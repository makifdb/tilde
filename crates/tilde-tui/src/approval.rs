//! Approval flow: grants, blocked actions, approver, and permission modal rendering.

use super::*;

/// Exact bash commands approved for the current process.
#[derive(Clone, Default)]
pub struct SessionGrants {
    pub(crate) commands: Arc<Mutex<HashSet<String>>>,
}

impl SessionGrants {
    pub fn allows(&self, command: &str) -> bool {
        self.commands
            .lock()
            .map(|commands| commands.contains(command))
            .unwrap_or(false)
    }

    pub fn insert(&self, command: &str) {
        if let Ok(mut commands) = self.commands.lock() {
            commands.insert(command.to_string());
        }
    }

    pub fn clear(&self) {
        if let Ok(mut commands) = self.commands.lock() {
            commands.clear();
        }
    }

    pub fn list(&self) -> Vec<String> {
        self.commands
            .lock()
            .map(|commands| {
                let mut commands: Vec<String> = commands.iter().cloned().collect();
                commands.sort();
                commands
            })
            .unwrap_or_default()
    }
}

/// Recent auto-review denials, shown by `/permissions`.
#[derive(Clone, Default)]
pub struct BlockedActions {
    pub(crate) entries: Arc<Mutex<Vec<String>>>,
}

impl BlockedActions {
    pub fn push(&self, entry: impl Into<String>) {
        let entry = entry.into();
        if let Ok(mut entries) = self.entries.lock() {
            if !entries.iter().any(|existing| existing == &entry) {
                entries.push(entry);
            }
            if entries.len() > 20 {
                entries.remove(0);
            }
        }
    }

    pub fn list(&self) -> Vec<String> {
        self.entries
            .lock()
            .map(|entries| entries.clone())
            .unwrap_or_default()
    }

    pub fn clear(&self) {
        if let Ok(mut entries) = self.entries.lock() {
            entries.clear();
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ApprovalMode {
    Manual,
    Auto,
    Yolo,
    Plan,
}

impl ApprovalMode {
    pub fn label(self) -> &'static str {
        match self {
            Self::Manual => "manual",
            Self::Auto => "auto",
            Self::Yolo => "yolo",
            Self::Plan => "plan",
        }
    }

    pub fn description(self) -> &'static str {
        match self {
            Self::Manual => "Prompt for writes and exec",
            Self::Auto => {
                "Allow reads, writes and reviewed commands; prompts only if review is undecided"
            }
            Self::Yolo => "Allow everything without prompting; deny rules still apply",
            Self::Plan => "Read-only; the plan tool writes a plan file for approval",
        }
    }

    pub(crate) fn code(self) -> u8 {
        match self {
            Self::Manual => 0,
            Self::Auto => 1,
            Self::Yolo => 2,
            Self::Plan => 3,
        }
    }

    pub(crate) fn from_code(code: u8) -> Self {
        match code {
            1 => Self::Auto,
            2 => Self::Yolo,
            3 => Self::Plan,
            _ => Self::Manual,
        }
    }

    pub fn next(self) -> Self {
        match self {
            Self::Manual => Self::Auto,
            Self::Auto => Self::Yolo,
            Self::Yolo => Self::Plan,
            Self::Plan => Self::Manual,
        }
    }
}

#[derive(Debug, Clone)]
pub struct ModeState {
    pub(crate) code: Arc<AtomicU8>,
    pub(crate) changed: Arc<tokio::sync::Notify>,
}

impl ModeState {
    pub fn new(mode: ApprovalMode) -> Self {
        Self {
            code: Arc::new(AtomicU8::new(mode.code())),
            changed: Arc::new(tokio::sync::Notify::new()),
        }
    }

    pub fn get(&self) -> ApprovalMode {
        ApprovalMode::from_code(self.code.load(Ordering::Acquire))
    }

    pub fn set(&self, mode: ApprovalMode) {
        let previous = ApprovalMode::from_code(self.code.swap(mode.code(), Ordering::AcqRel));
        if previous != mode {
            self.changed.notify_waiters();
        }
    }

    /// Resolves once the mode differs from `previous`.
    pub(crate) async fn wait_change(&self, previous: ApprovalMode) {
        loop {
            let notified = self.changed.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if self.get() != previous {
                return;
            }
            notified.await;
        }
    }
}

/// UI-side approval request. The agent waits on `reply` before executing.
pub struct ApprovalPrompt {
    pub request: ApprovalRequest,
    pub reply: oneshot::Sender<ApprovalDecision>,
    /// Set for prompts coming from a `/btw` side fork (`"btw"`), `None` for
    /// the main conversation.
    pub source: Option<String>,
}

pub(crate) struct PendingApproval {
    pub(crate) prompt: ApprovalPrompt,
    pub(crate) selected: ApprovalChoice,
    /// First visible row of the request body; clamped by the last render.
    pub(crate) scroll: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ApprovalChoice {
    AllowOnce,
    AllowSession,
    AlwaysAllow,
    Deny,
}

impl ApprovalChoice {
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::AllowOnce => "Allow once",
            Self::AllowSession => "Allow for session",
            Self::AlwaysAllow => "Always allow",
            Self::Deny => "Deny",
        }
    }

    pub(crate) fn key_hint(self) -> &'static str {
        match self {
            Self::AllowOnce => "y",
            Self::AllowSession => "a",
            Self::AlwaysAllow => "A",
            Self::Deny => "n",
        }
    }
}

pub struct TuiApprover {
    pub(crate) tx: mpsc::UnboundedSender<ApprovalPrompt>,
    pub(crate) mode: ModeState,
    pub(crate) grants: SessionGrants,
    pub(crate) rules: RuleStore,
    pub(crate) blocked: BlockedActions,
    pub(crate) reviewer: Option<Arc<dyn ActionReviewer>>,
    pub(crate) cwd: PathBuf,
    pub(crate) source: Option<String>,
}

pub(crate) fn request_command(request: &ApprovalRequest) -> Option<&str> {
    if request.tool != "bash" || request.tier != ToolTier::Exec {
        return None;
    }
    request
        .args
        .get("command")
        .and_then(serde_json::Value::as_str)
}

/// Creates the approver passed to the host plus the receiver the TUI loop drains.
pub fn approval_channel(
    mode: ModeState,
    grants: SessionGrants,
) -> (Arc<TuiApprover>, UnboundedReceiver<ApprovalPrompt>) {
    approval_channel_with(
        mode,
        grants,
        RuleStore::default(),
        BlockedActions::default(),
        None,
    )
}

pub fn approval_channel_with(
    mode: ModeState,
    grants: SessionGrants,
    rules: RuleStore,
    blocked: BlockedActions,
    reviewer: Option<Arc<dyn ActionReviewer>>,
) -> (Arc<TuiApprover>, UnboundedReceiver<ApprovalPrompt>) {
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    approval_channel_with_cwd(mode, grants, rules, blocked, reviewer, cwd)
}

pub fn approval_channel_with_cwd(
    mode: ModeState,
    grants: SessionGrants,
    rules: RuleStore,
    blocked: BlockedActions,
    reviewer: Option<Arc<dyn ActionReviewer>>,
    cwd: PathBuf,
) -> (Arc<TuiApprover>, UnboundedReceiver<ApprovalPrompt>) {
    let (tx, rx) = mpsc::unbounded_channel();
    (
        Arc::new(TuiApprover {
            tx,
            mode,
            grants,
            rules,
            blocked,
            reviewer,
            cwd,
            source: None,
        }),
        rx,
    )
}

impl TuiApprover {
    pub(crate) fn send_prompt(
        &self,
        request: ApprovalRequest,
    ) -> Option<oneshot::Receiver<ApprovalDecision>> {
        let (reply, decision) = oneshot::channel();
        if self
            .tx
            .send(ApprovalPrompt {
                request,
                reply,
                source: self.source.clone(),
            })
            .is_err()
        {
            return None;
        }
        Some(decision)
    }

    pub(crate) async fn prompt(
        &self,
        request: ApprovalRequest,
        cancel: tokio_util::sync::CancellationToken,
        mode: ApprovalMode,
    ) -> ApprovalStep {
        if self.mode.get() != mode {
            return ApprovalStep::ModeChanged;
        }
        let Some(decision) = self.send_prompt(request) else {
            return ApprovalStep::Decided(ApprovalOutcome::deny("approval channel closed"));
        };
        let mode_change = self.mode.wait_change(mode);
        tokio::pin!(mode_change);
        tokio::select! {
            _ = cancel.cancelled() => ApprovalStep::Decided(ApprovalOutcome::deny("approval cancelled")),
            _ = &mut mode_change => ApprovalStep::ModeChanged,
            decision = decision => {
                if self.mode.get() != mode {
                    return ApprovalStep::ModeChanged;
                }
                ApprovalStep::Decided(match decision {
                    Ok(ApprovalDecision::Allow) => ApprovalOutcome::allow(),
                    Ok(ApprovalDecision::Deny) | Err(_) => ApprovalOutcome::deny("denied by user"),
                })
            }
        }
    }

    pub(crate) fn review_outcome(
        &self,
        request: &ApprovalRequest,
        outcome: tilde_core::ReviewOutcome,
    ) -> ApprovalOutcome {
        let reason = outcome
            .reason
            .unwrap_or_else(|| "auto-review declined".to_string());
        let mut result = match outcome.verdict {
            ReviewVerdict::Allow => ApprovalOutcome::allow(),
            ReviewVerdict::Ask => ApprovalOutcome::deny(reason),
            ReviewVerdict::Deny => {
                self.blocked.push(format!(
                    "{} · {}",
                    truncate_text(&request.summary, 160),
                    truncate_text(&reason, 160)
                ));
                ApprovalOutcome::deny(reason)
            }
        };
        if let Some(usage) = outcome.usage {
            result = result.with_usage(usage);
        }
        result
    }

    pub(crate) async fn review_action(
        &self,
        request: ApprovalRequest,
        cancel: tokio_util::sync::CancellationToken,
        mode: ApprovalMode,
    ) -> ApprovalStep {
        let Some(reviewer) = &self.reviewer else {
            return ApprovalStep::Decided(ApprovalOutcome::deny(
                "auto mode reviewer unavailable; action not auto-approved",
            ));
        };
        if request.context.is_none() {
            return ApprovalStep::Decided(ApprovalOutcome::deny(
                "auto mode reviewer context unavailable",
            ));
        }
        let mode_change = self.mode.wait_change(mode);
        tokio::pin!(mode_change);
        let outcome = tokio::select! {
            _ = cancel.cancelled() => {
                return ApprovalStep::Decided(ApprovalOutcome::deny("approval cancelled"))
            }
            _ = &mut mode_change => return ApprovalStep::ModeChanged,
            outcome = reviewer.review(&request, cancel.clone()) => outcome,
        };
        match outcome.verdict {
            ReviewVerdict::Allow | ReviewVerdict::Deny => {
                ApprovalStep::Decided(self.review_outcome(&request, outcome))
            }
            ReviewVerdict::Ask => {
                // Claude Code falls back to manual approval when its classifier
                // cannot evaluate an action; here the user answers the prompt.
                match self.prompt(request, cancel, mode).await {
                    ApprovalStep::Decided(mut result) => {
                        result.usage = outcome.usage;
                        ApprovalStep::Decided(result)
                    }
                    ApprovalStep::ModeChanged => ApprovalStep::ModeChanged,
                }
            }
        }
    }

    pub(crate) async fn decide(
        &self,
        request: ApprovalRequest,
        cancel: tokio_util::sync::CancellationToken,
        mode: ApprovalMode,
    ) -> ApprovalStep {
        let effect = self.rules.evaluate(&request);
        if effect == Some(RuleEffect::Deny) {
            return ApprovalStep::Decided(ApprovalOutcome::deny("denied by approval rule"));
        }
        if mode == ApprovalMode::Plan && request.tool == "plan" {
            return ApprovalStep::Decided(ApprovalOutcome::allow());
        }
        if mode == ApprovalMode::Plan && request.tier != ToolTier::Read {
            return ApprovalStep::Decided(ApprovalOutcome::deny(
                "approval mode denies writes and exec",
            ));
        }
        if let Some(folder) = self.rules.restricted_hit(&request, &self.cwd) {
            let mut request = request;
            request.summary = format!("{} · restricted folder: {folder}", request.summary);
            return self.prompt(request, cancel, mode).await;
        }
        if mode == ApprovalMode::Yolo {
            return ApprovalStep::Decided(ApprovalOutcome::allow());
        }
        if effect == Some(RuleEffect::Ask) {
            return self.prompt(request, cancel, mode).await;
        }
        let allow_by_rule = effect == Some(RuleEffect::Allow);
        if request.tier == ToolTier::Read {
            return ApprovalStep::Decided(ApprovalOutcome::allow());
        }
        if request.protected {
            // Claude Code routes protected-path writes to the auto-mode
            // classifier instead of prompting, and allow rules do not
            // pre-approve them.
            return match mode {
                ApprovalMode::Auto => self.review_action(request, cancel, mode).await,
                ApprovalMode::Plan => ApprovalStep::Decided(ApprovalOutcome::deny(
                    "approval mode denies writes and exec",
                )),
                ApprovalMode::Manual => self.prompt(request, cancel, mode).await,
                ApprovalMode::Yolo => ApprovalStep::Decided(ApprovalOutcome::allow()),
            };
        }
        if allow_by_rule {
            return ApprovalStep::Decided(ApprovalOutcome::allow());
        }
        if let Some(key) = grantable_key(&request) {
            if self.grants.allows(&key) {
                return ApprovalStep::Decided(ApprovalOutcome::allow());
            }
        }
        match mode {
            ApprovalMode::Plan => ApprovalStep::Decided(ApprovalOutcome::deny(
                "approval mode denies writes and exec",
            )),
            ApprovalMode::Auto => match request.tier {
                ToolTier::Read | ToolTier::Write => ApprovalStep::Decided(ApprovalOutcome::allow()),
                ToolTier::Exec => {
                    if let Some(command) = request_command(&request) {
                        if auto_exec_allowed_in(command, Some(&self.cwd)) {
                            return ApprovalStep::Decided(ApprovalOutcome::allow());
                        }
                    }
                    // Auto mode never shows a permission card: the reviewer
                    // allows, or denies and the model continues.
                    self.review_action(request, cancel, mode).await
                }
            },
            ApprovalMode::Manual => self.prompt(request, cancel, mode).await,
            ApprovalMode::Yolo => ApprovalStep::Decided(ApprovalOutcome::allow()),
        }
    }
}

pub(crate) enum ApprovalStep {
    Decided(ApprovalOutcome),
    ModeChanged,
}

#[async_trait]
impl Approver for TuiApprover {
    async fn approve(
        &self,
        request: ApprovalRequest,
        cancel: tokio_util::sync::CancellationToken,
    ) -> ApprovalOutcome {
        loop {
            let mode = self.mode.get();
            match self.decide(request.clone(), cancel.clone(), mode).await {
                ApprovalStep::Decided(outcome) => return outcome,
                ApprovalStep::ModeChanged => continue,
            }
        }
    }

    fn needs_context(&self) -> bool {
        self.reviewer.is_some()
    }

    fn system_instruction(&self) -> Option<&'static str> {
        match self.mode.get() {
            ApprovalMode::Auto => Some(AUTO_MODE_INSTRUCTION),
            ApprovalMode::Plan => Some(tilde_core::PLAN_MODE_INSTRUCTION),
            ApprovalMode::Yolo => Some(YOLO_MODE_INSTRUCTION),
            _ => None,
        }
    }

    fn for_side_fork(&self, source: &str) -> Option<Arc<dyn Approver>> {
        Some(Arc::new(TuiApprover {
            tx: self.tx.clone(),
            mode: self.mode.clone(),
            grants: self.grants.clone(),
            rules: self.rules.clone(),
            blocked: self.blocked.clone(),
            reviewer: self.reviewer.clone(),
            cwd: self.cwd.clone(),
            source: Some(source.to_string()),
        }))
    }
}

pub(crate) fn permission_detail(request: &ApprovalRequest) -> String {
    let raw = request
        .summary
        .strip_prefix("bash: ")
        .unwrap_or(&request.summary);
    match request.tool.as_str() {
        "bash" => raw.to_string(),
        "write" => {
            let Ok(value) = serde_json::from_str::<serde_json::Value>(&request.summary) else {
                return format_tool_call(&request.tool, &request.summary);
            };
            let path = value
                .get("path")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("?");
            let content = value
                .get("content")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("");
            let mut out = format!("Write({path})\n");
            for line in content.lines().take(20) {
                out.push_str("  ");
                out.push_str(line);
                out.push('\n');
            }
            if content.lines().count() > 20 {
                out.push_str("  … (content truncated)\n");
            }
            out
        }
        "edit" => {
            let Ok(value) = serde_json::from_str::<serde_json::Value>(&request.summary) else {
                return format_tool_call(&request.tool, &request.summary);
            };
            let path = value
                .get("path")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("?");
            let mut out = format!("Edit({path})\n");
            if let Some(edits) = value.get("edits").and_then(serde_json::Value::as_array) {
                for (index, edit) in edits.iter().take(6).enumerate() {
                    let old = edit
                        .get("oldText")
                        .and_then(serde_json::Value::as_str)
                        .unwrap_or("");
                    let new = edit
                        .get("newText")
                        .and_then(serde_json::Value::as_str)
                        .unwrap_or("");
                    out.push_str(&format!(
                        "  edit {}:\n  - {}\n  + {}\n",
                        index + 1,
                        truncate_text(&old.replace('\n', " ⏎ "), 160),
                        truncate_text(&new.replace('\n', " ⏎ "), 160)
                    ));
                }
                if edits.len() > 6 {
                    out.push_str("  … (more edits)\n");
                }
            }
            out
        }
        _ => format_tool_call(&request.tool, &request.summary),
    }
}

pub(crate) fn grantable_key(request: &ApprovalRequest) -> Option<String> {
    if request.tier != ToolTier::Exec {
        return None;
    }
    if request.tool == "bash" {
        let command = request.args.get("command")?.as_str()?;
        return session_grantable(command).then(|| format!("bash:{command}"));
    }
    if request.tool.starts_with("mcp__") {
        return Some(format!("tool:{}", request.tool));
    }
    None
}

pub(crate) fn approval_choices(request: &ApprovalRequest) -> Vec<ApprovalChoice> {
    let mut choices = vec![ApprovalChoice::AllowOnce];
    if grantable_key(request).is_some() {
        choices.push(ApprovalChoice::AllowSession);
        choices.push(ApprovalChoice::AlwaysAllow);
    }
    choices.push(ApprovalChoice::Deny);
    choices
}

pub(crate) fn approval_risk_style(risk: RiskLevel) -> Style {
    match risk {
        RiskLevel::Safe | RiskLevel::Low => theme::ok(),
        RiskLevel::Confirm => theme::warn(),
        RiskLevel::Catastrophic => theme::error(),
    }
}

pub(crate) fn permission_detail_lines(
    request: &ApprovalRequest,
    width: usize,
) -> Vec<Line<'static>> {
    let width = width.max(1);
    let raw = permission_detail(request);
    let raw = raw.strip_suffix('\n').unwrap_or(&raw);
    let mut lines = Vec::new();
    if request.tool == "bash" {
        if raw.is_empty() {
            lines.push(Line::from(Span::styled(" $ ", theme::muted())));
            return lines;
        }
        let available = width.saturating_sub(3).max(1);
        for (line_index, command_line) in raw.split('\n').enumerate() {
            for (wrap_index, chunk) in hard_wrap(command_line, available).into_iter().enumerate() {
                let first = line_index == 0 && wrap_index == 0;
                let prefix = if first { " $ " } else { "   " };
                lines.push(Line::from(vec![
                    Span::styled(prefix.to_string(), theme::muted()),
                    Span::raw(chunk),
                ]));
            }
        }
        return lines;
    }
    let available = width.saturating_sub(1).max(1);
    for (index, detail_line) in raw.split('\n').enumerate() {
        let style = if index == 0 {
            theme::accent()
        } else {
            Style::default()
        };
        for chunk in hard_wrap(detail_line, available) {
            lines.push(Line::from(Span::styled(format!(" {chunk}"), style)));
        }
    }
    if lines.is_empty() {
        lines.push(Line::from(Span::raw(" ")));
    }
    lines
}

pub(crate) fn permission_meta_lines(request: &ApprovalRequest, width: usize) -> Vec<Line<'static>> {
    let mut spans = vec![
        Span::styled("risk: ", theme::muted()),
        Span::styled(
            format!("{:?}", request.risk),
            approval_risk_style(request.risk),
        ),
        Span::styled(" · tier: ", theme::muted()),
        Span::styled(format!("{:?}", request.tier), Style::default()),
    ];
    if request.protected {
        spans.push(Span::styled(" · protected", theme::warn()));
    }
    let available = width.saturating_sub(1).max(1);
    wrap_spans(&spans, available)
        .into_iter()
        .map(|wrapped| {
            let mut line = vec![Span::raw(" ")];
            line.extend(wrapped);
            Line::from(line)
        })
        .collect()
}

pub(crate) const PERMISSION_GRID_MIN_WIDTH: usize = 52;

pub(crate) fn approval_action_cell(
    choice: ApprovalChoice,
    selected: ApprovalChoice,
    width: usize,
) -> Vec<Span<'static>> {
    let selected_row = choice == selected;
    let base = if selected_row {
        theme::selected()
    } else {
        Style::default()
    };
    let hint_style = if selected_row { base } else { theme::muted() };
    let label = choice.label();
    let hint = format!("[{}]", choice.key_hint());
    let marker = if selected_row { " › " } else { "   " };
    let used = 3 + UnicodeWidthStr::width(label) + 1 + UnicodeWidthStr::width(hint.as_str());
    let padding = width.saturating_sub(used);
    let mut spans = vec![Span::styled(marker, base), Span::styled(label, base)];
    if padding > 0 {
        spans.push(Span::styled(" ".repeat(padding), base));
    }
    spans.push(Span::styled(
        " ",
        if selected_row { base } else { Style::default() },
    ));
    spans.push(Span::styled(hint, hint_style));
    spans
}

pub(crate) fn approval_action_lines(
    choices: &[ApprovalChoice],
    selected: ApprovalChoice,
    width: usize,
    columns: usize,
) -> Vec<Line<'static>> {
    if columns <= 1 {
        return choices
            .iter()
            .map(|choice| Line::from(approval_action_cell(*choice, selected, width)))
            .collect();
    }
    let cell_width = width.saturating_sub(2) / 2;
    let right_width = width.saturating_sub(cell_width + 2);
    choices
        .chunks(2)
        .map(|pair| {
            let mut spans = approval_action_cell(pair[0], selected, cell_width);
            if let Some(second) = pair.get(1) {
                spans.push(Span::raw("  "));
                spans.extend(approval_action_cell(*second, selected, right_width));
            }
            Line::from(spans)
        })
        .collect()
}

/// Fits the request into `rows`. A body that does not fit scrolls above a row
/// counting what is hidden, and the risk line stays visible.
fn permission_visible_lines(
    mut body: Vec<Line<'static>>,
    meta: Vec<Line<'static>>,
    rows: usize,
    width: usize,
    scroll: &mut usize,
) -> Vec<Line<'static>> {
    if body.len() + meta.len() <= rows {
        *scroll = 0;
        body.extend(meta);
        return body;
    }
    // Body first, then the hidden-row counter, then the risk line.
    let counter = usize::from(rows >= 2);
    let meta_rows = meta.len().min(rows.saturating_sub(1 + counter));
    let visible = rows - counter - meta_rows;
    let max_scroll = body.len().saturating_sub(visible);
    *scroll = (*scroll).min(max_scroll);
    let above = *scroll;
    let below = max_scroll - above;
    let mut lines: Vec<Line<'static>> = body.into_iter().skip(above).take(visible).collect();
    if counter > 0 {
        let text = match (above, below) {
            (0, 0) => String::new(),
            (0, below) => format!(" … +{below} more lines · PgDn"),
            (above, 0) => format!(" … {above} lines above · PgUp"),
            (above, below) => format!(" … {above} lines above · +{below} more · PgUp/PgDn"),
        };
        lines.push(Line::from(Span::styled(
            clip_line(&text, width),
            theme::warn(),
        )));
    }
    lines.extend(meta.into_iter().take(meta_rows));
    lines
}

pub(crate) fn render_permission_modal(
    frame: &mut Frame,
    area: Rect,
    request: &ApprovalRequest,
    selected: ApprovalChoice,
    scroll: &mut usize,
) {
    if area.height < 3 || area.width < 8 {
        return;
    }
    let inner_width = area.width.saturating_sub(2) as usize;
    let choices = approval_choices(request);
    let body_lines = permission_detail_lines(request, inner_width);
    let meta_lines = permission_meta_lines(request, inner_width);
    let detail_height = u16::try_from(body_lines.len() + meta_lines.len()).unwrap_or(u16::MAX);
    let max_inner = area.height.saturating_sub(2);
    let single_rows = choices.len() as u16;
    let grid_rows = single_rows.div_ceil(2);
    let (action_columns, action_rows, gap) =
        if detail_height.saturating_add(1).saturating_add(single_rows) <= max_inner {
            (1, single_rows, 1)
        } else if detail_height.saturating_add(single_rows) <= max_inner {
            (1, single_rows, 0)
        } else if inner_width >= PERMISSION_GRID_MIN_WIDTH {
            let gap =
                u16::from(detail_height.saturating_add(1).saturating_add(grid_rows) <= max_inner);
            (2, grid_rows, gap)
        } else {
            (1, single_rows, 0)
        };
    let desired = detail_height
        .saturating_add(gap)
        .saturating_add(action_rows)
        .saturating_add(2);
    let height = desired.min(area.height);
    let modal_area = Rect::new(
        area.x,
        area.y + area.height.saturating_sub(height),
        area.width,
        height,
    );
    frame.render_widget(Clear, modal_area);
    let title = format!(
        " Permission · {} · ↑/↓ select · Enter confirm · Esc ",
        tool_display_name(&request.tool)
    );
    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(theme::accent())
        .title(title);
    let inner = block.inner(modal_area);
    frame.render_widget(block, modal_area);
    if inner.width == 0 || inner.height == 0 {
        return;
    }
    let visible_actions = action_rows.min(inner.height);
    let gap_rows = gap.min(inner.height.saturating_sub(visible_actions));
    let detail_area_height = inner
        .height
        .saturating_sub(visible_actions)
        .saturating_sub(gap_rows);
    if detail_area_height > 0 {
        let detail_area = Rect::new(inner.x, inner.y, inner.width, detail_area_height);
        let detail_lines = permission_visible_lines(
            body_lines,
            meta_lines,
            usize::from(detail_area_height),
            inner_width,
            scroll,
        );
        frame.render_widget(Paragraph::new(Text::from(detail_lines)), detail_area);
    }
    let actions_area = Rect::new(
        inner.x,
        inner.y + inner.height.saturating_sub(visible_actions),
        inner.width,
        visible_actions,
    );
    let action_lines =
        approval_action_lines(&choices, selected, inner.width as usize, action_columns);
    frame.render_widget(Paragraph::new(Text::from(action_lines)), actions_area);
}

impl App {
    pub(crate) fn on_approval(&mut self, prompt: ApprovalPrompt) {
        self.cancel_history_search();
        self.quit_armed = false;
        if self.pending_approvals.is_empty() {
            self.arm_typing_guard();
        }
        self.pending_approvals.push_back(PendingApproval {
            prompt,
            selected: ApprovalChoice::AllowOnce,
            scroll: 0,
        });
        self.transcript_scroll.reset();
        if self.started_at.is_none() {
            self.started_at = Some(Instant::now());
        }
        self.state = "approval";
        self.dirty = true;
    }

    pub(crate) fn move_approval(&mut self, delta: isize) {
        let Some(pending) = self.pending_approvals.front_mut() else {
            return;
        };
        let choices = approval_choices(&pending.prompt.request);
        if choices.is_empty() {
            return;
        }
        let position = choices
            .iter()
            .position(|choice| *choice == pending.selected)
            .unwrap_or(0);
        let next = (position as isize + delta).rem_euclid(choices.len() as isize) as usize;
        pending.selected = choices[next];
        self.dirty = true;
    }

    pub(crate) fn scroll_approval(&mut self, delta: isize) {
        if let Some(pending) = self.pending_approvals.front_mut() {
            pending.scroll = pending.scroll.saturating_add_signed(delta);
            self.dirty = true;
        }
    }

    pub(crate) fn apply_approval_choice(&mut self, choice: ApprovalChoice) {
        let Some(request) = self
            .pending_approvals
            .front()
            .map(|pending| pending.prompt.request.clone())
        else {
            return;
        };
        match choice {
            ApprovalChoice::AllowOnce => self.resolve_approval(ApprovalDecision::Allow),
            ApprovalChoice::AllowSession => {
                if let Some(key) = grantable_key(&request) {
                    self.grants.insert(&key);
                    self.show_toast(format!("allowed for session: {}", truncate_text(&key, 60)));
                    self.resolve_approval(ApprovalDecision::Allow);
                }
            }
            ApprovalChoice::AlwaysAllow => {
                if grantable_key(&request).is_some() {
                    match self.rules.add_persistent_allow(&request) {
                        Ok(rule) => {
                            self.show_toast(format!("always allowed: {}", truncate_text(&rule, 60)))
                        }
                        Err(error) => self.show_toast(format!("not saved: {error}")),
                    }
                    self.resolve_approval(ApprovalDecision::Allow);
                }
            }
            ApprovalChoice::Deny => self.resolve_approval(ApprovalDecision::Deny),
        }
    }

    pub(crate) fn resolve_approval(&mut self, decision: ApprovalDecision) {
        if let Some(pending) = self.pending_approvals.pop_front() {
            let _ = pending.prompt.reply.send(decision);
            self.state = if decision == ApprovalDecision::Allow {
                "running"
            } else {
                "denied"
            };
            self.dirty = true;
        }
    }

    /// Denies and removes queued approvals that do not match `keep`.
    pub(crate) fn drop_approvals(&mut self, keep: impl Fn(&PendingApproval) -> bool) {
        let mut denied = Vec::new();
        let mut kept = VecDeque::new();
        while let Some(pending) = self.pending_approvals.pop_front() {
            if keep(&pending) {
                kept.push_back(pending);
            } else {
                denied.push(pending);
            }
        }
        self.pending_approvals = kept;
        for pending in denied {
            let _ = pending.prompt.reply.send(ApprovalDecision::Deny);
        }
        self.dirty = true;
    }

    pub(crate) fn deny_pending(&mut self) {
        self.drop_approvals(|_| false);
    }
}
