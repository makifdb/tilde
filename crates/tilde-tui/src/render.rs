//! Frame rendering: status bar, transcript area, composer, overlays and selection.

use super::*;

use crate::markdown::LineLink;
use ratatui::buffer::{Buffer, CellDiffOption, CellWidth};
use std::num::NonZeroU16;

/// Task strip rows allowed for a screen of `height` rows: capped at three and
/// shrinking on short terminals so the strip never crowds the transcript.
pub(crate) fn task_strip_row_budget(height: u16) -> usize {
    (usize::from(height) / 4).clamp(1, 3)
}

pub(crate) fn todo_progress(todos: &[TodoItem]) -> (usize, usize) {
    let done = todos
        .iter()
        .filter(|item| matches!(item.status, TodoStatus::Done | TodoStatus::Cancelled))
        .count();
    (done, todos.len())
}

pub(crate) fn todo_mark(status: TodoStatus) -> &'static str {
    match status {
        TodoStatus::Pending => "[ ]",
        TodoStatus::InProgress => "[~]",
        TodoStatus::Done => "[x]",
        TodoStatus::Cancelled => "[-]",
    }
}

pub(crate) fn todo_text(todos: &[TodoItem]) -> String {
    if todos.is_empty() {
        return "no todos".to_string();
    }
    let (done, total) = todo_progress(todos);
    let mut out = format!("todos: {done}/{total} complete");
    for item in todos {
        out.push_str(&format!(
            "\n{} {}. {}",
            todo_mark(item.status),
            item.id,
            item.text
        ));
        if let Some(evidence) = item.evidence.as_deref() {
            out.push_str(&format!(" — {evidence}"));
        }
    }
    out
}

/// Compact todo strip shown above the task strip. Collapsed it shows the
/// header plus the active item; `/todos` expands the full checklist.
pub(crate) fn todo_strip_lines(
    todos: &[TodoItem],
    width: usize,
    expanded: bool,
) -> Vec<Line<'static>> {
    if todos.is_empty() {
        return Vec::new();
    }
    let inner = width.saturating_sub(2).max(1);
    let (done, total) = todo_progress(todos);
    let current = todos
        .iter()
        .find(|item| item.status == TodoStatus::InProgress)
        .or_else(|| todos.iter().find(|item| item.status == TodoStatus::Pending));
    // A finished checklist adds no live context; the status bar keeps the
    // count, and `/todos` or the transcript tool card still show the list.
    if current.is_none() && !expanded {
        return Vec::new();
    }
    let header = match current {
        Some(item) if !expanded => format!(
            "Todos {done}/{total} · {} {}. {}",
            todo_mark(item.status),
            item.id,
            item.text
        ),
        _ => format!("Todos {done}/{total} complete"),
    };
    let mut lines = vec![Line::from(Span::styled(
        clip_line(header.as_str(), inner),
        theme::accent(),
    ))];
    if expanded {
        let max_items = 10;
        for item in todos.iter().take(max_items) {
            let style = match item.status {
                TodoStatus::Done | TodoStatus::Cancelled => theme::muted(),
                TodoStatus::InProgress => Style::default().fg(theme::accent_color()),
                TodoStatus::Pending => Style::default(),
            };
            let text = format!(" {} {}. {}", todo_mark(item.status), item.id, item.text);
            lines.push(Line::from(Span::styled(clip_line(&text, inner), style)));
        }
        if todos.len() > max_items {
            lines.push(Line::from(Span::styled(
                clip_line(
                    &format!(
                        " … +{} more · /todos closes the panel",
                        todos.len() - max_items
                    ),
                    inner,
                ),
                theme::muted(),
            )));
        }
    }
    lines
}

/// Compact live strip shown above the status bar while subagents are active
/// or restored as interrupted. The full interactive view lives in Ctrl+B.
pub(crate) fn task_strip_lines(
    entries: &[SubagentEntry],
    spinner: &str,
    width: usize,
    max_rows: usize,
) -> Vec<Line<'static>> {
    let shown: Vec<&SubagentEntry> = entries
        .iter()
        .filter(|entry| entry.status.is_active() || entry.status == SubagentStatus::Interrupted)
        .collect();
    if shown.is_empty() {
        return Vec::new();
    }
    let max_rows = max_rows.max(1);
    let overflow = shown.len() > max_rows;
    let display_count = if overflow && max_rows > 1 {
        max_rows - 1
    } else {
        max_rows.min(shown.len())
    };
    let inner = width.saturating_sub(2).max(1);
    let mut lines = Vec::new();
    for entry in shown.iter().take(display_count) {
        let (icon, color) = task_status_icon(entry.status, spinner);
        let tokens = entry.usage.input.saturating_add(entry.usage.output);
        let mut text = format!(
            "#{} {} · {} · {}s · turn {} · {} tok",
            entry.id,
            truncate_text(&entry.label, 40),
            entry.role.label_prefix(),
            entry.elapsed_secs(),
            entry.turns,
            tilde_core::token_label(tokens)
        );
        if entry.status == SubagentStatus::Interrupted {
            text.push_str(" · not restarted");
        } else if let Some(tool) = entry.current_tool.as_deref() {
            text.push_str(&format!(" · {}", truncate_text(tool, 36)));
        }
        lines.push(Line::from(vec![
            Span::styled(format!("{icon} "), Style::default().fg(color)),
            Span::styled(clip_line(&text, inner), theme::muted()),
        ]));
    }
    if overflow && max_rows > 1 {
        lines.push(Line::from(Span::styled(
            clip_line(
                &format!(
                    "  … +{} more · Ctrl+B opens the task transcript viewer",
                    shown.len() - display_count
                ),
                inner,
            ),
            theme::muted(),
        )));
    }
    lines
}

/// Running jobs are listed by default; `all` adds finished ones whose capped
/// output is still readable with `/jobs <id>`.
pub(crate) fn jobs_text(jobs: &[JobInfo], all: bool) -> String {
    if jobs.is_empty() {
        return "no background jobs".to_string();
    }
    let running = jobs.iter().filter(|job| job.running).count();
    let finished = jobs.len() - running;
    let mut output = format!("jobs: {running} running · {finished} finished");
    for job in jobs.iter().filter(|job| all || job.running) {
        output.push_str(&format!(
            "\n#{} {} {}s {}",
            job.id,
            job.status,
            job.elapsed_secs,
            truncate_text(&job.command, 80)
        ));
    }
    if !all && finished > 0 {
        output.push_str("\nfinished jobs: /jobs all");
    }
    output
}

pub(crate) fn render_modal_footer(frame: &mut Frame, area: Rect, text: &str) {
    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(theme::muted());
    let paragraph =
        Paragraph::new(Line::from(Span::styled(text.to_string(), theme::muted()))).block(block);
    frame.render_widget(paragraph, area);
}

/// Drops the least important segments until the remaining text fits `budget`
/// columns; the leading state segment is always kept.
pub(crate) fn fit_status_segments(segments: &mut Vec<(String, u8)>, budget: usize) -> String {
    loop {
        let width: usize = segments
            .iter()
            .map(|(text, _)| UnicodeWidthStr::width(text.as_str()))
            .sum();
        if width <= budget || segments.len() <= 1 {
            break;
        }
        let Some(index) = segments
            .iter()
            .enumerate()
            .max_by_key(|(index, (_, priority))| (*priority, *index))
            .map(|(index, _)| index)
        else {
            break;
        };
        segments.remove(index);
    }
    segments.iter().map(|(text, _)| text.as_str()).collect()
}

pub(crate) fn status_model_label(provider: &str, model: &str, variant: Option<&str>) -> String {
    let effective = tilde_core::find_model(provider, model)
        .and_then(|info| tilde_core::effective_variant(&info, variant).map(str::to_string));
    match effective {
        Some(variant) => format!(" {model}:{variant} "),
        None => format!(" {model} "),
    }
}

pub(crate) fn pending_input_lines(
    pending: &VecDeque<PendingInput>,
    width: usize,
    budget: usize,
) -> Vec<(Line<'static>, Option<u64>)> {
    if pending.is_empty() || width < 12 || budget == 0 {
        return Vec::new();
    }
    let hint = " Alt+Up/click edit \u{b7} Esc send now";
    let show_hint = budget >= 2;
    let item_budget = if show_hint { budget - 1 } else { budget };
    if item_budget == 0 {
        return Vec::new();
    }
    let total = pending.len();
    let mut shown = total.min(item_budget);
    if total > item_budget && item_budget > 1 {
        shown = item_budget - 1;
    }
    let mut lines = Vec::new();
    for item in pending.iter().take(shown) {
        let (label, style) = match item.kind {
            PendingInputKind::Steer => ("steer", theme::warn()),
            PendingInputKind::FollowUp => ("after run", theme::muted()),
        };
        let prefix = format!(" \u{21b3} {label} \u{b7} ");
        let mut body = item.text.split_whitespace().collect::<Vec<_>>().join(" ");
        if item.attachment_count > 0 {
            if !body.is_empty() {
                body.push(' ');
            }
            let suffix = if item.attachment_count == 1 {
                "[+1 attachment]".to_string()
            } else {
                format!("[+{} attachments]", item.attachment_count)
            };
            body.push_str(&suffix);
        }
        let available = width.saturating_sub(UnicodeWidthStr::width(prefix.as_str()));
        let clipped = clip_line(&body, available);
        lines.push((
            Line::from(vec![
                Span::styled(prefix, style),
                Span::styled(clipped, theme::subtle()),
            ]),
            Some(item.submission_id),
        ));
    }
    if shown < total && lines.len() < item_budget {
        lines.push((
            Line::from(Span::styled(
                format!(" \u{21b3} \u{2026} +{} more queued", total - shown),
                theme::muted(),
            )),
            None,
        ));
    }
    if show_hint && lines.len() < budget {
        lines.push((
            Line::from(Span::styled(clip_line(hint, width), theme::muted())),
            None,
        ));
    }
    lines
}

pub(crate) fn render_toast(frame: &mut Frame, area: Rect, toast: Option<&Toast>) {
    let Some(toast) = toast else {
        return;
    };
    let width = (UnicodeWidthStr::width(toast.text.as_str()) as u16 + 2).min(area.width);
    if width == 0 {
        return;
    }
    let toast_area = Rect::new(area.right().saturating_sub(width), area.y, width, 1);
    let line = Line::from(Span::styled(format!(" {} ", toast.text), theme::selected()));
    frame.render_widget(Paragraph::new(line), toast_area);
}

pub(crate) fn line_plain(line: &Line<'_>, width: usize) -> String {
    let mut text = String::new();
    for span in &line.spans {
        text.push_str(span.content.as_ref());
    }
    let used = UnicodeWidthStr::width(text.as_str());
    if used < width {
        text.push_str(&" ".repeat(width - used));
    }
    text
}

pub(crate) fn selected_text(
    rows: &[String],
    copy: &[CopyMeta],
    area: Rect,
    selection: TextSelection,
) -> Option<String> {
    if area.width == 0 || area.height == 0 {
        return None;
    }
    let max_col = area.right().saturating_sub(1);
    let max_row = area.bottom().saturating_sub(1);
    let anchor = (
        selection.anchor.0.clamp(area.x, max_col),
        selection.anchor.1.clamp(area.y, max_row),
    );
    let focus = (
        selection.focus.0.clamp(area.x, max_col),
        selection.focus.1.clamp(area.y, max_row),
    );
    let (start, end) = if (anchor.1, anchor.0) <= (focus.1, focus.0) {
        (anchor, focus)
    } else {
        (focus, anchor)
    };
    if start == end {
        return None;
    }
    let mut out = String::new();
    let mut pushed_any = false;
    for row in start.1..=end.1 {
        let index = row.saturating_sub(area.y) as usize;
        let Some(line) = rows.get(index) else {
            continue;
        };
        let meta = copy.get(index).copied().unwrap_or_default();
        if meta.skip_row {
            continue;
        }
        let from = if row == start.1 { start.0 - area.x } else { 0 };
        let to = if row == end.1 {
            end.0 - area.x + 1
        } else {
            area.width
        };
        let from = from.max(meta.skip_cols.min(area.width as usize) as u16);
        if from >= to {
            continue;
        }
        let mut segment = slice_cells(line, from as usize, to as usize);
        while segment.ends_with(' ') {
            segment.pop();
        }
        if pushed_any && !meta.join_prev {
            out.push('\n');
        }
        out.push_str(&segment);
        pushed_any = true;
    }
    let text = out.trim_end().to_string();
    if text.is_empty() {
        None
    } else {
        Some(text)
    }
}

/// Wraps linked cells in OSC 8 hyperlinks after layout, so escape bytes never
/// participate in width measurement or selection columns.
pub(crate) fn mark_hyperlinks(buf: &mut Buffer, area: Rect, lines: &[Vec<LineLink>]) {
    if area.width == 0 || area.height == 0 {
        return;
    }
    for (row, links) in lines.iter().enumerate().take(area.height as usize) {
        if links.is_empty() {
            continue;
        }
        let y = area.y + row as u16;
        for link in links {
            if !markdown::is_clickable_link(&link.dest) {
                continue;
            }
            let end = link.end.min(area.width as usize);
            let start = link.start.min(end);
            let destination = link.dest.trim().replace(' ', "%20");
            let mut column = start;
            while column < end {
                let x = area.x + column as u16;
                let Some(cell) = buf.cell_mut((x, y)) else {
                    break;
                };
                if cell.diff_option == CellDiffOption::Skip {
                    column += 1;
                    continue;
                }
                let width = cell.cell_width().max(1);
                let symbol = format!("\x1b]8;;{destination}\x1b\\{}\x1b]8;;\x1b\\", cell.symbol());
                cell.set_symbol(&symbol)
                    .set_diff_option(CellDiffOption::ForcedWidth(
                        NonZeroU16::new(width).unwrap_or(NonZeroU16::MIN),
                    ));
                column += width as usize;
            }
        }
    }
}

pub(crate) fn paint_selection(frame: &mut Frame, area: Rect, selection: Option<TextSelection>) {
    let Some(selection) = selection else {
        return;
    };
    if area.width == 0 || area.height == 0 {
        return;
    }
    let max_col = area.right().saturating_sub(1);
    let max_row = area.bottom().saturating_sub(1);
    let anchor = (
        selection.anchor.0.clamp(area.x, max_col),
        selection.anchor.1.clamp(area.y, max_row),
    );
    let focus = (
        selection.focus.0.clamp(area.x, max_col),
        selection.focus.1.clamp(area.y, max_row),
    );
    let (start, end) = if (anchor.1, anchor.0) <= (focus.1, focus.0) {
        (anchor, focus)
    } else {
        (focus, anchor)
    };
    if start == end {
        return;
    }
    let style = Style::default()
        .fg(theme::on_accent())
        .bg(theme::selection_bg());
    let buffer = frame.buffer_mut();
    for row in start.1..=end.1 {
        let from = if row == start.1 { start.0 } else { area.x };
        let to = if row == end.1 { end.0 } else { max_col };
        for column in from..=to {
            if let Some(cell) = buffer.cell_mut((column, row)) {
                cell.set_style(style);
            }
        }
    }
}

impl App {
    pub(crate) fn spinner_frame(&self) -> u128 {
        self.spinner_epoch.elapsed().as_millis() / 100
    }

    /// Anything on screen that shows a spinner.
    fn animating(&self) -> bool {
        self.active
            || self.update_in_progress
            || !self.pending_approvals.is_empty()
            || self.auth_verifying()
            || self.tasks_running > 0
            || self.btw_busy()
            || self.shell_busy()
    }

    /// True when a visible spinner moved to a frame that is not drawn yet.
    pub(crate) fn advance_spinner(&mut self) -> bool {
        let frame = self.spinner_frame();
        let moved = self.animating() && frame != self.last_spinner_frame;
        if moved {
            self.last_spinner_frame = frame;
        }
        moved
    }

    /// True while the screen animates or a filter is still filling in, so the
    /// event loop keeps its fast tick. Everything else can wait for the idle
    /// tick.
    pub(crate) fn needs_fast_tick(&self) -> bool {
        self.animating()
            || self
                .palette
                .as_ref()
                .is_some_and(|palette| palette.filter_pending())
    }

    pub(crate) fn spinner_icon(&self) -> &'static str {
        const FRAMES: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
        FRAMES[(self.spinner_frame() as usize) % FRAMES.len()]
    }

    pub(crate) fn elapsed_secs(&self) -> u64 {
        self.started_at
            .map(|started| started.elapsed().as_secs())
            .unwrap_or(0)
    }

    pub(crate) fn status_model_chip(&self) -> String {
        status_model_label(&self.provider, &self.model, self.variant.as_deref())
    }

    /// Status segments paired with a drop priority: lower numbers survive
    /// longest when the terminal is too narrow for the whole line.
    pub(crate) fn status_segments(&self) -> Vec<(String, u8)> {
        let mut segments = vec![
            (
                if self.active {
                    format!(" {} · {}s", self.state, self.elapsed_secs())
                } else {
                    format!(" {}", self.state)
                },
                0,
            ),
            (format!(" · {}", self.mode), 1),
        ];
        if let Some(goal) = &self.goal {
            let mut label = format!(" · goal: {}", goal.status.as_str());
            if let Some(budget) = goal.token_budget {
                label.push_str(&format!(
                    " {}/{}",
                    tilde_core::token_label(goal.tokens_used),
                    tilde_core::token_label(budget)
                ));
            } else if goal.tokens_used > 0 {
                label.push_str(&format!(" {}", tilde_core::token_label(goal.tokens_used)));
            }
            segments.push((label, 2));
        }
        if let Some(context) = self.context_status_segment() {
            segments.push((format!(" · {context}"), 4));
        }
        if let Some(git) = self.git_status_segment() {
            segments.push((format!(" · {git}"), 4));
        }
        if self.sandbox != "none" {
            // The sandbox backend is a security indicator, so it outlives
            // lower-value chips like git status or jobs when the bar is narrow.
            segments.push((format!(" · sandbox: {}", self.sandbox), 3));
        }
        let running = self.jobs.running_len();
        if running > 0 {
            segments.push((format!(" · jobs: {running}"), 3));
        }
        if let Some(modal) = &self.shell_modal {
            if let Some(command) = modal.running_command() {
                let elapsed = modal
                    .running
                    .as_ref()
                    .map(|run| run.started_at.elapsed().as_secs())
                    .unwrap_or(0);
                segments.push((
                    format!(" · !{} · {}s", truncate_text(command, 32), elapsed),
                    1,
                ));
            }
        }
        if self.tasks_running > 0 {
            segments.push((format!(" · tasks: {} · Ctrl+B", self.tasks_running), 1));
        }
        if !self.todos.is_empty() {
            let (done, total) = todo_progress(&self.todos);
            segments.push((format!(" · todos: {done}/{total}"), 2));
        }
        if let Some(label) = &self.loop_label {
            segments.push((format!(" · {label}"), 2));
        }
        if !self.pending_inputs.is_empty() {
            segments.push((format!(" · queued: {}", self.pending_inputs.len()), 2));
        }
        segments
    }

    pub(crate) fn status_icon(&self) -> &'static str {
        if self.state == "error" {
            "✕"
        } else if self.animating() {
            self.spinner_icon()
        } else {
            "●"
        }
    }

    #[cfg(test)]
    pub(crate) fn status_parts(&self) -> (&'static str, String) {
        let text: String = self
            .status_segments()
            .into_iter()
            .map(|(text, _)| text)
            .collect();
        (self.status_icon(), text)
    }

    /// `folder:branch` for the status line; `*` marks uncommitted changes.
    pub(crate) fn git_status_segment(&self) -> Option<String> {
        let git = self.git.as_ref()?;
        let mut text = truncate_text(&git.folder, GIT_FOLDER_MAX_CHARS);
        if let Some(branch) = &git.branch {
            text.push(':');
            text.push_str(&truncate_text(branch, GIT_BRANCH_MAX_CHARS));
            if git.dirty {
                text.push('*');
            }
        }
        Some(text)
    }

    pub(crate) fn status_icon_style(&self) -> Style {
        if self.state == "error" {
            theme::error()
        } else if self.animating() {
            theme::accent()
        } else {
            theme::muted()
        }
    }

    pub(crate) fn working_text(&self) -> String {
        if let Some(tool) = self.tool_entries.iter().find(|tool| tool.result.is_none()) {
            format!(
                "{} {} · {}s",
                self.spinner_icon(),
                truncate_text(&tool.label, 96),
                tool.started_at.elapsed().as_secs()
            )
        } else {
            format!("{} working… {}s", self.spinner_icon(), self.elapsed_secs())
        }
    }

    pub(crate) fn draw(&mut self, terminal: &mut Term) -> io::Result<()> {
        self.dirty = false;
        self.history.frame_tick = self.history.frame_tick.wrapping_add(1);
        let _ = execute!(io::stdout(), BeginSynchronizedUpdate);
        let result = terminal.draw(|frame| self.render_frame(frame));
        let _ = execute!(io::stdout(), EndSynchronizedUpdate);
        result?;
        Ok(())
    }

    pub(crate) fn render_frame(&mut self, frame: &mut Frame) {
        {
            let area = frame.area();
            self.width = area.width;
            let todo_lines = if self.tasks_modal.is_none() && self.plan_modal.is_none() {
                todo_strip_lines(&self.todos, area.width as usize, self.todo_panel)
            } else {
                Vec::new()
            };
            let todo_height = todo_lines.len() as u16;
            let strip_lines = if self.tasks_modal.is_none() && self.plan_modal.is_none() {
                task_strip_lines(
                    &self.tasks.list(),
                    self.spinner_icon(),
                    area.width as usize,
                    task_strip_row_budget(area.height),
                )
            } else {
                Vec::new()
            };
            let strip_height = strip_lines.len() as u16;
            let pending_rows = if self.pending_inputs.is_empty()
                || self.auth_modal.is_some()
                || !self.pending_approvals.is_empty()
                || self.tasks_modal.is_some()
                || self.plan_modal.is_some()
                || self.usage_modal.is_some()
                || self.btw_modal.is_some()
                || self.shell_modal.is_some()
            {
                Vec::new()
            } else {
                let budget = if area.height <= 12 { 2 } else { 4 };
                pending_input_lines(&self.pending_inputs, area.width as usize, budget)
            };
            let pending_height = pending_rows.len() as u16;
            let mut constraints = vec![Constraint::Min(3), Constraint::Length(1)];
            if todo_height > 0 {
                constraints.push(Constraint::Length(todo_height));
            }
            if strip_height > 0 {
                constraints.push(Constraint::Length(strip_height));
            }
            constraints.push(Constraint::Length(1));
            if pending_height > 0 {
                constraints.push(Constraint::Length(pending_height));
            }
            constraints.push(Constraint::Length(self.composer_height(area)));
            let chunks = Layout::vertical(constraints).split(area);
            let mut chunk = 0;
            let transcript_area = chunks[chunk];
            chunk += 1;
            chunk += 1;
            let todo_area = if todo_height > 0 {
                let area = Some(chunks[chunk]);
                chunk += 1;
                area
            } else {
                None
            };
            let strip_area = if strip_height > 0 {
                let area = Some(chunks[chunk]);
                chunk += 1;
                area
            } else {
                None
            };
            let status_area = chunks[chunk];
            chunk += 1;
            let pending_area = if pending_height > 0 {
                let area = Some(chunks[chunk]);
                chunk += 1;
                area
            } else {
                None
            };
            let composer_area = chunks[chunk];
            let width = transcript_area.width.max(1) as usize;
            let config = LayoutConfig {
                width,
                expanded: self.expanded_tools,
                verbosity: self.tool_verbosity,
                show_reasoning: self.show_reasoning,
                edit_diff_style: self.edit_diff_style,
                hyperlinks: self.hyperlinks,
                theme_generation: theme::generation(),
            };
            let tail = self.transcript_tail_parts(width);
            let live_part = tail
                .iter()
                .find(|part| part.kind == TailKind::Live)
                .map(|part| (Rc::clone(&part.lines), part.connect_auto));
            let viewport = {
                let sections = vec![
                    CellSection::new(&self.history.cells, &mut self.history.cache),
                    CellSection::new(
                        &self.history.placeholder_cells,
                        &mut self.history.placeholder_cache,
                    ),
                    CellSection::new(&self.live_cells, &mut self.live_cache),
                ];
                let mut sequence = TranscriptSequence::new(config, sections, tail);
                render_viewport(
                    &mut sequence,
                    &mut self.transcript_scroll,
                    transcript_area.height.max(1) as usize,
                    width,
                )
            };
            // Hold the tail revision the reader anchored in, and drop the hold as
            // soon as the anchor leaves it (jump to latest, scroll into cells, or
            // the tail was remapped onto the cells that replaced it).
            match self.transcript_scroll.reading_tail_kind() {
                Some(kind) => {
                    if self
                        .tail_hold
                        .as_ref()
                        .is_some_and(|hold| hold.kind != kind || hold.width != width)
                    {
                        self.tail_hold = None;
                    }
                    if self.tail_hold.is_none() && kind == TailKind::Live {
                        if let Some((lines, connect_auto)) = live_part {
                            self.tail_hold = Some(TailHold {
                                kind: TailKind::Live,
                                width,
                                lines,
                                connect_auto,
                            });
                        }
                    }
                }
                None => self.tail_hold = None,
            }
            if self.transcript_scroll.is_latest() {
                self.scroll_unseen = false;
            }
            let near_top = viewport.near_top;
            let visible_cell_ranges = viewport.visible_cell_ranges;
            self.screen_rows = viewport.rows;
            self.screen_copy = viewport.copy;
            self.transcript_area = transcript_area;
            frame.render_widget(Paragraph::new(Text::from(viewport.lines)), transcript_area);
            if self.hyperlinks {
                mark_hyperlinks(frame.buffer_mut(), transcript_area, &viewport.links);
            }
            let placeholder_visible = visible_cell_ranges
                .iter()
                .any(|(stream, _, _)| *stream == 1);
            if self.history.enforce_budget(&visible_cell_ranges) {
                self.dirty = true;
            }
            self.maybe_request_history(near_top);
            self.maybe_request_newer_history(placeholder_visible);
            if let (Some(todo_area), false) = (todo_area, todo_lines.is_empty()) {
                frame.render_widget(Paragraph::new(Text::from(todo_lines)), todo_area);
            }
            if let (Some(strip_area), false) = (strip_area, strip_lines.is_empty()) {
                frame.render_widget(Paragraph::new(Text::from(strip_lines)), strip_area);
            }
            if let Some(pending_area) = pending_area {
                self.pending_row_areas.clear();
                let mut lines = Vec::with_capacity(pending_rows.len());
                for (index, (line, submission_id)) in pending_rows.into_iter().enumerate() {
                    if let Some(id) = submission_id {
                        self.pending_row_areas.push((
                            id,
                            Rect::new(
                                pending_area.x,
                                pending_area.y.saturating_add(index as u16),
                                pending_area.width,
                                1,
                            ),
                        ));
                    }
                    lines.push(line);
                }
                frame.render_widget(Paragraph::new(Text::from(lines)), pending_area);
            } else {
                self.pending_row_areas.clear();
            }
            self.render_overlays(frame, transcript_area);

            self.render_status_bar(frame, status_area);

            self.render_footer(frame, area, composer_area);
        }
    }

    fn render_overlays(&mut self, frame: &mut Frame, transcript_area: Rect) {
        // Same priority the input dispatcher uses, so keys always go to the
        // modal that is drawn on top.
        match self.active_modal() {
            Some(ActiveModal::Auth) => {
                let spinner = self.spinner_icon();
                if let Some(modal) = &self.auth_modal {
                    render_auth_modal(frame, transcript_area, modal, spinner);
                }
                return;
            }
            Some(ActiveModal::Approval) => {
                if let Some(pending) = self.pending_approvals.front_mut() {
                    render_permission_modal(
                        frame,
                        transcript_area,
                        &pending.prompt.request,
                        pending.selected,
                        &mut pending.scroll,
                    );
                }
                return;
            }
            Some(ActiveModal::Plan) => {
                if let Some(modal) = self.plan_modal.clone() {
                    render_plan_modal(frame, transcript_area, &modal);
                }
                return;
            }
            Some(ActiveModal::Tasks) => {
                if let Some(mut modal) = self.tasks_modal.take() {
                    let entries = self.tasks.list();
                    let steps = modal.detail.and_then(|id| self.tasks.steps(id));
                    let spinner = self.spinner_icon().to_string();
                    render_tasks_modal(
                        frame,
                        transcript_area,
                        &mut modal,
                        &entries,
                        steps.as_deref(),
                        &spinner,
                    );
                    self.tasks_modal = Some(modal);
                }
                return;
            }
            Some(ActiveModal::Usage) => {
                if let Some(modal) = self.usage_modal.clone() {
                    let lines = self
                        .usage_modal_lines(transcript_area.width.saturating_sub(2).max(1) as usize);
                    render_usage_modal(frame, transcript_area, &modal, &lines);
                }
                return;
            }
            Some(ActiveModal::Btw) => {
                let spinner = self.spinner_icon().to_string();
                let expanded = self.expanded_tools;
                let verbosity = self.tool_verbosity;
                let show_reasoning = self.show_reasoning;
                let edit_diff_style = self.edit_diff_style;
                let selection = self.btw_modal.as_ref().and_then(|modal| modal.selection);
                let modal_id = self.btw_modal.as_ref().map(|modal| modal.id);
                let mut near_top = false;
                let mut placeholder_visible = false;
                if let Some(modal) = self.btw_modal.as_mut() {
                    let (
                        body_area,
                        screen_rows,
                        screen_copy,
                        modal_near_top,
                        modal_placeholder_visible,
                        budget_changed,
                    ) = render_btw_modal(
                        frame,
                        transcript_area,
                        modal,
                        &spinner,
                        expanded,
                        verbosity,
                        show_reasoning,
                        edit_diff_style,
                        self.hyperlinks,
                    );
                    near_top = modal_near_top;
                    placeholder_visible = modal_placeholder_visible;
                    self.btw_body_area = body_area;
                    self.btw_screen_rows = screen_rows;
                    self.btw_screen_copy = screen_copy;
                    paint_selection(frame, body_area, selection);
                    if budget_changed {
                        self.dirty = true;
                    }
                }
                if let Some(id) = modal_id {
                    self.maybe_request_btw_history(id, near_top);
                    self.maybe_request_btw_newer_history(id, placeholder_visible);
                }
                return;
            }
            Some(ActiveModal::Shell) => {
                let spinner = self.spinner_icon().to_string();
                let selection = self.shell_modal.as_ref().and_then(|modal| modal.selection);
                if let Some(modal) = self.shell_modal.as_mut() {
                    let (body_area, screen_rows) =
                        render_shell_modal(frame, transcript_area, modal, &spinner);
                    modal.body_area = body_area;
                    modal.screen_rows = screen_rows;
                    paint_selection(frame, body_area, selection);
                }
                return;
            }
            None => {}
        }
        if let Some(palette) = self.palette.as_mut() {
            palette.run_active = self.active;
            let preview_rows =
                palette_preview_rows(palette.kind, transcript_area.width, transcript_area.height);
            let height =
                palette_window_height(palette.items.len(), transcript_area.height, preview_rows);
            let palette_area = Rect::new(
                transcript_area.x,
                transcript_area.y + transcript_area.height.saturating_sub(height),
                transcript_area.width,
                height,
            );
            let preview_style = (palette.kind == PaletteKind::EditDiffStyles)
                .then(|| palette.items.get(palette.selected))
                .flatten()
                .and_then(|item| EditDiffStyle::parse(&item.value));
            if let Some(style) = preview_style {
                render_diff_style_preview(frame, transcript_area, palette_area, style);
            }
            frame.render_widget(Clear, palette_area);
            render_palette(frame, palette_area, palette);
        }
    }

    fn render_status_bar(&mut self, frame: &mut Frame, status_area: Rect) {
        let icon = self.status_icon();
        let chip = self.status_model_chip();
        let base_width = UnicodeWidthStr::width(chip.as_str()) + 1 + UnicodeWidthStr::width(icon);
        // Reserve room for the follow hint so the status line never pushes it
        // off the right edge while the reader is scrolled away.
        let hint_reserve = if self.toast.is_none() && self.transcript_scroll.is_scrolled_away() {
            self.follow_hint_label(status_area.width)
                .map(|label| UnicodeWidthStr::width(label) + 1)
                .unwrap_or(0)
        } else {
            0
        };
        let mut segments = self.status_segments();
        let state = fit_status_segments(
            &mut segments,
            usize::from(status_area.width).saturating_sub(base_width + hint_reserve),
        );
        let status_width = base_width + UnicodeWidthStr::width(state.as_str());
        let status = Line::from(vec![
            Span::styled(chip, theme::selected()),
            Span::raw(" "),
            Span::styled(icon, self.status_icon_style()),
            Span::styled(state, theme::muted()),
        ]);
        frame.render_widget(Paragraph::new(status), status_area);
        render_toast(frame, status_area, self.toast.as_ref());
        self.follow_hint_area = Rect::new(0, 0, 0, 0);
        if self.toast.is_none() && self.transcript_scroll.is_scrolled_away() {
            let available = status_area
                .width
                .saturating_sub((status_width as u16).saturating_add(1));
            if let Some(hint) = self.follow_hint_label(available) {
                let hint_width = UnicodeWidthStr::width(hint) as u16;
                self.follow_hint_area = Rect::new(
                    status_area.right().saturating_sub(hint_width),
                    status_area.y,
                    hint_width,
                    status_area.height,
                );
                let hovered = self
                    .follow_hint_pointer
                    .is_some_and(|point| self.follow_hint_contains(point.x, point.y));
                let style = if hovered || self.follow_hint_pressed {
                    theme::selected_warn().add_modifier(Modifier::BOLD)
                } else {
                    theme::warn()
                };
                frame.render_widget(
                    Paragraph::new(Line::from(Span::styled(hint, style)))
                        .alignment(Alignment::Right),
                    status_area,
                );
            }
        }
        if self.follow_hint_area.width == 0 {
            self.follow_hint_pressed = false;
        }
    }

    fn render_footer(&mut self, frame: &mut Frame, area: Rect, composer_area: Rect) {
        match self.active_modal() {
            Some(ActiveModal::Auth) => self.render_auth_footer(frame, composer_area),
            Some(ActiveModal::Approval) => {
                let footer = if self.typing_guard_until.is_some() {
                    " typing goes to your draft · pause to answer · Esc denies and cancels the run"
                } else {
                    " permission modal — Esc denies and cancels the run"
                };
                render_modal_footer(frame, composer_area, footer);
            }
            Some(ActiveModal::Plan) => {
                if let Some(modal) = &self.plan_modal {
                    let footer = if self.typing_guard_until.is_some() {
                        " typing goes to your draft · pause to review the plan · Esc close "
                            .to_string()
                    } else {
                        plan_modal_footer(modal)
                    };
                    render_modal_footer(frame, composer_area, &footer);
                }
            }
            Some(ActiveModal::Tasks) => {
                if let Some(modal) = &self.tasks_modal {
                    let footer = task_modal_footer(modal);
                    render_modal_footer(frame, composer_area, &footer);
                }
            }
            Some(ActiveModal::Usage) => {
                render_modal_footer(frame, composer_area, usage_modal_footer());
            }
            Some(ActiveModal::Btw) => {
                if let Some(modal) = &self.btw_modal {
                    let footer = btw_modal_footer(modal);
                    render_modal_footer(frame, composer_area, &footer);
                }
            }
            Some(ActiveModal::Shell) => {
                if let Some(modal) = &self.shell_modal {
                    let footer = shell_modal_footer(modal);
                    render_modal_footer(frame, composer_area, &footer);
                }
            }
            None => {
                self.render_composer(frame, composer_area);
                self.place_composer_cursor(frame, composer_area, area);
            }
        }
        if self.active_modal().is_none() {
            paint_selection(frame, self.transcript_area, self.selection);
        }
    }

    /// Composer text width for the last drawn screen width.
    pub(crate) fn composer_width(&self) -> usize {
        composer_text_width(self.width)
    }

    /// Returns the cached composer row map, recomputing only when the input or
    /// width changed.
    pub(crate) fn composer_rows_cached(&mut self, width: usize) -> Vec<(usize, usize)> {
        if let Some(cache) = &self.composer_rows_cache {
            if cache.width == width && cache.input == self.input {
                return cache.rows.clone();
            }
        }
        let rows = composer_rows(&self.input, width);
        self.composer_rows_cache = Some(ComposerRowsCache {
            input: self.input.clone(),
            width,
            rows: rows.clone(),
        });
        rows
    }

    pub(crate) fn composer_height(&mut self, area: Rect) -> u16 {
        let width = composer_text_width(area.width);
        let lines = self
            .composer_rows_cached(width)
            .len()
            .min(COMPOSER_MAX_LINES)
            .saturating_add(usize::from(!self.draft_attachments.is_empty()));
        (lines as u16 + 2).min(area.height.saturating_sub(2).max(3))
    }

    pub(crate) fn render_composer(&mut self, frame: &mut Frame, area: Rect) {
        let width = composer_text_width(area.width);
        let rows = self.composer_rows_cached(width);
        let total = rows.len();
        let content_height = area.height.saturating_sub(2) as usize;
        let strip = attachments_strip(&self.draft_attachments).filter(|_| content_height > 1);
        let strip_rows = usize::from(strip.is_some());
        let visible = content_height.saturating_sub(strip_rows).max(1);
        let (cursor_row, _) = composer_cursor_at_with_rows(&self.input, self.cursor, width, &rows);
        self.composer_scroll =
            composer_scroll_adjust(self.composer_scroll, total, visible, cursor_row);
        let start = self.composer_scroll;
        let mut text = Vec::with_capacity(visible + strip_rows);
        if let Some(strip) = strip {
            let inner = (area.width.saturating_sub(2) as usize).max(1);
            let line = clip_line(&strip, inner.saturating_sub(1).max(1));
            text.push(Line::from(Span::styled(
                format!(" {line}"),
                theme::accent(),
            )));
        }
        let placeholders: Vec<&str> = self
            .pasted_texts
            .iter()
            .map(|paste| paste.placeholder.as_str())
            .collect();
        text.extend(composer_lines_with_placeholders(
            &self.input,
            width,
            start,
            visible,
            &placeholders,
        ));
        if let Some(ghost) = self.command_ghost() {
            if let Some(line) = text.last_mut() {
                line.spans
                    .push(Span::styled(ghost.to_string(), theme::muted()));
            }
        }
        let above = start;
        let below = total.saturating_sub(start + visible);
        let mut block = Block::default()
            .borders(Borders::ALL)
            .border_style(theme::muted())
            .title_alignment(Alignment::Right);
        if let Some(search) = &self.history_search {
            block = block
                .title_alignment(Alignment::Left)
                .title_top(Line::from(Span::styled(
                    format!(" reverse-i-search: {} ", search.query),
                    theme::warn(),
                )));
        } else if above > 0 {
            block = block.title_top(Line::from(Span::styled(
                format!(" ↑ {above} "),
                theme::warn(),
            )));
        }
        if below > 0 && self.history_search.is_none() {
            block = block.title_bottom(Line::from(Span::styled(
                format!(" ↓ {below} "),
                theme::warn(),
            )));
        }
        frame.render_widget(Paragraph::new(Text::from(text)).block(block), area);
    }

    pub(crate) fn place_composer_cursor(&mut self, frame: &mut Frame, area: Rect, screen: Rect) {
        let width = composer_text_width(area.width);
        let rows = self.composer_rows_cached(width);
        let total = rows.len();
        let (line, column) = composer_cursor_at_with_rows(&self.input, self.cursor, width, &rows);
        let content_height = area.height.saturating_sub(2) as usize;
        let strip_rows = usize::from(!self.draft_attachments.is_empty() && content_height > 1);
        let visible = content_height.saturating_sub(strip_rows).max(1);
        let start = self.composer_scroll.min(total.saturating_sub(visible));
        let row = line.saturating_sub(start).min(visible - 1) + strip_rows;
        let column = u16::try_from(column).unwrap_or(u16::MAX);
        let x = area.x.saturating_add(3).saturating_add(column);
        frame.set_cursor_position(Position::new(
            x.min(screen.right().saturating_sub(1)),
            area.y.saturating_add(1).saturating_add(row as u16),
        ));
    }
}
