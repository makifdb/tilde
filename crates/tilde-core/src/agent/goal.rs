//! Goal lifecycle: commands, per-turn accounting and context injection.

use super::*;

#[derive(Debug, Default)]
pub(super) struct GoalTurnState {
    pub(super) automatic: bool,
    goal_id: Option<String>,
    tool_activity: Vec<String>,
    successful_tool: bool,
    failed_execution_tool: bool,
}

#[derive(Debug, Default)]
pub(super) struct GoalRuntime {
    last_snapshot: Option<Goal>,
    accounting_tokens: u64,
    active_since: Option<Instant>,
    automatic_empty_turns: u32,
    failed_execution_turns: u32,
    last_activity_digest: Option<String>,
    budget_limit_injected_for: Option<String>,
    pub(super) context_pending: bool,
    pub(super) turn: Option<GoalTurnState>,
}

impl Agent {
    pub fn goal_snapshot(&self) -> Option<Goal> {
        self.tool_context.with_state(|state| state.goal.clone())
    }

    /// True when the host may automatically start another goal turn after a
    /// completed run.
    pub fn goal_should_continue(&self) -> bool {
        !self.approver.is_plan_mode()
            && self
                .goal_snapshot()
                .is_some_and(|goal| goal.is_active() && !goal.budget_exhausted())
    }

    pub fn goal_context_prompt(&self) -> Option<String> {
        self.goal_snapshot().map(|goal| goal.render_context())
    }

    pub fn goal_continuation_prompt(&self) -> Option<String> {
        let goal = self.goal_snapshot()?;
        let todo_detail = self.goal_todo_detail();
        Some(goal.render_continuation(todo_detail.as_deref()))
    }

    fn goal_todo_detail(&self) -> Option<String> {
        let items = incomplete_todos(&self.tool_context);
        if items.is_empty() {
            return None;
        }
        let mut ordered: Vec<&TodoItem> = items.iter().collect();
        ordered.sort_by_key(|item| item.status != TodoStatus::InProgress);
        let mut text = String::new();
        for item in ordered.iter().take(TODO_CONTINUATION_NAMED_LIMIT) {
            let status = match item.status {
                TodoStatus::Pending => "pending",
                TodoStatus::InProgress => "in_progress",
                TodoStatus::Done => "done",
                TodoStatus::Cancelled => "cancelled",
            };
            text.push_str(&format!("- [{status}] {}. {}\n", item.id, item.text));
        }
        if ordered.len() > TODO_CONTINUATION_NAMED_LIMIT {
            text.push_str(&format!(
                "- ... +{} more\n",
                ordered.len() - TODO_CONTINUATION_NAMED_LIMIT
            ));
        }
        Some(text)
    }

    /// Applies a user-level goal command and persists/emits the resulting
    /// snapshot. Setting a goal replaces any unfinished goal with a fresh one.
    pub fn apply_goal_command(&mut self, command: GoalCommand) -> Result<Option<Goal>, String> {
        match command {
            GoalCommand::Set {
                objective,
                token_budget,
            } => self.goal_set(&objective, token_budget).map(Some),
            GoalCommand::Pause => self.goal_pause("paused by user").map(Some),
            GoalCommand::Resume => self.goal_resume().map(Some),
            GoalCommand::Drop => self.goal_drop(),
            GoalCommand::SetBudget(budget) => self.goal_set_budget(budget).map(Some),
        }
    }

    pub fn goal_set(&mut self, objective: &str, token_budget: Option<u64>) -> Result<Goal, String> {
        if self.approver.is_plan_mode() {
            return Err(
                "goal mode is unavailable in plan mode; leave plan mode before setting a goal"
                    .to_string(),
            );
        }
        validate_goal_budget(token_budget, self.config.max_goal_token_budget)?;
        let goal = Goal::new(objective, token_budget)?;
        if self
            .goal_snapshot()
            .is_some_and(|current| current.is_active())
        {
            self.account_goal_progress();
        }
        self.tool_context
            .with_state(|state| state.goal = Some(goal.clone()));
        self.goal_runtime.automatic_empty_turns = 0;
        self.goal_runtime.failed_execution_turns = 0;
        self.goal_runtime.last_activity_digest = None;
        self.goal_runtime.budget_limit_injected_for = None;
        self.goal_runtime.context_pending = true;
        self.sync_goal_snapshot();
        Ok(goal)
    }

    pub fn goal_pause(&mut self, reason: &str) -> Result<Goal, String> {
        let Some(current) = self.goal_snapshot() else {
            return Err("no goal to pause".to_string());
        };
        if current.status == GoalStatus::Complete {
            return Err("goal is already complete".to_string());
        }
        if current.status == GoalStatus::Active {
            self.account_goal_progress();
        }
        let mut changed = false;
        self.tool_context.with_state(|state| {
            if let Some(goal) = state.goal.as_mut() {
                if goal.status != GoalStatus::Paused {
                    goal.set_status(GoalStatus::Paused, Some(reason.to_string()));
                    changed = true;
                }
            }
        });
        if changed {
            self.goal_runtime.active_since = None;
            self.sync_goal_snapshot();
        }
        self.goal_snapshot()
            .ok_or_else(|| "no goal to pause".to_string())
    }

    pub fn goal_resume(&mut self) -> Result<Goal, String> {
        let Some(current) = self.goal_snapshot() else {
            return Err("no goal to resume".to_string());
        };
        match current.status {
            GoalStatus::Active => return Ok(current),
            GoalStatus::Complete => {
                return Err(
                    "goal is already complete; set a new goal with /goal <objective>".into(),
                )
            }
            GoalStatus::Paused | GoalStatus::Blocked | GoalStatus::BudgetLimited => {}
        }
        if self.approver.is_plan_mode() {
            return Err("goal mode is unavailable in plan mode".to_string());
        }
        if current.budget_exhausted() {
            return Err(
                "goal token budget is exhausted; raise it with /goal budget <N> or /goal budget off"
                    .to_string(),
            );
        }
        let mut changed = false;
        self.tool_context.with_state(|state| {
            if let Some(goal) = state.goal.as_mut() {
                goal.set_status(GoalStatus::Active, None);
                changed = true;
            }
        });
        if changed {
            self.goal_runtime.automatic_empty_turns = 0;
            self.goal_runtime.failed_execution_turns = 0;
            self.goal_runtime.last_activity_digest = None;
            self.goal_runtime.budget_limit_injected_for = None;
            self.goal_runtime.context_pending = true;
            self.sync_goal_snapshot();
        }
        self.goal_snapshot()
            .ok_or_else(|| "no goal to resume".to_string())
    }

    pub fn goal_drop(&mut self) -> Result<Option<Goal>, String> {
        let Some(current) = self.goal_snapshot() else {
            return Ok(None);
        };
        if current.status == GoalStatus::Active {
            self.account_goal_progress();
        }
        self.tool_context.with_state(|state| state.goal = None);
        self.goal_runtime.active_since = None;
        self.goal_runtime.context_pending = false;
        self.sync_goal_snapshot();
        Ok(None)
    }

    pub fn goal_set_budget(&mut self, budget: Option<u64>) -> Result<Goal, String> {
        let Some(current) = self.goal_snapshot() else {
            return Err("no goal to update budget for".to_string());
        };
        if current.status == GoalStatus::Complete {
            return Err("goal is already complete".to_string());
        }
        validate_goal_budget(budget, self.config.max_goal_token_budget)?;
        if current.status == GoalStatus::Active {
            self.account_goal_progress();
        }
        let mut changed = false;
        let mut became_budget_limited = false;
        self.tool_context.with_state(|state| {
            if let Some(goal) = state.goal.as_mut() {
                if goal.token_budget != budget && goal.set_token_budget(budget).is_ok() {
                    changed = true;
                }
                if goal.status == GoalStatus::Active && goal.budget_exhausted() {
                    goal.set_status(
                        GoalStatus::BudgetLimited,
                        Some("token budget exhausted".to_string()),
                    );
                    became_budget_limited = true;
                    changed = true;
                } else if goal.status == GoalStatus::BudgetLimited && !goal.budget_exhausted() {
                    goal.set_status(GoalStatus::Active, None);
                    changed = true;
                }
            }
        });
        if became_budget_limited {
            self.goal_runtime.active_since = None;
            self.goal_runtime.budget_limit_injected_for = None;
        }
        if changed {
            self.sync_goal_snapshot();
        }
        self.goal_snapshot()
            .ok_or_else(|| "no goal to update budget for".to_string())
    }

    /// Syncs the cached snapshot after a tool batch mutated the goal state.
    pub(super) fn sync_goal_after_tools(&mut self) {
        self.sync_goal_snapshot();
        self.account_goal_progress();
    }

    fn sync_goal_snapshot(&mut self) {
        let snapshot = self.goal_snapshot();
        let previous = self.goal_runtime.last_snapshot.clone();
        if snapshot == previous {
            return;
        }
        let previous_id = previous.as_ref().map(|goal| goal.id.clone());
        let snapshot_id = snapshot.as_ref().map(|goal| goal.id.clone());
        if previous_id != snapshot_id {
            self.goal_runtime.automatic_empty_turns = 0;
            self.goal_runtime.failed_execution_turns = 0;
            self.goal_runtime.last_activity_digest = None;
            self.goal_runtime.budget_limit_injected_for = None;
            self.goal_runtime.turn = None;
            match snapshot.as_ref() {
                Some(goal) => {
                    self.goal_runtime.accounting_tokens = self.total_usage.goal_tokens();
                    self.goal_runtime.active_since = goal.is_active().then(Instant::now);
                    if goal.is_active() {
                        self.goal_runtime.context_pending = true;
                    }
                }
                None => {
                    self.goal_runtime.active_since = None;
                    self.goal_runtime.context_pending = false;
                }
            }
        } else if let (Some(previous), Some(snapshot)) = (previous.as_ref(), snapshot.as_ref()) {
            if previous.status == snapshot.status {
                // Same goal, accounting/objective-only update.
            } else if snapshot.is_active() {
                self.goal_runtime.accounting_tokens = self.total_usage.goal_tokens();
                self.goal_runtime.active_since = Some(Instant::now());
                self.goal_runtime.automatic_empty_turns = 0;
                self.goal_runtime.failed_execution_turns = 0;
                self.goal_runtime.last_activity_digest = None;
                self.goal_runtime.budget_limit_injected_for = None;
                self.goal_runtime.context_pending = true;
            } else if previous.is_active() {
                self.goal_runtime.active_since = None;
                self.goal_runtime.context_pending = false;
            }
        }
        if let Some(session) = self.session.as_mut() {
            if let Err(error) = session.record_goal(snapshot.as_ref()) {
                let message = format!(
                    "session goal append failed ({}): {error}",
                    session.path().display()
                );
                self.emit(AgentEvent::Notice { message });
            }
        }
        if snapshot.is_some() {
            self.activate_tool("goal");
        }
        self.emit(AgentEvent::GoalUpdated {
            goal: snapshot.clone(),
        });
        self.goal_runtime.last_snapshot = snapshot;
    }

    /// Accounts token usage and wall time for an active goal. Returns true when
    /// the token budget was just exhausted by this accounting step.
    pub(super) fn account_goal_progress(&mut self) -> bool {
        let Some(goal) = self.goal_snapshot() else {
            return false;
        };
        if !matches!(goal.status, GoalStatus::Active | GoalStatus::BudgetLimited) {
            return false;
        }
        let accounting_active = goal.status == GoalStatus::Active;
        let total = self.total_usage.goal_tokens();
        let mut baseline = self.goal_runtime.accounting_tokens;
        let mut active_since = self.goal_runtime.active_since;
        let now = Instant::now();
        let mut updated = false;
        let mut just_exhausted = false;
        self.tool_context.with_state(|state| {
            let Some(current) = state.goal.as_mut() else {
                return;
            };
            if current.id != goal.id || current.status != goal.status {
                return;
            }
            if total > baseline {
                current.tokens_used = current.tokens_used.saturating_add(total - baseline);
                baseline = total;
                updated = true;
            }
            if accounting_active {
                if let Some(since) = active_since {
                    let seconds = now.saturating_duration_since(since).as_secs();
                    if seconds > 0 {
                        current.time_used_seconds =
                            current.time_used_seconds.saturating_add(seconds);
                        active_since = Some(since + std::time::Duration::from_secs(seconds));
                        updated = true;
                    }
                }
                if current.budget_exhausted() {
                    current.set_status(
                        GoalStatus::BudgetLimited,
                        Some("token budget exhausted".to_string()),
                    );
                    just_exhausted = true;
                    updated = true;
                } else if updated {
                    current.touch();
                }
            } else if updated {
                // Budget-limited wrap-up turns still count tokens so reported
                // usage reflects the real work performed.
                current.touch();
            }
        });
        self.goal_runtime.accounting_tokens = baseline;
        if just_exhausted {
            self.goal_runtime.active_since = None;
        } else {
            self.goal_runtime.active_since = active_since;
        }
        if updated {
            self.sync_goal_snapshot();
        }
        just_exhausted
    }

    pub(super) fn begin_goal_turn(&mut self, prompt_kind: Option<MessageKind>) {
        let automatic = prompt_kind == Some(MessageKind::GoalContinuation);
        if matches!(
            prompt_kind,
            Some(MessageKind::GoalContext | MessageKind::GoalContinuation)
        ) {
            self.goal_runtime.context_pending = false;
        }
        let goal = self.goal_snapshot();
        let active_id = goal.filter(Goal::is_active).map(|goal| goal.id);
        self.goal_runtime.turn = active_id.map(|id| GoalTurnState {
            automatic,
            goal_id: Some(id),
            ..GoalTurnState::default()
        });
        if self.goal_runtime.turn.is_some() && self.goal_runtime.active_since.is_none() {
            self.goal_runtime.active_since = Some(Instant::now());
            self.goal_runtime.accounting_tokens = self.total_usage.goal_tokens();
        }
    }

    pub(super) fn inject_goal_context_if_pending(&mut self) {
        if !self.goal_runtime.context_pending {
            return;
        }
        self.goal_runtime.context_pending = false;
        let Some(goal) = self.goal_snapshot() else {
            return;
        };
        if !goal.is_active() {
            return;
        }
        self.append(Message::synthetic_user(
            MessageKind::GoalContext,
            goal.render_context(),
        ));
    }

    pub(super) fn inject_goal_budget_limit_if_needed(&mut self) -> bool {
        let Some(goal) = self.goal_snapshot() else {
            return false;
        };
        if goal.status != GoalStatus::BudgetLimited {
            return false;
        }
        if self.goal_runtime.budget_limit_injected_for.as_deref() == Some(goal.id.as_str()) {
            return false;
        }
        self.goal_runtime.budget_limit_injected_for = Some(goal.id.clone());
        self.append(Message::synthetic_user(
            MessageKind::GoalBudgetLimit,
            goal.render_budget_limit(),
        ));
        true
    }

    pub(super) fn goal_allows_todo_continuation(&self) -> bool {
        self.goal_snapshot().is_none_or(|goal| {
            !matches!(
                goal.status,
                GoalStatus::BudgetLimited | GoalStatus::Complete
            )
        })
    }

    pub(super) fn note_goal_tool_outcome(
        &mut self,
        call: &ToolCall,
        is_error: bool,
        summary: &str,
        content: &str,
    ) {
        let Some(turn) = self.goal_runtime.turn.as_mut() else {
            return;
        };
        let name = call.name.as_ref();
        let output_hash = blake3::hash(content.as_bytes()).to_hex();
        let digest = format!(
            "{}:{}:{}:{}:{}",
            name,
            call.arguments,
            is_error,
            summary,
            &output_hash.as_str()[..16]
        );
        turn.tool_activity.push(digest);
        if name == "goal" {
            return;
        }
        if is_error {
            if name == "bash" {
                turn.failed_execution_tool = true;
            }
        } else {
            turn.successful_tool = true;
        }
    }

    pub(super) fn finish_goal_run(&mut self, reason: RunEnd) {
        if self
            .goal_snapshot()
            .is_some_and(|goal| goal.status == GoalStatus::Active)
        {
            self.account_goal_progress();
        }
        let turn = self.goal_runtime.turn.take();
        let Some(current) = self.goal_snapshot() else {
            return;
        };
        if current.status != GoalStatus::Active {
            return;
        }
        let mut transition: Option<(GoalStatus, String)> = None;
        match reason {
            RunEnd::Completed => {
                let Some(turn) =
                    turn.filter(|turn| turn.goal_id.as_deref() == Some(current.id.as_str()))
                else {
                    return;
                };
                let mut empty_turns = self.goal_runtime.automatic_empty_turns;
                let mut last_digest = self.goal_runtime.last_activity_digest.clone();
                if turn.automatic {
                    let digest = if turn.tool_activity.is_empty() {
                        "empty".to_string()
                    } else {
                        turn.tool_activity.join("\n")
                    };
                    if digest == "empty" || last_digest.as_deref() == Some(digest.as_str()) {
                        empty_turns = empty_turns.saturating_add(1);
                    } else {
                        empty_turns = 0;
                        last_digest = Some(digest);
                    }
                    if empty_turns >= GOAL_NO_PROGRESS_TURNS {
                        transition = Some((
                            GoalStatus::Blocked,
                            format!(
                                "no progress across {GOAL_NO_PROGRESS_TURNS} automatic goal turns"
                            ),
                        ));
                    }
                } else {
                    empty_turns = 0;
                    last_digest = None;
                }
                let mut failed = self.goal_runtime.failed_execution_turns;
                if turn.successful_tool {
                    failed = 0;
                } else if turn.failed_execution_tool {
                    failed = failed.saturating_add(1);
                    if failed >= GOAL_EXECUTION_FAILURE_TURNS && transition.is_none() {
                        transition = Some((
                            GoalStatus::Blocked,
                            format!(
                                "repeated bash execution failures across {GOAL_EXECUTION_FAILURE_TURNS} goal turns"
                            ),
                        ));
                    }
                }
                self.goal_runtime.automatic_empty_turns = empty_turns;
                self.goal_runtime.last_activity_digest = last_digest;
                self.goal_runtime.failed_execution_turns = failed;
            }
            RunEnd::Aborted => {
                transition = Some((GoalStatus::Paused, "interrupted".to_string()));
            }
            RunEnd::Error => {
                transition = Some((GoalStatus::Blocked, "run error".to_string()));
            }
            RunEnd::Budget => {
                transition = Some((GoalStatus::Paused, "run budget exceeded".to_string()));
            }
            RunEnd::MaxTurns => {
                transition = Some((GoalStatus::Paused, "turn limit reached".to_string()));
            }
        }
        if let Some((status, stop_reason)) = transition {
            self.tool_context.with_state(|state| {
                if let Some(goal) = state.goal.as_mut() {
                    if goal.id == current.id && goal.status == GoalStatus::Active {
                        goal.set_status(status, Some(stop_reason));
                    }
                }
            });
            self.goal_runtime.active_since = None;
            self.sync_goal_snapshot();
        }
    }

    /// Restores a persisted goal into the live tool state. Cold resume and
    /// forks pause an active goal so two branches never auto-continue at once.
    pub(super) fn restore_goal_state(&mut self, loaded: Option<Goal>) {
        let original = loaded.clone();
        let mut goal = loaded;
        if let Some(current) = goal.as_mut() {
            if current.status == GoalStatus::Active {
                current.set_status(GoalStatus::Paused, Some("session resumed".to_string()));
            }
        }
        self.tool_context
            .with_state(|state| state.goal = goal.clone());
        self.goal_runtime = GoalRuntime::default();
        self.goal_runtime.last_snapshot = goal.clone();
        if let Some(current) = goal.as_ref() {
            self.goal_runtime.accounting_tokens = self.total_usage.goal_tokens();
            self.activate_tool("goal");
            if goal != original {
                let snapshot = Some(current.clone());
                if let Some(session) = self.session.as_mut() {
                    if let Err(error) = session.record_goal(snapshot.as_ref()) {
                        let message = format!(
                            "session goal append failed ({}): {error}",
                            session.path().display()
                        );
                        self.emit(AgentEvent::Notice { message });
                    }
                }
            }
        }
    }
}
