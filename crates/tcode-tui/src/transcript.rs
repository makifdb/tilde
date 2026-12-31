//! Transcript cells, tool entries, history reconstruction and line rendering.

use super::*;

#[derive(Debug, Clone)]
pub(crate) struct ToolEntry {
    pub(crate) id: String,
    pub(crate) name: String,
    pub(crate) label: String,
    pub(crate) command: Option<String>,
    pub(crate) exploration: bool,
    pub(crate) ui: Option<ToolUi>,
    pub(crate) result: Option<ToolResultInfo>,
    pub(crate) output: Option<String>,
    pub(crate) detail: Option<String>,
    /// First attachment modality the current model cannot consume.
    pub(crate) omitted_attachment: Option<Modality>,
    pub(crate) started_at: Instant,
}

#[derive(Debug, Clone)]
pub(crate) struct ToolResultInfo {
    pub(crate) ok: bool,
    pub(crate) summary: String,
    pub(crate) duration_ms: u64,
}

pub(crate) fn tool_entry_from_started(
    call_id: Arc<str>,
    name: Arc<str>,
    preview: String,
) -> ToolEntry {
    let command = (name.as_ref() == "bash")
        .then(|| bash_command(&preview))
        .flatten();
    let exploration = tool_is_exploration(&name, command.as_deref());
    ToolEntry {
        id: call_id.to_string(),
        name: name.to_string(),
        label: format_tool_call(&name, &preview),
        command,
        exploration,
        ui: None,
        result: None,
        output: None,
        detail: None,
        omitted_attachment: None,
        started_at: Instant::now(),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ToolVerbosity {
    Quiet,
    Full,
}

impl ToolVerbosity {
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Quiet => "quiet",
            Self::Full => "full",
        }
    }
}

#[derive(Debug, Clone)]
pub(crate) enum TranscriptCell {
    /// A group of source cells that was committed together. Grouping keeps
    /// spacing inside one event (for example two adjacent compaction notices)
    /// intact when the transcript is re-rendered at a new width.
    Group(Vec<TranscriptCell>),
    Markdown {
        text: String,
        dim: bool,
    },
    User {
        text: String,
        attachments: Vec<AttachmentBlock>,
    },
    Notice {
        text: String,
        style: Style,
        wrap: bool,
    },
    Reasoning {
        text: String,
    },
    Blank,
    ToolCard(Box<ToolEntry>),
    ToolGroup(Vec<ToolEntry>),
}

pub(crate) fn history_cells_from_messages(
    messages: &[Message],
    provider: &str,
    model: &str,
) -> Vec<TranscriptCell> {
    let mut cells = Vec::new();
    let results: std::collections::HashMap<&str, &ToolResult> = messages
        .iter()
        .flat_map(Message::tool_results)
        .map(|result| (result.call_id.as_ref(), result))
        .collect();
    let mut tools: Vec<ToolEntry> = Vec::new();
    for message in messages {
        match message.role {
            Role::User => {
                // Prompt section updates and goal prompts are internal
                // harness context, not user bubbles.
                if matches!(
                    message.kind,
                    Some(
                        MessageKind::PromptUpdate
                            | MessageKind::GoalContext
                            | MessageKind::GoalContinuation
                            | MessageKind::GoalBudgetLimit
                            | MessageKind::TodoContinuation
                            | MessageKind::UserShellResult
                            | MessageKind::SubagentLaunch
                    )
                ) {
                    continue;
                }
                let text = message.text();
                let attachments: Vec<AttachmentBlock> = message.attachments().cloned().collect();
                if text.starts_with("[background-task-result]")
                    || text.starts_with("[background-job-result]")
                {
                    if !cells.last().map(cell_ends_blank).unwrap_or(true) {
                        cells.push(TranscriptCell::Blank);
                    }
                    cells.push(TranscriptCell::Notice {
                        text: background_result_notice(&text).unwrap_or(text),
                        style: theme::accent(),
                        wrap: true,
                    });
                } else if !text.is_empty() || !attachments.is_empty() {
                    if !cells.last().map(cell_ends_blank).unwrap_or(true) {
                        cells.push(TranscriptCell::Blank);
                    }
                    cells.push(TranscriptCell::User { text, attachments });
                }
            }
            Role::Assistant => {
                if let Some(reasoning) = message.reasoning() {
                    if !cells.last().map(cell_ends_blank).unwrap_or(true) {
                        cells.push(TranscriptCell::Blank);
                    }
                    cells.push(TranscriptCell::Reasoning {
                        text: reasoning.to_string(),
                    });
                }
                let text = message.text();
                if !text.is_empty() {
                    if !cells.last().map(cell_ends_blank).unwrap_or(true) {
                        cells.push(TranscriptCell::Blank);
                    }
                    cells.push(TranscriptCell::Markdown { text, dim: false });
                }
                let mut calls = message.tool_calls().peekable();
                if calls.peek().is_some() {
                    for call in calls {
                        let result = results.get(call.id.as_ref()).copied();
                        tools.push(history_tool_entry(call, result, provider, model));
                    }
                    let entries = std::mem::take(&mut tools);
                    let mut index = 0;
                    while index < entries.len() {
                        if entries[index].exploration {
                            let start = index;
                            while index < entries.len() && entries[index].exploration {
                                index += 1;
                            }
                            if !cells.last().map(cell_ends_blank).unwrap_or(true) {
                                cells.push(TranscriptCell::Blank);
                            }
                            cells.push(TranscriptCell::ToolGroup(entries[start..index].to_vec()));
                        } else {
                            if !cells.last().map(cell_ends_blank).unwrap_or(true) {
                                cells.push(TranscriptCell::Blank);
                            }
                            cells.push(TranscriptCell::ToolCard(Box::new(entries[index].clone())));
                            index += 1;
                        }
                    }
                }
            }
            Role::System | Role::Tool => {}
        }
    }
    cells
}

pub(crate) fn styled_line_view(
    spans: &[Span<'static>],
    bg: Option<Color>,
    width: usize,
) -> Line<'static> {
    let mut rendered = spans.to_vec();
    if let Some(bg) = bg {
        let mut used = 0usize;
        for span in &mut rendered {
            used += UnicodeWidthStr::width(span.content.as_ref());
            if span.style.bg.is_none() {
                span.style = span.style.bg(bg);
            }
        }
        let pad = width.saturating_sub(used);
        if pad > 0 {
            rendered.push(Span::styled(" ".repeat(pad), Style::default().bg(bg)));
        }
    }
    Line::from(rendered)
}

pub(crate) fn stored_line_view(line: &StoredLine, width: usize) -> Line<'static> {
    styled_line_view(&line.spans, line.bg, width)
}

pub(crate) fn cell_plain_text(cell: &TranscriptCell) -> String {
    match cell {
        TranscriptCell::Group(cells) => cells
            .iter()
            .map(cell_plain_text)
            .filter(|text| !text.trim().is_empty())
            .collect::<Vec<_>>()
            .join("\n"),
        TranscriptCell::Markdown { text, .. } | TranscriptCell::Reasoning { text } => text.clone(),
        TranscriptCell::User { text, .. } => text.clone(),
        TranscriptCell::Notice { text, .. } => text.clone(),
        TranscriptCell::Blank => String::new(),
        TranscriptCell::ToolCard(tool) => tool_plain_text(tool),
        TranscriptCell::ToolGroup(tools) => tools
            .iter()
            .map(tool_plain_text)
            .collect::<Vec<_>>()
            .join("\n"),
    }
}

pub(crate) fn tool_plain_text(tool: &ToolEntry) -> String {
    let mut out = tool.label.clone();
    if let Some(command) = &tool.command {
        out.push('\n');
        out.push_str(command);
    }
    if let Some(output) = &tool.output {
        out.push('\n');
        out.push_str(output);
    }
    if let Some(detail) = &tool.detail {
        out.push('\n');
        out.push_str(detail);
    }
    if let Some(result) = &tool.result {
        out.push('\n');
        out.push_str(&result.summary);
    }
    out
}

impl App {
    pub(crate) fn finalize_live(&mut self, stop: StopReason) {
        let reasoning = std::mem::take(&mut self.live_reasoning);
        let text = std::mem::take(&mut self.live);
        self.live_markdown_cache.reset();
        self.live_reasoning_cache.reset();
        if reasoning.trim().is_empty() && text.trim().is_empty() {
            return;
        }
        self.live_revision = self.live_revision.wrapping_add(1);
        self.pending_live_commit = Some(PendingLiveCommit {
            reasoning: None,
            markdown_lead: None,
        });
        if !reasoning.trim().is_empty() {
            self.push_reasoning_cell(&reasoning);
        }
        if text.trim().is_empty() {
            if let Some(commit) = self.pending_live_commit.take() {
                if let Some(key) = commit.reasoning {
                    self.set_live_tail_remap(vec![TailTarget { key, lead_rows: 0 }]);
                }
            }
            return;
        }
        self.last_assistant_text = text.clone();
        let aborted = stop == StopReason::Aborted;
        self.ensure_blank();
        let markdown_lead = if self
            .pending
            .iter()
            .all(|cell| matches!(cell, TranscriptCell::Blank))
        {
            Some(self.pending.len())
        } else {
            None
        };
        if let Some(commit) = self.pending_live_commit.as_mut() {
            commit.markdown_lead = markdown_lead;
        }
        self.pending
            .push(TranscriptCell::Markdown { text, dim: aborted });
    }

    pub(crate) fn push_reasoning_cell(&mut self, reasoning: &str) {
        self.ensure_blank();
        self.flush_pending_cell();
        self.live_cells.push(TranscriptCell::Reasoning {
            text: reasoning.to_string(),
        });
        let key = BlockKey::Cell {
            stream: LIVE_STREAM,
            id: self.live_cache.base_id() + (self.live_cells.len() - 1) as u64,
        };
        if let Some(commit) = self.pending_live_commit.as_mut() {
            commit.reasoning = Some(key);
        }
        self.last_committed_blank = Some(false);
    }

    /// Arms the anchor rewrite from the held live tail onto the cells that now
    /// hold the same text.
    pub(crate) fn set_live_tail_remap(&mut self, targets: Vec<TailTarget>) {
        let Some(hold) = self.tail_hold.as_ref() else {
            return;
        };
        if hold.kind != TailKind::Live {
            return;
        }
        self.transcript_scroll.set_tail_remap(TailRemap {
            from: TailKind::Live,
            source_rows: hold.lines.len(),
            targets,
        });
    }

    pub(crate) fn flush_tool_entries(&mut self, force: bool) {
        if self.tool_entries.is_empty() {
            return;
        }
        if !force && self.tool_entries.iter().any(|tool| tool.result.is_none()) {
            return;
        }
        let entries = std::mem::take(&mut self.tool_entries);
        let mut index = 0;
        while index < entries.len() {
            if entries[index].exploration {
                let start = index;
                while index < entries.len() && entries[index].exploration {
                    index += 1;
                }
                self.push_explored_group(&entries[start..index]);
            } else {
                self.push_tool_card(&entries[index]);
                index += 1;
            }
        }
        self.dirty = true;
    }

    pub(crate) fn push_tool_card(&mut self, tool: &ToolEntry) {
        self.push_tool_cell(TranscriptCell::ToolCard(Box::new(tool.clone())));
    }

    pub(crate) fn push_explored_group(&mut self, calls: &[ToolEntry]) {
        if calls.is_empty() {
            return;
        }
        self.push_tool_cell(TranscriptCell::ToolGroup(calls.to_vec()));
    }

    pub(crate) fn commit_pending(&mut self) {
        if self.pending.is_empty() {
            return;
        }
        self.flush_pending_cell();
        self.dirty = true;
    }

    pub(crate) fn flush_pending_cell(&mut self) {
        if self.pending.is_empty() {
            return;
        }
        let pending = std::mem::take(&mut self.pending);
        self.last_committed_blank = Some(cell_ends_blank(
            pending.last().expect("pending was checked above"),
        ));
        self.live_cells.push(TranscriptCell::Group(pending));
        if let Some(commit) = self.pending_live_commit.as_mut() {
            if commit.markdown_lead.is_none() {
                return;
            }
        } else {
            return;
        }
        let commit = self
            .pending_live_commit
            .take()
            .expect("pending commit was checked above");
        let Some(lead_rows) = commit.markdown_lead else {
            return;
        };
        let key = BlockKey::Cell {
            stream: LIVE_STREAM,
            id: self.live_cache.base_id() + (self.live_cells.len() - 1) as u64,
        };
        let mut targets = Vec::new();
        if let Some(reasoning) = commit.reasoning {
            targets.push(TailTarget {
                key: reasoning,
                lead_rows: 0,
            });
        }
        targets.push(TailTarget { key, lead_rows });
        self.set_live_tail_remap(targets);
    }

    pub(crate) fn push_tool_cell(&mut self, cell: TranscriptCell) {
        self.flush_pending_cell();
        self.live_cells.push(cell);
        self.last_committed_blank = Some(false);
    }

    /// Renders the streaming live block, reusing the previous render while the
    /// content, width and reasoning visibility are unchanged.
    pub(crate) fn live_tail_lines(&mut self, width: usize) -> Option<Rc<Vec<StoredLine>>> {
        let has_running_tool = self.tool_entries.iter().any(|tool| tool.result.is_none());
        if self.live.is_empty()
            && (!self.show_reasoning || self.live_reasoning.is_empty())
            && !has_running_tool
        {
            return None;
        }
        let key = LiveTailKey {
            width,
            revision: self.live_revision,
            show_reasoning: self.show_reasoning,
        };
        if let Some(cache) = self.live_tail_cache.as_ref() {
            if cache.key == key {
                return Some(Rc::clone(&cache.lines));
            }
        }
        let mut lines = Vec::new();
        if self.show_reasoning && !self.live_reasoning.is_empty() {
            let prose_style = Style::default()
                .fg(theme::muted_color())
                .add_modifier(Modifier::ITALIC);
            let prefix_width = UnicodeWidthStr::width("∴ ");
            let inner = width.saturating_sub(prefix_width).max(1);
            let options = markdown::MarkdownOptions {
                prose_style,
                preserve_soft_breaks: true,
                hyperlinks: self.hyperlinks,
                streaming: true,
            };
            let rendered =
                self.live_reasoning_cache
                    .render(self.live_reasoning.trim(), inner, options);
            for (index, line) in rendered.into_iter().enumerate() {
                let mut stored = StoredLine::from_markdown(line);
                let prefix = if index == 0 { "∴ " } else { "  " };
                let mut spans = vec![Span::styled(prefix.to_string(), theme::muted())];
                spans.append(&mut stored.spans);
                stored.spans = spans;
                for link in &mut stored.links {
                    link.start += prefix_width;
                    link.end += prefix_width;
                }
                lines.push(stored);
            }
        }
        if !self.live.is_empty() {
            let options = markdown::MarkdownOptions {
                hyperlinks: self.hyperlinks,
                streaming: true,
                ..markdown::MarkdownOptions::default()
            };
            lines.extend(
                self.live_markdown_cache
                    .render(&self.live, width, options)
                    .into_iter()
                    .map(StoredLine::from_markdown),
            );
        }
        for tool in self
            .tool_entries
            .iter()
            .filter(|tool| tool.result.is_none())
        {
            lines.extend(tool_running_lines(tool, width, self.tool_verbosity));
        }
        // The layout reserves the blank row above the bottom bar, so tails must
        // not append their own trailing padding.
        let lines = Rc::new(lines);
        self.live_tail_cache = Some(LiveTailCache {
            key,
            lines: Rc::clone(&lines),
        });
        Some(lines)
    }

    pub(crate) fn transcript_tail_parts(&mut self, width: usize) -> Vec<TailPart> {
        let mut parts = Vec::new();
        let overlay_visible = !self.pending_approvals.is_empty()
            || self.auth_modal.is_some()
            || self.tasks_modal.is_some()
            || self.usage_modal.is_some()
            || self.btw_modal.is_some()
            || self.shell_modal.is_some();
        let reading_tail = self.transcript_scroll.reading_tail_kind();
        let held = self
            .tail_hold
            .as_ref()
            .filter(|hold| reading_tail == Some(hold.kind) && hold.width == width)
            .map(|hold| TailPart::from_rc(hold.kind, Rc::clone(&hold.lines), hold.connect_auto));
        if let Some(held) = held {
            parts.push(held);
        } else if !overlay_visible {
            if let Some(lines) = self.live_tail_lines(width) {
                if !lines.is_empty() {
                    parts.push(TailPart::from_rc(TailKind::Live, lines, true));
                }
            }
        }
        if self.active
            && self.live.is_empty()
            && (!self.show_reasoning || self.live_reasoning.is_empty())
            && self.tool_entries.is_empty()
            && self.pending_approvals.is_empty()
            && self.palette.is_none()
            && self.auth_modal.is_none()
            && self.tasks_modal.is_none()
            && self.usage_modal.is_none()
            && self.btw_modal.is_none()
            && self.shell_modal.is_none()
        {
            parts.push(TailPart::new(
                TailKind::Working,
                vec![StoredLine::plain(self.working_text(), theme::accent())],
                true,
            ));
        }
        parts
    }
}
