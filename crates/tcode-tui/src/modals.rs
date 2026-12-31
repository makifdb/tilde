//! Plan, tasks and usage modal content builders and rendering.

use super::*;

/// Running subagents and interrupted restored tasks are listed by default;
/// `all` also includes recent finished ones.
pub(crate) fn task_visible(entry: &SubagentEntry, all: bool) -> bool {
    all || entry.status.is_active() || entry.status == SubagentStatus::Interrupted
}

pub(crate) fn task_counts(entries: &[SubagentEntry]) -> (usize, usize, usize) {
    let active = entries
        .iter()
        .filter(|entry| entry.status.is_active())
        .count();
    let interrupted = entries
        .iter()
        .filter(|entry| entry.status == SubagentStatus::Interrupted)
        .count();
    (active, interrupted, entries.len() - active - interrupted)
}

pub(crate) fn filtered_tasks(entries: &[SubagentEntry], all: bool) -> Vec<SubagentEntry> {
    entries
        .iter()
        .filter(|entry| task_visible(entry, all))
        .cloned()
        .collect()
}

impl TasksModal {
    pub(crate) fn list(show_all: bool) -> Self {
        Self {
            show_all,
            selected: 0,
            selected_id: None,
            detail: None,
            detail_from_list: false,
            detail_top: None,
            detail_max_top: 0,
        }
    }

    pub(crate) fn detail(id: u64) -> Self {
        Self {
            detail: Some(id),
            ..Self::list(false)
        }
    }

    /// Re-resolves the highlighted row after `entries` (the visible rows)
    /// changed, falling back to the same position when the task is gone.
    pub(crate) fn sync_selection(&mut self, entries: &[SubagentEntry]) {
        let row = entries
            .iter()
            .position(|entry| Some(entry.id) == self.selected_id)
            .unwrap_or(self.selected);
        self.select_row(entries, row);
    }

    fn select_row(&mut self, entries: &[SubagentEntry], row: usize) {
        self.selected = row.min(entries.len().saturating_sub(1));
        self.selected_id = entries.get(self.selected).map(|entry| entry.id);
    }

    pub(crate) fn scroll_detail_up(&mut self, rows: usize) {
        let top = self.detail_top.unwrap_or(self.detail_max_top);
        self.set_detail_top(top.saturating_sub(rows));
    }

    pub(crate) fn scroll_detail_down(&mut self, rows: usize) {
        let top = self.detail_top.unwrap_or(self.detail_max_top);
        self.set_detail_top(top.saturating_add(rows));
    }

    fn set_detail_top(&mut self, top: usize) {
        self.detail_top = (top < self.detail_max_top).then_some(top);
    }
}

pub(crate) fn task_status_icon(status: SubagentStatus, spinner: &str) -> (String, Color) {
    match status {
        SubagentStatus::Queued => ("○".to_string(), theme::muted_color()),
        SubagentStatus::Running => (spinner.to_string(), theme::accent_color()),
        SubagentStatus::Completed => ("✓".to_string(), theme::ok_color()),
        SubagentStatus::Partial => ("◐".to_string(), theme::warn_color()),
        SubagentStatus::Failed => ("✕".to_string(), theme::error_color()),
        SubagentStatus::Cancelled => ("–".to_string(), theme::muted_color()),
        SubagentStatus::Interrupted => ("!".to_string(), theme::warn_color()),
    }
}

pub(crate) fn tasks_list_row(
    entry: &SubagentEntry,
    selected: bool,
    spinner: &str,
    width: usize,
) -> Line<'static> {
    let (icon, color) = task_status_icon(entry.status, spinner);
    let tokens = entry.usage.input.saturating_add(entry.usage.output);
    let mut detail = format!(
        "{} · {} · {}s · turn {} · {} tok",
        entry.role.label_prefix(),
        entry.status.label(),
        entry.elapsed_secs(),
        entry.turns,
        tcode_core::token_label(tokens)
    );
    if let Some(tool) = entry.current_tool.as_deref() {
        detail.push_str(&format!(" · {}", truncate_text(tool, 42)));
    }
    let marker = if selected { "› " } else { "  " };
    let base = if selected {
        theme::selected()
    } else {
        Style::default()
    };
    let icon_style = if selected {
        base
    } else {
        Style::default().fg(color)
    };
    let head = format!(
        "#{} {} · {}",
        entry.id,
        truncate_text(&entry.label, 44),
        detail
    );
    let available = width.saturating_sub(4).max(1);
    Line::from(vec![
        Span::styled(marker.to_string(), base),
        Span::styled(format!("{icon} "), icon_style),
        Span::styled(clip_line(&head, available), base),
    ])
}

pub(crate) fn modal_kv_lines(
    label: &str,
    value: &str,
    style: Style,
    width: usize,
) -> Vec<Line<'static>> {
    let prefix = if label.is_empty() {
        String::new()
    } else {
        format!("{label}: ")
    };
    let prefix_width = UnicodeWidthStr::width(prefix.as_str());
    let inner = width.saturating_sub(prefix_width).max(1);
    let cont = " ".repeat(prefix_width);
    wrap_text(value, inner)
        .into_iter()
        .enumerate()
        .map(|(index, line)| {
            let lead = if index == 0 {
                prefix.clone()
            } else {
                cont.clone()
            };
            Line::from(vec![
                Span::styled(lead, theme::muted()),
                Span::styled(line, style),
            ])
        })
        .collect()
}

pub(crate) fn task_detail_lines(
    entry: &SubagentEntry,
    steps: Option<&[SubagentStep]>,
    spinner: &str,
    width: usize,
) -> Vec<Line<'static>> {
    let (icon, color) = task_status_icon(entry.status, spinner);
    let mut lines = Vec::new();
    lines.push(Line::from(vec![
        Span::styled(format!("{icon} "), Style::default().fg(color)),
        Span::styled(
            format!(
                "#{} {} · {}",
                entry.id,
                entry.role.label_prefix(),
                truncate_text(&entry.label, 80)
            ),
            Style::default().fg(color).add_modifier(Modifier::BOLD),
        ),
    ]));
    lines.extend(modal_kv_lines(
        "status",
        entry.status.label(),
        Style::default().fg(color),
        width,
    ));
    let model = match entry.variant.as_deref() {
        Some(variant) => format!("{}:{variant}", entry.model),
        None => entry.model.clone(),
    };
    lines.extend(modal_kv_lines("model", &model, Style::default(), width));
    let tokens = entry.usage.input.saturating_add(entry.usage.output);
    lines.extend(modal_kv_lines(
        "progress",
        &format!(
            "{}s · turn {} · {} tokens",
            entry.elapsed_secs(),
            entry.turns,
            tcode_core::token_label(tokens)
        ),
        Style::default(),
        width,
    ));
    lines.extend(modal_kv_lines(
        "prompt",
        &entry.prompt,
        Style::default(),
        width,
    ));
    // Always one row while active, so a scrolled view does not jump whenever a
    // tool starts or ends.
    if entry.status.is_active() {
        let tool = entry.current_tool.as_deref().unwrap_or("none");
        let tool = clip_line(tool, width.saturating_sub("current tool: ".len()).max(1));
        lines.extend(modal_kv_lines(
            "current tool",
            &tool,
            theme::accent(),
            width,
        ));
    }
    if let Some(result) = &entry.result {
        if !result.summary.trim().is_empty() {
            lines.extend(modal_kv_lines(
                "result",
                &result.summary,
                Style::default().fg(if result.partial {
                    theme::warn_color()
                } else {
                    theme::ok_color()
                }),
                width,
            ));
        }
        if !result.changed_files.is_empty() {
            lines.extend(modal_kv_lines(
                "files changed",
                &result.changed_files.join(", "),
                Style::default(),
                width,
            ));
        }
        if let Some(worktree) = &result.worktree {
            if !result
                .trailer
                .lines()
                .any(|line| line.starts_with("worktree:"))
            {
                lines.extend(modal_kv_lines(
                    "worktree",
                    worktree,
                    Style::default(),
                    width,
                ));
            }
        }
        if !result.trailer.trim().is_empty() {
            lines.extend(modal_kv_lines(
                "trailer",
                &result.trailer,
                theme::muted(),
                width,
            ));
        }
    }
    if let Some(error) = &entry.error {
        lines.extend(modal_kv_lines(
            "error",
            error,
            Style::default().fg(if entry.status == SubagentStatus::Interrupted {
                theme::warn_color()
            } else {
                theme::error_color()
            }),
            width,
        ));
    }
    lines.push(Line::from(Span::styled(
        "─".repeat(width.clamp(1, 200)),
        theme::muted(),
    )));
    match steps {
        Some(steps) if !steps.is_empty() => {
            for step in steps {
                match &step.kind {
                    SubagentStepKind::User { text } => {
                        lines.push(Line::from(Span::styled("› user", theme::muted())));
                        for line in wrap_text(text, width.saturating_sub(2).max(1)) {
                            lines.push(Line::from(vec![
                                Span::raw("  "),
                                Span::styled(line, theme::text()),
                            ]));
                        }
                        lines.push(Line::from(""));
                    }
                    SubagentStepKind::Assistant { text } => {
                        lines.push(Line::from(Span::styled(
                            format!("● assistant · turn {}", step.turn),
                            theme::accent(),
                        )));
                        for md in render_markdown(text, width.saturating_sub(2).max(1)) {
                            let mut stored = StoredLine::from_markdown(md);
                            stored.spans.insert(0, Span::raw("  "));
                            lines.push(Line::from(stored.spans));
                        }
                        lines.push(Line::from(""));
                    }
                    SubagentStepKind::Tool {
                        name,
                        preview,
                        output,
                        ok,
                        summary,
                        duration_ms,
                        ..
                    } => {
                        let label = if preview.trim().is_empty() {
                            name.clone()
                        } else {
                            format_tool_call(name, preview)
                        };
                        let (state, state_color) = match ok {
                            Some(true) => ("ok", theme::ok_color()),
                            Some(false) => ("failed", theme::error_color()),
                            None => ("running", theme::accent_color()),
                        };
                        let mut spans = vec![
                            Span::styled("  ● ", Style::default().fg(state_color)),
                            Span::styled(format!("{label} · turn {}", step.turn), theme::accent()),
                        ];
                        if let Some(duration) = duration_ms {
                            spans.push(Span::styled(
                                format!(" · {:.1}s", *duration as f64 / 1000.0),
                                theme::muted(),
                            ));
                        }
                        spans.push(Span::styled(
                            format!(" · {state}"),
                            Style::default().fg(state_color),
                        ));
                        lines.push(Line::from(spans));
                        let summary = summary.as_deref().unwrap_or("").trim();
                        let output = output.as_deref().unwrap_or("").trim();
                        if !summary.is_empty() && !output_matches_summary(name, output, summary) {
                            lines.push(Line::from(vec![
                                Span::styled("    ⎿ ", theme::muted()),
                                Span::styled(
                                    truncate_text(summary, width.saturating_sub(6).max(1)),
                                    Style::default().fg(if matches!(ok, Some(false)) {
                                        theme::error_color()
                                    } else {
                                        theme::ok_color()
                                    }),
                                ),
                            ]));
                        }
                        if !output.is_empty() {
                            let output_style = Style::default().fg(if matches!(ok, Some(false)) {
                                theme::error_color()
                            } else {
                                theme::muted_color()
                            });
                            for raw in output.lines() {
                                for line in
                                    wrap_preformatted_from(raw, width.saturating_sub(4).max(1), 4)
                                {
                                    lines.push(Line::from(vec![
                                        Span::raw("    "),
                                        Span::styled(line, output_style),
                                    ]));
                                }
                            }
                        }
                        lines.push(Line::from(""));
                    }
                    SubagentStepKind::Error { message } => {
                        lines.push(Line::from(Span::styled(
                            format!("  ✕ error · turn {}", step.turn),
                            theme::error(),
                        )));
                        for line in wrap_text(message, width.saturating_sub(4).max(1)) {
                            lines.push(Line::from(vec![
                                Span::raw("    "),
                                Span::styled(line, theme::error()),
                            ]));
                        }
                        lines.push(Line::from(""));
                    }
                }
            }
        }
        _ => {
            let has_result = entry
                .result
                .as_ref()
                .is_some_and(|result| !result.content.trim().is_empty());
            if !has_result {
                lines.push(Line::from(Span::styled(
                    "no activity captured yet",
                    theme::muted(),
                )));
            }
        }
    }
    if let Some(result) = entry.result.as_ref().filter(|result| {
        !result.content.trim().is_empty()
            && !steps.is_some_and(|steps| {
                steps.iter().any(|step| {
                    matches!(
                        &step.kind,
                        SubagentStepKind::Assistant { text }
                            if text.contains(result.content.trim())
                    )
                })
            })
    }) {
        lines.push(Line::from(Span::styled("result", theme::muted())));
        for line in wrap_text(result.content.trim(), width.saturating_sub(2).max(1)) {
            lines.push(Line::from(vec![
                Span::raw("  "),
                Span::styled(line, theme::text()),
            ]));
        }
    }
    lines
}

pub(crate) fn plan_modal_footer(modal: &PlanModal) -> String {
    if modal.typing_comment {
        format!(
            " annotation: {}█ · Enter save · Esc cancel ",
            modal.comment_input
        )
    } else {
        format!(
            " plan review · ↑/↓ scroll · Enter approve · a annotate ({}) · r refine · d discard · Esc close ",
            modal.comments.len()
        )
    }
}

pub(crate) fn render_plan_modal(frame: &mut Frame, area: Rect, modal: &PlanModal) {
    if area.height < 4 || area.width < 12 {
        return;
    }
    frame.render_widget(Clear, area);
    let inner_width = area.width.saturating_sub(2).max(1) as usize;
    let title = format!(" Plan Review · {} ", modal.path.display());
    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(theme::accent())
        .title(title);
    let inner = block.inner(area);
    frame.render_widget(block, area);
    if inner.width == 0 || inner.height == 0 {
        return;
    }
    let mut lines: Vec<Line<'static>> = Vec::new();
    let mut in_fence = false;
    for raw in modal.content.lines() {
        let trimmed = raw.trim_start();
        let style = if trimmed.starts_with("```") {
            in_fence = !in_fence;
            theme::muted()
        } else if in_fence {
            theme::muted()
        } else if trimmed.starts_with('#') {
            Style::default().fg(theme::accent_color())
        } else {
            theme::text()
        };
        let wrapped = wrap_spans(&[Span::styled(raw.to_string(), style)], inner_width);
        for spans in wrapped {
            lines.push(Line::from(spans));
        }
    }
    if lines.is_empty() {
        lines.push(Line::from(Span::styled("(empty plan)", theme::muted())));
    }
    if !modal.comments.is_empty() {
        lines.push(Line::from(""));
        lines.push(Line::from(Span::styled(
            "Annotations:",
            Style::default().fg(theme::accent_color()),
        )));
        for (index, comment) in modal.comments.iter().enumerate() {
            let wrapped = wrap_spans(
                &[Span::raw(format!("{}. {}", index + 1, comment))],
                inner_width,
            );
            for spans in wrapped {
                lines.push(Line::from(spans));
            }
        }
    }
    let visible = inner.height as usize;
    let max_start = lines.len().saturating_sub(visible);
    let start = max_start.saturating_sub(modal.scroll_back);
    let view: Vec<Line<'static>> = lines.into_iter().skip(start).take(visible).collect();
    frame.render_widget(Paragraph::new(Text::from(view)), inner);
}

pub(crate) fn task_modal_footer(modal: &TasksModal) -> String {
    match modal.detail {
        Some(id) => {
            format!(" task #{id} — ↑/↓ scroll · ←/→ prev/next task · x stop · m message · Esc back/close ")
        }
        None => {
            " subagents — ↑/↓ select · Enter transcript · a all · x stop · m message · Esc close "
                .to_string()
        }
    }
}

pub(crate) fn render_tasks_modal(
    frame: &mut Frame,
    area: Rect,
    modal: &mut TasksModal,
    entries: &[SubagentEntry],
    steps: Option<&[SubagentStep]>,
    spinner: &str,
) {
    if area.height < 4 || area.width < 12 {
        return;
    }
    frame.render_widget(Clear, area);
    let inner_width = area.width.saturating_sub(2) as usize;
    match modal.detail {
        Some(id) => {
            let entry = entries.iter().find(|entry| entry.id == id);
            let title = match entry {
                Some(entry) => format!(
                    " Subagent #{} · {} · {} ",
                    entry.id,
                    truncate_text(&entry.label, 44),
                    entry.status.label()
                ),
                None => format!(" Subagent #{id} "),
            };
            let block = Block::default()
                .borders(Borders::ALL)
                .border_style(theme::accent())
                .title(title);
            let inner = block.inner(area);
            frame.render_widget(block, area);
            if inner.width == 0 || inner.height == 0 {
                return;
            }
            let lines = match entry {
                Some(entry) => task_detail_lines(entry, steps, spinner, inner_width),
                None => vec![Line::from(format!("no task #{id}"))],
            };
            let visible = inner.height as usize;
            modal.detail_max_top = lines.len().saturating_sub(visible);
            if let Some(top) = modal.detail_top {
                modal.set_detail_top(top);
            }
            let start = modal.detail_top.unwrap_or(modal.detail_max_top);
            let view: Vec<Line<'static>> = lines.into_iter().skip(start).take(visible).collect();
            frame.render_widget(Paragraph::new(Text::from(view)), inner);
        }
        None => {
            let (active, interrupted, finished) = task_counts(entries);
            let title = format!(
                " Tasks · {active} active · {interrupted} interrupted · {finished} finished "
            );
            let block = Block::default()
                .borders(Borders::ALL)
                .border_style(theme::accent())
                .title(title);
            let inner = block.inner(area);
            frame.render_widget(block, area);
            if inner.width == 0 || inner.height == 0 {
                return;
            }
            let visible_entries = filtered_tasks(entries, modal.show_all);
            modal.sync_selection(&visible_entries);
            let rows: Vec<Line<'static>> = if visible_entries.is_empty() {
                let message = if entries.is_empty() {
                    "No subagents yet."
                } else {
                    "No active subagents. Press a to show finished tasks."
                };
                vec![Line::from(Span::styled(message, theme::muted()))]
            } else {
                visible_entries
                    .iter()
                    .enumerate()
                    .map(|(index, entry)| {
                        tasks_list_row(entry, index == modal.selected, spinner, inner_width)
                    })
                    .collect()
            };
            let visible = inner.height as usize;
            let start = modal
                .selected
                .saturating_sub(visible.saturating_sub(1) / 2)
                .min(rows.len().saturating_sub(visible));
            let view: Vec<Line<'static>> = rows.into_iter().skip(start).take(visible).collect();
            frame.render_widget(Paragraph::new(Text::from(view)), inner);
        }
    }
}

pub(crate) fn usage_modal_footer() -> &'static str {
    " usage — ↑/↓ scroll · PgUp/PgDn · Home/End · Esc close "
}

pub(crate) fn render_usage_modal(
    frame: &mut Frame,
    area: Rect,
    modal: &UsageModal,
    lines: &[Line<'static>],
) {
    if area.height < 4 || area.width < 12 {
        return;
    }
    frame.render_widget(Clear, area);
    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(theme::accent())
        .title(" Usage · session ");
    let inner = block.inner(area);
    frame.render_widget(block, area);
    if inner.width == 0 || inner.height == 0 {
        return;
    }
    let visible = inner.height as usize;
    let max_start = lines.len().saturating_sub(visible);
    let start = modal.scroll.min(max_start);
    let view: Vec<Line<'static>> = lines.iter().skip(start).take(visible).cloned().collect();
    frame.render_widget(Paragraph::new(Text::from(view)), inner);
}

pub(crate) fn plan_file_path() -> PathBuf {
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    tcode_core::auth::project_dir(&cwd)
        .join("plans")
        .join("plan.md")
}

impl App {
    pub(crate) fn open_plan_modal(&mut self) {
        let path = plan_file_path();
        let content = match std::fs::read_to_string(&path) {
            Ok(content) if !content.trim().is_empty() => content,
            _ => {
                self.push_local(&format!(
                    "no plan file at {}; run /plan <task> first",
                    path.display()
                ));
                return;
            }
        };
        self.plan_modal = Some(PlanModal {
            path,
            content,
            scroll_back: 0,
            comments: Vec::new(),
            typing_comment: false,
            comment_input: String::new(),
        });
        self.dirty = true;
    }

    pub(crate) fn approve_plan_content(&mut self, path: PathBuf, content: String) {
        if self.active {
            self.push_local("abort the active run first (Esc)");
            return;
        }
        let previous = self.previous_mode.unwrap_or(ApprovalMode::Auto);
        self.set_mode(previous);
        self.plan_modal = None;
        let steps = extract_plan_steps(&content);
        let seeded = steps.len();
        if seeded > 0 {
            self.handle.seed_todos(steps);
        }
        self.push_local(&format!(
            "plan approved ({}); implementing with mode {}{}",
            path.display(),
            previous.label(),
            if seeded > 0 {
                format!(" and {seeded} todo step(s)")
            } else {
                String::new()
            }
        ));
        self.startcode_prompt(format!(
            "The user approved the plan at {}. Implement it now and verify the result:\n\n{}",
            path.display(),
            content
        ));
    }

    pub(crate) fn refine_plan_modal(&mut self) {
        if self.active {
            self.push_local("abort the active run first (Esc)");
            return;
        }
        let Some(modal) = self.plan_modal.take() else {
            return;
        };
        if modal.comments.is_empty() {
            self.push_local("add at least one annotation with a before refining");
            self.plan_modal = Some(modal);
            return;
        }
        let comments = modal
            .comments
            .iter()
            .enumerate()
            .map(|(index, comment)| format!("{}. {}", index + 1, comment))
            .collect::<Vec<_>>()
            .join("\n");
        self.push_local("refining plan with review annotations");
        self.startcode_prompt(format!(
            "Revise the implementation plan at {}. Address these review annotations and update the plan with the `plan` tool:\n{}\n\nCurrent plan:\n\n{}",
            modal.path.display(),
            comments,
            modal.content
        ));
    }

    pub(crate) fn discard_plan_file(&mut self) {
        let path = plan_file_path();
        if path.exists() {
            match std::fs::remove_file(&path) {
                Ok(()) => self.push_local(&format!("discarded plan {}", path.display())),
                Err(error) => {
                    self.push_local(&format!("cannot discard {}: {error}", path.display()))
                }
            }
        } else {
            self.push_local("no plan file to discard");
        }
        self.plan_modal = None;
        if self.mode_state.get() == ApprovalMode::Plan {
            let previous = self.previous_mode.unwrap_or(ApprovalMode::Manual);
            self.set_mode(previous);
        }
        self.dirty = true;
    }

    pub(crate) fn handle_plan_modal_event(&mut self, event: Event) -> bool {
        if self.plan_modal.is_none() {
            return false;
        }
        let Event::Key(key) = event else {
            return true;
        };
        if key.kind != KeyEventKind::Press {
            return true;
        }
        let Some(mut modal) = self.plan_modal.clone() else {
            return true;
        };
        if modal.typing_comment {
            match key.code {
                KeyCode::Enter => {
                    let text = modal.comment_input.trim().to_string();
                    if !text.is_empty() {
                        modal.comments.push(text);
                    }
                    modal.comment_input.clear();
                    modal.typing_comment = false;
                }
                KeyCode::Esc => {
                    modal.typing_comment = false;
                    modal.comment_input.clear();
                }
                KeyCode::Backspace => {
                    // Grapheme-aware delete so a combining mark or emoji sequence
                    // is removed as one character, matching the composer.
                    let start = prev_boundary(&modal.comment_input, modal.comment_input.len());
                    modal.comment_input.truncate(start);
                }
                KeyCode::Char(ch)
                    if !key.modifiers.contains(KeyModifiers::CONTROL) && !ch.is_ascii_control() =>
                {
                    modal.comment_input.push(ch);
                }
                _ => {}
            }
            self.plan_modal = Some(modal);
            self.dirty = true;
            return true;
        }
        if key.modifiers.contains(KeyModifiers::CONTROL) {
            if matches!(key.code, KeyCode::Char('c')) {
                self.plan_modal = None;
                self.dirty = true;
            }
            return true;
        }
        match key.code {
            KeyCode::Esc => {
                self.plan_modal = None;
                self.dirty = true;
                return true;
            }
            KeyCode::Up | KeyCode::Char('k') => {
                modal.scroll_back = modal.scroll_back.saturating_add(1);
            }
            KeyCode::Down | KeyCode::Char('j') => {
                modal.scroll_back = modal.scroll_back.saturating_sub(1);
            }
            KeyCode::PageUp => modal.scroll_back = modal.scroll_back.saturating_add(10),
            KeyCode::PageDown => modal.scroll_back = modal.scroll_back.saturating_sub(10),
            KeyCode::Home => modal.scroll_back = usize::MAX / 2,
            KeyCode::End => modal.scroll_back = 0,
            KeyCode::Char('a') | KeyCode::Char('A') => {
                modal.typing_comment = true;
                modal.comment_input.clear();
            }
            KeyCode::Char('c') | KeyCode::Char('C') => modal.comments.clear(),
            KeyCode::Char('r') | KeyCode::Char('R') => {
                self.plan_modal = Some(modal);
                self.refine_plan_modal();
                return true;
            }
            KeyCode::Enter | KeyCode::Char('y') | KeyCode::Char('Y') => {
                self.plan_modal = None;
                self.approve_plan_content(modal.path, modal.content);
                return true;
            }
            KeyCode::Char('d') | KeyCode::Char('D') | KeyCode::Char('x') | KeyCode::Char('X') => {
                self.discard_plan_file();
                return true;
            }
            _ => {}
        }
        self.plan_modal = Some(modal);
        self.dirty = true;
        true
    }

    pub(crate) fn open_tasks_modal(&mut self, show_all: bool) {
        self.palette = None;
        self.history_search = None;
        self.selection = None;
        let mut modal = TasksModal::list(show_all);
        modal.sync_selection(&filtered_tasks(&self.tasks.list(), show_all));
        self.tasks_modal = Some(modal);
        self.dirty = true;
    }

    pub(crate) fn open_task_detail_modal(&mut self, id: u64) {
        if self.tasks.get(id).is_none() {
            self.push_local(&format!("no task #{id}"));
            return;
        }
        self.palette = None;
        self.history_search = None;
        self.selection = None;
        self.tasks_modal = Some(TasksModal::detail(id));
        self.dirty = true;
    }

    /// Task the modal keys act on: the one last shown as selected, even if it
    /// has finished since, so a key press never lands on its neighbour.
    pub(crate) fn modal_task_target(&self) -> Option<u64> {
        let modal = self.tasks_modal.as_ref()?;
        modal.detail.or(modal.selected_id)
    }

    fn move_task_selection(&self, modal: &mut TasksModal, delta: isize) {
        let entries = filtered_tasks(&self.tasks.list(), modal.show_all);
        modal.sync_selection(&entries);
        let row = modal.selected.saturating_add_signed(delta);
        modal.select_row(&entries, row);
    }

    /// Opens the previous or next listed task from the detail view. Compares ids
    /// because the current task may have finished and left the list.
    fn step_task_detail(&self, modal: &mut TasksModal, forward: bool) {
        let Some(current) = modal.detail else {
            return;
        };
        let entries = filtered_tasks(&self.tasks.list(), modal.show_all);
        let target = if forward {
            entries.iter().position(|entry| entry.id > current)
        } else {
            entries.iter().rposition(|entry| entry.id < current)
        };
        if let Some(row) = target {
            modal.select_row(&entries, row);
            modal.detail = modal.selected_id;
            modal.detail_top = None;
        }
    }

    fn handle_tasks_modal_mouse(&mut self, mouse: MouseEvent) {
        let up = match mouse.kind {
            MouseEventKind::ScrollUp => true,
            MouseEventKind::ScrollDown => false,
            _ => return,
        };
        let Some(mut modal) = self.tasks_modal.clone() else {
            return;
        };
        match (modal.detail.is_some(), up) {
            (true, true) => modal.scroll_detail_up(3),
            (true, false) => modal.scroll_detail_down(3),
            (false, true) => self.move_task_selection(&mut modal, -1),
            (false, false) => self.move_task_selection(&mut modal, 1),
        }
        self.tasks_modal = Some(modal);
        self.dirty = true;
    }

    pub(crate) fn handle_tasks_modal_event(&mut self, event: Event) -> bool {
        if self.tasks_modal.is_none() {
            return false;
        }
        let key = match event {
            Event::Key(key) => key,
            Event::Mouse(mouse) => {
                self.handle_tasks_modal_mouse(mouse);
                return true;
            }
            _ => return true,
        };
        if key.kind != KeyEventKind::Press {
            return true;
        }
        if key.modifiers.contains(KeyModifiers::CONTROL) {
            if matches!(key.code, KeyCode::Char('c') | KeyCode::Char('b')) {
                self.tasks_modal = None;
                self.dirty = true;
            }
            return true;
        }
        if key.modifiers.contains(KeyModifiers::ALT) {
            return true;
        }
        let Some(mut modal) = self.tasks_modal.clone() else {
            return true;
        };
        match key.code {
            KeyCode::Esc => {
                if modal.detail.is_some() && modal.detail_from_list {
                    modal.detail = None;
                } else {
                    self.tasks_modal = None;
                    self.dirty = true;
                    return true;
                }
            }
            KeyCode::Up | KeyCode::Char('k') if modal.detail.is_some() => {
                modal.scroll_detail_up(1);
            }
            KeyCode::Down | KeyCode::Char('j') if modal.detail.is_some() => {
                modal.scroll_detail_down(1);
            }
            KeyCode::PageUp if modal.detail.is_some() => {
                modal.scroll_detail_up(10);
            }
            KeyCode::PageDown if modal.detail.is_some() => {
                modal.scroll_detail_down(10);
            }
            KeyCode::Left => self.step_task_detail(&mut modal, false),
            KeyCode::Right => self.step_task_detail(&mut modal, true),
            KeyCode::Home if modal.detail.is_some() => {
                modal.set_detail_top(0);
            }
            KeyCode::End if modal.detail.is_some() => {
                modal.detail_top = None;
            }
            KeyCode::Up | KeyCode::Char('k') => {
                self.move_task_selection(&mut modal, -1);
            }
            KeyCode::Down | KeyCode::Char('j') => {
                self.move_task_selection(&mut modal, 1);
            }
            KeyCode::PageUp => {
                self.move_task_selection(&mut modal, -10);
            }
            KeyCode::PageDown => {
                self.move_task_selection(&mut modal, 10);
            }
            KeyCode::Home => self.move_task_selection(&mut modal, isize::MIN),
            KeyCode::End => self.move_task_selection(&mut modal, isize::MAX),
            KeyCode::Enter if modal.detail.is_none() => {
                if let Some(id) = modal.selected_id {
                    modal.detail = Some(id);
                    modal.detail_from_list = true;
                    modal.detail_top = None;
                }
            }
            KeyCode::Char('a') | KeyCode::Char('A') if modal.detail.is_none() => {
                modal.show_all = !modal.show_all;
                modal.sync_selection(&filtered_tasks(&self.tasks.list(), modal.show_all));
            }
            KeyCode::Char('x') | KeyCode::Char('X') | KeyCode::Char('s') | KeyCode::Char('S') => {
                if let Some(id) = self.modal_task_target() {
                    if self.tasks.cancel(id) {
                        self.show_toast(format!("cancelling task #{id}"));
                    } else {
                        self.show_toast(format!("task #{id} is not running"));
                    }
                }
            }
            KeyCode::Char('m') | KeyCode::Char('M') => {
                if let Some(id) = self.modal_task_target() {
                    self.tasks_modal = None;
                    self.start_task_message(id);
                    return true;
                }
            }
            _ => {}
        }
        self.tasks_modal = Some(modal);
        self.dirty = true;
        true
    }

    pub(crate) fn open_usage_modal(&mut self) {
        self.palette = None;
        self.history_search = None;
        self.selection = None;
        self.usage_modal = Some(UsageModal { scroll: 0 });
        self.plan_usage = None;
        self.plan_usage_requested =
            tcode_providers::opencode::is_go_model(&self.provider, &self.model);
        self.dirty = true;
    }

    /// Credentials for a pending limits request, if they belong to the
    /// session's provider.
    pub(crate) fn take_plan_usage_request(&mut self) -> Option<TuiAuthConfig> {
        if !std::mem::take(&mut self.plan_usage_requested) {
            return None;
        }
        self.auth
            .clone()
            .filter(|auth| auth.provider == self.provider)
    }

    pub(crate) fn on_plan_usage(&mut self, usage: PlanUsage) {
        self.plan_usage = Some(usage);
        self.dirty = true;
    }

    pub(crate) fn plan_usage_text(&self) -> Option<String> {
        if !tcode_providers::opencode::is_go_model(&self.provider, &self.model) {
            return None;
        }
        let rows = match &self.plan_usage {
            None => "limits: loading".to_string(),
            Some(Err(error)) => format!("limits: unavailable ({error})"),
            Some(Ok(rows)) => rows
                .iter()
                .map(|(label, value)| format!("{label}: {value}"))
                .collect::<Vec<_>>()
                .join("\n"),
        };
        Some(format!("OpenCode Go\n{rows}"))
    }

    pub(crate) fn handle_usage_modal_event(&mut self, event: Event) -> bool {
        if self.usage_modal.is_none() {
            return false;
        }
        let Event::Key(key) = event else {
            return true;
        };
        if key.kind != KeyEventKind::Press {
            return true;
        }
        if key.modifiers.contains(KeyModifiers::ALT) {
            return true;
        }
        if key.modifiers.contains(KeyModifiers::CONTROL) {
            if matches!(key.code, KeyCode::Char('c') | KeyCode::Char('q')) {
                self.usage_modal = None;
                self.dirty = true;
            }
            return true;
        }
        let lines =
            self.usage_modal_lines(self.transcript_area.width.saturating_sub(2).max(1) as usize);
        let visible = self.transcript_area.height.saturating_sub(2).max(1) as usize;
        let max_scroll = lines.len().saturating_sub(visible);
        let Some(mut modal) = self.usage_modal.clone() else {
            return true;
        };
        match key.code {
            KeyCode::Esc | KeyCode::Char('q') | KeyCode::Enter => {
                self.usage_modal = None;
                self.dirty = true;
                return true;
            }
            KeyCode::Up | KeyCode::Char('k') => {
                modal.scroll = modal.scroll.saturating_sub(1);
            }
            KeyCode::Down | KeyCode::Char('j') => {
                modal.scroll = modal.scroll.saturating_add(1).min(max_scroll);
            }
            KeyCode::PageUp => {
                modal.scroll = modal.scroll.saturating_sub(10);
            }
            KeyCode::PageDown => {
                modal.scroll = modal.scroll.saturating_add(10).min(max_scroll);
            }
            KeyCode::Home => modal.scroll = 0,
            KeyCode::End => modal.scroll = max_scroll,
            _ => return true,
        }
        self.usage_modal = Some(modal);
        self.dirty = true;
        true
    }
}
