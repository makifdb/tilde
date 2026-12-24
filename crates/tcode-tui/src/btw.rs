//! Side-question ("btw") modal state, rendering and agent events.

use super::*;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum BtwPhase {
    Compose,
    Running,
    Cancelling,
    Done,
    Promoting,
    Saving,
}

/// State of the `/btw` side fork modal. The fork itself runs in the host as an
/// independent Agent with its own session; this modal only renders its event
/// stream and collects follow-up questions.
#[derive(Debug, Clone)]
pub(crate) struct BtwModal {
    pub(crate) id: u64,
    pub(crate) phase: BtwPhase,
    pub(crate) input: String,
    pub(crate) cursor: usize,
    pub(crate) selection: Option<TextSelection>,
    /// Inherited main-conversation snapshot, rendered above the side-fork turns.
    pub(crate) history: Vec<TranscriptCell>,
    pub(crate) cells: Vec<TranscriptCell>,
    pub(crate) live: String,
    pub(crate) live_reasoning: String,
    pub(crate) tools: Vec<ToolEntry>,
    pub(crate) usage: Usage,
    pub(crate) started: bool,
    pub(crate) awaiting_first: bool,
    pub(crate) cancel_requested: bool,
    pub(crate) placeholder_cells: Vec<TranscriptCell>,
    pub(crate) history_cache: CellChunkCache,
    pub(crate) cells_cache: CellChunkCache,
    pub(crate) placeholder_cache: CellChunkCache,
    pub(crate) history_chunks: VecDeque<HistoryChunk>,
    pub(crate) history_start_index: usize,
    pub(crate) history_end_index: usize,
    pub(crate) history_total: usize,
    pub(crate) history_exhausted: bool,
    pub(crate) history_request: Option<u64>,
    pub(crate) history_request_seq: u64,
    pub(crate) frame_tick: u64,
    pub(crate) scroll: TranscriptScroll,
    pub(crate) live_revision: u64,
    pub(crate) tail_hold: Option<TailHold>,
    pub(crate) tail_cache: Option<BtwTailCache>,
}

impl BtwModal {
    pub(crate) fn new(id: u64) -> Self {
        Self {
            id,
            phase: BtwPhase::Compose,
            input: String::new(),
            cursor: 0,
            selection: None,
            history: Vec::new(),
            cells: Vec::new(),
            live: String::new(),
            live_reasoning: String::new(),
            tools: Vec::new(),
            usage: Usage::default(),
            started: false,
            awaiting_first: false,
            cancel_requested: false,
            placeholder_cells: Vec::new(),
            history_cache: CellChunkCache::new(),
            cells_cache: CellChunkCache::new(),
            placeholder_cache: CellChunkCache::new(),
            history_chunks: VecDeque::new(),
            history_start_index: 0,
            history_end_index: 0,
            history_total: 0,
            history_exhausted: true,
            history_request: None,
            history_request_seq: 0,
            frame_tick: 0,
            scroll: TranscriptScroll::new(),
            live_revision: 0,
            tail_hold: None,
            tail_cache: None,
        }
    }

    pub(crate) fn busy(&self) -> bool {
        matches!(self.phase, BtwPhase::Running | BtwPhase::Cancelling)
    }

    pub(crate) fn promoting(&self) -> bool {
        self.phase == BtwPhase::Promoting
    }

    pub(crate) fn saving(&self) -> bool {
        self.phase == BtwPhase::Saving
    }

    pub(crate) fn input_enabled(&self) -> bool {
        !self.busy() && !self.promoting() && !self.saving()
    }

    pub(crate) fn ensure_blank(&mut self) {
        let last_blank = self.cells.last().map(cell_ends_blank).unwrap_or(true);
        if !last_blank {
            self.cells.push(TranscriptCell::Blank);
        }
    }

    pub(crate) fn insert_char(&mut self, ch: char) {
        self.input.insert(self.cursor, ch);
        self.cursor += ch.len_utf8();
    }

    pub(crate) fn insert_text(&mut self, text: &str) {
        if text.is_empty() {
            return;
        }
        self.input.insert_str(self.cursor, text);
        self.cursor += text.len();
    }

    pub(crate) fn delete_backward(&mut self) {
        if self.cursor == 0 {
            return;
        }
        let start = prev_boundary(&self.input, self.cursor);
        self.input.replace_range(start..self.cursor, "");
        self.cursor = start;
    }

    pub(crate) fn delete_forward(&mut self) {
        if self.cursor >= self.input.len() {
            return;
        }
        let end = next_boundary(&self.input, self.cursor);
        self.input.replace_range(self.cursor..end, "");
    }

    pub(crate) fn finalize_live(&mut self, stop: StopReason) {
        let reasoning = std::mem::take(&mut self.live_reasoning);
        let text = std::mem::take(&mut self.live);
        self.live_revision = self.live_revision.wrapping_add(1);
        let mut reasoning_key = None;
        if !reasoning.trim().is_empty() {
            self.ensure_blank();
            self.cells
                .push(TranscriptCell::Reasoning { text: reasoning });
            reasoning_key = Some(self.cell_key(self.cells.len() - 1));
        }
        let mut markdown_key = None;
        if !text.trim().is_empty() {
            let aborted = stop == StopReason::Aborted;
            self.ensure_blank();
            self.cells
                .push(TranscriptCell::Markdown { text, dim: aborted });
            markdown_key = Some(self.cell_key(self.cells.len() - 1));
        }
        if let Some(key) = reasoning_key {
            self.arm_tail_remap(TailKind::BtwReasoning, key);
        }
        if let Some(key) = markdown_key {
            self.arm_tail_remap(TailKind::BtwLive, key);
        }
    }

    pub(crate) fn cell_key(&self, index: usize) -> BlockKey {
        BlockKey::Cell {
            stream: LIVE_STREAM,
            id: self.cells_cache.base_id() + index as u64,
        }
    }

    /// Keeps a reader anchored in a streaming modal block on the same text once
    /// that block is committed into a cell.
    pub(crate) fn arm_tail_remap(&mut self, from: TailKind, key: BlockKey) {
        let Some(hold) = self.tail_hold.as_ref().filter(|hold| hold.kind == from) else {
            return;
        };
        self.scroll.set_tail_remap(TailRemap {
            from,
            source_rows: hold.lines.len(),
            targets: vec![TailTarget { key, lead_rows: 0 }],
        });
    }

    pub(crate) fn install_snapshot_history(
        &mut self,
        history: Vec<TranscriptCell>,
        start_index: usize,
        end_index: usize,
        total: usize,
    ) {
        let cell_count = history.len();
        self.history = history;
        self.placeholder_cells.clear();
        self.history_cache.reset();
        self.placeholder_cache.reset();
        self.history_chunks.clear();
        if start_index < total || cell_count > 0 {
            self.history_chunks.push_back(HistoryChunk {
                start_index,
                end_index,
                cell_count,
                last_used: 0,
            });
        }
        self.history_start_index = start_index;
        self.history_end_index = end_index;
        self.history_total = total;
        self.history_exhausted = start_index == 0;
        self.history_request = None;
    }

    pub(crate) fn sync_history_placeholder(&mut self) {
        let gap = self.history_end_index < self.history_total;
        if gap {
            if self.placeholder_cells.is_empty() {
                self.placeholder_cells.push(TranscriptCell::Notice {
                    text: "… loading newer history …".to_string(),
                    style: theme::muted(),
                    wrap: false,
                });
                self.placeholder_cache.reset();
            }
        } else if !self.placeholder_cells.is_empty() {
            self.placeholder_cells.clear();
            self.placeholder_cache.reset();
        }
    }

    pub(crate) fn touch_visible_history(&mut self, visible: &[(usize, u64, u64)]) {
        let Some((visible_min, visible_max)) = visible
            .iter()
            .find(|(stream, _, _)| *stream == 0)
            .map(|(_, min, max)| (*min, *max))
        else {
            return;
        };
        let base = self.history_cache.base_id();
        let mut position = 0usize;
        for chunk in &mut self.history_chunks {
            let count = chunk.cell_count as u64;
            if count > 0 {
                let start = base + position as u64;
                let end = start + count - 1;
                if start <= visible_max && end >= visible_min {
                    chunk.last_used = self.frame_tick;
                }
            }
            position += chunk.cell_count;
        }
    }

    pub(crate) fn chunk_visible(start: u64, count: usize, visible: Option<(u64, u64)>) -> bool {
        if count == 0 {
            return false;
        }
        let Some((visible_min, visible_max)) = visible else {
            return false;
        };
        let end = start.saturating_add(count as u64 - 1);
        start <= visible_max && end >= visible_min
    }

    pub(crate) fn enforce_history_budget(&mut self, visible: &[(usize, u64, u64)]) -> bool {
        self.touch_visible_history(visible);
        let visible_history = visible
            .iter()
            .find(|(stream, _, _)| *stream == 0)
            .map(|(_, min, max)| (*min, *max));
        let mut changed = false;
        loop {
            if self.history_chunks.len() <= 1 {
                break;
            }
            let over_chunks = self.history_chunks.len() > MAX_LOADED_HISTORY_CHUNKS;
            let over_cells = self.history.len() > MAX_LOADED_HISTORY_CELLS;
            if !over_chunks && !over_cells {
                break;
            }
            let base = self.history_cache.base_id();
            let front = *self.history_chunks.front().expect("checked non-empty");
            let back = *self.history_chunks.back().expect("checked non-empty");
            let front_visible = Self::chunk_visible(base, front.cell_count, visible_history);
            let back_start = base + (self.history.len().saturating_sub(back.cell_count)) as u64;
            let back_visible = Self::chunk_visible(back_start, back.cell_count, visible_history);
            let can_front = !front_visible;
            let can_back = !back_visible;
            if !can_front && !can_back {
                break;
            }
            let evict_back = match (visible_history, can_front, can_back) {
                (None, _, _) => false,
                (_, true, true) => back.last_used <= front.last_used,
                (_, false, true) => true,
                (_, true, false) => false,
                _ => break,
            };
            if evict_back {
                let chunk = self.history_chunks.pop_back().expect("checked non-empty");
                let new_len = self.history.len().saturating_sub(chunk.cell_count);
                self.history.truncate(new_len);
                self.history_cache.truncate_back(new_len);
                self.history_end_index = chunk.start_index;
                self.sync_history_placeholder();
            } else {
                let chunk = self.history_chunks.pop_front().expect("checked non-empty");
                self.history.drain(..chunk.cell_count);
                self.history_cache.drain_front(chunk.cell_count);
                self.history_start_index = chunk.end_index;
                if self.history_start_index > 0 {
                    self.history_exhausted = false;
                }
            }
            changed = true;
        }
        changed
    }

    pub(crate) fn flush_tools(&mut self, force: bool) {
        if self.tools.is_empty() {
            return;
        }
        if !force && self.tools.iter().any(|tool| tool.result.is_none()) {
            return;
        }
        let entries = std::mem::take(&mut self.tools);
        let mut index = 0;
        while index < entries.len() {
            if entries[index].exploration {
                let start = index;
                while index < entries.len() && entries[index].exploration {
                    index += 1;
                }
                self.ensure_blank();
                self.cells
                    .push(TranscriptCell::ToolGroup(entries[start..index].to_vec()));
            } else {
                self.ensure_blank();
                self.cells
                    .push(TranscriptCell::ToolCard(Box::new(entries[index].clone())));
                index += 1;
            }
        }
    }
}

pub(crate) fn btw_modal_title(modal: &BtwModal, spinner: &str) -> String {
    let status = match modal.phase {
        BtwPhase::Compose => "ask a question".to_string(),
        BtwPhase::Running => format!("{spinner} running"),
        BtwPhase::Cancelling => format!("{spinner} cancelling"),
        BtwPhase::Done => "ready for follow-up".to_string(),
        BtwPhase::Promoting => format!("{spinner} switching to main"),
        BtwPhase::Saving => format!("{spinner} saving fork"),
    };
    let tokens = modal.usage.input.saturating_add(modal.usage.output);
    if tokens > 0 {
        format!(
            " /btw · side fork · {status} · {} tok ",
            tcode_core::token_label(tokens)
        )
    } else {
        format!(" /btw · side fork · {status} ")
    }
}

pub(crate) fn btw_modal_footer(modal: &BtwModal) -> String {
    match modal.phase {
        BtwPhase::Compose => " /btw — Enter ask · Shift+Enter newline · Esc close ".to_string(),
        BtwPhase::Running | BtwPhase::Cancelling => " /btw — Esc cancel ".to_string(),
        BtwPhase::Done => {
            " /btw — Enter follow-up · Ctrl+P make main · Ctrl+S save fork · PgUp/PgDn scroll · Esc close "
                .to_string()
        }
        BtwPhase::Promoting => " /btw — switching to main conversation… ".to_string(),
        BtwPhase::Saving => " /btw — saving fork as a new session… ".to_string(),
    }
}

pub(crate) fn btw_tail_parts(
    modal: &mut BtwModal,
    width: usize,
    expanded: bool,
    verbosity: ToolVerbosity,
    show_reasoning: bool,
    edit_diff_style: EditDiffStyle,
) -> Vec<TailPart> {
    let mut parts = Vec::new();
    let reading_tail = modal.scroll.reading_tail_kind();
    let key = LiveTailKey {
        width,
        revision: modal.live_revision,
        show_reasoning,
    };
    let (reasoning, live) = match modal.tail_cache.as_ref().filter(|cache| cache.key == key) {
        Some(cache) => (cache.reasoning.clone(), cache.live.clone()),
        None => {
            let reasoning = if show_reasoning && !modal.live_reasoning.is_empty() {
                let lines = reasoning_lines(&modal.live_reasoning, width);
                (!lines.is_empty()).then(|| Rc::new(lines))
            } else {
                None
            };
            let live = if !modal.live.is_empty() {
                let lines: Vec<StoredLine> = render_markdown(&modal.live, width)
                    .into_iter()
                    .map(StoredLine::from_markdown)
                    .collect();
                (!lines.is_empty()).then(|| Rc::new(lines))
            } else {
                None
            };
            modal.tail_cache = Some(BtwTailCache {
                key,
                reasoning: reasoning.clone(),
                live: live.clone(),
            });
            (reasoning, live)
        }
    };
    let held = |kind: TailKind| {
        modal
            .tail_hold
            .as_ref()
            .filter(|hold| hold.kind == kind && hold.width == width && reading_tail == Some(kind))
            .map(|hold| TailPart::from_rc(kind, Rc::clone(&hold.lines), hold.connect_auto))
    };
    if let Some(part) = held(TailKind::BtwReasoning) {
        parts.push(part);
    } else if let Some(lines) = reasoning {
        parts.push(TailPart::from_rc(TailKind::BtwReasoning, lines, true));
    }
    if let Some(part) = held(TailKind::BtwLive) {
        parts.push(part);
    } else if let Some(lines) = live {
        parts.push(TailPart::from_rc(TailKind::BtwLive, lines, true));
    }
    for (index, tool) in modal.tools.iter().enumerate() {
        let lines = tool_entry_lines(tool, width, expanded, verbosity, edit_diff_style);
        if !lines.is_empty() {
            parts.push(TailPart::new(TailKind::BtwTool(index), lines, true));
        }
    }
    parts
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn render_btw_modal(
    frame: &mut Frame,
    area: Rect,
    modal: &mut BtwModal,
    spinner: &str,
    expanded: bool,
    verbosity: ToolVerbosity,
    show_reasoning: bool,
    edit_diff_style: EditDiffStyle,
) -> (Rect, Vec<String>, bool, bool, bool) {
    if area.height < 4 || area.width < 12 {
        return (Rect::new(0, 0, 0, 0), Vec::new(), false, false, false);
    }
    let modal_width = area
        .width
        .saturating_sub(2)
        .max(area.width.min(20))
        .min(area.width);
    let modal_height = area
        .height
        .saturating_sub(2)
        .max(10.min(area.height))
        .min(area.height);
    let rect = Rect::new(
        area.x + (area.width - modal_width) / 2,
        area.y + (area.height - modal_height) / 2,
        modal_width,
        modal_height,
    );
    frame.render_widget(Clear, rect);
    frame
        .buffer_mut()
        .set_style(rect, Style::default().fg(BTW_SURFACE_FG).bg(BTW_SURFACE_BG));
    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(theme::accent())
        .title(Line::from(Span::styled(
            btw_modal_title(modal, spinner),
            theme::accent_bright().add_modifier(Modifier::BOLD),
        )));
    let inner = block.inner(rect);
    frame.render_widget(block, rect);
    if inner.width < 8 || inner.height < 4 {
        return (Rect::new(0, 0, 0, 0), Vec::new(), false, false, false);
    }
    let inner_width = inner.width as usize;
    let input_height = if modal.input_enabled() {
        3u16.min(inner.height.saturating_sub(1)).max(1)
    } else {
        1
    };
    // Keep one blank row between the transcript body and the input box.
    let spacer = u16::from(inner.height > input_height + 1);
    let body_height = inner
        .height
        .saturating_sub(input_height)
        .saturating_sub(spacer)
        .max(1);
    let body_area = Rect::new(inner.x, inner.y, inner.width, body_height);
    let input_y = inner.y + body_height + spacer;
    let input_area = Rect::new(
        inner.x,
        input_y,
        inner.width,
        inner.height.saturating_sub(body_height + spacer).max(1),
    );

    let config = LayoutConfig {
        width: inner_width,
        expanded,
        verbosity,
        show_reasoning,
        edit_diff_style,
    };
    let tail = btw_tail_parts(
        modal,
        inner_width,
        expanded,
        verbosity,
        show_reasoning,
        edit_diff_style,
    );
    let tail_candidate = tail
        .iter()
        .find(|part| matches!(part.kind, TailKind::BtwReasoning | TailKind::BtwLive))
        .map(|part| (part.kind, Rc::clone(&part.lines), part.connect_auto));
    modal.frame_tick = modal.frame_tick.wrapping_add(1);
    let viewport = {
        let sections = vec![
            CellSection::new(&modal.history, &mut modal.history_cache),
            CellSection::new(&modal.placeholder_cells, &mut modal.placeholder_cache),
            CellSection::new(&modal.cells, &mut modal.cells_cache),
        ];
        let mut sequence = TranscriptSequence::new(config, sections, tail);
        render_viewport(
            &mut sequence,
            &mut modal.scroll,
            body_area.height.max(1) as usize,
            inner_width,
        )
    };
    match modal.scroll.reading_tail_kind() {
        Some(kind) => {
            if modal
                .tail_hold
                .as_ref()
                .is_some_and(|hold| hold.kind != kind || hold.width != inner_width)
            {
                modal.tail_hold = None;
            }
            if modal.tail_hold.is_none() {
                if let Some((part_kind, lines, connect_auto)) = tail_candidate {
                    if part_kind == kind {
                        modal.tail_hold = Some(TailHold {
                            kind,
                            width: inner_width,
                            lines,
                            connect_auto,
                        });
                    }
                }
            }
        }
        None => modal.tail_hold = None,
    }
    let near_top = viewport.near_top;
    let visible_cell_ranges = viewport.visible_cell_ranges;
    let placeholder_visible = visible_cell_ranges
        .iter()
        .any(|(stream, _, _)| *stream == 1);
    let budget_changed = modal.enforce_history_budget(&visible_cell_ranges);
    let screen_rows = viewport.rows;
    frame.render_widget(Paragraph::new(Text::from(viewport.lines)), body_area);

    if modal.input_enabled() {
        let block = Block::default()
            .borders(Borders::ALL)
            .border_style(Style::default().fg(if modal.phase == BtwPhase::Compose {
                theme::ACCENT
            } else {
                theme::SUBTLE
            }))
            .title(if modal.started {
                " follow-up question "
            } else {
                " side question "
            });
        let field = block.inner(input_area);
        frame.render_widget(block, input_area);
        if field.width > 3 && field.height > 0 {
            let prefix = " › ";
            let prefix_width = UnicodeWidthStr::width(prefix);
            let text_width = (field.width as usize).saturating_sub(prefix_width).max(1);
            let rows = composer_rows(&modal.input, text_width);
            let (cursor_row, cursor_col) =
                composer_cursor_at(&modal.input, modal.cursor, text_width);
            let visible_rows = field.height as usize;
            let start_row = cursor_row.saturating_sub(visible_rows.saturating_sub(1));
            let mut out: Vec<Line> = Vec::new();
            for (row_index, (start, end)) in
                rows.iter().enumerate().skip(start_row).take(visible_rows)
            {
                let empty = modal.input.is_empty();
                let text = if empty {
                    "Ask a side question…".to_string()
                } else {
                    modal.input[*start..*end].to_string()
                };
                let style = if empty { theme::muted() } else { theme::text() };
                let first_prefix = if row_index == 0 { prefix } else { "   " };
                out.push(Line::from(vec![
                    Span::styled(first_prefix.to_string(), theme::accent()),
                    Span::styled(text, style),
                ]));
            }
            frame.render_widget(Paragraph::new(Text::from(out)), field);
            let row_offset = cursor_row.saturating_sub(start_row);
            if row_offset < visible_rows {
                let x = field.x + prefix_width as u16 + cursor_col as u16;
                let y = field.y + row_offset as u16;
                frame.set_cursor_position(Position::new(
                    x.min(field.right().saturating_sub(1)),
                    y.min(field.bottom().saturating_sub(1)),
                ));
            }
        }
    } else {
        let status = match modal.phase {
            BtwPhase::Running => format!(" {spinner} running… Esc cancels"),
            BtwPhase::Cancelling => format!(" {spinner} cancelling…"),
            BtwPhase::Promoting => format!(" {spinner} switching to main conversation…"),
            BtwPhase::Saving => format!(" {spinner} saving fork as a new session…"),
            _ => String::new(),
        };
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(status, theme::accent()))),
            input_area,
        );
    }
    (
        body_area,
        screen_rows,
        near_top,
        placeholder_visible,
        budget_changed,
    )
}

impl App {
    pub(crate) fn btw_busy(&self) -> bool {
        self.btw_modal.as_ref().is_some_and(BtwModal::busy)
    }

    pub(crate) fn open_btw(&mut self, question: Option<String>) {
        if let Some(previous) = self.btw_modal.take() {
            self.handle.btw_close(previous.id);
        }
        self.btw_seq = self.btw_seq.wrapping_add(1).max(1);
        let id = self.btw_seq;
        self.palette = None;
        self.history_search = None;
        self.selection = None;
        self.btw_modal = Some(BtwModal::new(id));
        self.handle.btw_snapshot(id);
        if let Some(question) = question {
            let question = question.trim().to_string();
            if !question.is_empty() {
                if let Some(modal) = self.btw_modal.as_mut() {
                    modal.input = question;
                    modal.cursor = modal.input.len();
                }
                self.submit_btw();
            }
        }
        self.dirty = true;
    }

    pub(crate) fn submit_btw(&mut self) {
        let Some(modal) = self.btw_modal.as_mut() else {
            return;
        };
        if !modal.input_enabled() {
            return;
        }
        let question = modal.input.trim().to_string();
        if question.is_empty() {
            return;
        }
        let id = modal.id;
        let first = !modal.started;
        modal.started = true;
        modal.awaiting_first = first;
        modal.phase = BtwPhase::Running;
        modal.cancel_requested = false;
        modal.input.clear();
        modal.cursor = 0;
        modal.scroll.reset();
        modal.selection = None;
        modal.live.clear();
        modal.live_reasoning.clear();
        modal.live_revision = modal.live_revision.wrapping_add(1);
        modal.tail_hold = None;
        modal.tools.clear();
        modal.ensure_blank();
        modal.cells.push(TranscriptCell::User {
            text: question.clone(),
            attachments: Vec::new(),
        });
        if first {
            self.handle.btw_start(id, UserPrompt::text(question));
        } else {
            self.handle.btw_ask(id, UserPrompt::text(question));
        }
        self.dirty = true;
    }

    pub(crate) fn close_btw(&mut self) {
        if let Some(modal) = self.btw_modal.take() {
            self.handle.btw_close(modal.id);
            self.drop_approvals(|pending| pending.prompt.source.as_deref() != Some("btw"));
        }
        self.dirty = true;
    }

    pub(crate) fn cancel_btw(&mut self) {
        let Some(modal) = self.btw_modal.as_mut() else {
            return;
        };
        if !modal.busy() {
            return;
        }
        modal.phase = BtwPhase::Cancelling;
        modal.cancel_requested = true;
        let id = modal.id;
        self.handle.btw_cancel(id);
        self.drop_approvals(|pending| pending.prompt.source.as_deref() != Some("btw"));
        self.dirty = true;
    }

    pub(crate) fn promote_btw(&mut self) {
        let Some(modal) = self.btw_modal.as_mut() else {
            return;
        };
        if !modal.input_enabled() || modal.cells.is_empty() {
            return;
        }
        modal.phase = BtwPhase::Promoting;
        let id = modal.id;
        self.handle.btw_promote(id);
        self.dirty = true;
    }

    pub(crate) fn save_btw(&mut self) {
        let Some(modal) = self.btw_modal.as_mut() else {
            return;
        };
        if !modal.started || !modal.input_enabled() || modal.cells.is_empty() {
            return;
        }
        modal.phase = BtwPhase::Saving;
        let id = modal.id;
        self.handle.btw_save(id);
        self.dirty = true;
    }

    pub(crate) fn handle_btw_modal_event(&mut self, event: Event) -> bool {
        if self.btw_modal.is_none() {
            return false;
        }
        match event {
            Event::Paste(text) => {
                let normalized = normalize_paste(&text);
                let changed = if let Some(modal) = self.btw_modal.as_mut() {
                    if modal.input_enabled() {
                        modal.insert_text(&normalized);
                        true
                    } else {
                        false
                    }
                } else {
                    false
                };
                if changed {
                    self.dirty = true;
                }
            }
            Event::Mouse(mouse) => {
                let area = self.btw_body_area;
                let inside = area.width > 0
                    && area.height > 0
                    && mouse.column >= area.x
                    && mouse.column < area.right()
                    && mouse.row >= area.y
                    && mouse.row < area.bottom();
                let mut changed = false;
                let mut selected = None;
                if let Some(modal) = self.btw_modal.as_mut() {
                    match mouse.kind {
                        MouseEventKind::ScrollUp => {
                            modal.scroll.up(3);
                            modal.selection = None;
                            changed = true;
                        }
                        MouseEventKind::ScrollDown => {
                            modal.scroll.down(3);
                            modal.selection = None;
                            changed = true;
                        }
                        MouseEventKind::Down(MouseButton::Left) if inside => {
                            modal.scroll.freeze_for_selection();
                            modal.selection = Some(TextSelection {
                                anchor: (mouse.column, mouse.row),
                                focus: (mouse.column, mouse.row),
                            });
                            changed = true;
                        }
                        MouseEventKind::Drag(MouseButton::Left) => {
                            if let Some(mut selection) = modal.selection {
                                selection.focus = (
                                    mouse.column.clamp(area.x, area.right().saturating_sub(1)),
                                    mouse.row.clamp(area.y, area.bottom().saturating_sub(1)),
                                );
                                modal.selection = Some(selection);
                                changed = true;
                            }
                        }
                        MouseEventKind::Up(MouseButton::Left) => {
                            if let Some(selection) = modal.selection.take() {
                                if selection.anchor != selection.focus {
                                    selected = Some(selection);
                                }
                                modal.scroll.finish_selection();
                                changed = true;
                            }
                        }
                        _ => {}
                    }
                }
                if let Some(selection) = selected {
                    if let Some(text) = selected_text(&self.btw_screen_rows, area, selection) {
                        self.pending_copy = Some(text);
                    }
                }
                if changed {
                    self.dirty = true;
                }
            }
            Event::Key(key) if key.kind == KeyEventKind::Press => {
                let control = key.modifiers.contains(KeyModifiers::CONTROL);
                let alt = key.modifiers.contains(KeyModifiers::ALT);
                if control && key.code == KeyCode::Char('c') {
                    if self.btw_modal.as_ref().is_some_and(BtwModal::busy) {
                        self.cancel_btw();
                    } else {
                        self.close_btw();
                    }
                    return true;
                }
                if control && key.code == KeyCode::Char('p') {
                    self.promote_btw();
                    return true;
                }
                if control && key.code == KeyCode::Char('s') {
                    self.save_btw();
                    return true;
                }
                if control && matches!(key.code, KeyCode::Char('a' | 'e')) {
                    if let Some(modal) = self.btw_modal.as_mut() {
                        let (start, end) = cursor_line_bounds(&modal.input, modal.cursor);
                        modal.cursor = if key.code == KeyCode::Char('a') {
                            start
                        } else {
                            end
                        };
                        self.dirty = true;
                    }
                    return true;
                }
                if control && key.code == KeyCode::Char('u') {
                    if let Some(modal) = self.btw_modal.as_mut() {
                        if modal.input_enabled() {
                            modal.input.clear();
                            modal.cursor = 0;
                            self.dirty = true;
                        }
                    }
                    return true;
                }
                if alt {
                    return true;
                }
                match key.code {
                    KeyCode::Esc => {
                        let busy = self.btw_modal.as_ref().is_some_and(BtwModal::busy);
                        let promoting = self.btw_modal.as_ref().is_some_and(BtwModal::promoting);
                        let saving = self.btw_modal.as_ref().is_some_and(BtwModal::saving);
                        if busy {
                            self.cancel_btw();
                        } else if promoting || saving {
                            // A deferred save/promotion while the main run is
                            // active can be aborted before it finishes.
                            if self.active {
                                self.close_btw();
                            }
                        } else {
                            self.close_btw();
                        }
                    }
                    KeyCode::Enter if key.modifiers.contains(KeyModifiers::SHIFT) => {
                        if let Some(modal) = self.btw_modal.as_mut() {
                            if modal.input_enabled() {
                                modal.insert_char('\n');
                                self.dirty = true;
                            }
                        }
                    }
                    KeyCode::Enter => self.submit_btw(),
                    KeyCode::PageUp => {
                        if let Some(modal) = self.btw_modal.as_mut() {
                            modal.scroll.up(10);
                            modal.selection = None;
                            self.dirty = true;
                        }
                    }
                    KeyCode::PageDown => {
                        if let Some(modal) = self.btw_modal.as_mut() {
                            modal.scroll.down(10);
                            modal.selection = None;
                            self.dirty = true;
                        }
                    }
                    KeyCode::Char(ch) if !control => {
                        if let Some(modal) = self.btw_modal.as_mut() {
                            if modal.input_enabled() {
                                modal.insert_char(ch);
                                self.dirty = true;
                            }
                        }
                    }
                    KeyCode::Backspace => {
                        if let Some(modal) = self.btw_modal.as_mut() {
                            if modal.input_enabled() {
                                modal.delete_backward();
                                self.dirty = true;
                            }
                        }
                    }
                    KeyCode::Delete => {
                        if let Some(modal) = self.btw_modal.as_mut() {
                            if modal.input_enabled() {
                                modal.delete_forward();
                                self.dirty = true;
                            }
                        }
                    }
                    KeyCode::Left => {
                        if let Some(modal) = self.btw_modal.as_mut() {
                            if modal.input_enabled() {
                                modal.cursor = prev_boundary(&modal.input, modal.cursor);
                                self.dirty = true;
                            }
                        }
                    }
                    KeyCode::Right => {
                        if let Some(modal) = self.btw_modal.as_mut() {
                            if modal.input_enabled() {
                                modal.cursor = next_boundary(&modal.input, modal.cursor);
                                self.dirty = true;
                            }
                        }
                    }
                    KeyCode::Home => {
                        if let Some(modal) = self.btw_modal.as_mut() {
                            if modal.input_enabled() {
                                let (start, _) = cursor_line_bounds(&modal.input, modal.cursor);
                                modal.cursor = start;
                                self.dirty = true;
                            }
                        }
                    }
                    KeyCode::End => {
                        if let Some(modal) = self.btw_modal.as_mut() {
                            if modal.input_enabled() {
                                let (_, end) = cursor_line_bounds(&modal.input, modal.cursor);
                                modal.cursor = end;
                                self.dirty = true;
                            }
                        }
                    }
                    _ => {}
                }
            }
            _ => {}
        }
        true
    }

    pub(crate) fn on_btw_event(&mut self, id: u64, event: AgentEvent) {
        if let AgentEvent::BtwSaved { path: _, title } = event {
            if self.btw_modal.as_ref().is_some_and(|modal| modal.id == id) {
                self.btw_modal = None;
                self.drop_approvals(|pending| pending.prompt.source.as_deref() != Some("btw"));
                let label = title
                    .filter(|title| !title.trim().is_empty())
                    .unwrap_or_else(|| "new session".to_string());
                self.show_toast(format!("saved fork · {label}"));
                self.dirty = true;
            }
            return;
        }
        let model = self.model.clone();
        let provider = self.provider.clone();
        let Some(modal) = self.btw_modal.as_mut() else {
            return;
        };
        if modal.id != id {
            return;
        }
        let replaces_content = matches!(&event, AgentEvent::SessionChanged { .. })
            || matches!(
                &event,
                AgentEvent::HistoryPage { request_id, .. }
                    if *request_id == HISTORY_SNAPSHOT_REQUEST_ID
            );
        if replaces_content {
            modal.selection = None;
            modal.scroll.finish_selection();
        }
        match event {
            AgentEvent::RunStarted => {
                modal.awaiting_first = false;
                modal.phase = BtwPhase::Running;
                modal.cancel_requested = false;
            }
            AgentEvent::TurnStarted { .. } => {}
            AgentEvent::MessageDelta { delta } => {
                modal.flush_tools(true);
                modal.live.push_str(&delta);
                modal.live_revision = modal.live_revision.wrapping_add(1);
            }
            AgentEvent::ReasoningDelta { delta } => {
                modal.flush_tools(true);
                modal.live_reasoning.push_str(&delta);
                modal.live_revision = modal.live_revision.wrapping_add(1);
            }
            AgentEvent::MessageCompleted { stop } => {
                modal.flush_tools(true);
                modal.finalize_live(stop);
            }
            AgentEvent::ToolStarted {
                call_id,
                name,
                preview,
            } => {
                modal
                    .tools
                    .push(tool_entry_from_started(call_id, name, preview));
            }
            AgentEvent::ToolOutput { call_id, content } => {
                let call_id = call_id.to_string();
                if let Some(tool) = modal.tools.iter_mut().find(|tool| tool.id == call_id) {
                    let cleaned = display_tool_content(&content);
                    let preview: String = cleaned.chars().take(32 * 1024).collect();
                    if matches!(tool.name.as_str(), "write" | "edit") {
                        tool.detail = Some(preview.clone());
                    }
                    tool.output = Some(preview);
                }
            }
            AgentEvent::ToolFinished {
                call_id,
                ok,
                summary,
                duration_ms,
                usage,
                ui,
                attachment_modalities,
            } => {
                if let Some(usage) = usage {
                    modal.usage = add_usage(modal.usage, usage);
                }
                let call_id = call_id.to_string();
                let omitted = attachment_modalities.iter().copied().find(|modality| {
                    tcode_core::supports_modality(&provider, &model, *modality) == Some(false)
                });
                if let Some(tool) = modal.tools.iter_mut().find(|tool| tool.id == call_id) {
                    tool.omitted_attachment = omitted;
                    tool.ui = ui;
                    tool.result = Some(ToolResultInfo {
                        ok,
                        summary,
                        duration_ms,
                    });
                }
                if modal.tools.iter().all(|tool| tool.result.is_some()) {
                    modal.flush_tools(false);
                }
            }
            AgentEvent::CompactionStarted { reason } => {
                modal.flush_tools(true);
                modal.ensure_blank();
                modal.cells.push(TranscriptCell::Notice {
                    text: format!("compacting side context ({reason})…"),
                    style: theme::accent(),
                    wrap: false,
                });
            }
            AgentEvent::CompactionFinished { before, after } => {
                modal.ensure_blank();
                modal.cells.push(TranscriptCell::Notice {
                    text: format!("side context compacted: {before} → {after} tokens"),
                    style: theme::muted(),
                    wrap: false,
                });
            }
            AgentEvent::CompactionFailed { reason, message } => {
                modal.ensure_blank();
                modal.cells.push(TranscriptCell::Notice {
                    text: format!("side context compaction failed ({reason}): {message}"),
                    style: theme::warn(),
                    wrap: true,
                });
            }
            AgentEvent::Usage(usage) | AgentEvent::SubagentUsage(usage) => {
                modal.usage = add_usage(modal.usage, usage);
            }
            AgentEvent::BudgetExceeded { message } => {
                modal.ensure_blank();
                modal.cells.push(TranscriptCell::Notice {
                    text: message,
                    style: theme::warn(),
                    wrap: true,
                });
            }
            AgentEvent::Error { message, .. } => {
                modal.flush_tools(true);
                modal.finalize_live(StopReason::Aborted);
                let before_run = modal.awaiting_first;
                modal.awaiting_first = false;
                modal.ensure_blank();
                modal.cells.push(TranscriptCell::Notice {
                    text: format!("side fork error: {message}"),
                    style: theme::error(),
                    wrap: true,
                });
                if before_run {
                    modal.started = false;
                    modal.phase = BtwPhase::Compose;
                } else {
                    modal.phase = BtwPhase::Done;
                }
                modal.cancel_requested = false;
            }
            AgentEvent::RunFinished { reason } => {
                modal.flush_tools(true);
                let stop = if reason == RunEnd::Aborted {
                    StopReason::Aborted
                } else {
                    StopReason::Stop
                };
                modal.finalize_live(stop);
                modal.awaiting_first = false;
                if modal.cancel_requested && reason == RunEnd::Aborted {
                    modal.ensure_blank();
                    modal.cells.push(TranscriptCell::Notice {
                        text: "side fork cancelled".to_string(),
                        style: theme::muted(),
                        wrap: false,
                    });
                }
                if !matches!(modal.phase, BtwPhase::Promoting | BtwPhase::Saving) {
                    modal.phase = BtwPhase::Done;
                }
                modal.cancel_requested = false;
            }
            AgentEvent::Notice { message } => {
                modal.ensure_blank();
                modal.cells.push(TranscriptCell::Notice {
                    text: message,
                    style: theme::muted(),
                    wrap: true,
                });
            }
            AgentEvent::SessionChanged { messages, .. } => {
                let history = history_cells_from_messages(&messages, &provider, &model);
                let total = messages.len();
                modal.install_snapshot_history(history, 0, total, total);
                modal.scroll.reset();
            }
            AgentEvent::HistoryPage {
                request_id,
                start_index,
                end_index,
                total,
                has_more,
                messages,
            } => {
                if request_id == HISTORY_SNAPSHOT_REQUEST_ID {
                    let history = history_cells_from_messages(&messages, &provider, &model);
                    modal.install_snapshot_history(history, start_index, end_index, total);
                    modal.scroll.reset();
                } else if modal.history_request == Some(request_id) {
                    modal.history_request = None;
                    if end_index == modal.history_start_index {
                        if start_index >= modal.history_start_index {
                            modal.history_exhausted = true;
                        } else {
                            let mut page_cells =
                                history_cells_from_messages(&messages, &provider, &model);
                            let added = page_cells.len();
                            if added > 0 {
                                page_cells.extend(std::mem::take(&mut modal.history));
                                modal.history = page_cells;
                                if !modal.history_cache.prepend(added) {
                                    modal.history_cache.reset();
                                }
                            }
                            modal.history_chunks.push_front(HistoryChunk {
                                start_index,
                                end_index,
                                cell_count: added,
                                last_used: modal.frame_tick,
                            });
                            modal.history_start_index = start_index;
                            modal.history_exhausted = !has_more || start_index == 0;
                        }
                    } else if end_index > modal.history_end_index
                        && end_index <= modal.history_total
                        && modal.history_end_index < modal.history_total
                    {
                        let skip = modal
                            .history_end_index
                            .saturating_sub(start_index)
                            .min(messages.len());
                        let page_cells =
                            history_cells_from_messages(&messages[skip..], &provider, &model);
                        let added = page_cells.len();
                        if added > 0 {
                            modal.history.extend(page_cells);
                        }
                        let old_end = modal.history_end_index;
                        modal.history_chunks.push_back(HistoryChunk {
                            start_index: old_end,
                            end_index,
                            cell_count: added,
                            last_used: modal.frame_tick,
                        });
                        modal.history_end_index = end_index;
                        modal.sync_history_placeholder();
                    } else {
                        modal.history_exhausted = !has_more || total == 0;
                    }
                }
            }
            AgentEvent::RequestPrefix { .. }
            | AgentEvent::SessionWindow { .. }
            | AgentEvent::GoalUpdated { .. }
            | AgentEvent::TodoUpdated { .. }
            | AgentEvent::LoopUpdated { .. }
            | AgentEvent::Btw { .. }
            | AgentEvent::BtwSaved { .. }
            | AgentEvent::SessionTitle { .. }
            | AgentEvent::SessionAttached { .. }
            | AgentEvent::UserPromptDelivered { .. }
            | AgentEvent::PromptDequeued { .. }
            | AgentEvent::PromptRestored { .. }
            | AgentEvent::QueueCleared { .. }
            | AgentEvent::Idle => {}
        }
        self.dirty = true;
    }
}
