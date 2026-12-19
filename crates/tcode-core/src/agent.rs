use crate::approval::{ApprovalOutcome, ApprovalRequest, Approver};
use crate::config::AgentConfig;
use crate::context::ProjectContext;
use crate::event::{AgentEvent, RunEnd, UserPromptKind};
use crate::extensions::skills_index;
use crate::goal::{
    validate_goal_budget, Goal, GoalCommand, GoalStatus, GOAL_EXECUTION_FAILURE_TURNS,
    GOAL_NO_PROGRESS_TURNS,
};
use crate::hooks::{run_hooks, HookEvent, HookOutcome};
use crate::logging;
use crate::message::{
    conversation_usage, AttachmentBlock, ContentBlock, Message, MessageKind, Modality, Role,
    StopReason, ToolCall, ToolResult, Usage, UserPrompt, COMPACTED_SUMMARY_PREFIX,
};
use crate::output::fit_tool_body;
use crate::provider::{CompletionRequest, Provider, ProviderError, ProviderEvent};
use crate::review::ReviewContext;
use crate::session::{HistoryPage, Session};
use crate::tool::{
    coerce_tool_arguments, is_protected_resolved_write, is_protected_write, parse_arguments,
    RiskLevel, TodoItem, TodoStatus, ToolCallAccumulator, ToolContext, ToolError, ToolRegistry,
    ToolReview, ToolUi,
};
use futures_util::StreamExt;
use serde_json::Value;
use std::collections::{BTreeSet, HashSet, VecDeque};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;
use tokio::sync::mpsc::UnboundedSender;
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;

/// Extra attempts for a failed model call when nothing was streamed yet.
const MAX_STREAM_RETRIES: u32 = 2;
/// A compaction is skipped when fewer messages than this arrived since the last one.
const MIN_MESSAGES_BETWEEN_COMPACTIONS: usize = 4;
/// Auto compaction summary budget bounds and scaling divisor. A summary uses
/// roughly one output token per six discarded tokens, clamped to [4k, 8k].
const SUMMARY_MIN_TOKENS: usize = 4_096;
const SUMMARY_MAX_TOKENS: usize = 8_192;
const SUMMARY_DISCARDED_PER_TOKEN: usize = 6;
/// Extra output headroom for thinking modes so reasoning tokens do not
/// truncate the summary before the configured budget is used.
const SUMMARY_REASONING_HEADROOM: usize = 4_096;
/// Maximum synthetic todo continuations per user run before yielding.
const MAX_TODO_CONTINUATIONS: u32 = 5;
/// Longest list of named todos a continuation reminder spells out.
const TODO_CONTINUATION_NAMED_LIMIT: usize = 6;

fn incomplete_todos(tool_context: &ToolContext) -> Vec<TodoItem> {
    tool_context.with_state(|state| {
        state
            .todos
            .iter()
            .filter(|item| !matches!(item.status, TodoStatus::Done | TodoStatus::Cancelled))
            .cloned()
            .collect()
    })
}

fn todo_fingerprint(items: &[TodoItem]) -> String {
    items
        .iter()
        .map(|item| format!("{}:{}:{:?}", item.id, item.text, item.status))
        .collect::<Vec<_>>()
        .join("|")
}

fn todo_continuation_prompt(items: &[TodoItem]) -> Arc<str> {
    let mut ordered: Vec<&TodoItem> = items.iter().collect();
    ordered.sort_by_key(|item| item.status != TodoStatus::InProgress);
    let count = ordered.len();
    let mut text = format!(
        "<system-reminder>\nAutomated continuation from tcode, not a message from the user.\nYou have {count} incomplete todo{}. Keep working on them.\nActionable todos:\n",
        if count == 1 { "" } else { "s" }
    );
    for item in ordered.iter().take(TODO_CONTINUATION_NAMED_LIMIT) {
        let status = match item.status {
            TodoStatus::Pending => "pending",
            TodoStatus::InProgress => "in_progress",
            TodoStatus::Done => "done",
            TodoStatus::Cancelled => "cancelled",
        };
        text.push_str(&format!("- [{status}] {}. {}\n", item.id, item.text));
    }
    if count > TODO_CONTINUATION_NAMED_LIMIT {
        text.push_str(&format!(
            "- … +{} more\n",
            count - TODO_CONTINUATION_NAMED_LIMIT
        ));
    }
    text.push_str("</system-reminder>");
    Arc::from(text)
}

pub struct Agent {
    provider: Arc<dyn Provider>,
    config: AgentConfig,
    tools: Arc<ToolRegistry>,
    tool_specs: Vec<crate::tool::ToolSpec>,
    active_tools: HashSet<String>,
    approver: Arc<dyn Approver>,
    tool_context: Arc<ToolContext>,
    messages: Vec<Message>,
    /// Live copy of committed messages for `/btw` forks. The host can read it
    /// while `run_user` holds `&mut Agent` during an active turn.
    fork_view: Arc<Mutex<Vec<Message>>>,
    events: UnboundedSender<AgentEvent>,
    session: Option<Session>,
    steering: Arc<Mutex<VecDeque<UserPrompt>>>,
    /// Live `interrupt_on_steer` switch shared with the host so toggling the
    /// setting affects an already-running turn.
    interrupt_on_steer: Arc<AtomicBool>,
    budget_warned: bool,
    last_undo_restored: usize,
    last_undo_errors: Vec<String>,
    review_usage: Usage,
    subagent_usage: Usage,
    /// Cumulative usage for the whole lifetime, surviving compaction and
    /// resume. Includes assistant turns, tool results, reviewer calls,
    /// compaction summaries and child agents.
    total_usage: Usage,
    review_context: Option<(usize, Arc<ReviewContext>)>,
    /// Message count right after the last compaction (thrash guard).
    last_compaction_at: Option<usize>,
    /// Learned ratio between provider-reported prompt tokens and the local
    /// trailing estimate; never below 1.0 so undercounts self-correct.
    estimate_calibration: f32,
    /// Number of compactions that rewrote the transcript in memory.
    compaction_count: u64,
    /// False for child agents so their writes join the coordinator's current
    /// undo turn instead of creating nested turns in the shared snapshot.
    own_undo_turn: bool,
    /// SessionStart hooks run once for the lifetime of this agent.
    hooks_started: bool,
    /// Leading prompt sections captured before the first request. The system
    /// prompt stays pinned to these sections for the whole session so the
    /// provider's prefix cache keeps hitting.
    prompt_baseline: Option<crate::prompt::PromptSections>,
    /// Sections last communicated to the model. Later changes are appended as
    /// `MessageKind::PromptUpdate` messages after the existing history.
    prompt_sent: Option<crate::prompt::PromptSections>,
    goal_runtime: GoalRuntime,
    todo_snapshot: Vec<TodoItem>,
}

struct StreamedTurn {
    text: String,
    reasoning: String,
    usage: Usage,
    stop: StopReason,
    tool_calls: Vec<ToolCall>,
    /// True when the stream was cut short because a steer arrived and
    /// `interrupt_on_steer` is enabled.
    steer_interrupt: bool,
}

struct PreparedCall {
    index: usize,
    call: ToolCall,
    tool: Arc<dyn crate::tool::Tool>,
    args: Value,
}

struct CallOutcome {
    call: ToolCall,
    content: String,
    trailer: String,
    summary: String,
    is_error: bool,
    full: Option<String>,
    duration_ms: u64,
    usage: Option<Usage>,
    activate: Vec<String>,
    ui: Option<ToolUi>,
    attachments: Vec<AttachmentBlock>,
}

#[derive(Debug, Default)]
struct GoalTurnState {
    automatic: bool,
    goal_id: Option<String>,
    tool_activity: Vec<String>,
    successful_tool: bool,
    failed_execution_tool: bool,
}

#[derive(Debug, Default)]
struct GoalRuntime {
    last_snapshot: Option<Goal>,
    accounting_tokens: u64,
    active_since: Option<Instant>,
    automatic_empty_turns: u32,
    failed_execution_turns: u32,
    last_activity_digest: Option<String>,
    budget_limit_injected_for: Option<String>,
    context_pending: bool,
    turn: Option<GoalTurnState>,
}

impl Agent {
    pub fn new(
        provider: Arc<dyn Provider>,
        config: AgentConfig,
        tools: Arc<ToolRegistry>,
        approver: Arc<dyn Approver>,
        tool_context: ToolContext,
        events: UnboundedSender<AgentEvent>,
    ) -> Self {
        let lazy: HashSet<String> = tools.lazy_tool_names().into_iter().collect();
        let specs = tools.specs();
        let active_tools: HashSet<String> = specs
            .iter()
            .filter(|spec| !lazy.contains(&spec.name))
            .map(|spec| spec.name.clone())
            .collect();
        let tool_specs = specs
            .into_iter()
            .filter(|spec| active_tools.contains(&spec.name))
            .collect();
        let interrupt_on_steer = Arc::new(AtomicBool::new(config.interrupt_on_steer));
        Self {
            provider,
            config,
            tools,
            tool_specs,
            active_tools,
            approver,
            tool_context: Arc::new(tool_context),
            messages: Vec::new(),
            fork_view: Arc::new(Mutex::new(Vec::new())),
            events,
            session: None,
            steering: Arc::new(Mutex::new(VecDeque::new())),
            interrupt_on_steer,
            budget_warned: false,
            last_undo_restored: 0,
            last_undo_errors: Vec::new(),
            review_usage: Usage::default(),
            subagent_usage: Usage::default(),
            total_usage: Usage::default(),
            review_context: None,
            last_compaction_at: None,
            estimate_calibration: 1.0,
            compaction_count: 0,
            own_undo_turn: true,
            hooks_started: false,
            prompt_baseline: None,
            prompt_sent: None,
            goal_runtime: GoalRuntime::default(),
            todo_snapshot: Vec::new(),
        }
    }

    /// Child agents share the coordinator's undo snapshots; they must record
    /// writes into the coordinator's active turn rather than starting one.
    pub fn with_own_undo_turn(mut self, own: bool) -> Self {
        self.own_undo_turn = own;
        self
    }

    /// Attaches a shared steering queue so another task (for example the TUI
    /// `/tasks send`) can inject user messages between child turns.
    pub fn with_steering(mut self, steering: Arc<Mutex<VecDeque<UserPrompt>>>) -> Self {
        self.steering = steering;
        self
    }

    pub fn steering_queue(&self) -> Arc<Mutex<VecDeque<UserPrompt>>> {
        Arc::clone(&self.steering)
    }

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
    fn sync_goal_after_tools(&mut self) {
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
    fn account_goal_progress(&mut self) -> bool {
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

    fn begin_goal_turn(&mut self, prompt_kind: Option<MessageKind>) {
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

    fn inject_goal_context_if_pending(&mut self) {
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

    fn inject_goal_budget_limit_if_needed(&mut self) -> bool {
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

    fn goal_allows_todo_continuation(&self) -> bool {
        self.goal_snapshot().is_none_or(|goal| {
            !matches!(
                goal.status,
                GoalStatus::BudgetLimited | GoalStatus::Complete
            )
        })
    }

    fn note_goal_tool_outcome(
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

    fn finish_goal_run(&mut self, reason: RunEnd) {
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

    pub fn with_messages(mut self, messages: Vec<Message>) -> Self {
        self.messages = messages;
        if self.session.is_none() {
            self.total_usage = conversation_usage(&self.messages).0;
        }
        self.publish_messages();
        self
    }

    pub fn with_session(mut self, session: Session) -> Self {
        let loaded_goal = session.goal().cloned();
        let loaded_todos = session.todos().to_vec();
        self.subagent_usage = session.subagent_usage();
        self.total_usage = restored_usage(Some(&session), &self.messages);
        self.last_compaction_at = session.compaction_boundary();
        self.rebase_session_context(Some(&session));
        self.restore_session_tools(&session);
        self.prompt_baseline = session.prompt_baseline().cloned();
        self.prompt_sent = session.prompt_sent().cloned();
        self.session = Some(session);
        self.restore_goal_state(loaded_goal);
        self.restore_todo_state(loaded_todos);
        self
    }

    fn restore_todo_state(&mut self, loaded: Vec<TodoItem>) {
        let next_id = loaded
            .iter()
            .map(|item| item.id)
            .max()
            .unwrap_or(0)
            .saturating_add(1);
        let changed = !loaded.is_empty() || !self.todo_snapshot.is_empty();
        self.tool_context.with_state(|state| {
            state.todos = loaded.clone();
            state.next_todo_id = next_id;
        });
        self.todo_snapshot = loaded.clone();
        if changed {
            self.emit(AgentEvent::TodoUpdated { todos: loaded });
        }
    }

    fn sync_todos(&mut self) {
        let todos = self.tool_context.with_state(|state| state.todos.clone());
        if todos == self.todo_snapshot {
            return;
        }
        if let Some(session) = self.session.as_mut() {
            if let Err(error) = session.record_todos(&todos) {
                let message = format!(
                    "session todo append failed ({}): {error}",
                    session.path().display()
                );
                self.emit(AgentEvent::Notice { message });
            }
        }
        self.todo_snapshot = todos.clone();
        self.emit(AgentEvent::TodoUpdated { todos });
    }

    /// Replaces the session todo list with pending items, used when an approved
    /// plan becomes the execution checklist.
    pub fn seed_todos(&mut self, steps: Vec<String>) {
        let mut items = Vec::new();
        for text in steps {
            let text = text.trim();
            if text.is_empty() {
                continue;
            }
            let text: String = text.chars().take(400).collect();
            items.push(TodoItem {
                id: items.len() as u32 + 1,
                text,
                status: TodoStatus::Pending,
                evidence: None,
                waiting_on: None,
            });
            if items.len() >= 50 {
                break;
            }
        }
        if items.is_empty() {
            return;
        }
        let next_id = items.len() as u32 + 1;
        self.tool_context.with_state(|state| {
            state.todos = items;
            state.next_todo_id = next_id;
        });
        self.sync_todos();
    }

    /// Restores a persisted goal into the live tool state. Cold resume and
    /// forks pause an active goal so two branches never auto-continue at once.
    fn restore_goal_state(&mut self, loaded: Option<Goal>) {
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

    pub fn prompt_baseline(&self) -> Option<&crate::prompt::PromptSections> {
        self.prompt_baseline.as_ref()
    }

    pub fn prompt_sent(&self) -> Option<&crate::prompt::PromptSections> {
        self.prompt_sent.as_ref()
    }

    /// Persists the agent's prompt baseline and delivered sections into a new
    /// or rotated session log so it keeps the same cache-stable prefix.
    pub fn copy_prompt_state_to(&self, session: &mut Session) -> std::io::Result<()> {
        session.record_prompt_baseline(self.prompt_baseline.clone())?;
        session.record_prompt_sent(self.prompt_sent.clone())?;
        Ok(())
    }

    fn persist_prompt_state(&mut self) {
        let baseline = self.prompt_baseline.clone();
        let sent = self.prompt_sent.clone();
        let error = self.session.as_mut().and_then(|session| {
            session
                .record_prompt_baseline(baseline)
                .and_then(|()| session.record_prompt_sent(sent))
                .err()
                .map(|error| {
                    format!(
                        "session prompt state append failed ({}): {error}",
                        session.path().display()
                    )
                })
        });
        if let Some(message) = error {
            self.emit(AgentEvent::Notice { message });
        }
    }

    /// Re-activates tools that were discovered in a previous run (for example
    /// lazy MCP tools exposed through `tool_search`) so resumed sessions send
    /// the same tool catalog and do not reject calls from stored history.
    fn restore_session_tools(&mut self, session: &Session) {
        let mut names: Vec<String> = session
            .recorded_tools()
            .iter()
            .filter(|name| !self.active_tools.contains(*name))
            .cloned()
            .collect();
        names.sort();
        for name in names {
            let Some(spec) = self.tools.spec(&name) else {
                continue;
            };
            self.active_tools.insert(name);
            self.tool_specs.push(spec);
        }
    }

    pub fn messages(&self) -> &[Message] {
        &self.messages
    }

    /// Appends a harness-authored contextual user message without starting a
    /// model request. Persisted with the active session and visible to the
    /// next prompt.
    pub fn inject_context(&mut self, kind: MessageKind, text: impl Into<Arc<str>>) {
        self.append(Message::synthetic_user(kind, text));
    }

    /// Appends an already-built contextual message without starting a turn.
    pub fn inject_context_message(&mut self, message: Message) {
        self.append(message);
    }

    pub fn session_path(&self) -> Option<&Path> {
        self.session.as_ref().map(Session::path)
    }

    pub fn session_title(&self) -> Option<&str> {
        self.session.as_ref().and_then(Session::title)
    }

    fn prompt_cache_key(&self) -> Option<String> {
        self.session.as_ref().map(Session::prompt_cache_key)
    }

    /// Reads a backward page of older history from the backing session file.
    /// Returns `None` when the session is not persisted to disk.
    pub fn history_page(
        &self,
        end_index: usize,
        limit: usize,
    ) -> Option<std::io::Result<HistoryPage>> {
        self.session
            .as_ref()
            .map(|session| session.history_page(end_index, limit))
    }

    pub fn auto_title_enabled(&self) -> bool {
        self.config.auto_title
    }

    /// Ask the provider for a short session title and persist it once.
    pub async fn generate_title(
        &mut self,
        prompt: &str,
        cancel: &CancellationToken,
    ) -> Option<String> {
        if !self.config.auto_title || self.session.as_ref()?.title().is_some() {
            return None;
        }
        let request = CompletionRequest {
            model: self.config.model.clone(),
            system: Some(TITLE_SYSTEM.to_string()),
            messages: vec![Message::user(format!(
                "First user message:\n{}",
                prompt.trim()
            ))],
            tools: Vec::new(),
            max_tokens: Some(64),
            temperature: Some(0.2),
            reasoning_effort: Some("off".to_string()),
            json_mode: false,
            prompt_cache_key: self.prompt_cache_key(),
        };
        let mut stream = self.provider.stream(request, cancel.clone()).await.ok()?;
        let mut raw = String::new();
        let mut saw_done = false;
        while let Some(event) = stream.next().await {
            match event.ok()? {
                ProviderEvent::Text(text) => raw.push_str(&text),
                ProviderEvent::Done { .. } => {
                    saw_done = true;
                    break;
                }
                _ => {}
            }
        }
        if !saw_done {
            return None;
        }
        let title = sanitize_title(&raw);
        if title.is_empty() {
            return None;
        }
        let session = self.session.as_mut()?;
        session.set_title(&title).ok()?;
        let _ = self.events.send(AgentEvent::SessionTitle {
            title: title.clone(),
            auto: true,
        });
        Some(title)
    }

    pub fn rename_session(&mut self, title: &str) -> std::io::Result<()> {
        let session = self.session.as_mut().ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::NotFound,
                "no session file; start with --session to rename",
            )
        })?;
        session.set_title(title)
    }

    pub fn can_compact(&self) -> bool {
        self.compaction_start().is_some()
    }

    pub fn reset_session(&mut self, session: Option<Session>) {
        self.hooks_started = false;
        self.messages.clear();
        self.subagent_usage = session
            .as_ref()
            .map(Session::subagent_usage)
            .unwrap_or_default();
        self.total_usage = restored_usage(session.as_ref(), &self.messages);
        self.rebase_session_context(session.as_ref());
        self.last_compaction_at = session.as_ref().and_then(Session::compaction_boundary);
        self.prompt_baseline = session
            .as_ref()
            .and_then(|session| session.prompt_baseline().cloned());
        self.prompt_sent = session
            .as_ref()
            .and_then(|session| session.prompt_sent().cloned());
        let loaded_goal = session.as_ref().and_then(|session| session.goal().cloned());
        let loaded_todos = session
            .as_ref()
            .map(|session| session.todos().to_vec())
            .unwrap_or_default();
        self.session = session;
        self.restore_goal_state(loaded_goal);
        self.restore_todo_state(loaded_todos);
        self.tool_context.snapshots().clear();
        self.publish_messages();
    }

    /// Switches the active leaf on the live session without reopening or
    /// re-locking the session file; returns the messages on that branch.
    pub fn switch_leaf(&mut self, leaf: u64) -> std::io::Result<Vec<Message>> {
        let Some(session) = self.session.as_mut() else {
            return Err(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                "leaf switching needs an active session",
            ));
        };
        let messages = session.switch_leaf(leaf)?;
        let compaction_boundary = session.compaction_boundary();
        let total_usage = restored_usage(Some(session), &messages);
        let loaded_goal = session.goal().cloned();
        let loaded_todos = session.todos().to_vec();
        self.messages = messages.clone();
        self.total_usage = total_usage;
        self.review_context = None;
        self.last_compaction_at = compaction_boundary;
        self.prompt_baseline = None;
        self.prompt_sent = None;
        self.restore_goal_state(loaded_goal);
        self.restore_todo_state(loaded_todos);
        self.publish_messages();
        Ok(messages)
    }

    pub fn replace_session(&mut self, session: Option<Session>, messages: Vec<Message>) {
        self.messages = messages;
        self.subagent_usage = session
            .as_ref()
            .map(Session::subagent_usage)
            .unwrap_or_default();
        self.total_usage = restored_usage(session.as_ref(), &self.messages);
        self.rebase_session_context(session.as_ref());
        self.last_compaction_at = session.as_ref().and_then(Session::compaction_boundary);
        self.prompt_baseline = session
            .as_ref()
            .and_then(|session| session.prompt_baseline().cloned());
        self.prompt_sent = session
            .as_ref()
            .and_then(|session| session.prompt_sent().cloned());
        let loaded_goal = session.as_ref().and_then(|session| session.goal().cloned());
        let loaded_todos = session
            .as_ref()
            .map(|session| session.todos().to_vec())
            .unwrap_or_default();
        self.session = session;
        self.restore_goal_state(loaded_goal);
        self.restore_todo_state(loaded_todos);
        self.review_context = None;
        self.publish_messages();
    }

    /// Attaches a freshly opened session file and writes any messages already
    /// held in memory into it.
    pub fn attach_session(&mut self, mut session: Session) -> std::io::Result<()> {
        let existing_goal = self.goal_snapshot();
        for message in &self.messages {
            session.append(message)?;
        }
        self.subagent_usage = session.subagent_usage();
        self.total_usage = restored_usage(Some(&session), &self.messages);
        self.last_compaction_at = session.compaction_boundary();
        self.rebase_session_context(Some(&session));
        if self.prompt_baseline.is_some() {
            session.record_prompt_baseline(self.prompt_baseline.clone())?;
            session.record_prompt_sent(self.prompt_sent.clone())?;
        } else {
            self.prompt_baseline = session.prompt_baseline().cloned();
            self.prompt_sent = session.prompt_sent().cloned();
        }
        let session_goal = session.goal().cloned();
        let session_todos = session.todos().to_vec();
        let preserve_live_goal = session_goal.is_none() && existing_goal.is_some();
        let live_todos = self.tool_context.with_state(|state| state.todos.clone());
        let preserve_live_todos = session_todos.is_empty() && !live_todos.is_empty();
        if preserve_live_goal {
            if let Some(goal) = existing_goal.as_ref() {
                session.record_goal(Some(goal))?;
            }
            if self.active_tools.contains("goal") {
                session.record_tool_change(&["goal".to_string()], &[])?;
            }
        }
        if preserve_live_todos {
            session.record_todos(&live_todos)?;
        }
        let loaded_goal = session_goal.or(existing_goal);
        self.session = Some(session);
        if preserve_live_goal {
            self.tool_context
                .with_state(|state| state.goal = loaded_goal);
        } else {
            self.restore_goal_state(loaded_goal);
        }
        if !preserve_live_todos {
            self.restore_todo_state(session_todos);
        }
        self.publish_messages();
        Ok(())
    }

    fn rebase_session_context(&mut self, session: Option<&Session>) {
        let Some(session) = session else {
            return;
        };
        let blob_dir = session.blob_dir();
        if blob_dir == self.tool_context.blob_dir() {
            return;
        }
        if let Ok(context) = self.tool_context.rebase_blob_dir(blob_dir) {
            self.tool_context = Arc::new(context);
        }
    }

    pub fn subagent_usage(&self) -> Usage {
        self.subagent_usage
    }

    pub fn tool_context(&self) -> &ToolContext {
        self.tool_context.as_ref()
    }

    pub fn tool_context_arc(&self) -> Arc<ToolContext> {
        Arc::clone(&self.tool_context)
    }

    /// Shared live view of committed messages, updated as turns commit. Used
    /// by the host to snapshot a conversation for a `/btw` fork mid-turn.
    pub fn fork_messages_view(&self) -> Arc<Mutex<Vec<Message>>> {
        Arc::clone(&self.fork_view)
    }

    fn publish_messages(&self) {
        if let Ok(mut view) = self.fork_view.lock() {
            *view = self.messages.clone();
        }
    }

    pub fn provider(&self) -> Arc<dyn Provider> {
        Arc::clone(&self.provider)
    }

    pub fn config(&self) -> &AgentConfig {
        &self.config
    }

    pub fn tools(&self) -> Arc<ToolRegistry> {
        Arc::clone(&self.tools)
    }

    pub fn approver(&self) -> Arc<dyn Approver> {
        Arc::clone(&self.approver)
    }

    /// Messages a fork should inherit: the normalized view sent to the
    /// provider, without dangling or empty assistant placeholders.
    pub fn fork_snapshot_messages(&self) -> Vec<Message> {
        provider_messages(&self.messages)
    }

    /// Records the active model and variant into the session log when the
    /// file has none yet, so resumed and forked sessions keep the selection.
    pub fn record_session_metadata(&mut self) -> std::io::Result<()> {
        let Some(session) = self.session.as_mut() else {
            return Ok(());
        };
        if session.recorded_model().is_none() {
            session.record_model(&self.config.model)?;
        }
        if session.recorded_variant().is_none() {
            if let Some(effort) = self.config.reasoning_effort.as_deref() {
                session.record_variant(Some(effort))?;
            }
        }
        Ok(())
    }

    /// Records child-agent usage whose result was delivered automatically
    /// (outside a tool result), keeping `/usage` and budget caps in sync.
    pub fn record_subagent_usage(&mut self, usage: Usage) {
        if usage.input == 0
            && usage.output == 0
            && usage.cache_read == 0
            && usage.cache_write == 0
            && usage.cost_usd.unwrap_or_default() == 0.0
        {
            return;
        }
        self.subagent_usage.merge(usage);
        self.total_usage.merge(usage);
        let error = self.session.as_mut().and_then(|session| {
            session.record_subagent_usage(usage).err().map(|error| {
                format!(
                    "session usage append failed ({}): {error}",
                    session.path().display()
                )
            })
        });
        if let Some(message) = error {
            self.emit(AgentEvent::Notice { message });
        }
        self.emit(AgentEvent::SubagentUsage(usage));
    }

    pub fn clear_file_snapshots(&self) {
        self.tool_context.snapshots().clear();
    }

    pub fn last_undo_restored(&self) -> usize {
        self.last_undo_restored
    }

    pub fn last_undo_errors(&self) -> &[String] {
        &self.last_undo_errors
    }

    /// Latest user prompt including any attachments, used by `/retry`.
    pub fn last_user_prompt(&self) -> Option<UserPrompt> {
        self.messages
            .iter()
            .rev()
            .find(|message| message.role == Role::User && !message.is_synthetic())
            .map(|message| UserPrompt {
                text: message.text(),
                attachments: message.attachments().cloned().collect(),
                submission_id: None,
                kind: None,
            })
            .filter(|prompt| !prompt.is_empty())
    }

    fn record_review_usage(&mut self, usage: Usage) {
        self.review_usage.merge(usage);
        self.total_usage.merge(usage);
        let error = self.session.as_mut().and_then(|session| {
            session.record_usage(usage).err().map(|error| {
                format!(
                    "session usage append failed ({}): {error}",
                    session.path().display()
                )
            })
        });
        if let Some(message) = error {
            self.emit(AgentEvent::Notice { message });
        }
        self.emit(AgentEvent::Usage(usage));
    }

    fn record_compaction_usage(&mut self, usage: Usage) {
        if usage == Usage::default() {
            return;
        }
        self.total_usage.merge(usage);
        let error = self.session.as_mut().and_then(|session| {
            session.record_usage(usage).err().map(|error| {
                format!(
                    "session usage append failed ({}): {error}",
                    session.path().display()
                )
            })
        });
        if let Some(message) = error {
            self.emit(AgentEvent::Notice { message });
        }
        self.emit(AgentEvent::Usage(usage));
    }

    /// Builds a bounded reviewer context once per message version. The reviewer
    /// only needs the user's intent and launch-time project constraints; raw
    /// tool output and file contents stay out of this payload.
    fn review_context(&mut self) -> Option<Arc<ReviewContext>> {
        if !self.approver.needs_context() {
            return None;
        }
        let key = self.messages.len();
        if let Some((cached_len, context)) = &self.review_context {
            if *cached_len == key {
                return Some(Arc::clone(context));
            }
        }
        let mut user_messages = Vec::new();
        for message in self.messages.iter().rev() {
            if message.role != Role::User || message.is_synthetic() {
                continue;
            }
            let mut text = message.text();
            if message.attachments().next().is_some() {
                if !text.trim().is_empty() {
                    text.push(' ');
                }
                text.push_str("[attachment attached]");
            }
            if !text.trim().is_empty() {
                user_messages.push(truncate(&text, 4_000));
            }
            if user_messages.len() >= 3 {
                break;
            }
        }
        user_messages.reverse();
        let project = self
            .config
            .project_context
            .as_ref()
            .and_then(ProjectContext::render)
            .map(ToString::to_string);
        let context = Arc::new(ReviewContext {
            user_messages,
            recent_actions: recent_tool_actions(&self.messages, 8),
            project,
            cwd: self.tool_context.cwd().to_path_buf(),
        });
        self.review_context = Some((key, Arc::clone(&context)));
        Some(context)
    }

    pub fn undo_last_turn(&mut self) -> bool {
        let Some(index) = self
            .messages
            .iter()
            .rposition(|message| message.role == Role::User && !message.is_synthetic())
        else {
            return false;
        };
        self.messages.truncate(index);
        // The dropped tail may have carried prompt updates; mark the delivered
        // sections stale so the next turn re-sends the delta.
        self.prompt_sent = None;
        self.persist_prompt_state();
        self.review_context = None;
        self.last_undo_restored = self.tool_context.snapshots().undo_last_turn();
        self.last_undo_errors = self.tool_context.snapshots().last_undo_errors();
        self.publish_messages();
        true
    }

    /// Changes the model used by subsequent provider turns.
    pub fn set_model(&mut self, model: impl Into<String>) {
        self.config.model = model.into();
        if !self.config.context_window_pinned {
            self.config.context_window_tokens = crate::models::context_window_tokens(
                &self.provider.resolved_name(),
                &self.config.model,
                None,
            );
        }
        let model = self.config.model.clone();
        self.tools
            .notify_model_change(&self.config.model, self.config.reasoning_effort.as_deref());
        if let Some(session) = self.session.as_mut() {
            if let Err(error) = session.record_model(&model) {
                let message = format!(
                    "session model append failed ({}): {error}",
                    session.path().display()
                );
                self.emit(AgentEvent::Notice { message });
            }
        }
    }

    /// Changes the thinking variant used by subsequent provider turns.
    pub fn set_reasoning_effort(&mut self, effort: Option<String>) {
        if self.config.reasoning_effort == effort {
            return;
        }
        self.config.reasoning_effort = effort;
        self.tools
            .notify_model_change(&self.config.model, self.config.reasoning_effort.as_deref());
        if let Some(session) = self.session.as_mut() {
            if let Err(error) = session.record_variant(self.config.reasoning_effort.as_deref()) {
                let message = format!(
                    "session variant append failed ({}): {error}",
                    session.path().display()
                );
                self.emit(AgentEvent::Notice { message });
            }
        }
    }

    pub fn reasoning_effort(&self) -> Option<&str> {
        self.config.reasoning_effort.as_deref()
    }

    /// Enables or disables cutting the active model stream when a steer arrives.
    pub fn set_interrupt_on_steer(&mut self, enabled: bool) {
        self.config.interrupt_on_steer = enabled;
        self.interrupt_on_steer.store(enabled, Ordering::Relaxed);
    }

    /// Live switch for the host to update while a run holds `&mut Agent`.
    pub fn interrupt_on_steer_flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.interrupt_on_steer)
    }

    /// How many times this agent has rewritten its in-memory transcript with a
    /// compaction checkpoint. Side forks use this to decide whether their
    /// session log still contains the raw appended turns.
    pub fn compaction_count(&self) -> u64 {
        self.compaction_count
    }

    /// Cumulative usage for the whole session lifetime, including reviewer,
    /// compaction and child-agent calls; survives compaction and resume.
    pub fn total_usage(&self) -> Usage {
        self.total_usage
    }

    fn session_usage(&self) -> Usage {
        self.total_usage
    }

    fn session_cost(&self) -> Option<f64> {
        let usage = self.session_usage();
        if let Some(reported) = usage.cost_usd {
            return Some(reported);
        }
        let model = crate::models::find_model(&self.provider.resolved_name(), &self.config.model)?;
        Some(crate::models::estimate_cost(&model, usage))
    }

    fn check_budget(&mut self, started: Instant) -> bool {
        let mut exceeded = None;
        if let Some(limit) = self.config.max_cost_usd {
            match self.session_cost() {
                Some(cost) if cost >= limit => {
                    exceeded = Some(format!("cost budget exceeded: ${cost:.4} / ${limit:.4}"));
                }
                Some(cost) if !self.budget_warned && cost >= limit * 0.8 => {
                    self.budget_warned = true;
                    self.emit(AgentEvent::Notice {
                        message: format!("cost budget warning: ${cost:.4} / ${limit:.4} used"),
                    });
                }
                None if !self.budget_warned => {
                    self.budget_warned = true;
                    self.emit(AgentEvent::Notice {
                        message: "cost budget ignored: no pricing for this provider/model"
                            .to_string(),
                    });
                }
                _ => {}
            }
        }
        if let Some(limit) = self.config.max_wall_seconds {
            let elapsed = started.elapsed().as_secs();
            if elapsed >= limit {
                exceeded = Some(format!("wall-time budget exceeded: {elapsed}s / {limit}s"));
            } else if !self.budget_warned && elapsed * 5 >= limit * 4 {
                self.budget_warned = true;
                self.emit(AgentEvent::Notice {
                    message: format!("wall-time budget warning: {elapsed}s / {limit}s used"),
                });
            }
        }
        if let Some(message) = exceeded {
            self.emit(AgentEvent::BudgetExceeded {
                message: message.clone(),
            });
            self.finish(RunEnd::Budget);
            return true;
        }
        false
    }

    fn emit(&self, event: AgentEvent) {
        // A dropped UI must not stop the agent from finishing its transcript.
        let _ = self.events.send(event);
    }

    fn append(&mut self, message: Message) {
        self.append_timed(message, None);
    }

    fn append_timed(&mut self, message: Message, duration_ms: Option<u64>) {
        if let Some(session) = self.session.as_mut() {
            if let Err(error) = session.append_timed(&message, duration_ms) {
                let notice = format!(
                    "session append failed ({}): {error}",
                    session.path().display()
                );
                self.emit(AgentEvent::Notice { message: notice });
            }
        }
        if message.role == Role::Assistant {
            self.total_usage.merge(message.usage);
        }
        for result in message.tool_results() {
            if let Some(usage) = result.usage {
                self.total_usage.merge(usage);
            }
        }
        self.messages.push(message);
        self.publish_messages();
    }

    /// Appends a user-authored prompt and tells UIs it is now part of the
    /// conversation, rendered at delivery time rather than at submit time.
    fn commit_user_prompt(&mut self, prompt: UserPrompt, kind: UserPromptKind) {
        let submission_id = prompt.submission_id;
        let text = prompt.text.clone();
        let attachments = prompt.attachments.clone();
        let synthetic_kind = prompt.kind;
        self.append(prompt.into_message());
        if synthetic_kind.is_none() {
            self.emit(AgentEvent::UserPromptDelivered {
                submission_id,
                kind,
                text,
                attachments,
            });
        }
    }

    /// Whether a steering message is waiting for the next safe boundary.
    fn has_steering(&self) -> bool {
        self.steering
            .lock()
            .map(|queue| !queue.is_empty())
            .unwrap_or(false)
    }

    /// Drains steering messages queued while the agent was running and appends
    /// them before the next model request. Returns whether any were delivered.
    fn drain_steering(&mut self) -> bool {
        let steered: Vec<UserPrompt> = self
            .steering
            .lock()
            .map(|mut queue| queue.drain(..).collect())
            .unwrap_or_default();
        if steered.is_empty() {
            return false;
        }
        for prompt in steered {
            self.commit_user_prompt(prompt, UserPromptKind::Steer);
        }
        true
    }

    fn finish(&mut self, reason: RunEnd) {
        self.finish_goal_run(reason);
        // Turn boundary: make the append log durable. A crash now loses at
        // most the turn in flight.
        if let Some(session) = self.session.as_mut() {
            if let Err(error) = session.sync() {
                let notice = format!(
                    "session sync failed ({}): {error}",
                    session.path().display()
                );
                self.emit(AgentEvent::Notice { message: notice });
            }
        }
        self.emit(AgentEvent::RunFinished { reason });
    }

    pub async fn run(
        &mut self,
        input: String,
        cancel: CancellationToken,
    ) -> Result<RunEnd, ProviderError> {
        self.run_user(UserPrompt::from(input), cancel).await
    }

    pub async fn run_user(
        &mut self,
        prompt: UserPrompt,
        cancel: CancellationToken,
    ) -> Result<RunEnd, ProviderError> {
        if self.own_undo_turn {
            self.tool_context.snapshots().begin_turn();
        }
        self.run_session_start_hooks(&cancel).await;
        let synthetic_prompt = prompt.kind.is_some();
        if !synthetic_prompt {
            let prompt_text = prompt.text.clone();
            let submit = run_hooks(
                &self.config.hooks,
                HookEvent::UserPromptSubmit,
                serde_json::json!({"prompt": prompt_text}),
                self.tool_context.cwd(),
                &cancel,
            )
            .await;
            self.emit_hook_outcome(&submit);
            if let Some(reason) = submit.denied {
                self.emit(AgentEvent::Notice {
                    message: format!("prompt blocked by hook: {reason}"),
                });
                self.finish(RunEnd::Aborted);
                return Ok(RunEnd::Aborted);
            }
        }
        let run_cancel = cancel.clone();
        let result = self.run_user_inner(prompt, run_cancel).await;
        let reason = match &result {
            Ok(end) => format!("{end:?}").to_ascii_lowercase(),
            Err(error) => format!("error: {error}"),
        };
        let end = run_hooks(
            &self.config.hooks,
            HookEvent::RunEnd,
            serde_json::json!({"reason": reason}),
            self.tool_context.cwd(),
            &cancel,
        )
        .await;
        self.emit_hook_outcome(&end);
        result
    }

    async fn run_session_start_hooks(&mut self, cancel: &CancellationToken) {
        if self.hooks_started {
            return;
        }
        self.hooks_started = true;
        let outcome = run_hooks(
            &self.config.hooks,
            HookEvent::SessionStart,
            serde_json::json!({"model": self.config.model}),
            self.tool_context.cwd(),
            cancel,
        )
        .await;
        self.emit_hook_outcome(&outcome);
    }

    fn emit_hook_outcome(&self, outcome: &HookOutcome) {
        for message in &outcome.messages {
            self.emit(AgentEvent::Notice {
                message: format!("hook: {message}"),
            });
        }
    }

    async fn run_user_inner(
        &mut self,
        prompt: UserPrompt,
        cancel: CancellationToken,
    ) -> Result<RunEnd, ProviderError> {
        let prompt_kind = prompt.kind;
        self.commit_user_prompt(prompt, UserPromptKind::Prompt);
        self.begin_goal_turn(prompt_kind);
        self.emit(AgentEvent::RunStarted);
        self.budget_warned = false;
        let budget_started = Instant::now();
        let mut overflow_retry_used = false;
        let mut length_recovery_used = false;
        let mut todo_continuations = 0u32;
        let mut last_todo_fingerprint: Option<String> = None;

        let configured_turns = self.config.max_turns;
        let max_turns = if configured_turns == 0 {
            u32::MAX
        } else {
            configured_turns
        };
        for turn in 1..=max_turns {
            if cancel.is_cancelled() {
                self.finish(RunEnd::Aborted);
                return Ok(RunEnd::Aborted);
            }
            if self.check_budget(budget_started) {
                return Ok(RunEnd::Budget);
            }
            self.refresh_project_context();
            let critical = self.critical_compaction_due();
            if critical || self.compaction_due() {
                let reason = if critical { "critical" } else { "threshold" };
                // Replaying the pinned prefix lets provider caching price the
                // summary against cached input; pruning old tool output first
                // would mutate that prefix and destroy the cache hit. Prune
                // only when no prefix can be replayed or nothing is compactable.
                if self.prompt_baseline.is_some() && self.can_compact() {
                    if !self.compact(reason, None, &cancel).await {
                        self.finish(RunEnd::Aborted);
                        return Ok(RunEnd::Aborted);
                    }
                } else {
                    let pruned = self.prune_old_tool_results();
                    if (pruned == 0 || self.should_compact() || critical)
                        && !self.compact(reason, None, &cancel).await
                    {
                        self.finish(RunEnd::Aborted);
                        return Ok(RunEnd::Aborted);
                    }
                }
            }
            self.inject_workspace_notices();
            self.inject_goal_context_if_pending();
            self.emit(AgentEvent::TurnStarted { turn });
            self.drain_steering();
            let last_turn = configured_turns > 0 && turn == max_turns;
            if last_turn {
                self.emit(AgentEvent::Notice {
                    message: "turn limit reached: final text-only summary turn".to_string(),
                });
                self.append(Message::synthetic_user(
                    MessageKind::TurnLimit,
                    Arc::from("Turn limit reached for this run. Tools are disabled on this final turn. Summarize your findings from the work already done and clearly state anything left unfinished."),
                ));
            }
            self.sync_prompt_update();

            // Retry the model call only when nothing reached the transcript:
            // a retry after streamed text would duplicate it.
            let turn_started = std::time::Instant::now();
            let mut attempt = 0u32;
            let streamed = loop {
                attempt += 1;
                match self.stream_assistant(&cancel, !last_turn).await {
                    Ok(streamed) => break streamed,
                    Err((error, emitted)) => {
                        if matches!(&error, ProviderError::Cancelled) || cancel.is_cancelled() {
                            self.finish(RunEnd::Aborted);
                            return Ok(RunEnd::Aborted);
                        }
                        if error.is_context_overflow() && !overflow_retry_used {
                            overflow_retry_used = true;
                            self.emit(AgentEvent::Notice {
                                message: "context overflow: compacting, then retrying once"
                                    .to_string(),
                            });
                            if !self.compact("overflow", None, &cancel).await {
                                self.finish(RunEnd::Aborted);
                                return Ok(RunEnd::Aborted);
                            }
                            attempt = attempt.saturating_sub(1);
                            continue;
                        }
                        if !emitted && error.is_retryable() && attempt <= MAX_STREAM_RETRIES {
                            let now = tokio::time::Instant::now();
                            let deadline = error.retry_after_deadline().unwrap_or_else(|| {
                                now + std::time::Duration::from_millis(
                                    400 * 2u64.saturating_pow(attempt - 1),
                                )
                            });
                            let wait = deadline.saturating_duration_since(now);
                            self.emit(AgentEvent::Notice {
                                message: format!(
                                    "{error}; retrying in {} ms (attempt {} of {})",
                                    wait.as_millis(),
                                    attempt,
                                    MAX_STREAM_RETRIES + 1
                                ),
                            });
                            tokio::select! {
                                _ = cancel.cancelled() => {
                                    self.finish(RunEnd::Aborted);
                                    return Ok(RunEnd::Aborted);
                                }
                                _ = tokio::time::sleep_until(deadline) => {}
                            }
                            continue;
                        }
                        let retryable = error.is_retryable();
                        let mut message = error.to_string();
                        if let Some(hint) = error.action_hint() {
                            message.push('\n');
                            message.push_str(hint);
                        }
                        self.emit(AgentEvent::Error { message, retryable });
                        self.finish(RunEnd::Error);
                        return Err(error);
                    }
                }
            };
            let StreamedTurn {
                text,
                reasoning,
                usage,
                stop,
                tool_calls,
                steer_interrupt,
            } = streamed;
            if usage.input > 0 {
                // Messages are unchanged between the request and this point, so
                // the current estimate is the one the provider just answered.
                let request_estimate = self.estimate_tokens();
                self.learn_estimate_calibration(request_estimate, usage.input as usize);
            }
            if steer_interrupt && !cancel.is_cancelled() {
                let mut blocks = Vec::new();
                if !reasoning.is_empty() && !text.is_empty() {
                    blocks.push(ContentBlock::Reasoning(Arc::from(reasoning)));
                }
                if !text.is_empty() {
                    blocks.push(ContentBlock::Text(Arc::from(text)));
                }
                if !blocks.is_empty() {
                    self.append_timed(
                        Message::assistant_blocks(blocks, usage, StopReason::Aborted),
                        Some(turn_started.elapsed().as_millis() as u64),
                    );
                }
                self.emit(AgentEvent::MessageCompleted {
                    stop: StopReason::Aborted,
                });
                // The steer that cut the stream starts the next turn in this run.
                self.drain_steering();
                continue;
            }
            let tool_calls = if last_turn { Vec::new() } else { tool_calls };
            let mut blocks: Vec<ContentBlock> = Vec::new();
            if !reasoning.is_empty() && (!text.is_empty() || !tool_calls.is_empty()) {
                blocks.push(ContentBlock::Reasoning(Arc::from(reasoning)));
            }
            if !text.is_empty() {
                blocks.push(ContentBlock::Text(Arc::from(text)));
            }
            for call in &tool_calls {
                blocks.push(ContentBlock::ToolCall(call.clone()));
            }
            let aborted = stop == StopReason::Aborted || cancel.is_cancelled();
            if aborted && !tool_calls.is_empty() {
                // A cancelled assistant message with tool calls has no results;
                // committing it would make the next provider request invalid.
                self.emit(AgentEvent::MessageCompleted { stop });
                self.finish(RunEnd::Aborted);
                return Ok(RunEnd::Aborted);
            }
            if !blocks.is_empty() {
                self.append_timed(
                    Message::assistant_blocks(blocks, usage, stop),
                    Some(turn_started.elapsed().as_millis() as u64),
                );
            }
            self.emit(AgentEvent::MessageCompleted { stop });
            self.account_goal_progress();

            if aborted {
                self.finish(RunEnd::Aborted);
                return Ok(RunEnd::Aborted);
            }

            if stop == StopReason::Length && !tool_calls.is_empty() {
                for call in tool_calls {
                    let content = "not executed: response truncated".to_string();
                    self.record_tool_result(
                        &call,
                        content.clone(),
                        String::new(),
                        true,
                        None,
                        None,
                        0,
                        Vec::new(),
                    );
                    self.emit(AgentEvent::ToolFinished {
                        call_id: call.id.clone(),
                        ok: false,
                        summary: content,
                        duration_ms: 0,
                        usage: None,
                        ui: None,
                        attachment_modalities: Vec::new(),
                    });
                }
                self.emit(AgentEvent::Error {
                    message: "response truncated before tool execution".to_string(),
                    retryable: false,
                });
                self.finish(RunEnd::Error);
                return Ok(RunEnd::Error);
            }

            if tool_calls.is_empty() {
                if last_turn {
                    self.finish(RunEnd::MaxTurns);
                    return Ok(RunEnd::MaxTurns);
                }
                // A length stop means the model ran out of output budget
                // mid-answer. Compact once and let it continue instead of
                // returning a truncated answer.
                if stop == StopReason::Length && !length_recovery_used && self.can_compact() {
                    length_recovery_used = true;
                    self.emit(AgentEvent::Notice {
                        message: "output hit the token limit: compacting and continuing"
                            .to_string(),
                    });
                    if !self.compact("length", None, &cancel).await {
                        self.finish(RunEnd::Aborted);
                        return Ok(RunEnd::Aborted);
                    }
                    continue;
                }
                // User steering wins over automatic todo continuation and keeps
                // the run alive even when the model stopped without tool calls.
                if self.drain_steering() {
                    continue;
                }
                if self.inject_goal_budget_limit_if_needed() {
                    continue;
                }
                let incomplete = incomplete_todos(&self.tool_context);
                if !incomplete.is_empty()
                    && self.goal_allows_todo_continuation()
                    && todo_continuations < MAX_TODO_CONTINUATIONS
                {
                    let fingerprint = todo_fingerprint(&incomplete);
                    if last_todo_fingerprint.as_deref() != Some(fingerprint.as_str()) {
                        todo_continuations += 1;
                        last_todo_fingerprint = Some(fingerprint);
                        self.emit(AgentEvent::Notice {
                            message: format!(
                                "continuing: {} incomplete todo item(s)",
                                incomplete.len()
                            ),
                        });
                        self.append(Message::synthetic_user(
                            MessageKind::TodoContinuation,
                            todo_continuation_prompt(&incomplete),
                        ));
                        continue;
                    }
                }
                self.finish(RunEnd::Completed);
                return Ok(RunEnd::Completed);
            }

            let context_targets = context_targets(&tool_calls, self.tool_context.cwd());
            let aborted = self.execute_tool_batch(tool_calls, &cancel).await;
            if aborted {
                self.finish(RunEnd::Aborted);
                return Ok(RunEnd::Aborted);
            }
            self.inject_goal_budget_limit_if_needed();
            self.discover_nested_context(&context_targets);
        }

        self.finish(RunEnd::MaxTurns);
        Ok(RunEnd::MaxTurns)
    }

    /// Streams one assistant turn. Returns the failure together with a flag
    /// telling the caller whether anything already reached the transcript, so
    /// only untouched turns are retried.
    async fn stream_assistant(
        &self,
        cancel: &CancellationToken,
        allow_tools: bool,
    ) -> Result<StreamedTurn, (ProviderError, bool)> {
        let current_sections = self.prompt_sections();
        let effective_system = current_sections.render();
        let system = match self.prompt_baseline.as_ref() {
            Some(baseline) => Some(baseline.render()),
            None => Some(effective_system.clone()),
        };
        let messages = provider_messages(&self.messages);
        let tools = if allow_tools {
            self.request_tool_specs()
        } else {
            Vec::new()
        };
        let fingerprint = request_prefix_fingerprint(&self.config.model, system.as_deref(), &tools);
        let system_bytes = system.as_deref().map(str::len).unwrap_or(0);
        let tools_bytes: usize = tools
            .iter()
            .map(|tool| {
                tool.name.len() + tool.description.len() + tool.parameters.to_string().len()
            })
            .sum();
        self.emit(AgentEvent::RequestPrefix {
            fingerprint: fingerprint.clone(),
            model: self.config.model.clone(),
            system_bytes,
            tools_bytes,
            tools: tools.len(),
            messages: messages.len(),
        });
        logging::debug(
            "agent",
            "provider request",
            serde_json::json!({
                "model": self.config.model,
                "fingerprint": fingerprint,
                "system_bytes": system_bytes,
                "tools_bytes": tools_bytes,
                "tools": tools.len(),
                "messages": messages.len(),
            }),
        );
        let max_tokens = self.config.max_tokens.or_else(|| {
            crate::models::request_max_tokens(
                &self.provider.resolved_name(),
                &self.config.model,
                self.config.context_window_tokens,
                self.estimate_tokens(),
            )
        });
        let request = CompletionRequest {
            model: self.config.model.clone(),
            system,
            messages,
            tools,
            max_tokens,
            temperature: self.config.temperature,
            reasoning_effort: self.config.reasoning_effort.clone(),
            json_mode: false,
            prompt_cache_key: self.prompt_cache_key(),
        };

        let stream_fut = self.provider.stream(request, cancel.clone());
        let mut stream = tokio::select! {
            _ = cancel.cancelled() => return Err((ProviderError::Cancelled, false)),
            result = stream_fut => match result {
                Ok(stream) => stream,
                Err(error) => return Err((error, false)),
            },
        };

        let mut text = String::new();
        let mut reasoning = String::new();
        let mut usage = Usage::default();
        let mut stop = StopReason::Stop;
        let mut calls = ToolCallAccumulator::default();
        let mut emitted = false;
        let mut saw_done = false;
        let interrupt_on_steer = self.interrupt_on_steer.load(Ordering::Relaxed);
        let mut steer_interrupted = false;
        let steering = Arc::clone(&self.steering);
        let steer_watch = async move {
            loop {
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                if steering
                    .lock()
                    .map(|queue| !queue.is_empty())
                    .unwrap_or(false)
                {
                    break;
                }
            }
        };
        tokio::pin!(steer_watch);

        loop {
            tokio::select! {
                _ = cancel.cancelled() => {
                    stop = StopReason::Aborted;
                    break;
                }
                _ = &mut steer_watch, if interrupt_on_steer && !steer_interrupted => {
                    steer_interrupted = true;
                    stop = StopReason::Aborted;
                    break;
                }
                item = stream.next() => match item {
                    Some(Ok(ProviderEvent::Text(delta))) => {
                        text.push_str(&delta);
                        emitted = true;
                        self.emit(AgentEvent::MessageDelta { delta });
                    }
                    Some(Ok(ProviderEvent::Reasoning(delta))) => {
                        reasoning.push_str(&delta);
                        emitted = true;
                        self.emit(AgentEvent::ReasoningDelta { delta });
                    }
                    Some(Ok(ProviderEvent::ToolCallDelta { index, id, name, arguments })) => {
                        emitted = true;
                        calls.push(index, id, name, &arguments);
                    }
                    Some(Ok(ProviderEvent::Usage(next))) => {
                        usage = crate::models::with_estimated_cost(
                            &self.provider.resolved_name(),
                            &self.config.model,
                            next,
                        );
                        self.emit(AgentEvent::Usage(usage));
                    }
                    Some(Ok(ProviderEvent::Done { stop: next })) => {
                        stop = next;
                        saw_done = true;
                        break;
                    }
                    Some(Err(error)) => return Err((error, emitted)),
                    None => break,
                }
            }
        }
        if !saw_done && !cancel.is_cancelled() && !steer_interrupted {
            return Err((ProviderError::StreamIncomplete, emitted));
        }

        let tool_calls = if steer_interrupted {
            Vec::new()
        } else {
            calls
                .finish()
                .map_err(|error| (ProviderError::Other(error.to_string()), emitted))?
        };
        Ok(StreamedTurn {
            text,
            reasoning,
            usage,
            stop,
            tool_calls,
            steer_interrupt: steer_interrupted,
        })
    }

    /// Builds the ordered, named prompt sections for the current turn.
    pub fn prompt_sections(&self) -> crate::prompt::PromptSections {
        let active = self.prompt_active_tools();
        let rules = self.tools.prompt_guidelines(&active);
        let project_context = self
            .config
            .project_context
            .as_ref()
            .and_then(ProjectContext::render)
            .map(str::to_string);
        crate::prompt::PromptSections {
            base: crate::prompt::base_system_prompt(self.config.system.as_deref()).to_string(),
            tool_guidelines: crate::prompt::tool_guidelines_section(&rules),
            system_append: self
                .config
                .system_append
                .as_deref()
                .map(str::trim)
                .filter(|text| !text.is_empty())
                .map(str::to_string),
            environment: Some(crate::prompt::environment_section(self.tool_context.cwd())),
            project_context,
            skills: skills_index(self.tool_context.cwd()),
            model: crate::prompt::model_section(&self.config.model, &self.provider.resolved_name()),
            mode: self.approver.system_instruction().map(str::to_string),
        }
    }

    pub fn effective_system(&self) -> Option<String> {
        Some(self.prompt_sections().render())
    }

    /// Tool names visible to the model this turn. Plan mode narrows the schema
    /// to read-only tools plus the plan writer instead of relying on runtime
    /// denials for write/edit/bash calls.
    fn prompt_active_tools(&self) -> HashSet<String> {
        if !self.approver.is_plan_mode() {
            return self.active_tools.clone();
        }
        let mut active: HashSet<String> = self
            .tool_specs
            .iter()
            .filter(|spec| {
                spec.name == "plan"
                    || self
                        .tools
                        .get(&spec.name)
                        .is_some_and(|tool| tool.tier() == crate::tool::ToolTier::Read)
            })
            .map(|spec| spec.name.clone())
            .collect();
        active.insert("plan".to_string());
        active
    }

    fn request_tool_specs(&self) -> Vec<crate::tool::ToolSpec> {
        if !self.approver.is_plan_mode() {
            return self.tool_specs.clone();
        }
        let mut specs: Vec<crate::tool::ToolSpec> = self
            .tool_specs
            .iter()
            .filter(|spec| {
                spec.name == "plan"
                    || self
                        .tools
                        .get(&spec.name)
                        .is_some_and(|tool| tool.tier() == crate::tool::ToolTier::Read)
            })
            .cloned()
            .collect();
        if !specs.iter().any(|spec| spec.name == "plan") {
            if let Some(spec) = self.tools.spec("plan") {
                specs.push(spec);
            }
        }
        specs
    }

    /// Keeps the system prompt pinned to the session baseline and delivers
    /// changed sections as a synthetic tail message. Rewriting the system
    /// prompt mid-session moves every later token and invalidates the
    /// provider's prefix cache for the whole conversation.
    fn sync_prompt_update(&mut self) {
        let current = self.prompt_sections();
        if self.prompt_baseline.is_none() {
            self.prompt_baseline = Some(current.clone());
            self.prompt_sent = Some(current);
            self.persist_prompt_state();
            return;
        }
        let update = self
            .prompt_sent
            .as_ref()
            .or(self.prompt_baseline.as_ref())
            .and_then(|previous| current.render_update(previous));
        if let Some(update) = update {
            self.prompt_sent = Some(current);
            self.append(Message::synthetic_user(MessageKind::PromptUpdate, update));
            self.persist_prompt_state();
        }
    }

    fn refresh_project_context(&mut self) {
        let changes = match self.config.project_context.as_mut() {
            Some(context) => context.refresh(),
            None => return,
        };
        if changes.is_empty() {
            return;
        }
        let loaded = changes.iter().filter(|change| !change.removed).count();
        let removed = changes.len().saturating_sub(loaded);
        let mut names: Vec<String> = changes
            .iter()
            .take(4)
            .map(|change| {
                format!(
                    "{}{}",
                    if change.removed { "-" } else { "+" },
                    change.path.display()
                )
            })
            .collect();
        if changes.len() > 4 {
            names.push(format!("… +{}", changes.len() - 4));
        }
        self.emit(AgentEvent::Notice {
            message: format!(
                "project context updated: {loaded} loaded/reloaded, {removed} removed\n{}",
                names.join("\n")
            ),
        });
    }

    fn discover_nested_context(&mut self, targets: &[std::path::PathBuf]) {
        let mut loaded = Vec::new();
        if let Some(context) = self.config.project_context.as_mut() {
            for target in targets {
                loaded.extend(context.nested_for(target));
            }
        }
        loaded.sort();
        loaded.dedup();
        if loaded.is_empty() {
            return;
        }
        let mut names: Vec<String> = loaded
            .iter()
            .take(4)
            .map(|path| format!("+{}", path.display()))
            .collect();
        if loaded.len() > 4 {
            names.push(format!("… +{}", loaded.len() - 4));
        }
        self.emit(AgentEvent::Notice {
            message: format!("project context loaded:\n{}", names.join("\n")),
        });
    }

    pub fn context_report(&self) -> String {
        match self.config.project_context.as_ref() {
            Some(context) => context.report(),
            None => "project context: disabled (--no-project-context)".to_string(),
        }
    }

    /// Characters/4 estimate for the fixed part of a request: system prompt
    /// and tool schemas. The provider never reports these separately.
    fn fixed_prefix_tokens(&self) -> usize {
        let system = self.effective_system();
        let mut chars = system.as_deref().unwrap_or("").len();
        for spec in self.request_tool_specs() {
            chars += spec.name.len() + spec.description.len() + spec.parameters.to_string().len();
        }
        chars / 4 + 32
    }

    /// Tokens of one message (text, tool arguments, tool output, attachments).
    /// Attachment payloads are base64 and must not be estimated with chars/4;
    /// images use an area-based tile estimate instead.
    fn message_tokens(message: &Message) -> usize {
        let mut chars = message.text().len() + 32;
        if let Some(reasoning) = message.reasoning() {
            chars += reasoning.len();
        }
        for call in message.tool_calls() {
            chars += call.name.len() + call.arguments.len();
        }
        for result in message.tool_results() {
            chars += result.content.len();
        }
        let mut tokens = chars / 4 + 1;
        for attachment in message.attachments() {
            tokens += attachment_tokens(attachment);
        }
        for result in message.tool_results() {
            for attachment in &result.attachments {
                tokens += attachment_tokens(attachment);
            }
        }
        tokens
    }

    /// Size of the next request: the provider-reported prompt size of the last
    /// answered turn plus an estimate of everything appended since. Falls back
    /// to a full estimate when no usage has been reported yet or when the last
    /// usage predates the most recent compaction (its input counted the old
    /// history before rewriting).
    pub fn estimate_tokens(&self) -> usize {
        let measured_from = self.last_compaction_at.unwrap_or(0);
        let measured = self
            .messages
            .iter()
            .enumerate()
            .rev()
            .find_map(|(index, message)| {
                (index >= measured_from
                    && message.role == Role::Assistant
                    && message.usage.input > 0)
                    .then_some(index)
            });
        let calibrate = |tokens: usize| -> usize {
            ((tokens as f32) * self.estimate_calibration).round() as usize
        };
        match measured {
            Some(index) => {
                let base = self.messages[index].usage.input as usize;
                let since: usize = self.messages[index + 1..]
                    .iter()
                    .map(Self::message_tokens)
                    .sum();
                base + calibrate(since) + 32
            }
            None => calibrate(
                self.fixed_prefix_tokens()
                    + self
                        .messages
                        .iter()
                        .map(Self::message_tokens)
                        .sum::<usize>(),
            ),
        }
    }

    /// Learn how far the local estimate undercounts the provider's reported
    /// prompt tokens. Ratios below 1 are clamped away: the provider number is
    /// the exact base, so only trailing-estimate inflation is needed.
    fn learn_estimate_calibration(&mut self, raw_estimate: usize, observed_prompt: usize) {
        if raw_estimate < 2_000 || observed_prompt == 0 {
            return;
        }
        let ratio = (observed_prompt as f32 / raw_estimate as f32).clamp(1.0, 3.0);
        self.estimate_calibration = ratio;
    }

    fn compaction_summary_budget(&self, discarded_tokens: usize) -> usize {
        let configured = if self.config.compact_summary_tokens > 0 {
            self.config.compact_summary_tokens
        } else {
            (discarded_tokens / SUMMARY_DISCARDED_PER_TOKEN)
                .clamp(SUMMARY_MIN_TOKENS, SUMMARY_MAX_TOKENS)
        };
        match self.config.max_tokens {
            Some(limit) => configured.min(limit as usize).max(512),
            None => configured,
        }
    }

    fn compact_threshold_tokens(&self) -> usize {
        crate::config::compact_threshold_tokens(
            self.config.context_window_tokens,
            self.config.compact_threshold,
        )
    }

    fn should_compact(&self) -> bool {
        if self.config.context_window_tokens == 0 {
            return false;
        }
        self.estimate_tokens() >= self.compact_threshold_tokens()
    }

    /// Emergency pressure check that bypasses the thrash guard.
    fn critical_compaction_due(&self) -> bool {
        if self.config.context_window_tokens == 0 {
            return false;
        }
        self.estimate_tokens()
            >= crate::config::critical_compact_threshold_tokens(self.config.context_window_tokens)
    }

    /// True when the threshold is crossed and the thrash guard allows another
    /// pass. The message count since the last compaction is the guard: a
    /// summary that did not bring the session under the threshold would
    /// otherwise re-compact on every turn.
    fn compaction_due(&mut self) -> bool {
        if !self.should_compact() {
            return false;
        }
        if let Some(at) = self.last_compaction_at {
            if self.messages.len().saturating_sub(at) < MIN_MESSAGES_BETWEEN_COMPACTIONS {
                return false;
            }
        }
        true
    }

    /// Start index of the verbatim tail: bounded by `keep_recent_tokens`, never
    /// split from the assistant message that owns a tool result, and never
    /// shorter than `keep_recent` messages.
    ///
    /// A zero token budget disables the token bound, so `keep_recent` alone
    /// decides the tail (the pre-v2 behavior).
    fn compaction_start(&self) -> Option<usize> {
        if self.messages.len() <= self.config.keep_recent.max(1) + 1 {
            return None;
        }
        let keep_at_least = self
            .messages
            .len()
            .saturating_sub(self.config.keep_recent.max(1));
        let mut start = keep_at_least;
        if self.config.keep_recent_tokens > 0 {
            let mut tokens = 0;
            let mut index = self.messages.len();
            for (position, message) in self.messages.iter().enumerate().rev() {
                tokens += Self::message_tokens(message);
                index = position;
                if tokens >= self.config.keep_recent_tokens {
                    break;
                }
            }
            start = start.min(index);
        }
        // Never split an assistant tool-call message from its tool results.
        while start > 0 && self.messages[start].role == Role::Tool {
            start -= 1;
        }
        (start > 0).then_some(start)
    }

    /// Replaces large tool outputs outside the compaction tail with a short
    /// stub and removes old image attachments. Used when a provider prefix
    /// cache cannot be replayed because mutating old messages invalidates it;
    /// cached sessions compact first instead, keeping the prefix byte-stable.
    /// Returns the estimated tokens saved.
    fn prune_old_tool_results(&mut self) -> usize {
        const KEEP_TURNS: usize = 4;
        const PRUNE_ABOVE_CHARS: usize = 2_000;
        const HEAD_CHARS: usize = 400;
        let cutoff = match self.compaction_start() {
            Some(start) => start,
            None => self.messages.len().saturating_sub(KEEP_TURNS),
        };
        let mut saved_chars = 0;
        let mut saved_image_tokens = 0;
        let mut blob_pending: Vec<(usize, usize, String)> = Vec::new();
        for (message_index, message) in self.messages[..cutoff].iter_mut().enumerate() {
            for (block_index, block) in message.blocks.iter_mut().enumerate() {
                let ContentBlock::ToolResult(result) = block else {
                    continue;
                };
                if !result.attachments.is_empty() {
                    let count = result.attachments.len();
                    saved_image_tokens += result
                        .attachments
                        .iter()
                        .map(attachment_tokens)
                        .sum::<usize>();
                    result.attachments.clear();
                    let note = if count == 1 {
                        "[image attachment pruned from request]".to_string()
                    } else {
                        format!("[{count} image attachments pruned from request]")
                    };
                    if !result.content.is_empty() {
                        result.content.push('\n');
                    }
                    result.content.push_str(&note);
                }
                if result.content.len() <= PRUNE_ABOVE_CHARS {
                    continue;
                }
                let full = std::mem::take(&mut result.content);
                let head: String = full.chars().take(HEAD_CHARS).collect();
                let blob = blob_handle(&full);
                let mut stub = format!(
                    "{head}\n… [tool output pruned: {} bytes removed from the request]",
                    full.len().saturating_sub(head.len())
                );
                match blob {
                    Some(handle) => {
                        stub.push_str(&format!(
                            "\nfull output: {handle} (read this path to inspect)"
                        ));
                    }
                    None => blob_pending.push((message_index, block_index, full.clone())),
                }
                saved_chars += full.len().saturating_sub(stub.len());
                result.content = stub;
            }
        }
        for (message_index, block_index, full) in blob_pending {
            let Some(handle) = self.store_blob(&full) else {
                continue;
            };
            if let ContentBlock::ToolResult(result) =
                &mut self.messages[message_index].blocks[block_index]
            {
                result.content.push_str(&format!(
                    "\nfull output: {handle} (read this path to inspect)"
                ));
            }
        }
        let saved = saved_chars / 4 + saved_image_tokens;
        if saved == 0 {
            return 0;
        }
        self.publish_messages();
        self.emit(AgentEvent::Notice {
            message: format!("pruned old tool output/images: ~{} tokens saved", saved),
        });
        saved
    }

    pub async fn compact_now(&mut self, cancel: &CancellationToken) -> bool {
        self.compact("manual", None, cancel).await
    }

    /// Manual compaction with an optional focus line for the summarizer.
    pub async fn compact_with_focus(
        &mut self,
        focus: Option<&str>,
        cancel: &CancellationToken,
    ) -> bool {
        self.compact("manual", focus, cancel).await
    }

    async fn compact(
        &mut self,
        reason: &str,
        focus: Option<&str>,
        cancel: &CancellationToken,
    ) -> bool {
        let Some(start) = self.compaction_start() else {
            return true;
        };
        if start == 0 {
            return true;
        }
        let tokens_before = self.estimate_tokens();
        self.emit(AgentEvent::CompactionStarted {
            reason: reason.to_string(),
        });
        let old: Vec<Message> = self.messages[..start]
            .iter()
            .map(|message| Message {
                role: message.role,
                blocks: message.blocks.clone(),
                usage: message.usage,
                stop: message.stop,
                kind: message.kind,
            })
            .collect();
        let (previous_summary, new_messages) = split_previous_summary(&old);
        let previous_clean = previous_summary
            .as_deref()
            .map(|summary| parse_file_lists(summary).0)
            .filter(|summary| !summary.trim().is_empty());
        let (read_files, modified_files) =
            collect_file_lists(previous_summary.as_deref(), &new_messages);
        let file_lists = format_file_lists(&read_files, &modified_files);
        let fallback = match &previous_clean {
            Some(previous) => format!(
                "{previous}\n\n[new messages were not summarized: {}]",
                new_messages.len()
            ),
            None => deterministic_summary(&old),
        };
        let fallback = format!("{}{file_lists}", fallback.trim_end());
        let discarded_tokens: usize = old.iter().map(Self::message_tokens).sum();
        let mut summary_usage = Usage::default();
        let summary_result = self
            .summarize_old(
                &old,
                &new_messages,
                previous_clean.as_deref(),
                focus,
                discarded_tokens,
                cancel,
                &mut summary_usage,
            )
            .await;
        self.record_compaction_usage(summary_usage);
        if cancel.is_cancelled() {
            return false;
        }
        let summary = match summary_result {
            Ok(Some(summary)) if !summary.trim().is_empty() => {
                let clean = parse_file_lists(&summary).0;
                format!("{}{file_lists}", clean.trim_end())
            }
            _ => fallback,
        };
        let summary_message = format!("{COMPACTED_SUMMARY_PREFIX}{summary}");
        let kept_count = self.messages.len().saturating_sub(start);
        if let Some(session) = self.session.as_mut() {
            if let Err(error) = session.checkpoint(&summary_message, kept_count) {
                let notice = format!(
                    "session checkpoint append failed ({}): {error}",
                    session.path().display()
                );
                self.emit(AgentEvent::Notice { message: notice });
                return false;
            }
        }
        let kept = self.messages.split_off(start);
        self.messages.clear();
        self.messages.push(Message::synthetic_user(
            MessageKind::CompactionSummary,
            summary_message,
        ));
        self.messages.extend(kept);
        // Compaction rewrote history, so the next request starts a new prefix:
        // re-pin the system prompt to the current sections instead of resending
        // updates that the summary replaced.
        self.prompt_baseline = None;
        self.prompt_sent = None;
        self.persist_prompt_state();
        self.last_compaction_at = Some(self.messages.len());
        self.compaction_count = self.compaction_count.saturating_add(1);
        if self.goal_snapshot().is_some_and(|goal| goal.is_active()) {
            self.goal_runtime.context_pending = true;
        }
        self.publish_messages();
        let tokens_after = self.estimate_tokens();
        if let Some(session) = self.session.as_mut() {
            if let Err(error) =
                session.append_compaction(reason, tokens_before, tokens_after, kept_count)
            {
                let notice = format!(
                    "session compaction record failed ({}): {error}",
                    session.path().display()
                );
                self.emit(AgentEvent::Notice { message: notice });
            }
        }
        self.emit(AgentEvent::CompactionFinished {
            before: tokens_before,
            after: tokens_after,
        });
        true
    }

    #[allow(clippy::too_many_arguments)]
    async fn summarize_old(
        &self,
        full_history: &[Message],
        old: &[Message],
        previous_summary: Option<&str>,
        focus: Option<&str>,
        discarded_tokens: usize,
        cancel: &CancellationToken,
        usage_out: &mut Usage,
    ) -> Result<Option<String>, ProviderError> {
        let chunks = transcript_chunks(old);
        if chunks.is_empty() {
            return Ok(None);
        }
        let budget = self.compaction_summary_budget(discarded_tokens);
        let detail = format!(
            "Use up to about {budget} output tokens when the discarded conversation contains that much useful detail. Prefer preserving facts over brevity."
        );
        let focus = focus.map(str::trim).filter(|focus| !focus.is_empty());
        if self.prompt_baseline.is_some() {
            match self
                .summarize_cached(
                    full_history,
                    previous_summary,
                    focus,
                    &detail,
                    budget,
                    cancel,
                    usage_out,
                )
                .await
            {
                Ok(Some(summary)) => return Ok(Some(summary)),
                Ok(None) => {}
                Err(ProviderError::Cancelled) => return Err(ProviderError::Cancelled),
                // A full-history request can overflow when manual compaction
                // runs near the window limit; fall back to chunked transcripts.
                Err(_) => {}
            }
        }
        let mut previous = previous_summary.map(str::to_string);
        let mut summary_out = None;
        for chunk in chunks {
            let system = if previous.is_some() {
                COMPACTION_UPDATE_SYSTEM_PROMPT
            } else {
                COMPACTION_SYSTEM_PROMPT
            };
            let prompt = match (previous.as_deref(), focus) {
                (Some(previous), Some(focus)) => format!(
                    "Keep details relevant to: {focus}\n\nThe messages below are NEW conversation messages to incorporate into the existing summary provided in <previous-summary> tags.\n\n<previous-summary>\n{previous}\n</previous-summary>\n\n{detail}\n\n{chunk}"
                ),
                (Some(previous), None) => format!(
                    "The messages below are NEW conversation messages to incorporate into the existing summary provided in <previous-summary> tags.\n\n<previous-summary>\n{previous}\n</previous-summary>\n\n{detail}\n\n{chunk}"
                ),
                (None, Some(focus)) => format!(
                    "Summarize this conversation. Keep details relevant to: {focus}\n\n{detail}\n\n{chunk}"
                ),
                (None, None) => format!("Summarize this conversation:\n\n{detail}\n\n{chunk}"),
            };
            let request = CompletionRequest {
                model: self.config.model.clone(),
                system: Some(system.to_string()),
                messages: vec![Message::user(prompt)],
                tools: Vec::new(),
                max_tokens: Some(budget as u32),
                temperature: Some(0.0),
                reasoning_effort: Some("off".to_string()),
                json_mode: false,
                prompt_cache_key: self.prompt_cache_key(),
            };
            let Some(summary) = self.stream_summary(request, cancel, usage_out).await? else {
                return Ok(None);
            };
            previous = Some(summary.clone());
            summary_out = Some(summary);
        }
        Ok(summary_out)
    }

    /// Summarizes by replaying the session's own prompt prefix (stable system
    /// prompt, same tool catalog, same history messages) so provider prefix
    /// caching serves the bulky history at the cached-input rate. Only the
    /// trailing summary instruction is uncached.
    #[allow(clippy::too_many_arguments)]
    async fn summarize_cached(
        &self,
        history: &[Message],
        previous_summary: Option<&str>,
        focus: Option<&str>,
        detail: &str,
        budget: usize,
        cancel: &CancellationToken,
        usage_out: &mut Usage,
    ) -> Result<Option<String>, ProviderError> {
        let Some(baseline) = self.prompt_baseline.as_ref() else {
            return Ok(None);
        };
        let rules = if previous_summary.is_some() {
            COMPACTION_UPDATE_SYSTEM_PROMPT
        } else {
            COMPACTION_SYSTEM_PROMPT
        };
        let mut prompt = String::from(
            "The conversation above is the history to compact into a context checkpoint for another LLM that will continue the work.\n\n",
        );
        prompt.push_str(rules);
        prompt.push_str("\n\n");
        if previous_summary.is_some() {
            prompt.push_str(
                "The conversation starts with the existing summary; preserve its facts while updating it with the later messages.\n\n",
            );
        }
        if let Some(focus) = focus {
            prompt.push_str(&format!("Keep details relevant to: {focus}\n\n"));
        }
        prompt.push_str(detail);
        prompt.push_str("\n\nDo not call any tools; reply only with the summary text.");
        let mut messages = provider_messages(history);
        messages.push(Message::user(prompt));
        let max_tokens =
            if self.config.reasoning_effort.as_deref() == Some(crate::models::VARIANT_OFF) {
                budget
            } else {
                budget.saturating_add(SUMMARY_REASONING_HEADROOM)
            };
        let request = CompletionRequest {
            model: self.config.model.clone(),
            system: Some(baseline.render()),
            messages,
            tools: self.request_tool_specs(),
            max_tokens: Some(max_tokens as u32),
            // Keep cache-relevant request fields identical to ordinary turns;
            // only the output limit changes for the summary budget.
            temperature: self.config.temperature,
            reasoning_effort: self.config.reasoning_effort.clone(),
            json_mode: false,
            prompt_cache_key: self.prompt_cache_key(),
        };
        self.stream_summary(request, cancel, usage_out).await
    }

    async fn stream_summary(
        &self,
        request: CompletionRequest,
        cancel: &CancellationToken,
        usage_out: &mut Usage,
    ) -> Result<Option<String>, ProviderError> {
        let stream_fut = self.provider.stream(request, cancel.clone());
        let mut stream = tokio::select! {
            _ = cancel.cancelled() => return Err(ProviderError::Cancelled),
            result = stream_fut => result?,
        };
        let mut summary = String::new();
        let mut stop = StopReason::Stop;
        let mut chunk_usage = Usage::default();
        let mut saw_done = false;
        let mut saw_tool_call = false;
        loop {
            tokio::select! {
                _ = cancel.cancelled() => {
                    usage_out.merge(chunk_usage);
                    return Err(ProviderError::Cancelled);
                }
                item = stream.next() => match item {
                    Some(Ok(ProviderEvent::Text(delta))) => summary.push_str(&delta),
                    Some(Ok(ProviderEvent::ToolCallDelta { .. })) => saw_tool_call = true,
                    Some(Ok(ProviderEvent::Usage(usage))) => {
                        chunk_usage = crate::models::with_estimated_cost(
                            &self.provider.resolved_name(),
                            &self.config.model,
                            usage,
                        );
                    }
                    Some(Ok(ProviderEvent::Done { stop: done })) => {
                        stop = done;
                        saw_done = true;
                        break;
                    }
                    None => break,
                    Some(Ok(_)) => {}
                    Some(Err(error)) => {
                        usage_out.merge(chunk_usage);
                        return Err(error);
                    }
                }
            }
        }
        usage_out.merge(chunk_usage);
        // A tool call or a truncated/empty stream is not a usable summary.
        if !saw_done || stop == StopReason::Length || saw_tool_call || summary.trim().is_empty() {
            return Ok(None);
        }
        Ok(Some(summary))
    }

    /// Approves all calls first, then runs consecutive parallel-safe tools
    /// concurrently while writes/exec stay serial barriers. Results are
    /// appended in assistant source order.
    async fn execute_tool_batch(
        &mut self,
        calls: Vec<ToolCall>,
        cancel: &CancellationToken,
    ) -> bool {
        let call_list = calls.clone();
        let mut outcomes: Vec<Option<CallOutcome>> = (0..calls.len()).map(|_| None).collect();
        let mut ready = Vec::new();

        for (index, call) in calls.into_iter().enumerate() {
            if cancel.is_cancelled() {
                break;
            }
            if index > 0 && self.has_steering() {
                for later in index..call_list.len() {
                    if outcomes[later].is_none() {
                        outcomes[later] =
                            Some(error_outcome(&call_list[later], "not executed: steered"));
                    }
                }
                break;
            }
            let tool = match self.tools.get(&call.name) {
                Some(tool) => tool,
                None => {
                    outcomes[index] =
                        Some(error_outcome(&call, format!("unknown tool: {}", call.name)));
                    continue;
                }
            };
            let tool_active = self.active_tools.contains(call.name.as_ref())
                || (call.name.as_ref() == "plan" && self.approver.is_plan_mode());
            if !tool_active {
                outcomes[index] = Some(error_outcome(
                    &call,
                    format!("tool not active: {}; use tool_search first", call.name),
                ));
                continue;
            }
            let mut args = match parse_arguments(&call.arguments) {
                Ok(args) => args,
                Err(error) => {
                    outcomes[index] = Some(error_outcome(&call, error.to_string()));
                    continue;
                }
            };
            coerce_tool_arguments(&tool.schema(), &mut args);
            if let Err(error) = tool.preflight(&self.tool_context, &args) {
                outcomes[index] = Some(error_outcome(&call, error.to_string()));
                continue;
            }
            let review = tool.review(&args).unwrap_or_else(|error| {
                ToolReview::new(preview_tool_call(&call.name, &args), RiskLevel::Confirm)
                    .with_details(error.to_string())
            });
            self.emit(AgentEvent::ToolStarted {
                call_id: call.id.clone(),
                name: call.name.clone(),
                preview: truncate(&review.summary, 200),
            });

            let pre_hook = run_hooks(
                &self.config.hooks,
                HookEvent::PreToolUse,
                serde_json::json!({
                    "tool": call.name.as_ref(),
                    "args": args,
                    "summary": review.summary,
                    "cwd": self.tool_context.cwd().display().to_string(),
                }),
                self.tool_context.cwd(),
                cancel,
            )
            .await;
            self.emit_hook_outcome(&pre_hook);
            if let Some(reason) = pre_hook.denied {
                outcomes[index] = Some(error_outcome(&call, format!("denied by hook: {reason}")));
                continue;
            }

            if review.risk == RiskLevel::Catastrophic {
                let reason = review
                    .details
                    .unwrap_or_else(|| "catastrophic command".to_string());
                outcomes[index] = Some(error_outcome(&call, format!("blocked: {reason}")));
                continue;
            }

            let request = ApprovalRequest {
                tool: call.name.to_string(),
                tier: tool.tier(),
                protected: is_protected_write(&call.name, &args)
                    || is_protected_resolved_write(&self.tool_context, &call.name, &args),
                risk: review.risk,
                args: args.clone(),
                summary: review.summary,
                context: self.review_context(),
            };
            let outcome = tokio::select! {
                _ = cancel.cancelled() => ApprovalOutcome::deny("approval cancelled"),
                decision = self.approver.approve(request, cancel.clone()) => decision,
            };
            if let Some(usage) = outcome.usage {
                self.record_review_usage(usage);
            }
            if !outcome.is_allowed() {
                let reason = outcome
                    .reason
                    .unwrap_or_else(|| "denied by user".to_string());
                let message = if reason.starts_with("denied") {
                    reason
                } else {
                    format!("denied: {reason}")
                };
                outcomes[index] = Some(error_outcome(&call, message));
                continue;
            }
            ready.push(PreparedCall {
                index,
                call,
                tool,
                args,
            });
        }

        if cancel.is_cancelled() {
            fill_cancelled(&mut outcomes, &call_list);
            self.record_outcomes(outcomes);
            return true;
        }

        let mut parallel_group: Vec<PreparedCall> = Vec::new();
        let mut steered_skip = false;
        for prepared in ready {
            if steered_skip {
                outcomes[prepared.index] =
                    Some(error_outcome(&prepared.call, "not executed: steered"));
                continue;
            }
            if prepared.tool.parallel_safe() {
                parallel_group.push(prepared);
                continue;
            }
            if !parallel_group.is_empty() {
                self.run_parallel_group(std::mem::take(&mut parallel_group), &mut outcomes, cancel)
                    .await;
                if self.has_steering() {
                    steered_skip = true;
                    outcomes[prepared.index] =
                        Some(error_outcome(&prepared.call, "not executed: steered"));
                    continue;
                }
            }
            let started = Instant::now();
            let result = prepared
                .tool
                .execute(&self.tool_context, prepared.args, cancel.clone())
                .await;
            let duration_ms = started.elapsed().as_millis().min(u64::MAX as u128) as u64;
            outcomes[prepared.index] =
                Some(outcome_from_result(prepared.call, result, duration_ms));
            if self.has_steering() {
                steered_skip = true;
            }
        }
        if !parallel_group.is_empty() {
            if steered_skip {
                for prepared in parallel_group {
                    outcomes[prepared.index] =
                        Some(error_outcome(&prepared.call, "not executed: steered"));
                }
            } else {
                self.run_parallel_group(parallel_group, &mut outcomes, cancel)
                    .await;
            }
        }

        if cancel.is_cancelled() {
            fill_cancelled(&mut outcomes, &call_list);
        }
        for (index, outcome) in outcomes.iter_mut().enumerate() {
            if outcome.is_none() {
                let call = &call_list[index];
                *outcome = Some(error_outcome(call, "tool task did not return"));
            }
        }
        if !self.config.hooks.post_tool_use.is_empty() && !cancel.is_cancelled() {
            for outcome in outcomes.iter_mut().flatten() {
                let post = run_hooks(
                    &self.config.hooks,
                    HookEvent::PostToolUse,
                    serde_json::json!({
                        "tool": outcome.call.name.as_ref(),
                        "call_id": outcome.call.id.as_ref(),
                        "summary": outcome.summary,
                        "is_error": outcome.is_error,
                        "content": truncate(&outcome.content, 4000),
                        "cwd": self.tool_context.cwd().display().to_string(),
                    }),
                    self.tool_context.cwd(),
                    cancel,
                )
                .await;
                self.emit_hook_outcome(&post);
                if let Some(reason) = post.denied {
                    append_line(&mut outcome.trailer, &format!("[post hook: {reason}]"));
                }
            }
        }
        self.record_outcomes(outcomes);
        cancel.is_cancelled()
    }

    /// Runs one contiguous run of parallel-safe calls concurrently. Callers
    /// flush these groups in source order so serial tools stay barriers.
    async fn run_parallel_group(
        &self,
        group: Vec<PreparedCall>,
        outcomes: &mut [Option<CallOutcome>],
        cancel: &CancellationToken,
    ) {
        let mut set = JoinSet::new();
        for prepared in group {
            let context = self.tool_context.clone();
            let tool_cancel = cancel.clone();
            set.spawn(async move {
                let started = Instant::now();
                let result = prepared
                    .tool
                    .execute(&context, prepared.args, tool_cancel)
                    .await;
                let duration_ms = started.elapsed().as_millis().min(u64::MAX as u128) as u64;
                (prepared.index, prepared.call, result, duration_ms)
            });
        }
        while let Some(joined) = set.join_next().await {
            match joined {
                Ok((index, call, result, duration_ms)) => {
                    outcomes[index] = Some(outcome_from_result(call, result, duration_ms));
                }
                Err(error) => {
                    eprintln!("parallel tool task failed: {error}");
                }
            }
        }
    }

    /// Surfaces peer file changes recorded by the shared workspace tracker.
    /// Notices arrive between tool turns so the model can account for them
    /// while working, matching the optimistic coordination used by other agents.
    fn inject_workspace_notices(&mut self) {
        let notices = self.tool_context.take_workspace_notices();
        if notices.is_empty() {
            return;
        }
        let body = format!(
            "[workspace notice]\n{}\nTake changed files into account before editing; keep going with your assigned task.",
            notices.join("\n")
        );
        self.emit(AgentEvent::Notice {
            message: format!("workspace update:\n{}", notices.join("\n")),
        });
        self.append(Message::synthetic_user(
            MessageKind::WorkspaceNotice,
            Arc::from(body),
        ));
    }

    fn record_outcomes(&mut self, outcomes: Vec<Option<CallOutcome>>) {
        for outcome in outcomes.into_iter().flatten() {
            let CallOutcome {
                call,
                content,
                trailer,
                summary,
                is_error,
                full,
                duration_ms,
                usage,
                activate,
                ui,
                attachments,
            } = outcome;
            for name in activate {
                self.activate_tool(&name);
            }
            let attachment_modalities = attachments
                .iter()
                .map(AttachmentBlock::modality)
                .collect::<Vec<_>>();
            self.note_goal_tool_outcome(&call, is_error, &summary, &content);
            let content = self.record_tool_result(
                &call,
                content,
                trailer,
                is_error,
                full,
                usage,
                duration_ms,
                attachments,
            );
            self.emit(AgentEvent::ToolOutput {
                call_id: call.id.clone(),
                content,
            });
            self.emit(AgentEvent::ToolFinished {
                call_id: call.id.clone(),
                ok: !is_error,
                summary,
                duration_ms,
                usage,
                ui,
                attachment_modalities,
            });
        }
        self.sync_goal_after_tools();
        self.sync_todos();
    }

    fn activate_tool(&mut self, name: &str) {
        if !self.active_tools.insert(name.to_string()) {
            return;
        }
        if let Some(spec) = self.tools.spec(name) {
            // Append rather than re-sort: existing tool schema bytes stay a
            // stable provider prefix when a lazy MCP tool is discovered mid-session.
            self.tool_specs.push(spec);
        }
        if let Some(session) = self.session.as_mut() {
            if let Err(error) = session.record_tool_change(&[name.to_string()], &[]) {
                let message = format!(
                    "session tool set append failed ({}): {error}",
                    session.path().display()
                );
                self.emit(AgentEvent::Notice { message });
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn record_tool_result(
        &mut self,
        call: &ToolCall,
        content: String,
        trailer: String,
        is_error: bool,
        full: Option<String>,
        usage: Option<Usage>,
        duration_ms: u64,
        attachments: Vec<AttachmentBlock>,
    ) -> String {
        let (attachments, notes) = self.dedupe_tool_attachments(attachments);
        let mut trailer = trailer;
        for note in notes {
            if !trailer.is_empty() {
                trailer.push('\n');
            }
            trailer.push_str(&note);
        }

        let fitted = fit_tool_body(&content, self.tool_context.output_budget());
        let fitted_len = fitted.body.len();
        let truncated = fitted.truncated;
        let mut result = fitted.body;

        // One budgeted body (with its middle omitted-count marker), then
        // never-cut trailers, then the blob handle.
        if !trailer.is_empty() {
            append_line(&mut result, &trailer);
        }
        let spill: Option<&str> = match full.as_deref() {
            Some(full) if full.len() > fitted_len => Some(full),
            _ if truncated => Some(content.as_str()),
            _ => None,
        };
        if let Some(full) = spill {
            if let Some(handle) = self.store_blob(full) {
                append_line(
                    &mut result,
                    &format!("[full output: {handle} (read this path to inspect)]"),
                );
            }
        }

        self.append_timed(
            Message::tool(ToolResult {
                call_id: call.id.clone(),
                content: result.clone(),
                is_error,
                usage,
                attachments,
            }),
            Some(duration_ms),
        );
        result
    }

    fn store_blob(&self, content: &str) -> Option<String> {
        let dir = self.tool_context.blob_dir();
        crate::storage::private_dir(dir).ok()?;
        let hash = blake3::hash(content.as_bytes()).to_hex().to_string();
        let path = dir.join(&hash);
        match crate::storage::write_private_new_file(&path, content.as_bytes()) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                let meta = std::fs::symlink_metadata(&path).ok()?;
                if !meta.file_type().is_file() {
                    return None;
                }
            }
            Err(_) => return None,
        }
        Some(format!("blob://{hash}"))
    }

    /// Drops attachments whose bytes are already present in the transcript so
    /// re-reading the same image/PDF does not resend it on every request. The
    /// tool content gets a visible note instead.
    fn dedupe_tool_attachments(
        &self,
        attachments: Vec<AttachmentBlock>,
    ) -> (Vec<AttachmentBlock>, Vec<String>) {
        if attachments.is_empty() {
            return (attachments, Vec::new());
        }
        let (kept, notes) = {
            let existing: Vec<(&str, &str)> = self
                .messages
                .iter()
                .flat_map(|message| {
                    message
                        .attachments()
                        .map(|attachment| (attachment.mime.as_ref(), attachment.data.as_ref()))
                        .chain(message.tool_results().flat_map(|result| {
                            result.attachments.iter().map(|attachment| {
                                (attachment.mime.as_ref(), attachment.data.as_ref())
                            })
                        }))
                })
                .collect();
            let mut kept: Vec<AttachmentBlock> = Vec::with_capacity(attachments.len());
            let mut notes = Vec::new();
            for attachment in attachments {
                let duplicated = existing.iter().any(|(mime, data)| {
                    *mime == attachment.mime.as_ref() && *data == attachment.data.as_ref()
                }) || kept
                    .iter()
                    .any(|other| other.mime == attachment.mime && other.data == attachment.data);
                if duplicated {
                    notes.push(format!(
                        "[{} already attached earlier in this conversation; not re-sent]",
                        attachment.modality().label()
                    ));
                } else {
                    kept.push(attachment);
                }
            }
            (kept, notes)
        };
        (kept, notes)
    }
}

fn outcome_from_result(
    call: ToolCall,
    result: Result<crate::tool::ToolOutput, ToolError>,
    duration_ms: u64,
) -> CallOutcome {
    match result {
        Ok(output) => CallOutcome {
            call,
            content: output.content,
            trailer: output.trailer,
            summary: output.summary,
            is_error: output.is_error,
            full: output.full,
            duration_ms,
            usage: output.usage,
            activate: output.activate,
            ui: output.ui,
            attachments: output.attachments,
        },
        Err(ToolError::Cancelled) => error_outcome(&call, "cancelled"),
        Err(error) => error_outcome(&call, error.to_string()),
    }
}

fn error_outcome(call: &ToolCall, content: impl Into<String>) -> CallOutcome {
    let content = content.into();
    CallOutcome {
        call: call.clone(),
        summary: content.clone(),
        content,
        trailer: String::new(),
        is_error: true,
        full: None,
        duration_ms: 0,
        usage: None,
        activate: Vec::new(),
        ui: None,
        attachments: Vec::new(),
    }
}

fn fill_cancelled(outcomes: &mut [Option<CallOutcome>], calls: &[ToolCall]) {
    for (index, outcome) in outcomes.iter_mut().enumerate() {
        if outcome.is_none() {
            *outcome = Some(error_outcome(&calls[index], "cancelled"));
        }
    }
}

fn preview_tool_call(_name: &str, args: &serde_json::Value) -> String {
    truncate(&args.to_string(), 160)
}

fn request_prefix_fingerprint(
    model: &str,
    system: Option<&str>,
    tools: &[crate::tool::ToolSpec],
) -> String {
    let mut hasher = blake3::Hasher::new();
    hasher.update(model.as_bytes());
    hasher.update(b"\0");
    hasher.update(system.unwrap_or("").as_bytes());
    hasher.update(b"\0");
    for tool in tools {
        hasher.update(tool.name.as_bytes());
        hasher.update(b"\0");
        hasher.update(tool.description.as_bytes());
        hasher.update(b"\0");
        hasher.update(tool.parameters.to_string().as_bytes());
        hasher.update(b"\0");
    }
    hasher.finalize().to_hex().to_string()
}

/// Usage to resume with. New-format sessions carry explicit `Usage` records
/// and an authoritative cumulative total; older logs only have subagent
/// records, so the active branch's messages supply the rest.
fn restored_usage(session: Option<&Session>, messages: &[Message]) -> Usage {
    let Some(session) = session else {
        return conversation_usage(messages).0;
    };
    if session.has_usage_records() {
        return session.total_usage();
    }
    let mut usage = conversation_usage(messages).0;
    usage.merge(session.total_usage());
    usage
}

fn context_targets(calls: &[ToolCall], cwd: &Path) -> Vec<std::path::PathBuf> {
    let mut targets = Vec::new();
    for call in calls {
        if !matches!(
            call.name.as_ref(),
            "read" | "write" | "edit" | "grep" | "glob"
        ) {
            continue;
        }
        let Ok(args) = parse_arguments(&call.arguments) else {
            continue;
        };
        let Some(path) = args.get("path").and_then(Value::as_str) else {
            continue;
        };
        if path.is_empty() || path.starts_with("blob://") {
            continue;
        }
        let path = Path::new(path);
        targets.push(if path.is_absolute() {
            path.to_path_buf()
        } else {
            cwd.join(path)
        });
    }
    targets
}

/// Latest tool calls for the reviewer, newest last. Assistant prose and tool
/// results stay out so the reviewer judges actions, not the model's framing.
fn recent_tool_actions(messages: &[Message], limit: usize) -> Vec<String> {
    let mut actions = VecDeque::with_capacity(limit);
    for message in messages {
        for call in message.tool_calls() {
            if actions.len() == limit {
                actions.pop_front();
            }
            actions.push_back(review_tool_action(call));
        }
    }
    actions.into()
}

fn review_tool_action(call: &ToolCall) -> String {
    let detail = match parse_arguments(&call.arguments) {
        Ok(args) => match call.name.as_ref() {
            "bash" => args
                .get("command")
                .and_then(Value::as_str)
                .map(str::to_string),
            "write" | "edit" => args.get("path").and_then(Value::as_str).map(str::to_string),
            _ => Some(args.to_string()),
        },
        Err(_) => Some(call.arguments.to_string()),
    };
    match detail.filter(|detail| !detail.trim().is_empty()) {
        Some(detail) => format!("{}({})", call.name, truncate(&detail, 600)),
        None => call.name.to_string(),
    }
}

/// Cheap pre-request token estimate for an attachment. The provider-reported
/// `usage.input` replaces it after the first answered turn.
fn attachment_tokens(attachment: &AttachmentBlock) -> usize {
    match attachment.modality() {
        Modality::Image => {
            let width = f64::from(attachment.width.unwrap_or(1024).max(1));
            let height = f64::from(attachment.height.unwrap_or(1024).max(1));
            let tiles = (width / 512.0).ceil().max(1.0) * (height / 512.0).ceil().max(1.0);
            (tiles * 170.0 + 85.0).round() as usize
        }
        _ => 1000,
    }
}

/// Returns the first `blob://<hash>` handle in `text`, if any.
fn blob_handle(text: &str) -> Option<String> {
    let position = text.find("blob://")?;
    let tail = &text[position..];
    let hash: String = tail["blob://".len()..].chars().take(64).collect();
    hash.chars()
        .all(|ch| ch.is_ascii_hexdigit())
        .then(|| format!("blob://{hash}"))
}

fn append_line(out: &mut String, line: &str) {
    if !out.is_empty() && !out.ends_with('\n') {
        out.push('\n');
    }
    out.push_str(line);
}

fn truncate(text: &str, max: usize) -> String {
    if text.len() <= max {
        return text.to_string();
    }
    let mut end = max;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…", &text[..end])
}

const TRANSCRIPT_LIMIT_BYTES: usize = 80_000;
#[cfg(test)]
const TRANSCRIPT_TRUNCATED_MARKER: &str = "[earlier transcript truncated]\n";

fn render_message(message: &Message) -> String {
    let role = match message.role {
        Role::System => "system",
        Role::User => "user",
        Role::Assistant => "assistant",
        Role::Tool => "tool",
    };
    let mut out = String::new();
    out.push_str(role);
    out.push_str(": ");
    out.push_str(&truncate(&message.text(), 2000));
    out.push('\n');
    for (index, attachment) in message.attachments().enumerate() {
        out.push_str(&format!(
            "[attachment {}: {}]\n",
            index + 1,
            attachment.card_label()
        ));
    }
    for call in message.tool_calls() {
        out.push_str(&format!(
            "tool_call {} {}\n",
            call.name,
            truncate(&call.arguments, 500)
        ));
    }
    for result in message.tool_results() {
        out.push_str(&format!(
            "tool_result: {}\n",
            truncate(&result.content, 2000)
        ));
        for (index, attachment) in result.attachments.iter().enumerate() {
            out.push_str(&format!(
                "[attachment {}: {}]\n",
                index + 1,
                attachment.card_label()
            ));
        }
    }
    out
}

fn tail_truncate(text: &str, max: usize) -> String {
    if text.len() <= max {
        return text.to_string();
    }
    let mut start = text.len() - max;
    while !text.is_char_boundary(start) {
        start += 1;
    }
    text[start..].to_string()
}

#[cfg(test)]
fn render_transcript(messages: &[Message]) -> String {
    let blocks: Vec<String> = messages.iter().map(render_message).collect();
    let total: usize = blocks.iter().map(String::len).sum();
    if total <= TRANSCRIPT_LIMIT_BYTES {
        return blocks.concat();
    }
    let budget = TRANSCRIPT_LIMIT_BYTES - TRANSCRIPT_TRUNCATED_MARKER.len();
    let mut start = blocks.len();
    let mut kept = 0usize;
    while start > 0 {
        let len = blocks[start - 1].len();
        if kept > 0 && kept + len > budget {
            break;
        }
        kept += len;
        start -= 1;
        if kept >= budget {
            break;
        }
    }
    let mut body = blocks[start..].concat();
    if body.len() > budget {
        body = tail_truncate(&body, budget);
    }
    format!("{TRANSCRIPT_TRUNCATED_MARKER}{body}")
}

fn transcript_chunks(messages: &[Message]) -> Vec<String> {
    let mut chunks = Vec::new();
    let mut current = String::new();
    for message in messages {
        let rendered = render_message(message);
        if rendered.len() > TRANSCRIPT_LIMIT_BYTES {
            if !current.is_empty() {
                chunks.push(std::mem::take(&mut current));
            }
            chunks.push(tail_truncate(&rendered, TRANSCRIPT_LIMIT_BYTES));
            continue;
        }
        if !current.is_empty() && current.len() + rendered.len() > TRANSCRIPT_LIMIT_BYTES {
            chunks.push(std::mem::take(&mut current));
        }
        current.push_str(&rendered);
    }
    if !current.is_empty() {
        chunks.push(current);
    }
    chunks
}

/// Drops empty assistant placeholders left by aborted or empty provider turns.
/// OpenAI-compatible providers reject assistant messages with no content blocks.
pub fn normalized_messages(messages: &[Message]) -> Vec<Message> {
    provider_messages(messages)
}

fn provider_messages(messages: &[Message]) -> Vec<Message> {
    let mut out = Vec::with_capacity(messages.len());
    let mut index = 0;
    while index < messages.len() {
        let message = &messages[index];
        if message.role == Role::Assistant && message.blocks.is_empty() {
            index += 1;
            continue;
        }
        if message.role == Role::Assistant && message.tool_calls().next().is_some() {
            let call_ids: HashSet<String> = message
                .tool_calls()
                .map(|call| call.id.to_string())
                .collect();
            let mut end = index + 1;
            let mut result_ids = HashSet::new();
            while end < messages.len() && messages[end].role == Role::Tool {
                for result in messages[end].tool_results() {
                    result_ids.insert(result.call_id.to_string());
                }
                end += 1;
            }
            if call_ids.iter().all(|id| result_ids.contains(id)) {
                out.push(message.clone());
                for tool_message in &messages[index + 1..end] {
                    if tool_message
                        .tool_results()
                        .all(|result| call_ids.contains(result.call_id.as_ref()))
                    {
                        out.push(tool_message.clone());
                    }
                }
            }
            index = end;
            continue;
        }
        if message.role == Role::Tool {
            index += 1;
            continue;
        }
        out.push(message.clone());
        index += 1;
    }
    out
}

const COMPACTION_SYSTEM_PROMPT: &str = "You summarize coding-agent conversation history into a detailed context checkpoint that another LLM will use to continue the work without repeating research.\n\nUse these sections in order:\n## Goal\n## Constraints & Preferences\n## Progress\n### Done\n### In Progress\n### Blocked\n## Key Decisions\n## Critical Context\n## Next Steps\n\nRules:\n- Preserve the user's actual requests, constraints, and preferences, including unanswered questions.\n- If an active session goal is present, preserve its full objective verbatim under ## Goal.\n- Preserve exact file paths and line references (path:line), working URLs, exact commands and command results, error messages, and unresolved errors.\n- Record decisions with their rationale, failed approaches that should not be retried, and open or unfinished work.\n- Include concrete technical details (code snippets, signatures, config values, relevant outputs) needed to continue.\n- Be complete rather than terse; omit filler and repetition, not facts.\n- Do not invent details. Do not include <read-files> or <modified-files> tags; the harness appends file lists.";

const COMPACTION_UPDATE_SYSTEM_PROMPT: &str = "You update an existing structured context checkpoint summary for another LLM to continue the work.\n\nRules:\n- Preserve all existing information from the previous summary.\n- Add new progress, decisions, and context from the new messages.\n- Move completed items from In Progress to Done; update Blocked and Next Steps.\n- Preserve the user's actual requests, constraints, and preferences, including unanswered questions.\n- If an active session goal is present, preserve its full objective verbatim under ## Goal.\n- Preserve exact file paths and line references (path:line), working URLs, exact commands and command results, error messages, and unresolved errors.\n- Record decisions with their rationale, failed approaches that should not be retried, and open or unfinished work.\n- Include concrete technical details (code snippets, signatures, config values, relevant outputs) needed to continue.\n- Be complete rather than terse; omit filler and repetition, not facts.\n- Remove items only when they are clearly no longer relevant.\n- Do not invent details.\n\nUse these sections in order:\n## Goal\n## Constraints & Preferences\n## Progress\n### Done\n### In Progress\n### Blocked\n## Key Decisions\n## Critical Context\n## Next Steps\n\nDo not include <read-files> or <modified-files> tags; the harness appends file lists.";

fn split_previous_summary(messages: &[Message]) -> (Option<String>, Vec<Message>) {
    let mut previous = None;
    let mut rest = Vec::with_capacity(messages.len());
    for message in messages {
        if previous.is_none() && message.role == Role::User {
            if let Some(summary) = message.text().strip_prefix(COMPACTED_SUMMARY_PREFIX) {
                previous = Some(summary.to_string());
                continue;
            }
        }
        rest.push(message.clone());
    }
    (previous, rest)
}

fn take_tagged_lines(text: &str, open: &str, close: &str, out: &mut Vec<String>) -> String {
    let mut rest = text.to_string();
    while let Some(start) = rest.find(open) {
        let after = start + open.len();
        let Some(relative_end) = rest[after..].find(close) else {
            break;
        };
        let end = after + relative_end;
        for line in rest[after..end].lines() {
            let line = line.trim();
            if !line.is_empty() {
                out.push(line.to_string());
            }
        }
        let tail = end + close.len();
        rest.replace_range(start..tail, "");
    }
    rest
}

fn parse_file_lists(summary: &str) -> (String, Vec<String>, Vec<String>) {
    let mut read = Vec::new();
    let mut modified = Vec::new();
    let mut rest = summary.to_string();
    rest = take_tagged_lines(&rest, "<read-files>", "</read-files>", &mut read);
    rest = take_tagged_lines(
        &rest,
        "<modified-files>",
        "</modified-files>",
        &mut modified,
    );
    (rest.trim().to_string(), read, modified)
}

fn collect_file_lists(
    previous_summary: Option<&str>,
    messages: &[Message],
) -> (Vec<String>, Vec<String>) {
    let mut read = BTreeSet::new();
    let mut modified = BTreeSet::new();
    if let Some(previous) = previous_summary {
        let (_, previous_read, previous_modified) = parse_file_lists(previous);
        read.extend(previous_read);
        modified.extend(previous_modified);
    }
    for message in messages {
        for call in message.tool_calls() {
            let Ok(args) = parse_arguments(&call.arguments) else {
                continue;
            };
            let Some(path) = args
                .get("path")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|path| !path.is_empty())
            else {
                continue;
            };
            match call.name.as_ref() {
                "read" => {
                    read.insert(path.to_string());
                }
                "write" | "edit" => {
                    modified.insert(path.to_string());
                }
                _ => {}
            }
        }
    }
    for path in &modified {
        read.remove(path);
    }
    (read.into_iter().collect(), modified.into_iter().collect())
}

fn format_file_lists(read: &[String], modified: &[String]) -> String {
    if read.is_empty() && modified.is_empty() {
        return String::new();
    }
    let mut out = String::new();
    if !read.is_empty() {
        out.push_str("\n\n<read-files>\n");
        out.push_str(&read.join("\n"));
        out.push_str("\n</read-files>");
    }
    if !modified.is_empty() {
        out.push_str("\n\n<modified-files>\n");
        out.push_str(&modified.join("\n"));
        out.push_str("\n</modified-files>");
    }
    out
}

fn deterministic_summary(messages: &[Message]) -> String {
    let last_user = messages
        .iter()
        .rev()
        .find(|message| message.role == Role::User)
        .map(|message| {
            let text = message.text();
            if text.trim().is_empty() && message.attachments().next().is_some() {
                "[attachment]".to_string()
            } else {
                truncate(&text, 2000)
            }
        })
        .unwrap_or_default();
    format!(
        "Earlier conversation ({} messages) was compacted. Last recorded user intent: {}",
        messages.len(),
        last_user
    )
}

const TITLE_SYSTEM: &str = "You name coding sessions. Return only a concise 3-6 word title, without quotes, punctuation, or explanation, at most 60 characters. Use the first user message to infer the task and write the title in the same language as that message.";

fn sanitize_title(raw: &str) -> String {
    let line = raw
        .lines()
        .find(|line| !line.trim().is_empty())
        .unwrap_or("");
    let trimmed = line
        .trim()
        .trim_matches(|ch: char| matches!(ch, '"' | '\'' | '`' | '#' | '*'));
    let trimmed = trimmed.trim_end_matches(['.', '!', ':', ',', ';']);
    trimmed
        .chars()
        .take(60)
        .collect::<String>()
        .trim()
        .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::approval::ApprovalPolicy;
    use crate::provider::{CompletionRequest, Provider, ProviderError, ProviderEvent};
    use crate::review::ReviewContext;
    use crate::tool::{Tool, ToolOutput, ToolTier};
    use futures_util::stream::{self, BoxStream};
    use serde_json::json;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::sync::mpsc;

    type RecordedRequest = (Option<String>, Vec<Message>);

    fn prompt_update_text(messages: &[Message]) -> String {
        let message = messages.last().expect("messages");
        assert_eq!(message.kind, Some(MessageKind::PromptUpdate));
        assert_eq!(message.role, Role::User);
        assert!(message.is_synthetic());
        let text = message.text();
        assert!(
            text.starts_with("[System prompt update]"),
            "unexpected prompt update: {text}"
        );
        text
    }

    struct ImmediateProvider;

    #[async_trait::async_trait]
    impl Provider for ImmediateProvider {
        fn name(&self) -> &str {
            "immediate-test"
        }

        async fn stream(
            &self,
            _request: CompletionRequest,
            _cancel: CancellationToken,
        ) -> Result<BoxStream<'static, Result<ProviderEvent, ProviderError>>, ProviderError>
        {
            Ok(Box::pin(stream::iter(vec![
                Ok(ProviderEvent::Text(Arc::from("ok"))),
                Ok(ProviderEvent::Done {
                    stop: StopReason::Stop,
                }),
            ])))
        }
    }

    struct CancelledProvider;

    #[async_trait::async_trait]
    impl Provider for CancelledProvider {
        fn name(&self) -> &str {
            "cancelled-test"
        }

        async fn stream(
            &self,
            _request: CompletionRequest,
            _cancel: CancellationToken,
        ) -> Result<BoxStream<'static, Result<ProviderEvent, ProviderError>>, ProviderError>
        {
            Err(ProviderError::Cancelled)
        }
    }

    struct SystemProvider {
        systems: Arc<Mutex<Vec<Option<String>>>>,
    }

    struct PromptRecordingProvider {
        name: &'static str,
        requests: Arc<Mutex<Vec<RecordedRequest>>>,
        reply: &'static str,
    }

    #[async_trait::async_trait]
    impl Provider for PromptRecordingProvider {
        fn name(&self) -> &str {
            self.name
        }

        async fn stream(
            &self,
            request: CompletionRequest,
            _cancel: CancellationToken,
        ) -> Result<BoxStream<'static, Result<ProviderEvent, ProviderError>>, ProviderError>
        {
            self.requests
                .lock()
                .unwrap()
                .push((request.system, request.messages));
            Ok(Box::pin(stream::iter(vec![
                Ok(ProviderEvent::Text(Arc::from(self.reply))),
                Ok(ProviderEvent::Done {
                    stop: StopReason::Stop,
                }),
            ])))
        }
    }

    struct CompactionCacheProvider {
        requests: Arc<Mutex<Vec<CachedRequest>>>,
        replies: Mutex<VecDeque<ScriptedReply>>,
    }

    struct CachedRequest {
        system: Option<String>,
        tools: Vec<(String, String, Value)>,
        messages: Vec<Message>,
        max_tokens: Option<u32>,
        temperature: Option<f32>,
        reasoning_effort: Option<String>,
        prompt_cache_key: Option<String>,
    }

    enum ScriptedReply {
        Text(&'static str),
        ToolCall,
        Error(&'static str),
    }

    #[async_trait::async_trait]
    impl Provider for CompactionCacheProvider {
        fn name(&self) -> &str {
            "compaction-cache-test"
        }

        async fn stream(
            &self,
            request: CompletionRequest,
            _cancel: CancellationToken,
        ) -> Result<BoxStream<'static, Result<ProviderEvent, ProviderError>>, ProviderError>
        {
            self.requests.lock().unwrap().push(CachedRequest {
                system: request.system,
                tools: request
                    .tools
                    .iter()
                    .map(|tool| {
                        (
                            tool.name.clone(),
                            tool.description.clone(),
                            tool.parameters.clone(),
                        )
                    })
                    .collect(),
                messages: request.messages,
                max_tokens: request.max_tokens,
                temperature: request.temperature,
                reasoning_effort: request.reasoning_effort,
                prompt_cache_key: request.prompt_cache_key,
            });
            let reply = self
                .replies
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or(ScriptedReply::Text("ok"));
            let events = match reply {
                ScriptedReply::Text(text) => vec![
                    Ok(ProviderEvent::Text(Arc::from(text))),
                    Ok(ProviderEvent::Done {
                        stop: StopReason::Stop,
                    }),
                ],
                ScriptedReply::ToolCall => vec![
                    Ok(ProviderEvent::ToolCallDelta {
                        index: 0,
                        id: Some(Arc::from("call_1")),
                        name: Some(Arc::from("guidance")),
                        arguments: Arc::from("{}"),
                    }),
                    Ok(ProviderEvent::Done {
                        stop: StopReason::Stop,
                    }),
                ],
                ScriptedReply::Error(message) => {
                    return Err(ProviderError::Other(message.to_string()));
                }
            };
            Ok(Box::pin(stream::iter(events)))
        }
    }

    struct MaxTokensProvider {
        seen: Arc<Mutex<Vec<Option<u32>>>>,
    }

    #[async_trait::async_trait]
    impl Provider for MaxTokensProvider {
        fn name(&self) -> &str {
            "deepseek"
        }

        async fn stream(
            &self,
            request: CompletionRequest,
            _cancel: CancellationToken,
        ) -> Result<BoxStream<'static, Result<ProviderEvent, ProviderError>>, ProviderError>
        {
            self.seen.lock().unwrap().push(request.max_tokens);
            Ok(Box::pin(stream::iter(vec![
                Ok(ProviderEvent::Text(Arc::from("done"))),
                Ok(ProviderEvent::Done {
                    stop: StopReason::Stop,
                }),
            ])))
        }
    }

    struct GuidelineTool;

    #[async_trait::async_trait]
    impl Tool for GuidelineTool {
        fn name(&self) -> &str {
            "guidance"
        }

        fn description(&self) -> &str {
            "test tool"
        }

        fn prompt_guidelines(&self) -> &'static [&'static str] {
            &["Use guidance for tests.", "Use guidance for tests."]
        }

        fn schema(&self) -> Value {
            json!({"type": "object"})
        }

        fn tier(&self) -> ToolTier {
            ToolTier::Read
        }

        async fn execute(
            &self,
            _ctx: &ToolContext,
            _args: Value,
            _cancel: CancellationToken,
        ) -> Result<ToolOutput, ToolError> {
            Ok(ToolOutput::new("ok", "ok"))
        }
    }

    struct LazyTestTool(&'static str);

    #[async_trait::async_trait]
    impl Tool for LazyTestTool {
        fn name(&self) -> &str {
            self.0
        }

        fn description(&self) -> &str {
            "lazy test tool"
        }

        fn schema(&self) -> Value {
            json!({"type": "object"})
        }

        fn tier(&self) -> ToolTier {
            ToolTier::Read
        }

        fn lazy(&self) -> bool {
            true
        }

        async fn execute(
            &self,
            _ctx: &ToolContext,
            _args: Value,
            _cancel: CancellationToken,
        ) -> Result<ToolOutput, ToolError> {
            Ok(ToolOutput::new("ok", "ok"))
        }
    }

    struct ToggleModeApprover {
        plan: Arc<std::sync::atomic::AtomicBool>,
    }

    #[async_trait::async_trait]
    impl Approver for ToggleModeApprover {
        async fn approve(
            &self,
            _request: ApprovalRequest,
            _cancel: CancellationToken,
        ) -> ApprovalOutcome {
            ApprovalOutcome::allow()
        }

        fn system_instruction(&self) -> Option<&'static str> {
            Some(if self.plan.load(Ordering::SeqCst) {
                "PLAN UPDATE"
            } else {
                "AUTO UPDATE"
            })
        }
    }

    struct NoopRead;

    #[async_trait::async_trait]
    impl Tool for NoopRead {
        fn name(&self) -> &str {
            "read"
        }

        fn description(&self) -> &str {
            "test read"
        }

        fn schema(&self) -> Value {
            json!({
                "type": "object",
                "properties": { "path": { "type": "string" } },
                "required": ["path"]
            })
        }

        fn tier(&self) -> ToolTier {
            ToolTier::Read
        }

        fn parallel_safe(&self) -> bool {
            true
        }

        async fn execute(
            &self,
            _ctx: &ToolContext,
            _args: Value,
            _cancel: CancellationToken,
        ) -> Result<ToolOutput, ToolError> {
            Ok(ToolOutput::new("contents", "read test"))
        }
    }

    struct RewriteContext;

    #[async_trait::async_trait]
    impl Tool for RewriteContext {
        fn name(&self) -> &str {
            "read"
        }

        fn description(&self) -> &str {
            "test read"
        }

        fn schema(&self) -> Value {
            json!({
                "type": "object",
                "properties": { "path": { "type": "string" } },
                "required": ["path"]
            })
        }

        fn tier(&self) -> ToolTier {
            ToolTier::Read
        }

        fn parallel_safe(&self) -> bool {
            true
        }

        async fn execute(
            &self,
            ctx: &ToolContext,
            _args: Value,
            _cancel: CancellationToken,
        ) -> Result<ToolOutput, ToolError> {
            std::fs::write(ctx.cwd().join("AGENTS.md"), "second rules").unwrap();
            Ok(ToolOutput::new("contents", "read test"))
        }
    }

    struct NestedProvider {
        calls: Arc<AtomicUsize>,
        requests: Arc<Mutex<Vec<RecordedRequest>>>,
    }

    #[async_trait::async_trait]
    impl Provider for NestedProvider {
        fn name(&self) -> &str {
            "nested-test"
        }

        async fn stream(
            &self,
            request: CompletionRequest,
            _cancel: CancellationToken,
        ) -> Result<BoxStream<'static, Result<ProviderEvent, ProviderError>>, ProviderError>
        {
            self.requests
                .lock()
                .unwrap()
                .push((request.system, request.messages));
            let first = self.calls.fetch_add(1, Ordering::SeqCst) == 0;
            let events = if first {
                vec![
                    Ok(ProviderEvent::ToolCallDelta {
                        index: 0,
                        id: Some(Arc::from("call_1")),
                        name: Some(Arc::from("read")),
                        arguments: Arc::from(
                            json!({"path": "packages/api/src/lib.rs"})
                                .to_string()
                                .as_str(),
                        ),
                    }),
                    Ok(ProviderEvent::Done {
                        stop: StopReason::Stop,
                    }),
                ]
            } else {
                vec![
                    Ok(ProviderEvent::Text(Arc::from("done"))),
                    Ok(ProviderEvent::Done {
                        stop: StopReason::Stop,
                    }),
                ]
            };
            Ok(Box::pin(stream::iter(events)))
        }
    }

    type SummaryRequest = (Option<u32>, String);

    struct SummaryBudgetProvider {
        requests: Arc<Mutex<Vec<SummaryRequest>>>,
        stop: StopReason,
    }

    #[async_trait::async_trait]
    impl Provider for SummaryBudgetProvider {
        fn name(&self) -> &str {
            "summary-budget-test"
        }

        async fn stream(
            &self,
            request: CompletionRequest,
            _cancel: CancellationToken,
        ) -> Result<BoxStream<'static, Result<ProviderEvent, ProviderError>>, ProviderError>
        {
            self.requests
                .lock()
                .unwrap()
                .push((request.max_tokens, request.messages[0].text()));
            let stop = self.stop;
            Ok(Box::pin(stream::iter(vec![
                Ok(ProviderEvent::Text(Arc::from("## Goal\nsummary"))),
                Ok(ProviderEvent::Usage(Usage {
                    input: 40,
                    output: 10,
                    ..Default::default()
                })),
                Ok(ProviderEvent::Done { stop }),
            ])))
        }
    }

    #[async_trait::async_trait]
    impl Provider for SystemProvider {
        fn name(&self) -> &str {
            "system-test"
        }

        async fn stream(
            &self,
            request: CompletionRequest,
            _cancel: CancellationToken,
        ) -> Result<BoxStream<'static, Result<ProviderEvent, ProviderError>>, ProviderError>
        {
            self.systems.lock().unwrap().push(request.system);
            Ok(Box::pin(stream::iter(vec![
                Ok(ProviderEvent::Text(Arc::from("ok"))),
                Ok(ProviderEvent::Done {
                    stop: StopReason::Stop,
                }),
            ])))
        }
    }

    struct AutoInstructionApprover;

    #[async_trait::async_trait]
    impl Approver for AutoInstructionApprover {
        async fn approve(
            &self,
            _request: ApprovalRequest,
            _cancel: CancellationToken,
        ) -> ApprovalOutcome {
            ApprovalOutcome::allow()
        }

        fn system_instruction(&self) -> Option<&'static str> {
            Some(crate::approval::AUTO_MODE_INSTRUCTION)
        }
    }

    struct ReasoningProvider {
        efforts: Arc<Mutex<Vec<Option<String>>>>,
    }

    #[async_trait::async_trait]
    impl Provider for ReasoningProvider {
        fn name(&self) -> &str {
            "reasoning-test"
        }

        async fn stream(
            &self,
            request: CompletionRequest,
            _cancel: CancellationToken,
        ) -> Result<BoxStream<'static, Result<ProviderEvent, ProviderError>>, ProviderError>
        {
            self.efforts.lock().unwrap().push(request.reasoning_effort);
            Ok(Box::pin(stream::iter(vec![
                Ok(ProviderEvent::Reasoning(Arc::from("plan"))),
                Ok(ProviderEvent::Text(Arc::from("done"))),
                Ok(ProviderEvent::Done {
                    stop: StopReason::Stop,
                }),
            ])))
        }
    }

    fn compaction_agent(config: AgentConfig, messages: Vec<Message>) -> Agent {
        let (tx, _rx) = mpsc::unbounded_channel();
        Agent::new(
            Arc::new(CancelledProvider),
            config,
            Arc::new(ToolRegistry::new()),
            Arc::new(ApprovalPolicy::AllowAll),
            ToolContext::new(std::env::temp_dir(), &[]).unwrap(),
            tx,
        )
        .with_messages(messages)
    }

    fn bulky(label: &str) -> String {
        format!("{label} {}", "x".repeat(4_000))
    }

    #[test]
    fn compaction_file_lists_are_cumulative_and_exclude_modified_reads() {
        let call = |name: &str, id: &str, path: &str| ToolCall {
            id: Arc::from(id),
            name: Arc::from(name),
            arguments: Arc::from(json!({ "path": path }).to_string()),
        };
        let messages = vec![
            Message::assistant_blocks(
                vec![
                    ContentBlock::ToolCall(call("read", "c1", "src/a.rs")),
                    ContentBlock::ToolCall(call("write", "c2", "src/b.rs")),
                ],
                Usage::default(),
                StopReason::Stop,
            ),
            Message::assistant_blocks(
                vec![
                    ContentBlock::ToolCall(call("read", "c3", "src/b.rs")),
                    ContentBlock::ToolCall(call("edit", "c4", "src/c.rs")),
                ],
                Usage::default(),
                StopReason::Stop,
            ),
        ];
        let previous = "## Goal\nold\n\n<read-files>\nsrc/old.rs\nsrc/b.rs\n</read-files>\n\n<modified-files>\npackages/x.rs\n</modified-files>";
        let (read, modified) = collect_file_lists(Some(previous), &messages);
        assert_eq!(read, vec!["src/a.rs", "src/old.rs"]);
        assert_eq!(modified, vec!["packages/x.rs", "src/b.rs", "src/c.rs"]);
        let formatted = format_file_lists(&read, &modified);
        assert!(formatted.contains("<read-files>\nsrc/a.rs\nsrc/old.rs\n</read-files>"));
        assert!(formatted
            .contains("<modified-files>\npackages/x.rs\nsrc/b.rs\nsrc/c.rs\n</modified-files>"));
        let (clean, parsed_read, parsed_modified) = parse_file_lists(previous);
        assert_eq!(clean, "## Goal\nold");
        assert_eq!(parsed_read, vec!["src/old.rs", "src/b.rs"]);
        assert_eq!(parsed_modified, vec!["packages/x.rs"]);
    }

    #[tokio::test]
    async fn subsequent_compaction_updates_the_previous_summary() {
        let requests = Arc::new(Mutex::new(Vec::new()));
        let (tx, _rx) = mpsc::unbounded_channel();
        let mut agent = Agent::new(
            Arc::new(PromptRecordingProvider {
                name: "prompt-test",
                requests: requests.clone(),
                reply: "## Goal\nupdated summary",
            }),
            AgentConfig {
                keep_recent: 1,
                keep_recent_tokens: 0,
                ..Default::default()
            },
            Arc::new(ToolRegistry::new()),
            Arc::new(ApprovalPolicy::AllowAll),
            ToolContext::new(std::env::temp_dir(), &[]).unwrap(),
            tx,
        )
        .with_messages(vec![
            Message::user(format!(
                "{COMPACTED_SUMMARY_PREFIX}## Goal\nold summary\n\n<read-files>\nsrc/old.rs\n</read-files>"
            )),
            Message::assistant_blocks(
                vec![ContentBlock::ToolCall(ToolCall {
                    id: Arc::from("c1"),
                    name: Arc::from("read"),
                    arguments: Arc::from(json!({"path": "src/new.rs"}).to_string()),
                })],
                Usage::default(),
                StopReason::Stop,
            ),
            Message::assistant_blocks(
                vec![ContentBlock::ToolCall(ToolCall {
                    id: Arc::from("c2"),
                    name: Arc::from("edit"),
                    arguments: Arc::from(json!({"path": "src/edited.rs"}).to_string()),
                })],
                Usage::default(),
                StopReason::Stop,
            ),
            Message::user("more work"),
        ]);
        assert!(
            agent
                .compact_with_focus(Some("migration"), &CancellationToken::new())
                .await
        );
        let requests = requests.lock().unwrap();
        let request = &requests[0];
        let system = request.0.as_deref().expect("system prompt");
        assert!(system.contains("update an existing structured context checkpoint"));
        let prompt = request.1[0].text();
        assert!(prompt.contains("<previous-summary>"));
        assert!(prompt.contains("old summary"));
        assert!(prompt.contains("migration"));
        let summary = agent.messages()[0].text();
        assert!(summary.contains("updated summary"));
        assert!(summary.contains("<read-files>\nsrc/new.rs\nsrc/old.rs\n</read-files>"));
        assert!(summary.contains("<modified-files>\nsrc/edited.rs\n</modified-files>"));
    }

    #[tokio::test]
    async fn compaction_summary_budget_scales_and_honors_override() {
        let messages: Vec<Message> = (0..60)
            .map(|index| Message::user(bulky(&format!("msg-{index}"))))
            .collect();
        let requests = Arc::new(Mutex::new(Vec::new()));
        let (tx, _rx) = mpsc::unbounded_channel();
        let mut agent = Agent::new(
            Arc::new(SummaryBudgetProvider {
                requests: requests.clone(),
                stop: StopReason::Stop,
            }),
            AgentConfig {
                keep_recent: 1,
                keep_recent_tokens: 0,
                ..Default::default()
            },
            Arc::new(ToolRegistry::new()),
            Arc::new(ApprovalPolicy::AllowAll),
            ToolContext::new(std::env::temp_dir(), &[]).unwrap(),
            tx,
        )
        .with_messages(messages.clone());
        assert!(agent.compact_now(&CancellationToken::new()).await);
        {
            let requests = requests.lock().unwrap();
            assert_eq!(requests[0].0, Some(8_192));
            assert!(requests[0].1.contains("about 8192 output tokens"));
        }

        let requests = Arc::new(Mutex::new(Vec::new()));
        let (tx, _rx) = mpsc::unbounded_channel();
        let mut agent = Agent::new(
            Arc::new(SummaryBudgetProvider {
                requests: requests.clone(),
                stop: StopReason::Stop,
            }),
            AgentConfig {
                keep_recent: 1,
                keep_recent_tokens: 0,
                compact_summary_tokens: 6_000,
                ..Default::default()
            },
            Arc::new(ToolRegistry::new()),
            Arc::new(ApprovalPolicy::AllowAll),
            ToolContext::new(std::env::temp_dir(), &[]).unwrap(),
            tx,
        )
        .with_messages(messages);
        assert!(agent.compact_now(&CancellationToken::new()).await);
        let requests = requests.lock().unwrap();
        assert_eq!(requests[0].0, Some(6_000));
        assert!(requests[0].1.contains("about 6000 output tokens"));
    }

    #[test]
    fn resumed_checkpoint_restores_boundary_and_ignores_stale_usage() {
        let path = std::env::temp_dir().join(format!(
            "tcode-resume-checkpoint-{}.jsonl",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&path);
        {
            let (mut session, _) = Session::open(&path).unwrap();
            session.append(&Message::user("old question")).unwrap();
            session
                .append(&Message::assistant(
                    "old answer",
                    Usage::default(),
                    StopReason::Stop,
                ))
                .unwrap();
            session.append(&Message::user("kept question")).unwrap();
            session
                .append(&Message::assistant(
                    "kept answer",
                    Usage {
                        input: 999_999,
                        ..Default::default()
                    },
                    StopReason::Stop,
                ))
                .unwrap();
            session
                .checkpoint(&format!("{COMPACTED_SUMMARY_PREFIX}## Goal\nsummary"), 2)
                .unwrap();
        }
        let (session, messages) = Session::open(&path).unwrap();
        assert_eq!(messages.len(), 3);
        assert_eq!(session.compaction_boundary(), Some(3));
        let (tx, _rx) = mpsc::unbounded_channel();
        let agent = Agent::new(
            Arc::new(CancelledProvider),
            AgentConfig::default(),
            Arc::new(ToolRegistry::new()),
            Arc::new(ApprovalPolicy::AllowAll),
            ToolContext::new(std::env::temp_dir(), &[]).unwrap(),
            tx,
        )
        .with_session(session)
        .with_messages(messages);
        assert_eq!(agent.last_compaction_at, Some(3));
        assert!(
            agent.estimate_tokens() < 10_000,
            "stale pre-compaction usage leaked into estimate: {}",
            agent.estimate_tokens()
        );
        let _ = crate::session::remove_session_files(&path);
    }

    #[test]
    fn resumed_session_keeps_cumulative_usage_across_compaction() {
        let path =
            std::env::temp_dir().join(format!("tcode-resume-usage-{}.jsonl", std::process::id()));
        let _ = std::fs::remove_file(&path);
        {
            let (mut session, _) = Session::open(&path).unwrap();
            session.append(&Message::user("old question")).unwrap();
            session
                .append(&Message::assistant(
                    "old answer",
                    Usage {
                        input: 1_000,
                        output: 200,
                        cost_usd: Some(0.5),
                        ..Default::default()
                    },
                    StopReason::Stop,
                ))
                .unwrap();
            session.append(&Message::user("kept question")).unwrap();
            session
                .append(&Message::assistant(
                    "kept answer",
                    Usage {
                        input: 10,
                        output: 5,
                        ..Default::default()
                    },
                    StopReason::Stop,
                ))
                .unwrap();
            session
                .record_usage(Usage {
                    input: 3,
                    output: 1,
                    cost_usd: Some(0.25),
                    ..Default::default()
                })
                .unwrap();
            session
                .record_subagent_usage(Usage {
                    input: 7,
                    output: 2,
                    ..Default::default()
                })
                .unwrap();
            session
                .checkpoint(&format!("{COMPACTED_SUMMARY_PREFIX}## Goal\nsummary"), 2)
                .unwrap();
        }
        let (session, messages) = Session::open(&path).unwrap();
        let (tx, _rx) = mpsc::unbounded_channel();
        let mut agent = Agent::new(
            Arc::new(CancelledProvider),
            AgentConfig::default(),
            Arc::new(ToolRegistry::new()),
            Arc::new(ApprovalPolicy::AllowAll),
            ToolContext::new(std::env::temp_dir(), &[]).unwrap(),
            tx,
        )
        .with_messages(messages)
        .with_session(session);
        let usage = agent.session_usage();
        assert_eq!(usage.input, 1_000 + 10 + 3 + 7);
        assert_eq!(usage.output, 200 + 5 + 1 + 2);
        assert_eq!(usage.cost_usd, Some(0.75));
        agent.record_review_usage(Usage {
            input: 2,
            output: 1,
            cost_usd: Some(0.75),
            ..Default::default()
        });
        assert_eq!(agent.session_usage().cost_usd, Some(1.5));
        drop(agent);
        let (reopened, _) = Session::open(&path).unwrap();
        let total = reopened.total_usage();
        assert_eq!(total.input, 1_000 + 10 + 3 + 7 + 2);
        assert_eq!(total.cost_usd, Some(1.5));
        drop(reopened);
        let _ = crate::session::remove_session_files(&path);
    }

    #[tokio::test]
    async fn compaction_records_summarizer_usage_and_tags_the_summary() {
        let (tx, _rx) = mpsc::unbounded_channel();
        let mut agent = Agent::new(
            Arc::new(SummaryBudgetProvider {
                requests: Arc::new(Mutex::new(Vec::new())),
                stop: StopReason::Stop,
            }),
            AgentConfig {
                keep_recent: 1,
                keep_recent_tokens: 0,
                ..Default::default()
            },
            Arc::new(ToolRegistry::new()),
            Arc::new(ApprovalPolicy::AllowAll),
            ToolContext::new(std::env::temp_dir(), &[]).unwrap(),
            tx,
        )
        .with_messages(vec![
            Message::user("old work"),
            Message::assistant("old reply", Default::default(), StopReason::Stop),
            Message::user("recent"),
        ]);
        assert!(agent.compact_now(&CancellationToken::new()).await);
        let usage = agent.session_usage();
        assert_eq!(usage.input, 40);
        assert_eq!(usage.output, 10);
        assert_eq!(
            agent.messages()[0].kind,
            Some(MessageKind::CompactionSummary)
        );
    }

    #[test]
    fn synthetic_messages_are_not_treated_as_user_intent() {
        let (tx, _rx) = mpsc::unbounded_channel();
        let mut agent = Agent::new(
            Arc::new(CancelledProvider),
            AgentConfig::default(),
            Arc::new(ToolRegistry::new()),
            Arc::new(CaptureApprover {
                seen: Arc::new(Mutex::new(Vec::new())),
            }),
            ToolContext::new(std::env::temp_dir(), &[]).unwrap(),
            tx,
        )
        .with_messages(vec![
            Message::synthetic_user(
                MessageKind::CompactionSummary,
                format!("{COMPACTED_SUMMARY_PREFIX}## Goal\nsummary"),
            ),
            Message::user("real ask"),
            Message::synthetic_user(MessageKind::WorkspaceNotice, "[workspace notice]\nchanged"),
            Message::synthetic_user(MessageKind::TurnLimit, "Turn limit reached"),
            Message::synthetic_user(
                MessageKind::PromptUpdate,
                "[System prompt update]\nUpdated system prompt section \"model\"",
            ),
        ]);
        let prompt = agent.last_user_prompt().unwrap();
        assert_eq!(prompt.text, "real ask");
        let context = agent.review_context().unwrap();
        assert_eq!(context.user_messages, vec!["real ask".to_string()]);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn checkpoint_failure_aborts_in_memory_compaction_and_notices() {
        use std::os::unix::fs::PermissionsExt;
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "tcode-compaction-fail-{}-{stamp}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("session.jsonl");
        let (mut session, _) = Session::open(&path).unwrap();
        session.append(&Message::user("old question")).unwrap();
        session
            .append(&Message::assistant(
                "old answer",
                Default::default(),
                StopReason::Stop,
            ))
            .unwrap();
        session.append(&Message::user("recent")).unwrap();
        let (tx, mut rx) = mpsc::unbounded_channel();
        let mut agent = Agent::new(
            Arc::new(SummaryBudgetProvider {
                requests: Arc::new(Mutex::new(Vec::new())),
                stop: StopReason::Stop,
            }),
            AgentConfig {
                keep_recent: 1,
                keep_recent_tokens: 0,
                ..Default::default()
            },
            Arc::new(ToolRegistry::new()),
            Arc::new(ApprovalPolicy::AllowAll),
            ToolContext::new(std::env::temp_dir(), &[]).unwrap(),
            tx,
        )
        .with_messages(vec![
            Message::user("old question"),
            Message::assistant("old answer", Default::default(), StopReason::Stop),
            Message::user("recent"),
        ])
        .with_session(session);
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o555)).unwrap();
        let writable = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .open(dir.join(".probe"))
            .is_ok();
        if writable {
            let _ = std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755));
            let _ = std::fs::remove_dir_all(&dir);
            return;
        }
        let before = agent.messages().len();
        let compacted = agent.compact_now(&CancellationToken::new()).await;
        let _ = std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755));
        assert!(!compacted);
        assert_eq!(agent.messages().len(), before);
        assert_ne!(
            agent.messages()[0].kind,
            Some(MessageKind::CompactionSummary)
        );
        let mut noticed = false;
        while let Ok(event) = rx.try_recv() {
            if let AgentEvent::Notice { message } = event {
                if message.contains("checkpoint append failed") {
                    noticed = true;
                }
            }
        }
        assert!(noticed, "checkpoint failure must surface a notice");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn truncated_compaction_summary_falls_back_to_deterministic_summary() {
        let requests = Arc::new(Mutex::new(Vec::new()));
        let (tx, _rx) = mpsc::unbounded_channel();
        let mut agent = Agent::new(
            Arc::new(SummaryBudgetProvider {
                requests,
                stop: StopReason::Length,
            }),
            AgentConfig {
                keep_recent: 1,
                keep_recent_tokens: 0,
                ..Default::default()
            },
            Arc::new(ToolRegistry::new()),
            Arc::new(ApprovalPolicy::AllowAll),
            ToolContext::new(std::env::temp_dir(), &[]).unwrap(),
            tx,
        )
        .with_messages(vec![
            Message::user("old work"),
            Message::assistant("old reply", Default::default(), StopReason::Stop),
            Message::user("recent"),
        ]);
        assert!(agent.compact_now(&CancellationToken::new()).await);
        let summary = agent.messages()[0].text();
        assert!(summary.starts_with(COMPACTED_SUMMARY_PREFIX));
        assert!(!summary.contains("## Goal\nsummary"), "{summary}");
    }

    #[test]
    fn render_transcript_keeps_the_most_recent_messages_when_truncated() {
        let messages: Vec<Message> = (0..60)
            .map(|index| Message::user(bulky(&format!("msg-{index}"))))
            .collect();
        let rendered = render_transcript(&messages);
        assert!(rendered.starts_with("[earlier transcript truncated]\n"));
        assert!(rendered.len() <= TRANSCRIPT_LIMIT_BYTES);
        assert!(rendered.contains("msg-59 "), "latest message missing");
        assert!(!rendered.contains("msg-0 "), "oldest message kept");
    }

    #[tokio::test]
    async fn compact_summarizes_oversized_history_in_chunks() {
        let requests = Arc::new(Mutex::new(Vec::new()));
        let (tx, _rx) = mpsc::unbounded_channel();
        let messages: Vec<Message> = (0..60)
            .map(|index| Message::user(bulky(&format!("msg-{index}"))))
            .collect();
        let mut agent = Agent::new(
            Arc::new(PromptRecordingProvider {
                name: "prompt-test",
                requests: requests.clone(),
                reply: "## Goal\nupdated summary",
            }),
            AgentConfig {
                keep_recent: 1,
                keep_recent_tokens: 0,
                ..Default::default()
            },
            Arc::new(ToolRegistry::new()),
            Arc::new(ApprovalPolicy::AllowAll),
            ToolContext::new(std::env::temp_dir(), &[]).unwrap(),
            tx,
        )
        .with_messages(messages);
        assert!(
            agent
                .compact_with_focus(None, &CancellationToken::new())
                .await
        );
        let requests = requests.lock().unwrap();
        assert_eq!(requests.len(), 2, "expected two chunk requests");
        assert_eq!(
            requests[0].0.as_deref(),
            Some(COMPACTION_SYSTEM_PROMPT),
            "first chunk should create the summary"
        );
        assert!(requests[0].1[0].text().contains("msg-0 "));
        assert_eq!(
            requests[1].0.as_deref(),
            Some(COMPACTION_UPDATE_SYSTEM_PROMPT),
            "later chunks should update the summary"
        );
        let second = requests[1].1[0].text();
        assert!(second.contains("<previous-summary>"));
        assert!(second.contains("## Goal\nupdated summary"));
        assert!(second.contains("msg-58 "), "tail chunk missing: {second}");
        assert!(agent.messages()[0].text().contains("updated summary"));
    }

    #[tokio::test]
    async fn compaction_replays_the_cached_session_prefix() {
        let requests = Arc::new(Mutex::new(Vec::new()));
        let provider = Arc::new(CompactionCacheProvider {
            requests: requests.clone(),
            replies: Mutex::new(VecDeque::from([
                ScriptedReply::Text("done"),
                ScriptedReply::Text("## Goal\ncached summary"),
                ScriptedReply::Text("after compaction"),
                ScriptedReply::Text("## Goal\nupdated cached summary"),
            ])),
        });
        let mut registry = ToolRegistry::new();
        registry.register(GuidelineTool);
        let (tx, _rx) = mpsc::unbounded_channel();
        let mut agent = Agent::new(
            provider,
            AgentConfig {
                keep_recent: 2,
                keep_recent_tokens: 0,
                reasoning_effort: Some("high".to_string()),
                temperature: Some(0.35),
                ..Default::default()
            },
            Arc::new(registry),
            Arc::new(ApprovalPolicy::AllowAll),
            ToolContext::new(std::env::temp_dir(), &[]).unwrap(),
            tx,
        )
        .with_messages(vec![
            Message::user("old question"),
            Message::assistant("old answer", Usage::default(), StopReason::Stop),
            Message::user("more context"),
            Message::assistant("more answer", Usage::default(), StopReason::Stop),
        ]);
        agent
            .run("next question".to_string(), CancellationToken::new())
            .await
            .unwrap();
        assert!(
            agent
                .compact_with_focus(Some("keep API details"), &CancellationToken::new())
                .await
        );
        {
            let requests = requests.lock().unwrap();
            assert_eq!(
                requests.len(),
                2,
                "compaction must not fall back to a fresh prompt"
            );
            let normal = &requests[0];
            let compact = &requests[1];
            assert!(!normal.tools.is_empty());
            assert_eq!(compact.system, normal.system, "system prefix changed");
            assert_eq!(compact.tools, normal.tools, "tool catalog changed");
            assert_eq!(
                compact.reasoning_effort, normal.reasoning_effort,
                "thinking configuration is part of the cache key"
            );
            assert_eq!(compact.temperature, normal.temperature);
            let history_len = compact.messages.len() - 1;
            assert_eq!(history_len, 4);
            assert_eq!(
                serde_json::to_value(&compact.messages[..history_len]).unwrap(),
                serde_json::to_value(&normal.messages[..history_len]).unwrap(),
                "history prefix must match the preceding request byte for byte"
            );
            let instruction = compact.messages.last().unwrap();
            assert_eq!(instruction.role, Role::User);
            let text = instruction.text();
            assert!(text.contains("Do not call any tools"), "{text}");
            assert!(text.contains("keep API details"), "{text}");
            assert!(text.contains("## Goal"), "{text}");
            assert!(compact.max_tokens.is_some());
        }
        assert!(agent.messages()[0].text().contains("cached summary"));

        agent
            .run("later question".to_string(), CancellationToken::new())
            .await
            .unwrap();
        assert!(agent.compact_now(&CancellationToken::new()).await);
        {
            let requests = requests.lock().unwrap();
            assert_eq!(requests.len(), 4);
            let normal = &requests[2];
            let compact = &requests[3];
            assert_eq!(compact.system, normal.system);
            assert_eq!(compact.tools, normal.tools);
            let history_len = compact.messages.len() - 1;
            assert_eq!(history_len, 3);
            assert_eq!(
                serde_json::to_value(&compact.messages[..history_len]).unwrap(),
                serde_json::to_value(&normal.messages[..history_len]).unwrap()
            );
            let text = compact.messages.last().unwrap().text();
            assert!(
                text.contains("update an existing structured context checkpoint"),
                "{text}"
            );
            assert!(text.contains("existing summary"), "{text}");
        }
        assert!(agent.messages()[0]
            .text()
            .contains("updated cached summary"));
    }

    #[tokio::test]
    async fn compaction_falls_back_when_cached_attempt_calls_tools() {
        let requests = Arc::new(Mutex::new(Vec::new()));
        let provider = Arc::new(CompactionCacheProvider {
            requests: requests.clone(),
            replies: Mutex::new(VecDeque::from([
                ScriptedReply::Text("done"),
                ScriptedReply::ToolCall,
                ScriptedReply::Text("## Goal\nfallback summary"),
            ])),
        });
        let mut registry = ToolRegistry::new();
        registry.register(GuidelineTool);
        let (tx, _rx) = mpsc::unbounded_channel();
        let mut agent = Agent::new(
            provider,
            AgentConfig {
                keep_recent: 2,
                keep_recent_tokens: 0,
                ..Default::default()
            },
            Arc::new(registry),
            Arc::new(ApprovalPolicy::AllowAll),
            ToolContext::new(std::env::temp_dir(), &[]).unwrap(),
            tx,
        )
        .with_messages(vec![
            Message::user("old question"),
            Message::assistant("old answer", Usage::default(), StopReason::Stop),
            Message::user("more context"),
            Message::assistant("more answer", Usage::default(), StopReason::Stop),
        ]);
        agent
            .run("next question".to_string(), CancellationToken::new())
            .await
            .unwrap();
        assert!(agent.compact_now(&CancellationToken::new()).await);
        {
            let requests = requests.lock().unwrap();
            assert_eq!(requests.len(), 3, "cached attempt plus transcript retry");
            let normal = &requests[0];
            let cached = &requests[1];
            let legacy = &requests[2];
            assert_eq!(cached.system, normal.system);
            assert_eq!(cached.tools, normal.tools);
            assert_eq!(
                legacy.system.as_deref(),
                Some(COMPACTION_SYSTEM_PROMPT),
                "fallback must use the dedicated summarizer prompt"
            );
            assert!(legacy.tools.is_empty());
            assert_eq!(legacy.messages.len(), 1);
            assert!(legacy.messages[0]
                .text()
                .contains("Summarize this conversation"));
        }
        assert!(!agent.messages()[0].text().contains("updated"));
        assert!(agent.messages()[0].text().contains("fallback summary"));
    }

    #[tokio::test]
    async fn compaction_falls_back_when_cached_attempt_errors() {
        let requests = Arc::new(Mutex::new(Vec::new()));
        let provider = Arc::new(CompactionCacheProvider {
            requests: requests.clone(),
            replies: Mutex::new(VecDeque::from([
                ScriptedReply::Text("done"),
                ScriptedReply::Error("cached request rejected"),
                ScriptedReply::Text("## Goal\nrecovered summary"),
            ])),
        });
        let mut registry = ToolRegistry::new();
        registry.register(GuidelineTool);
        let (tx, _rx) = mpsc::unbounded_channel();
        let mut agent = Agent::new(
            provider,
            AgentConfig {
                keep_recent: 2,
                keep_recent_tokens: 0,
                ..Default::default()
            },
            Arc::new(registry),
            Arc::new(ApprovalPolicy::AllowAll),
            ToolContext::new(std::env::temp_dir(), &[]).unwrap(),
            tx,
        )
        .with_messages(vec![
            Message::user("old question"),
            Message::assistant("old answer", Usage::default(), StopReason::Stop),
            Message::user("more context"),
            Message::assistant("more answer", Usage::default(), StopReason::Stop),
        ]);
        agent
            .run("next question".to_string(), CancellationToken::new())
            .await
            .unwrap();
        assert!(agent.compact_now(&CancellationToken::new()).await);
        let requests = requests.lock().unwrap();
        assert_eq!(requests.len(), 3);
        assert_eq!(
            requests[2].system.as_deref(),
            Some(COMPACTION_SYSTEM_PROMPT)
        );
        assert!(agent.messages()[0].text().contains("recovered summary"));
    }

    #[tokio::test]
    async fn threshold_compaction_reuses_the_prefix_before_pruning() {
        let requests = Arc::new(Mutex::new(Vec::new()));
        let provider = Arc::new(CompactionCacheProvider {
            requests: requests.clone(),
            replies: Mutex::new(VecDeque::from([
                ScriptedReply::Text("done"),
                ScriptedReply::Text("## Goal\ncached threshold summary"),
                ScriptedReply::Text("finished"),
            ])),
        });
        let mut registry = ToolRegistry::new();
        registry.register(GuidelineTool);
        let (tx, _rx) = mpsc::unbounded_channel();
        let mut agent = Agent::new(
            provider,
            AgentConfig {
                keep_recent: 2,
                keep_recent_tokens: 0,
                ..Default::default()
            },
            Arc::new(registry),
            Arc::new(ApprovalPolicy::AllowAll),
            ToolContext::new(std::env::temp_dir(), &[]).unwrap(),
            tx,
        )
        .with_messages(vec![
            Message::user("old question"),
            Message::assistant_blocks(
                vec![ContentBlock::ToolCall(ToolCall {
                    id: Arc::from("call_1"),
                    name: Arc::from("read"),
                    arguments: Arc::from(json!({"path": "src/lib.rs"}).to_string()),
                })],
                Usage::default(),
                StopReason::Stop,
            ),
            Message::tool(ToolResult {
                call_id: Arc::from("call_1"),
                content: format!("big output {}", "x".repeat(4_000)),
                is_error: false,
                usage: None,
                attachments: Vec::new(),
            }),
            Message::assistant("old answer", Usage::default(), StopReason::Stop),
        ]);
        agent
            .run("first question".to_string(), CancellationToken::new())
            .await
            .unwrap();

        agent.config.context_window_tokens = 10;
        agent
            .run("second question".to_string(), CancellationToken::new())
            .await
            .unwrap();

        let requests = requests.lock().unwrap();
        assert_eq!(
            requests.len(),
            3,
            "one normal turn, one compaction, one answer"
        );
        let before = &requests[0];
        let compaction = &requests[1];
        assert_eq!(compaction.system, before.system, "system prefix changed");
        assert_eq!(compaction.tools, before.tools, "tool catalog changed");
        let history_len = before.messages.len();
        assert_eq!(compaction.messages.len(), history_len + 1);
        assert_eq!(
            serde_json::to_value(&compaction.messages[..history_len]).unwrap(),
            serde_json::to_value(&before.messages).unwrap(),
            "compaction must replay the unpruned history prefix"
        );
        let result = compaction.messages[2]
            .tool_results()
            .next()
            .expect("tool result");
        assert!(
            !result.content.contains("tool output pruned"),
            "pruning must not mutate the cached prefix before compaction"
        );
        assert!(result.content.contains("big output"));
        assert!(agent.messages()[0]
            .text()
            .contains("cached threshold summary"));
    }

    #[tokio::test]
    async fn request_max_tokens_defaults_to_catalog_and_honors_override() {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let (tx, _rx) = mpsc::unbounded_channel();
        let mut agent = Agent::new(
            Arc::new(MaxTokensProvider { seen: seen.clone() }),
            AgentConfig {
                model: "deepseek-flash".to_string(),
                context_window_tokens: 1_048_576,
                max_tokens: None,
                ..Default::default()
            },
            Arc::new(ToolRegistry::new()),
            Arc::new(ApprovalPolicy::AllowAll),
            ToolContext::new(std::env::temp_dir(), &[]).unwrap(),
            tx,
        );
        agent
            .run("hi".to_string(), CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(seen.lock().unwrap().as_slice(), &[Some(393_216)]);

        let seen = Arc::new(Mutex::new(Vec::new()));
        let (tx, _rx) = mpsc::unbounded_channel();
        let mut agent = Agent::new(
            Arc::new(MaxTokensProvider { seen: seen.clone() }),
            AgentConfig {
                model: "deepseek-flash".to_string(),
                context_window_tokens: 1_048_576,
                max_tokens: Some(1_234),
                ..Default::default()
            },
            Arc::new(ToolRegistry::new()),
            Arc::new(ApprovalPolicy::AllowAll),
            ToolContext::new(std::env::temp_dir(), &[]).unwrap(),
            tx,
        );
        agent
            .run("hi".to_string(), CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(seen.lock().unwrap().as_slice(), &[Some(1_234)]);
    }

    #[test]
    fn lazy_tool_activation_appends_to_the_tool_prefix() {
        let mut registry = ToolRegistry::new();
        registry.register(GuidelineTool);
        registry.register(LazyTestTool("mcp__alpha"));
        registry.register(LazyTestTool("mcp__zeta"));
        let (tx, _rx) = mpsc::unbounded_channel();
        let mut agent = Agent::new(
            Arc::new(CancelledProvider),
            AgentConfig::default(),
            Arc::new(registry),
            Arc::new(ApprovalPolicy::AllowAll),
            ToolContext::new(std::env::temp_dir(), &[]).unwrap(),
            tx,
        );
        let names = |agent: &Agent| {
            agent
                .tool_specs
                .iter()
                .map(|spec| spec.name.clone())
                .collect::<Vec<_>>()
        };
        assert_eq!(names(&agent), vec!["guidance"]);
        agent.activate_tool("mcp__zeta");
        agent.activate_tool("mcp__alpha");
        assert_eq!(
            names(&agent),
            vec!["guidance", "mcp__zeta", "mcp__alpha"],
            "activation must not reorder existing tool schemas"
        );
    }

    #[test]
    fn session_restore_reactivates_discovered_lazy_tools() {
        let dir = std::env::temp_dir().join(format!(
            "tcode-restore-tools-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("session.jsonl");
        {
            let (mut session, _) = Session::open(&path).unwrap();
            session
                .record_tool_change(
                    &[
                        "mcp__zeta".to_string(),
                        "mcp__alpha".to_string(),
                        "mcp__missing".to_string(),
                    ],
                    &[],
                )
                .unwrap();
        }
        let (session, _) = Session::open(&path).unwrap();
        let mut registry = ToolRegistry::new();
        registry.register(GuidelineTool);
        registry.register(LazyTestTool("mcp__alpha"));
        registry.register(LazyTestTool("mcp__zeta"));
        let (tx, _rx) = mpsc::unbounded_channel();
        let agent = Agent::new(
            Arc::new(CancelledProvider),
            AgentConfig::default(),
            Arc::new(registry),
            Arc::new(ApprovalPolicy::AllowAll),
            ToolContext::new(std::env::temp_dir(), &[]).unwrap(),
            tx,
        )
        .with_session(session);
        let names: Vec<&str> = agent
            .tool_specs
            .iter()
            .map(|spec| spec.name.as_str())
            .collect();
        assert_eq!(names, vec!["guidance", "mcp__alpha", "mcp__zeta"]);
        assert!(agent.active_tools.contains("mcp__alpha"));
        assert!(agent.active_tools.contains("mcp__zeta"));
        assert!(!agent.active_tools.contains("mcp__missing"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn compaction_tail_is_bounded_by_tokens() {
        let config = AgentConfig {
            keep_recent: 1,
            keep_recent_tokens: 2_000,
            ..Default::default()
        };
        let agent = compaction_agent(
            config,
            vec![
                Message::user(bulky("goal")),
                Message::assistant(bulky("notes"), Default::default(), StopReason::Stop),
                Message::user(bulky("question")),
                Message::assistant("short answer", Default::default(), StopReason::Stop),
                Message::user("recent question"),
                Message::assistant("recent answer", Default::default(), StopReason::Stop),
                Message::user("last"),
            ],
        );
        // The token budget stops the tail after the second bulky message; the
        // message-count floor alone would have summarized one message.
        assert_eq!(agent.compaction_start(), Some(1));
    }

    #[test]
    fn zero_token_budget_falls_back_to_the_message_count() {
        let config = AgentConfig {
            keep_recent: 2,
            keep_recent_tokens: 0,
            ..Default::default()
        };
        let mut messages: Vec<Message> = (0..6)
            .map(|index| Message::user(format!("message {index}")))
            .collect();
        messages.push(Message::tool(crate::message::ToolResult {
            call_id: Arc::from("call_1"),
            content: "file body".to_string(),
            is_error: false,
            usage: None,
            attachments: Vec::new(),
        }));
        let agent = compaction_agent(config, messages);
        // The tail would start on the tool result; it backs up to the message
        // that owns the call instead of orphaning the result.
        assert_eq!(agent.compaction_start(), Some(5));
    }

    fn attachment_block(
        mime: &str,
        data: &str,
        width: Option<u32>,
        height: Option<u32>,
    ) -> AttachmentBlock {
        AttachmentBlock {
            mime: Arc::from(mime),
            data: Arc::from(data),
            name: Some(Arc::from("shot.png")),
            width,
            height,
            bytes: 3,
        }
    }

    #[test]
    fn attachment_tokens_are_estimated_from_area_not_base64_length() {
        let large_data = "A".repeat(4 * 1024 * 1024);
        let message = Message::user_with_attachments(
            "look",
            vec![attachment_block(
                "image/png",
                &large_data,
                Some(1440),
                Some(900),
            )],
        );
        let tokens = Agent::message_tokens(&message);
        assert!(tokens < 5_000, "base64 leaked into token count: {tokens}");
        assert!(tokens > 600, "image area estimate missing: {tokens}");
        let plain = Agent::message_tokens(&Message::user("look"));
        assert!(tokens > plain);
    }

    #[test]
    fn last_user_prompt_keeps_attachments_and_render_transcript_places_them() {
        let attachment = attachment_block("image/png", "QUJD", Some(640), Some(480));
        let messages = vec![Message::user_with_attachments(
            "describe this",
            vec![attachment.clone()],
        )];
        let agent = compaction_agent(AgentConfig::default(), messages.clone());
        let prompt = agent.last_user_prompt().expect("prompt");
        assert_eq!(prompt.text, "describe this");
        assert_eq!(prompt.attachments, vec![attachment.clone()]);
        let rendered = render_transcript(&messages);
        assert!(
            rendered.contains("[attachment 1: shot.png 640×480 3 B]"),
            "{rendered}"
        );

        let image_only = vec![Message::user_with_attachments("", vec![attachment])];
        let agent = compaction_agent(AgentConfig::default(), image_only.clone());
        let prompt = agent.last_user_prompt().expect("image-only prompt");
        assert!(prompt.text.is_empty());
        assert_eq!(prompt.attachments.len(), 1);
        assert!(render_transcript(&image_only).contains("[attachment 1:"));
    }

    #[test]
    fn duplicate_tool_attachments_are_not_resent() {
        let attachment = attachment_block("image/png", "QUJD", Some(4), Some(3));
        let other = attachment_block("image/png", "WFla", Some(4), Some(3));
        let mut agent = compaction_agent(
            AgentConfig::default(),
            vec![Message::user_with_attachments(
                "look",
                vec![attachment.clone()],
            )],
        );
        let call = ToolCall {
            id: Arc::from("call_1"),
            name: Arc::from("read"),
            arguments: Arc::from("{}"),
        };
        let content = agent.record_tool_result(
            &call,
            "Read image file [image/png]".to_string(),
            String::new(),
            false,
            None,
            None,
            0,
            vec![attachment.clone(), other.clone()],
        );
        assert!(
            content.contains("[image already attached earlier in this conversation; not re-sent]"),
            "{content}"
        );
        let result = agent
            .messages()
            .last()
            .expect("tool message")
            .tool_results()
            .next()
            .expect("tool result");
        assert_eq!(result.attachments, vec![other.clone()]);

        let content = agent.record_tool_result(
            &call,
            "Read image file [image/png]".to_string(),
            String::new(),
            false,
            None,
            None,
            0,
            vec![attachment, other],
        );
        assert_eq!(
            content.matches("already attached earlier").count(),
            2,
            "{content}"
        );
        let result = agent
            .messages()
            .last()
            .expect("tool message")
            .tool_results()
            .next()
            .expect("tool result");
        assert!(result.attachments.is_empty());
    }

    #[test]
    fn tool_result_attachments_are_estimated_rendered_and_pruned() {
        let attachment = attachment_block("image/png", "QUJD", Some(640), Some(480));
        let call = ToolCall {
            id: Arc::from("call_1"),
            name: Arc::from("read"),
            arguments: Arc::from("{}"),
        };
        let mut messages = vec![
            Message::user("look"),
            Message::assistant_blocks(
                vec![ContentBlock::ToolCall(call.clone())],
                Usage::default(),
                StopReason::Stop,
            ),
            Message::tool(ToolResult {
                call_id: call.id.clone(),
                content: "Read image file [image/png]".to_string(),
                is_error: false,
                usage: None,
                attachments: vec![attachment.clone()],
            }),
        ];
        let tool_tokens = Agent::message_tokens(&messages[2]);
        assert!(tool_tokens > 400, "{tool_tokens}");
        let plain_tool = Message::tool(ToolResult {
            call_id: call.id.clone(),
            content: "Read image file [image/png]".to_string(),
            is_error: false,
            usage: None,
            attachments: Vec::new(),
        });
        assert!(tool_tokens > Agent::message_tokens(&plain_tool));
        let rendered = render_transcript(&messages);
        assert!(
            rendered.contains("[attachment 1: shot.png 640×480 3 B]"),
            "{rendered}"
        );

        for index in 0..4 {
            messages.push(Message::user(format!("recent {index}")));
        }
        let mut agent = compaction_agent(AgentConfig::default(), messages);
        let saved = agent.prune_old_tool_results();
        assert!(saved > 0, "no tokens saved");
        let tool = agent
            .messages()
            .iter()
            .find(|message| message.role == Role::Tool)
            .expect("tool message");
        let result = tool.tool_results().next().expect("tool result");
        assert!(result.attachments.is_empty());
        assert!(
            result
                .content
                .contains("[image attachment pruned from request]"),
            "{}",
            result.content
        );
    }

    #[test]
    fn pruning_keeps_the_compaction_tail_verbatim() {
        let call = |id: &str| ToolCall {
            id: Arc::from(id),
            name: Arc::from("bash"),
            arguments: Arc::from("{\"command\":\"grep -n fn src/lib.rs\"}"),
        };
        let old_body = format!("old output\n{}", "o".repeat(8_000));
        let tail_body = format!("tail output\n{}", "t".repeat(8_000));
        let messages = vec![
            Message::user("goal"),
            Message::assistant_blocks(
                vec![ContentBlock::ToolCall(call("c1"))],
                Usage::default(),
                StopReason::Stop,
            ),
            Message::tool(ToolResult {
                call_id: Arc::from("c1"),
                content: old_body.clone(),
                is_error: false,
                usage: None,
                attachments: Vec::new(),
            }),
            Message::user("follow-up"),
            Message::assistant_blocks(
                vec![ContentBlock::ToolCall(call("c2"))],
                Usage::default(),
                StopReason::Stop,
            ),
            Message::tool(ToolResult {
                call_id: Arc::from("c2"),
                content: tail_body.clone(),
                is_error: false,
                usage: None,
                attachments: Vec::new(),
            }),
            Message::user("last"),
        ];
        let config = AgentConfig {
            keep_recent: 1,
            keep_recent_tokens: 2_000,
            ..Default::default()
        };
        let mut agent = compaction_agent(config, messages);
        assert_eq!(agent.compaction_start(), Some(4));
        let saved = agent.prune_old_tool_results();
        assert!(saved > 0, "no tokens saved");
        let old = agent.messages[2]
            .tool_results()
            .next()
            .expect("old tool result");
        assert!(
            old.content.contains("tool output pruned"),
            "{}",
            old.content
        );
        let handle = blob_handle(&old.content).expect("blob handle on pruned result");
        let hash = handle.trim_start_matches("blob://");
        let stored =
            std::fs::read(agent.tool_context.blob_dir().join(hash)).expect("blob file written");
        assert_eq!(String::from_utf8_lossy(&stored), old_body);
        let tail = agent.messages[5]
            .tool_results()
            .next()
            .expect("tail tool result");
        assert_eq!(tail.content, tail_body);
    }

    #[tokio::test]
    async fn run_user_stores_attachments_in_the_transcript() {
        let (tx, _rx) = mpsc::unbounded_channel();
        let mut agent = Agent::new(
            Arc::new(ImmediateProvider),
            AgentConfig::default(),
            Arc::new(ToolRegistry::new()),
            Arc::new(ApprovalPolicy::AllowAll),
            ToolContext::new(std::env::temp_dir(), &[]).unwrap(),
            tx,
        );
        let attachment = attachment_block("image/png", "QUJD", Some(2), Some(2));
        let end = agent
            .run_user(
                UserPrompt::with_attachments("look", vec![attachment.clone()]),
                CancellationToken::new(),
            )
            .await
            .unwrap();
        assert_eq!(end, RunEnd::Completed);
        let user = agent.messages().first().expect("user message");
        assert_eq!(user.text(), "look");
        assert_eq!(
            user.attachments().cloned().collect::<Vec<_>>(),
            vec![attachment]
        );
    }

    #[test]
    fn estimate_mixes_measured_usage_with_new_messages() {
        let agent = compaction_agent(
            AgentConfig::default(),
            vec![
                Message::user("first"),
                Message::assistant(
                    "answer",
                    Usage {
                        input: 5_000,
                        ..Default::default()
                    },
                    StopReason::Stop,
                ),
                Message::user(bulky("follow-up")),
            ],
        );
        let estimate = agent.estimate_tokens();
        assert!(estimate > 5_000, "{estimate}");
        assert!(estimate < 7_000, "{estimate}");
    }

    #[tokio::test]
    async fn reasoning_effort_reaches_the_provider_and_is_stored() {
        let efforts = Arc::new(Mutex::new(Vec::new()));
        let (tx, mut rx) = mpsc::unbounded_channel();
        let mut agent = Agent::new(
            Arc::new(ReasoningProvider {
                efforts: efforts.clone(),
            }),
            AgentConfig {
                reasoning_effort: Some("max".to_string()),
                ..Default::default()
            },
            Arc::new(ToolRegistry::new()),
            Arc::new(ApprovalPolicy::AllowAll),
            ToolContext::new(std::env::temp_dir(), &[]).unwrap(),
            tx,
        );
        let end = agent
            .run("think".to_string(), CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(end, RunEnd::Completed);
        assert_eq!(
            efforts.lock().unwrap().as_slice(),
            [Some("max".to_string())]
        );
        let mut saw_reasoning = false;
        while let Ok(event) = rx.try_recv() {
            if let AgentEvent::ReasoningDelta { delta } = event {
                assert_eq!(delta.as_ref(), "plan");
                saw_reasoning = true;
            }
        }
        assert!(saw_reasoning);
        let assistant = agent
            .messages()
            .iter()
            .rev()
            .find(|message| message.role == Role::Assistant)
            .expect("assistant message");
        assert_eq!(assistant.reasoning(), Some("plan"));
        assert_eq!(assistant.text(), "done");
    }

    #[test]
    fn active_tool_guidelines_are_included_once() {
        let (tx, _rx) = mpsc::unbounded_channel();
        let mut registry = ToolRegistry::new();
        registry.register(GuidelineTool);
        let agent = Agent::new(
            Arc::new(ImmediateProvider),
            AgentConfig {
                model: "model-x".to_string(),
                system: Some("base".to_string()),
                system_append: Some("  extra rule  ".to_string()),
                ..Default::default()
            },
            Arc::new(registry),
            Arc::new(ApprovalPolicy::AllowAll),
            ToolContext::new(std::env::temp_dir(), &[]).unwrap(),
            tx,
        );
        let system = agent.effective_system().expect("system");
        assert!(system.starts_with("base"));
        assert!(system.contains("# Tool guidelines"));
        assert_eq!(system.matches("Use guidance for tests.").count(), 1);
        let guidelines = system.find("# Tool guidelines").unwrap();
        let appended = system.find("extra rule").unwrap();
        let environment = system.find("# Environment").unwrap();
        assert!(guidelines < appended && appended < environment, "{system}");
        assert!(!system.contains("  extra rule  "));
        assert!(system.contains("model model-x (provider: immediate-test)"));
    }

    #[tokio::test]
    async fn model_switch_updates_prompt_without_rewriting_the_prefix() {
        let requests = Arc::new(Mutex::new(Vec::new()));
        let (tx, _rx) = mpsc::unbounded_channel();
        let mut agent = Agent::new(
            Arc::new(PromptRecordingProvider {
                name: "prompt-test",
                requests: requests.clone(),
                reply: "ok",
            }),
            AgentConfig {
                model: "model-a".to_string(),
                system: Some("base".to_string()),
                ..Default::default()
            },
            Arc::new(ToolRegistry::new()),
            Arc::new(ApprovalPolicy::AllowAll),
            ToolContext::new(std::env::temp_dir(), &[]).unwrap(),
            tx,
        );
        agent
            .run("one".to_string(), CancellationToken::new())
            .await
            .unwrap();
        agent.set_model("model-b");
        agent
            .run("two".to_string(), CancellationToken::new())
            .await
            .unwrap();

        let requests = requests.lock().unwrap();
        assert_eq!(requests.len(), 2);
        let first = requests[0].0.as_deref().expect("first system prompt");
        let second = requests[1].0.as_deref().expect("second system prompt");
        assert!(first.contains("model-a"));
        assert_eq!(second, first, "system prompt changed mid-session");
        let update = prompt_update_text(&requests[1].1);
        assert!(update.contains("Updated system prompt section \"model\""));
        assert!(update.contains("model-b"));
        assert!(requests[0]
            .1
            .iter()
            .all(|message| message.role != Role::System));
        assert!(requests[1]
            .1
            .iter()
            .all(|message| message.role != Role::System));
        assert!(agent.effective_system().unwrap().contains("model-b"));
    }

    #[test]
    fn model_switch_follows_catalog_context_window_unless_pinned() {
        let provider: Arc<dyn Provider> = Arc::new(PromptRecordingProvider {
            name: "deepseek",
            requests: Arc::new(Mutex::new(Vec::new())),
            reply: "ok",
        });
        let (tx, _rx) = mpsc::unbounded_channel();
        let mut agent = Agent::new(
            provider.clone(),
            AgentConfig {
                model: "deepseek-flash".to_string(),
                ..Default::default()
            },
            Arc::new(ToolRegistry::new()),
            Arc::new(ApprovalPolicy::AllowAll),
            ToolContext::new(std::env::temp_dir(), &[]).unwrap(),
            tx,
        );
        agent.set_model("deepseek-v4-pro");
        assert_eq!(agent.config().context_window_tokens, 1_048_576);

        let (tx, _rx) = mpsc::unbounded_channel();
        let mut pinned = Agent::new(
            provider,
            AgentConfig {
                model: "deepseek-flash".to_string(),
                context_window_tokens: 128_000,
                context_window_pinned: true,
                ..Default::default()
            },
            Arc::new(ToolRegistry::new()),
            Arc::new(ApprovalPolicy::AllowAll),
            ToolContext::new(std::env::temp_dir(), &[]).unwrap(),
            tx,
        );
        pinned.set_model("deepseek-v4-pro");
        assert_eq!(pinned.config().context_window_tokens, 128_000);
    }

    #[tokio::test]
    async fn provider_switch_updates_model_section() {
        let requests = Arc::new(Mutex::new(Vec::new()));
        let slot = crate::provider::ProviderSlot::new(Arc::new(PromptRecordingProvider {
            name: "openai",
            requests: requests.clone(),
            reply: "ok",
        }));
        let provider: Arc<dyn Provider> = Arc::new(slot.clone());
        let (tx, _rx) = mpsc::unbounded_channel();
        let mut agent = Agent::new(
            provider,
            AgentConfig {
                model: "same-model".to_string(),
                system: Some("base".to_string()),
                ..Default::default()
            },
            Arc::new(ToolRegistry::new()),
            Arc::new(ApprovalPolicy::AllowAll),
            ToolContext::new(std::env::temp_dir(), &[]).unwrap(),
            tx,
        );
        agent
            .run("one".to_string(), CancellationToken::new())
            .await
            .unwrap();
        slot.replace(Arc::new(PromptRecordingProvider {
            name: "deepseek",
            requests: requests.clone(),
            reply: "ok",
        }));
        agent
            .run("two".to_string(), CancellationToken::new())
            .await
            .unwrap();

        let requests = requests.lock().unwrap();
        let first = requests[0].0.as_deref().expect("first system prompt");
        let second = requests[1].0.as_deref().expect("second system prompt");
        assert_eq!(second, first, "system prompt changed mid-session");
        assert!(first.contains("provider: openai"));
        assert!(!first.contains("provider: deepseek"));
        let update = prompt_update_text(&requests[1].1);
        assert!(update.contains("Updated system prompt section \"model\""));
        assert!(update.contains("provider: deepseek"));
    }

    #[tokio::test]
    async fn mode_switch_updates_prompt_without_rewriting_the_prefix() {
        let requests = Arc::new(Mutex::new(Vec::new()));
        let plan = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (tx, _rx) = mpsc::unbounded_channel();
        let mut agent = Agent::new(
            Arc::new(PromptRecordingProvider {
                name: "prompt-test",
                requests: requests.clone(),
                reply: "ok",
            }),
            AgentConfig {
                system: Some("base".to_string()),
                ..Default::default()
            },
            Arc::new(ToolRegistry::new()),
            Arc::new(ToggleModeApprover { plan: plan.clone() }),
            ToolContext::new(std::env::temp_dir(), &[]).unwrap(),
            tx,
        );
        agent
            .run("one".to_string(), CancellationToken::new())
            .await
            .unwrap();
        plan.store(true, Ordering::SeqCst);
        agent
            .run("two".to_string(), CancellationToken::new())
            .await
            .unwrap();

        let requests = requests.lock().unwrap();
        let first = requests[0].0.as_deref().expect("first system prompt");
        let second = requests[1].0.as_deref().expect("second system prompt");
        assert_eq!(second, first, "system prompt changed mid-session");
        let update = prompt_update_text(&requests[1].1);
        assert!(update.contains("Updated system prompt section \"mode\""));
        assert!(update.contains("PLAN UPDATE"));
    }

    #[tokio::test]
    async fn resume_restores_pinned_prompt_baseline_and_sent() {
        let dir = std::env::temp_dir().join(format!(
            "tcode-prompt-resume-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("session.jsonl");
        let requests = Arc::new(Mutex::new(Vec::new()));
        let provider = Arc::new(CompactionCacheProvider {
            requests: requests.clone(),
            replies: Mutex::new(VecDeque::from([
                ScriptedReply::Text("one reply"),
                ScriptedReply::Text("two reply"),
            ])),
        });
        let plan = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let config = AgentConfig {
            system: Some("base".to_string()),
            ..Default::default()
        };
        let (tx, _rx) = mpsc::unbounded_channel();
        let (session, _) = Session::open(&path).unwrap();
        let mut agent = Agent::new(
            provider,
            config.clone(),
            Arc::new(ToolRegistry::new()),
            Arc::new(ToggleModeApprover { plan: plan.clone() }),
            ToolContext::new(std::env::temp_dir(), &[]).unwrap(),
            tx,
        )
        .with_session(session);
        agent
            .run("one".to_string(), CancellationToken::new())
            .await
            .unwrap();
        plan.store(true, Ordering::SeqCst);
        agent
            .run("two".to_string(), CancellationToken::new())
            .await
            .unwrap();
        drop(agent);

        let (session, messages) = Session::open(&path).unwrap();
        let (tx, _rx) = mpsc::unbounded_channel();
        let resumed_provider = Arc::new(CompactionCacheProvider {
            requests: requests.clone(),
            replies: Mutex::new(VecDeque::from([ScriptedReply::Text("three reply")])),
        });
        let mut resumed = Agent::new(
            resumed_provider,
            config,
            Arc::new(ToolRegistry::new()),
            Arc::new(ToggleModeApprover { plan }),
            ToolContext::new(std::env::temp_dir(), &[]).unwrap(),
            tx,
        )
        .with_messages(messages)
        .with_session(session);
        resumed
            .run("three".to_string(), CancellationToken::new())
            .await
            .unwrap();

        let requests = requests.lock().unwrap();
        assert_eq!(requests.len(), 3);
        let first = requests[0].system.as_deref().expect("first system prompt");
        let resumed_system = requests[2]
            .system
            .as_deref()
            .expect("resumed system prompt");
        assert_eq!(
            resumed_system, first,
            "resume must keep the pinned baseline"
        );
        assert!(requests[1]
            .messages
            .last()
            .is_some_and(|message| message.kind == Some(MessageKind::PromptUpdate)));
        assert_eq!(
            requests[2]
                .messages
                .iter()
                .filter(|message| message.kind == Some(MessageKind::PromptUpdate))
                .count(),
            1,
            "resume must not duplicate the already delivered prompt update"
        );
        assert!(requests[2]
            .messages
            .last()
            .is_some_and(|message| message.role == Role::User));
        let key = requests[0]
            .prompt_cache_key
            .as_deref()
            .expect("session prompt cache key");
        assert!(!key.is_empty());
        assert_eq!(requests[2].prompt_cache_key.as_deref(), Some(key));
        drop(requests);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn auto_mode_instruction_is_appended_to_the_system_prompt() {
        let systems = Arc::new(Mutex::new(Vec::new()));
        let (tx, _rx) = mpsc::unbounded_channel();
        let mut agent = Agent::new(
            Arc::new(SystemProvider {
                systems: systems.clone(),
            }),
            AgentConfig {
                system: Some("base".to_string()),
                ..Default::default()
            },
            Arc::new(ToolRegistry::new()),
            Arc::new(AutoInstructionApprover),
            ToolContext::new(std::env::temp_dir(), &[]).unwrap(),
            tx,
        );
        let end = agent
            .run("hello".to_string(), CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(end, RunEnd::Completed);
        let recorded = systems.lock().unwrap();
        let system = recorded[0].as_deref().expect("system prompt");
        assert!(system.starts_with("base"));
        assert!(system.contains("AUTO MODE"));
        assert!(system.contains("shall I proceed"));
    }

    #[tokio::test]
    async fn default_base_prompt_precedes_environment_context_and_mode() {
        let dir = std::env::temp_dir().join(format!(
            "tcode-default-system-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("AGENTS.md"), "root rules").unwrap();
        let context = ToolContext::new(&dir, &[]).unwrap();
        let systems = Arc::new(Mutex::new(Vec::new()));
        let (tx, _rx) = mpsc::unbounded_channel();
        let mut agent = Agent::new(
            Arc::new(SystemProvider {
                systems: systems.clone(),
            }),
            AgentConfig {
                system: None,
                project_context: Some(crate::context::ProjectContext::new(&dir, None, false)),
                ..Default::default()
            },
            Arc::new(ToolRegistry::new()),
            Arc::new(AutoInstructionApprover),
            context,
            tx,
        );
        let end = agent
            .run("hello".to_string(), CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(end, RunEnd::Completed);
        let recorded = systems.lock().unwrap();
        let system = recorded[0].as_deref().expect("default system prompt");
        assert!(system.starts_with(crate::prompt::base_system_prompt(None)));
        let environment = system.find("# Environment").expect("environment section");
        let context = system.find("# Project context").expect("project context");
        let model = system.find("# Model").expect("model section");
        let mode = system.find("AUTO MODE").expect("auto mode instruction");
        assert!(environment < context, "{system}");
        assert!(context < model, "{system}");
        assert!(model < mode, "{system}");
        assert!(system.contains("root rules"));
        assert!(system.contains("mock-model (provider: system-test)"));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn project_context_is_injected_into_the_system_prompt() {
        let dir = std::env::temp_dir().join(format!(
            "tcode-system-context-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("AGENTS.md"), "root rules").unwrap();
        let context = ToolContext::new(&dir, &[]).unwrap();
        let systems = Arc::new(Mutex::new(Vec::new()));
        let (tx, _rx) = mpsc::unbounded_channel();
        let mut agent = Agent::new(
            Arc::new(SystemProvider {
                systems: systems.clone(),
            }),
            AgentConfig {
                system: Some("base".to_string()),
                project_context: Some(crate::context::ProjectContext::new(&dir, None, false)),
                ..Default::default()
            },
            Arc::new(ToolRegistry::new()),
            Arc::new(ApprovalPolicy::AllowAll),
            context,
            tx,
        );
        let end = agent
            .run("hello".to_string(), CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(end, RunEnd::Completed);
        let recorded = systems.lock().unwrap();
        assert_eq!(recorded.len(), 1);
        let system = recorded[0].as_deref().expect("system prompt");
        assert!(system.starts_with("base"));
        assert!(system.contains("root rules"));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn nested_context_appears_on_the_next_turn() {
        let dir = std::env::temp_dir().join(format!(
            "tcode-nested-context-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(dir.join("packages/api/src")).unwrap();
        std::fs::write(dir.join("AGENTS.md"), "root rules").unwrap();
        std::fs::write(dir.join("packages/api/AGENTS.md"), "api rules").unwrap();
        std::fs::write(dir.join("packages/api/src/lib.rs"), "fn main() {}\n").unwrap();
        let context = ToolContext::new(&dir, &[]).unwrap();
        let requests = Arc::new(Mutex::new(Vec::new()));
        let calls = Arc::new(AtomicUsize::new(0));
        let (tx, _rx) = mpsc::unbounded_channel();
        let mut tools = ToolRegistry::new();
        tools.register(NoopRead);
        let mut agent = Agent::new(
            Arc::new(NestedProvider {
                calls: calls.clone(),
                requests: requests.clone(),
            }),
            AgentConfig {
                system: Some("base".to_string()),
                project_context: Some(crate::context::ProjectContext::new(&dir, None, false)),
                max_turns: 3,
                ..Default::default()
            },
            Arc::new(tools),
            Arc::new(ApprovalPolicy::AllowAll),
            context,
            tx,
        );
        let end = agent
            .run("inspect".to_string(), CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(end, RunEnd::Completed);
        let recorded = requests.lock().unwrap();
        assert_eq!(recorded.len(), 2);
        let first = recorded[0].0.as_deref().expect("first system prompt");
        let second = recorded[1].0.as_deref().expect("second system prompt");
        assert_eq!(second, first, "system prompt changed mid-session");
        assert!(first.contains("root rules"));
        assert!(!first.contains("api rules"));
        let update = prompt_update_text(&recorded[1].1);
        assert!(update.contains("Updated system prompt section \"project_context\""));
        assert!(update.contains("api rules"));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn context_refresh_updates_the_next_turn() {
        let dir = std::env::temp_dir().join(format!(
            "tcode-refresh-context-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("AGENTS.md"), "first rules").unwrap();
        let context = ToolContext::new(&dir, &[]).unwrap();
        let requests = Arc::new(Mutex::new(Vec::new()));
        let calls = Arc::new(AtomicUsize::new(0));
        let (tx, _rx) = mpsc::unbounded_channel();
        let mut tools = ToolRegistry::new();
        tools.register(RewriteContext);
        let mut agent = Agent::new(
            Arc::new(NestedProvider {
                calls: calls.clone(),
                requests: requests.clone(),
            }),
            AgentConfig {
                system: Some("base".to_string()),
                project_context: Some(crate::context::ProjectContext::new(&dir, None, false)),
                max_turns: 3,
                ..Default::default()
            },
            Arc::new(tools),
            Arc::new(ApprovalPolicy::AllowAll),
            context,
            tx,
        );
        let end = agent
            .run("inspect".to_string(), CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(end, RunEnd::Completed);
        let recorded = requests.lock().unwrap();
        assert_eq!(recorded.len(), 2);
        let first = recorded[0].0.as_deref().expect("first system prompt");
        let second = recorded[1].0.as_deref().expect("second system prompt");
        assert_eq!(second, first, "system prompt changed mid-session");
        assert!(first.contains("first rules"));
        let update = prompt_update_text(&recorded[1].1);
        assert!(update.contains("Updated system prompt section \"project_context\""));
        assert!(update.contains("second rules"));
        assert!(!update.contains("first rules"));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn context_targets_follow_file_tools() {
        let calls = vec![
            ToolCall {
                id: "1".into(),
                name: "read".into(),
                arguments: json!({"path": "packages/api/src/lib.rs"})
                    .to_string()
                    .into(),
            },
            ToolCall {
                id: "2".into(),
                name: "bash".into(),
                arguments: json!({"command": "cat x"}).to_string().into(),
            },
            ToolCall {
                id: "3".into(),
                name: "glob".into(),
                arguments: json!({"pattern": "*.rs", "path": "packages/api"})
                    .to_string()
                    .into(),
            },
            ToolCall {
                id: "4".into(),
                name: "read".into(),
                arguments: json!({"path": "blob://abc"}).to_string().into(),
            },
        ];
        let targets = context_targets(&calls, Path::new("/repo"));
        assert_eq!(
            targets,
            vec![
                Path::new("/repo/packages/api/src/lib.rs").to_path_buf(),
                Path::new("/repo/packages/api").to_path_buf()
            ]
        );
    }

    struct FinalTurnProvider {
        calls: AtomicUsize,
        seen: Arc<Mutex<Vec<(usize, String)>>>,
    }

    #[async_trait::async_trait]
    impl Provider for FinalTurnProvider {
        fn name(&self) -> &str {
            "final-turn-test"
        }

        async fn stream(
            &self,
            request: CompletionRequest,
            _cancel: CancellationToken,
        ) -> Result<BoxStream<'static, Result<ProviderEvent, ProviderError>>, ProviderError>
        {
            let call = self.calls.fetch_add(1, Ordering::SeqCst);
            let last = request
                .messages
                .last()
                .map(Message::text)
                .unwrap_or_default();
            self.seen.lock().unwrap().push((request.tools.len(), last));
            let events = if call == 0 {
                vec![
                    Ok(ProviderEvent::ToolCallDelta {
                        index: 0,
                        id: Some(Arc::from("call_1")),
                        name: Some(Arc::from("read")),
                        arguments: Arc::from(json!({"path": "note.txt"}).to_string().as_str()),
                    }),
                    Ok(ProviderEvent::Done {
                        stop: StopReason::Stop,
                    }),
                ]
            } else {
                vec![
                    Ok(ProviderEvent::Text(Arc::from("partial summary"))),
                    Ok(ProviderEvent::Done {
                        stop: StopReason::Stop,
                    }),
                ]
            };
            Ok(Box::pin(stream::iter(events)))
        }
    }

    #[tokio::test]
    async fn final_turn_disables_tools_and_returns_partial_summary() {
        let dir = std::env::temp_dir().join(format!(
            "tcode-final-turn-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("note.txt"), "note").unwrap();
        let context = ToolContext::new(&dir, &[]).unwrap();
        let mut tools = ToolRegistry::new();
        tools.register(NoopRead);
        let (tx, mut rx) = mpsc::unbounded_channel();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let mut agent = Agent::new(
            Arc::new(FinalTurnProvider {
                calls: AtomicUsize::new(0),
                seen: Arc::clone(&seen),
            }),
            AgentConfig {
                max_turns: 2,
                ..Default::default()
            },
            Arc::new(tools),
            Arc::new(ApprovalPolicy::AllowAll),
            context,
            tx,
        );
        let end = agent
            .run("hello".to_string(), CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(end, RunEnd::MaxTurns);
        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 2);
        assert!(seen[0].0 > 0, "first turn should advertise tools");
        assert_eq!(seen[1].0, 0, "last turn must not advertise tools");
        assert!(seen[1].1.contains("Tools are disabled"), "{}", seen[1].1);
        drop(seen);
        let last = agent.messages().last().expect("final summary message");
        assert!(last.text().contains("partial summary"), "{}", last.text());
        while let Ok(event) = rx.try_recv() {
            assert!(
                !matches!(event, AgentEvent::Error { .. }),
                "max turns must not emit an error event: {event:?}"
            );
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    struct BudgetProvider {
        calls: Arc<AtomicUsize>,
    }

    #[async_trait::async_trait]
    impl Provider for BudgetProvider {
        fn name(&self) -> &str {
            "deepseek"
        }

        async fn stream(
            &self,
            _request: CompletionRequest,
            _cancel: CancellationToken,
        ) -> Result<BoxStream<'static, Result<ProviderEvent, ProviderError>>, ProviderError>
        {
            if self.calls.fetch_add(1, Ordering::SeqCst) > 0 {
                return Err(ProviderError::Other(
                    "budget test made a second request".into(),
                ));
            }
            let events = vec![
                Ok(ProviderEvent::Usage(Usage {
                    input: 2_000_000,
                    output: 0,
                    cache_read: 0,
                    cache_write: 0,
                    cost_usd: None,
                })),
                Ok(ProviderEvent::ToolCallDelta {
                    index: 0,
                    id: Some(Arc::from("call_1")),
                    name: Some(Arc::from("bash")),
                    arguments: Arc::from("{}"),
                }),
                Ok(ProviderEvent::Done {
                    stop: StopReason::Stop,
                }),
            ];
            Ok(Box::pin(stream::iter(events)))
        }
    }

    #[tokio::test]
    async fn cost_budget_stops_before_the_next_turn() {
        let dir = std::env::temp_dir().join(format!(
            "tcode-budget-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let context = ToolContext::new(&dir, &[]).unwrap();
        let calls = Arc::new(AtomicUsize::new(0));
        let (tx, mut rx) = mpsc::unbounded_channel();
        let config = AgentConfig {
            model: "deepseek-flash".to_string(),
            max_turns: 4,
            max_cost_usd: Some(0.0001),
            ..Default::default()
        };
        let mut agent = Agent::new(
            Arc::new(BudgetProvider {
                calls: calls.clone(),
            }),
            config,
            Arc::new(ToolRegistry::new()),
            Arc::new(ApprovalPolicy::AllowAll),
            context,
            tx,
        );
        let end = agent
            .run("spend money".to_string(), CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(end, RunEnd::Budget);
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        let mut saw_budget = false;
        while let Ok(event) = rx.try_recv() {
            if matches!(event, AgentEvent::BudgetExceeded { .. }) {
                saw_budget = true;
            }
        }
        assert!(saw_budget);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn cancellation_is_aborted_without_an_error_event() {
        let dir = std::env::temp_dir().join(format!(
            "tcode-cancel-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let context = ToolContext::new(&dir, &[]).unwrap();
        let (tx, mut rx) = mpsc::unbounded_channel();
        let mut agent = Agent::new(
            Arc::new(CancelledProvider),
            AgentConfig::default(),
            Arc::new(ToolRegistry::new()),
            Arc::new(ApprovalPolicy::AllowAll),
            context,
            tx,
        );

        let end = agent
            .run("hello".to_string(), CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(end, RunEnd::Aborted);
        let mut saw_error = false;
        while let Ok(event) = rx.try_recv() {
            if matches!(event, AgentEvent::Error { .. }) {
                saw_error = true;
            }
        }
        assert!(!saw_error, "cancellation emitted an Error event");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn provider_messages_repair_aborted_history() {
        let call = ToolCall {
            id: "call-1".into(),
            name: "read".into(),
            arguments: "{}".into(),
        };
        let dangling = ToolCall {
            id: "call-2".into(),
            name: "bash".into(),
            arguments: "{}".into(),
        };
        let result = ToolResult {
            call_id: "call-1".into(),
            content: "ok".into(),
            is_error: false,
            usage: None,
            attachments: Vec::new(),
        };
        let messages = vec![
            Message::user("first"),
            Message::assistant_blocks(Vec::new(), Usage::default(), StopReason::Aborted),
            Message::assistant_blocks(
                vec![ContentBlock::ToolCall(call)],
                Usage::default(),
                StopReason::Stop,
            ),
            Message::tool(result),
            Message::assistant_blocks(
                vec![ContentBlock::ToolCall(dangling)],
                Usage::default(),
                StopReason::Aborted,
            ),
            Message::user("retry"),
            Message::tool(ToolResult {
                call_id: "orphan".into(),
                content: "nope".into(),
                is_error: true,
                usage: None,
                attachments: Vec::new(),
            }),
        ];
        let filtered = provider_messages(&messages);
        assert_eq!(filtered.len(), 4);
        assert_eq!(filtered[0].role, Role::User);
        assert_eq!(filtered[1].role, Role::Assistant);
        assert_eq!(filtered[2].role, Role::Tool);
        assert_eq!(filtered[3].role, Role::User);
        assert!(filtered
            .iter()
            .all(|message| !(message.role == Role::Assistant && message.blocks.is_empty())));
        assert_eq!(
            filtered
                .iter()
                .flat_map(Message::tool_calls)
                .map(|call| call.id.as_ref())
                .collect::<Vec<_>>(),
            ["call-1"]
        );
    }

    #[test]
    fn sanitizes_provider_titles() {
        assert_eq!(sanitize_title("\"Fix resume flow.\"\n"), "Fix resume flow");
        assert_eq!(sanitize_title(""), "");
    }

    #[test]
    fn undo_removes_the_last_user_turn() {
        let dir = std::env::temp_dir().join(format!(
            "tcode-undo-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let context = ToolContext::new(&dir, &[]).unwrap();
        let (tx, _rx) = mpsc::unbounded_channel();
        let mut agent = Agent::new(
            Arc::new(CancelledProvider),
            AgentConfig::default(),
            Arc::new(ToolRegistry::new()),
            Arc::new(ApprovalPolicy::AllowAll),
            context,
            tx,
        )
        .with_messages(vec![
            Message::user("first"),
            Message::assistant("one", Usage::default(), StopReason::Stop),
            Message::user("second"),
            Message::synthetic_user(
                MessageKind::PromptUpdate,
                "[System prompt update]\nUpdated system prompt section \"model\"",
            ),
            Message::assistant("two", Usage::default(), StopReason::Stop),
        ]);
        assert!(agent.undo_last_turn());
        assert_eq!(agent.messages().len(), 2);
        assert_eq!(agent.messages()[0].text(), "first");
        assert_eq!(agent.messages()[1].text(), "one");
        assert!(agent.prompt_sent.is_none());
        assert!(agent.undo_last_turn());
        assert!(agent.messages().is_empty());
        assert!(!agent.undo_last_turn());
        let _ = std::fs::remove_dir_all(dir);
    }

    struct SteeringProvider {
        steering: Arc<Mutex<VecDeque<UserPrompt>>>,
        requests: Arc<Mutex<Vec<Vec<String>>>>,
    }

    #[async_trait::async_trait]
    impl Provider for SteeringProvider {
        fn name(&self) -> &str {
            "steering-test"
        }

        async fn stream(
            &self,
            request: CompletionRequest,
            _cancel: CancellationToken,
        ) -> Result<BoxStream<'static, Result<ProviderEvent, ProviderError>>, ProviderError>
        {
            let texts: Vec<String> = request.messages.iter().map(Message::text).collect();
            let first = {
                let mut requests = self.requests.lock().unwrap();
                requests.push(texts);
                requests.len() == 1
            };
            let events = if first {
                self.steering
                    .lock()
                    .unwrap()
                    .push_back(UserPrompt::from("steer me"));
                vec![
                    Ok(ProviderEvent::ToolCallDelta {
                        index: 0,
                        id: Some(Arc::from("call_1")),
                        name: Some(Arc::from("missing")),
                        arguments: Arc::from("{}"),
                    }),
                    Ok(ProviderEvent::Done {
                        stop: StopReason::Stop,
                    }),
                ]
            } else {
                vec![
                    Ok(ProviderEvent::Text(Arc::from("done"))),
                    Ok(ProviderEvent::Done {
                        stop: StopReason::Stop,
                    }),
                ]
            };
            Ok(Box::pin(stream::iter(events)))
        }
    }

    #[tokio::test]
    async fn steering_messages_join_the_next_turn() {
        let dir = std::env::temp_dir().join(format!(
            "tcode-steering-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let context = ToolContext::new(&dir, &[]).unwrap();
        let requests = Arc::new(Mutex::new(Vec::new()));
        let steering = Arc::new(Mutex::new(VecDeque::new()));
        let (tx, _rx) = mpsc::unbounded_channel();
        let mut agent = Agent::new(
            Arc::new(SteeringProvider {
                steering: steering.clone(),
                requests: requests.clone(),
            }),
            AgentConfig {
                max_turns: 3,
                ..Default::default()
            },
            Arc::new(ToolRegistry::new()),
            Arc::new(ApprovalPolicy::AllowAll),
            context,
            tx,
        );
        agent.steering = steering;
        let end = agent
            .run("start".to_string(), CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(end, RunEnd::Completed);
        let recorded = requests.lock().unwrap();
        assert_eq!(recorded.len(), 2);
        assert!(recorded[1].iter().any(|text| text == "steer me"));
        let _ = std::fs::remove_dir_all(dir);
    }

    struct FinalTurnSteeringProvider {
        steering: Arc<Mutex<VecDeque<UserPrompt>>>,
        requests: Arc<Mutex<Vec<Vec<String>>>>,
    }

    #[async_trait::async_trait]
    impl Provider for FinalTurnSteeringProvider {
        fn name(&self) -> &str {
            "final-turn-steering-test"
        }

        async fn stream(
            &self,
            request: CompletionRequest,
            _cancel: CancellationToken,
        ) -> Result<BoxStream<'static, Result<ProviderEvent, ProviderError>>, ProviderError>
        {
            let texts: Vec<String> = request.messages.iter().map(Message::text).collect();
            let first = {
                let mut requests = self.requests.lock().unwrap();
                requests.push(texts);
                requests.len() == 1
            };
            let events = if first {
                let mut steer = UserPrompt::text("steer during final answer");
                steer.submission_id = Some(8);
                self.steering.lock().unwrap().push_back(steer);
                vec![
                    Ok(ProviderEvent::Text(Arc::from("first answer"))),
                    Ok(ProviderEvent::Done {
                        stop: StopReason::Stop,
                    }),
                ]
            } else {
                vec![
                    Ok(ProviderEvent::Text(Arc::from("second answer"))),
                    Ok(ProviderEvent::Done {
                        stop: StopReason::Stop,
                    }),
                ]
            };
            Ok(Box::pin(stream::iter(events)))
        }
    }

    #[tokio::test]
    async fn steering_during_final_answer_continues_the_run() {
        let dir = std::env::temp_dir().join(format!(
            "tcode-final-steering-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let context = ToolContext::new(&dir, &[]).unwrap();
        let requests = Arc::new(Mutex::new(Vec::new()));
        let steering = Arc::new(Mutex::new(VecDeque::new()));
        let (tx, mut rx) = mpsc::unbounded_channel();
        let mut agent = Agent::new(
            Arc::new(FinalTurnSteeringProvider {
                steering: steering.clone(),
                requests: requests.clone(),
            }),
            AgentConfig {
                max_turns: 4,
                ..Default::default()
            },
            Arc::new(ToolRegistry::new()),
            Arc::new(ApprovalPolicy::AllowAll),
            context,
            tx,
        );
        agent.steering = steering;
        let mut prompt = UserPrompt::text("start");
        prompt.submission_id = Some(7);
        let end = agent
            .run_user(prompt, CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(end, RunEnd::Completed);
        let recorded = requests.lock().unwrap();
        assert_eq!(recorded.len(), 2, "steer must start another turn");
        assert_eq!(recorded[1][0], "start");
        assert!(recorded[1].iter().any(|text| text == "first answer"));
        assert!(recorded[1]
            .iter()
            .any(|text| text == "steer during final answer"));
        drop(recorded);
        let mut delivered = Vec::new();
        while let Ok(event) = rx.try_recv() {
            if let AgentEvent::UserPromptDelivered {
                submission_id,
                kind,
                text,
                ..
            } = event
            {
                delivered.push((submission_id, kind, text));
            }
        }
        assert_eq!(
            delivered,
            vec![
                (Some(7), UserPromptKind::Prompt, "start".to_string()),
                (
                    Some(8),
                    UserPromptKind::Steer,
                    "steer during final answer".to_string()
                ),
            ]
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    struct SteeringTool {
        steering: Arc<Mutex<VecDeque<UserPrompt>>>,
    }

    #[async_trait::async_trait]
    impl Tool for SteeringTool {
        fn name(&self) -> &str {
            "steer_tool"
        }

        fn description(&self) -> &str {
            "queues a steering message and succeeds"
        }

        fn schema(&self) -> Value {
            json!({"type": "object", "properties": {}, "additionalProperties": false})
        }

        fn tier(&self) -> ToolTier {
            ToolTier::Read
        }

        async fn execute(
            &self,
            _ctx: &ToolContext,
            _args: Value,
            _cancel: CancellationToken,
        ) -> Result<ToolOutput, crate::tool::ToolError> {
            let mut steer = UserPrompt::text("cut the batch");
            steer.submission_id = Some(11);
            self.steering.lock().unwrap().push_back(steer);
            Ok(ToolOutput::new("first done", "first done"))
        }
    }

    struct CountingTool {
        runs: Arc<AtomicUsize>,
    }

    #[async_trait::async_trait]
    impl Tool for CountingTool {
        fn name(&self) -> &str {
            "second_tool"
        }

        fn description(&self) -> &str {
            "must be skipped after a steer"
        }

        fn schema(&self) -> Value {
            json!({"type": "object", "properties": {}, "additionalProperties": false})
        }

        fn tier(&self) -> ToolTier {
            ToolTier::Read
        }

        async fn execute(
            &self,
            _ctx: &ToolContext,
            _args: Value,
            _cancel: CancellationToken,
        ) -> Result<ToolOutput, crate::tool::ToolError> {
            self.runs.fetch_add(1, Ordering::SeqCst);
            Ok(ToolOutput::new("second ran", "second ran"))
        }
    }

    struct BatchSteerProvider {
        requests: Arc<Mutex<Vec<Vec<Message>>>>,
    }

    #[async_trait::async_trait]
    impl Provider for BatchSteerProvider {
        fn name(&self) -> &str {
            "batch-steer-test"
        }

        async fn stream(
            &self,
            request: CompletionRequest,
            _cancel: CancellationToken,
        ) -> Result<BoxStream<'static, Result<ProviderEvent, ProviderError>>, ProviderError>
        {
            let first = {
                let mut requests = self.requests.lock().unwrap();
                requests.push(request.messages);
                requests.len() == 1
            };
            let events = if first {
                vec![
                    Ok(ProviderEvent::ToolCallDelta {
                        index: 0,
                        id: Some(Arc::from("c1")),
                        name: Some(Arc::from("steer_tool")),
                        arguments: Arc::from("{}"),
                    }),
                    Ok(ProviderEvent::ToolCallDelta {
                        index: 1,
                        id: Some(Arc::from("c2")),
                        name: Some(Arc::from("second_tool")),
                        arguments: Arc::from("{}"),
                    }),
                    Ok(ProviderEvent::Done {
                        stop: StopReason::Stop,
                    }),
                ]
            } else {
                vec![
                    Ok(ProviderEvent::Text(Arc::from("finished"))),
                    Ok(ProviderEvent::Done {
                        stop: StopReason::Stop,
                    }),
                ]
            };
            Ok(Box::pin(stream::iter(events)))
        }
    }

    #[tokio::test]
    async fn steering_skips_the_remaining_tool_batch() {
        let dir = std::env::temp_dir().join(format!(
            "tcode-batch-steering-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let steering = Arc::new(Mutex::new(VecDeque::new()));
        let runs = Arc::new(AtomicUsize::new(0));
        let mut tools = ToolRegistry::new();
        tools.register(SteeringTool {
            steering: Arc::clone(&steering),
        });
        tools.register(CountingTool {
            runs: Arc::clone(&runs),
        });
        let requests = Arc::new(Mutex::new(Vec::new()));
        let (tx, mut rx) = mpsc::unbounded_channel();
        let mut agent = Agent::new(
            Arc::new(BatchSteerProvider {
                requests: Arc::clone(&requests),
            }),
            AgentConfig {
                max_turns: 4,
                ..Default::default()
            },
            Arc::new(tools),
            Arc::new(ApprovalPolicy::AllowAll),
            ToolContext::new(&dir, &[]).unwrap(),
            tx,
        );
        agent.steering = steering;
        let end = agent
            .run("start".to_string(), CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(end, RunEnd::Completed);
        assert_eq!(
            runs.load(Ordering::SeqCst),
            0,
            "tool after the steer must not run"
        );
        let recorded = requests.lock().unwrap();
        assert_eq!(recorded.len(), 2);
        let results: Vec<String> = recorded[1]
            .iter()
            .flat_map(|message| message.tool_results().map(|result| result.content.clone()))
            .collect();
        assert!(results.iter().any(|content| content == "first done"));
        assert!(results
            .iter()
            .any(|content| content == "not executed: steered"));
        assert!(recorded[1]
            .iter()
            .any(|message| message.text() == "cut the batch"));
        drop(recorded);
        let mut delivered = Vec::new();
        while let Ok(event) = rx.try_recv() {
            if let AgentEvent::UserPromptDelivered {
                submission_id,
                kind,
                text,
                ..
            } = event
            {
                delivered.push((submission_id, kind, text));
            }
        }
        assert!(delivered.contains(&(
            Some(11),
            UserPromptKind::Steer,
            "cut the batch".to_string()
        )));
        let _ = std::fs::remove_dir_all(dir);
    }

    struct InterruptStreamProvider {
        steering: Arc<Mutex<VecDeque<UserPrompt>>>,
        requests: Arc<Mutex<Vec<Vec<String>>>>,
    }

    #[async_trait::async_trait]
    impl Provider for InterruptStreamProvider {
        fn name(&self) -> &str {
            "interrupt-stream-test"
        }

        async fn stream(
            &self,
            request: CompletionRequest,
            _cancel: CancellationToken,
        ) -> Result<BoxStream<'static, Result<ProviderEvent, ProviderError>>, ProviderError>
        {
            let texts: Vec<String> = request.messages.iter().map(Message::text).collect();
            let first = {
                let mut requests = self.requests.lock().unwrap();
                requests.push(texts);
                requests.len() == 1
            };
            if first {
                let mut steer = UserPrompt::text("steer mid-stream");
                steer.submission_id = Some(9);
                self.steering.lock().unwrap().push_back(steer);
                let head = stream::iter(vec![Ok(ProviderEvent::Text(Arc::from("partial answer")))]);
                let tail = stream::pending::<Result<ProviderEvent, ProviderError>>();
                Ok(Box::pin(head.chain(tail)))
            } else {
                Ok(Box::pin(stream::iter(vec![
                    Ok(ProviderEvent::Text(Arc::from("full answer"))),
                    Ok(ProviderEvent::Done {
                        stop: StopReason::Stop,
                    }),
                ])))
            }
        }
    }

    #[tokio::test]
    async fn interrupt_on_steer_cuts_the_stream_and_continues_the_run() {
        let dir = std::env::temp_dir().join(format!(
            "tcode-interrupt-steer-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let steering = Arc::new(Mutex::new(VecDeque::new()));
        let requests = Arc::new(Mutex::new(Vec::new()));
        let (tx, _rx) = mpsc::unbounded_channel();
        let mut agent = Agent::new(
            Arc::new(InterruptStreamProvider {
                steering: Arc::clone(&steering),
                requests: Arc::clone(&requests),
            }),
            AgentConfig {
                max_turns: 4,
                interrupt_on_steer: true,
                ..Default::default()
            },
            Arc::new(ToolRegistry::new()),
            Arc::new(ApprovalPolicy::AllowAll),
            ToolContext::new(&dir, &[]).unwrap(),
            tx,
        );
        agent.steering = steering;
        let end = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            agent.run("start".to_string(), CancellationToken::new()),
        )
        .await
        .expect("interrupt_on_steer timed out")
        .unwrap();
        assert_eq!(end, RunEnd::Completed);
        let recorded = requests.lock().unwrap();
        assert_eq!(recorded.len(), 2, "steer must re-request immediately");
        assert!(recorded[1].iter().any(|text| text == "partial answer"));
        assert!(recorded[1].iter().any(|text| text == "steer mid-stream"));
        drop(recorded);
        let messages = agent.messages();
        assert!(messages
            .iter()
            .any(|message| message.role == Role::Assistant && message.text() == "partial answer"));
        assert!(messages
            .iter()
            .any(|message| message.role == Role::User && message.text() == "steer mid-stream"));
        assert!(messages
            .iter()
            .any(|message| message.role == Role::Assistant && message.text() == "full answer"));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn protected_writes_cover_agent_and_build_files() {
        assert!(is_protected_write("write", &json!({"path": "AGENTS.md"})));
        assert!(is_protected_write(
            "write",
            &json!({"path": "AGENTS.override.md"})
        ));
        assert!(is_protected_write(
            "edit",
            &json!({"path": ".git/hooks/pre-commit"})
        ));
        assert!(is_protected_write(
            "write",
            &json!({"path": ".github/workflows/ci.yml"})
        ));
        assert!(is_protected_write(
            "write",
            &json!({"path": ".tcode/permissions.json"})
        ));
        assert!(!is_protected_write(
            "write",
            &json!({"path": "src/main.rs"})
        ));
        assert!(!is_protected_write("read", &json!({"path": "AGENTS.md"})));
    }
    struct CaptureApprover {
        seen: Arc<Mutex<Vec<Option<Arc<ReviewContext>>>>>,
    }

    #[async_trait::async_trait]
    impl Approver for CaptureApprover {
        async fn approve(
            &self,
            request: ApprovalRequest,
            _cancel: CancellationToken,
        ) -> ApprovalOutcome {
            self.seen.lock().unwrap().push(request.context.clone());
            ApprovalOutcome::allow().with_usage(Usage {
                input: 3,
                output: 1,
                ..Usage::default()
            })
        }

        fn needs_context(&self) -> bool {
            true
        }
    }

    struct OneToolProvider {
        calls: AtomicUsize,
    }

    #[async_trait::async_trait]
    impl Provider for OneToolProvider {
        fn name(&self) -> &str {
            "one-tool-test"
        }

        async fn stream(
            &self,
            _request: CompletionRequest,
            _cancel: CancellationToken,
        ) -> Result<BoxStream<'static, Result<ProviderEvent, ProviderError>>, ProviderError>
        {
            let first = self.calls.fetch_add(1, Ordering::SeqCst) == 0;
            let events = if first {
                vec![
                    Ok(ProviderEvent::ToolCallDelta {
                        index: 0,
                        id: Some(Arc::from("call_1")),
                        name: Some(Arc::from("read")),
                        arguments: Arc::from(json!({"path": "note.txt"}).to_string().as_str()),
                    }),
                    Ok(ProviderEvent::Done {
                        stop: StopReason::Stop,
                    }),
                ]
            } else {
                vec![
                    Ok(ProviderEvent::Text(Arc::from("done"))),
                    Ok(ProviderEvent::Done {
                        stop: StopReason::Stop,
                    }),
                ]
            };
            Ok(Box::pin(stream::iter(events)))
        }
    }

    #[tokio::test]
    async fn reviewer_context_and_usage_reach_the_agent() {
        let dir = std::env::temp_dir().join(format!(
            "tcode-review-context-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("note.txt"), "note").unwrap();
        let context = ToolContext::new(&dir, &[]).unwrap();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let (tx, mut rx) = mpsc::unbounded_channel();
        let mut tools = ToolRegistry::new();
        tools.register(NoopRead);
        let mut agent = Agent::new(
            Arc::new(OneToolProvider {
                calls: AtomicUsize::new(0),
            }),
            AgentConfig {
                project_context: Some(crate::context::ProjectContext::new(&dir, None, false)),
                ..Default::default()
            },
            Arc::new(tools),
            Arc::new(CaptureApprover { seen: seen.clone() }),
            context,
            tx,
        );
        let end = agent
            .run("hello".to_string(), CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(end, RunEnd::Completed);
        let captured = seen.lock().unwrap();
        let context = captured[0].as_ref().expect("review context");
        assert_eq!(context.user_messages, vec!["hello".to_string()]);
        assert_eq!(context.cwd, dir.canonicalize().unwrap());
        drop(captured);
        let mut saw_review_usage = false;
        while let Ok(event) = rx.try_recv() {
            if let AgentEvent::Usage(usage) = event {
                saw_review_usage |= usage.input == 3 && usage.output == 1;
            }
        }
        assert!(saw_review_usage, "reviewer usage event was not emitted");
        let _ = std::fs::remove_dir_all(dir);
    }

    struct FlakyProvider {
        calls: Arc<AtomicUsize>,
        fail_after_text: bool,
    }

    #[async_trait::async_trait]
    impl Provider for FlakyProvider {
        fn name(&self) -> &str {
            "flaky-test"
        }

        async fn stream(
            &self,
            _request: CompletionRequest,
            _cancel: CancellationToken,
        ) -> Result<BoxStream<'static, Result<ProviderEvent, ProviderError>>, ProviderError>
        {
            let attempt = self.calls.fetch_add(1, Ordering::SeqCst);
            if attempt == 0 && !self.fail_after_text {
                return Err(ProviderError::Http("connection reset".to_string()));
            }
            if attempt == 0 && self.fail_after_text {
                return Ok(Box::pin(stream::iter(vec![
                    Ok(ProviderEvent::Text(Arc::from("partial"))),
                    Err(ProviderError::Idle(std::time::Duration::from_secs(1))),
                ])));
            }
            Ok(Box::pin(stream::iter(vec![
                Ok(ProviderEvent::Text(Arc::from("recovered"))),
                Ok(ProviderEvent::Done {
                    stop: StopReason::Stop,
                }),
            ])))
        }
    }

    #[tokio::test]
    async fn retries_a_failed_call_before_any_output() {
        let calls = Arc::new(AtomicUsize::new(0));
        let (tx, _rx) = mpsc::unbounded_channel();
        let mut agent = Agent::new(
            Arc::new(FlakyProvider {
                calls: calls.clone(),
                fail_after_text: false,
            }),
            AgentConfig::default(),
            Arc::new(ToolRegistry::new()),
            Arc::new(ApprovalPolicy::AllowAll),
            ToolContext::new(std::env::temp_dir(), &[]).unwrap(),
            tx,
        );
        let end = agent
            .run("hello".to_string(), CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(end, RunEnd::Completed);
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        assert_eq!(agent.messages().last().unwrap().text(), "recovered");
    }

    #[tokio::test]
    async fn does_not_retry_after_streamed_text() {
        let calls = Arc::new(AtomicUsize::new(0));
        let (tx, _rx) = mpsc::unbounded_channel();
        let mut agent = Agent::new(
            Arc::new(FlakyProvider {
                calls: calls.clone(),
                fail_after_text: true,
            }),
            AgentConfig::default(),
            Arc::new(ToolRegistry::new()),
            Arc::new(ApprovalPolicy::AllowAll),
            ToolContext::new(std::env::temp_dir(), &[]).unwrap(),
            tx,
        );
        let error = agent
            .run("hello".to_string(), CancellationToken::new())
            .await
            .expect_err("stream failure must surface");
        assert!(error.is_retryable());
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    struct OverloadedProvider {
        calls: Arc<AtomicUsize>,
        after_text: bool,
    }

    #[async_trait::async_trait]
    impl Provider for OverloadedProvider {
        fn name(&self) -> &str {
            "overloaded-test"
        }

        async fn stream(
            &self,
            _request: CompletionRequest,
            _cancel: CancellationToken,
        ) -> Result<BoxStream<'static, Result<ProviderEvent, ProviderError>>, ProviderError>
        {
            let attempt = self.calls.fetch_add(1, Ordering::SeqCst);
            if attempt == 0 {
                let error = ProviderError::Status {
                    status: 529,
                    message: "Overloaded".to_string(),
                    retry_after: None,
                };
                if self.after_text {
                    return Ok(Box::pin(stream::iter(vec![
                        Ok(ProviderEvent::Text(Arc::from("partial"))),
                        Err(error),
                    ])));
                }
                return Err(error);
            }
            Ok(Box::pin(stream::iter(vec![
                Ok(ProviderEvent::Text(Arc::from("recovered"))),
                Ok(ProviderEvent::Done {
                    stop: StopReason::Stop,
                }),
            ])))
        }
    }

    #[tokio::test]
    async fn retries_overloaded_stream_error_before_any_output() {
        let calls = Arc::new(AtomicUsize::new(0));
        let (tx, _rx) = mpsc::unbounded_channel();
        let mut agent = Agent::new(
            Arc::new(OverloadedProvider {
                calls: calls.clone(),
                after_text: false,
            }),
            AgentConfig::default(),
            Arc::new(ToolRegistry::new()),
            Arc::new(ApprovalPolicy::AllowAll),
            ToolContext::new(std::env::temp_dir(), &[]).unwrap(),
            tx,
        );
        let end = agent
            .run("hello".to_string(), CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(end, RunEnd::Completed);
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        assert_eq!(agent.messages().last().unwrap().text(), "recovered");
    }

    #[tokio::test]
    async fn does_not_retry_overloaded_error_after_streamed_text() {
        let calls = Arc::new(AtomicUsize::new(0));
        let (tx, _rx) = mpsc::unbounded_channel();
        let mut agent = Agent::new(
            Arc::new(OverloadedProvider {
                calls: calls.clone(),
                after_text: true,
            }),
            AgentConfig::default(),
            Arc::new(ToolRegistry::new()),
            Arc::new(ApprovalPolicy::AllowAll),
            ToolContext::new(std::env::temp_dir(), &[]).unwrap(),
            tx,
        );
        let error = agent
            .run("hello".to_string(), CancellationToken::new())
            .await
            .expect_err("overloaded stream failure must surface");
        assert_eq!(error.status(), Some(529));
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    struct RetryAfterProvider {
        calls: Arc<AtomicUsize>,
        retry_after: Option<std::time::Duration>,
        always_fail: bool,
    }

    #[async_trait::async_trait]
    impl Provider for RetryAfterProvider {
        fn name(&self) -> &str {
            "retry-after-test"
        }

        async fn stream(
            &self,
            _request: CompletionRequest,
            _cancel: CancellationToken,
        ) -> Result<BoxStream<'static, Result<ProviderEvent, ProviderError>>, ProviderError>
        {
            let attempt = self.calls.fetch_add(1, Ordering::SeqCst);
            if attempt == 0 || self.always_fail {
                return Err(ProviderError::Status {
                    status: 429,
                    message: "slow down".to_string(),
                    retry_after: self
                        .retry_after
                        .and_then(crate::provider::RetryAfter::from_delay),
                });
            }
            Ok(Box::pin(stream::iter(vec![
                Ok(ProviderEvent::Text(Arc::from("recovered"))),
                Ok(ProviderEvent::Done {
                    stop: StopReason::Stop,
                }),
            ])))
        }
    }

    #[tokio::test]
    async fn retry_notice_honors_server_retry_after_over_backoff() {
        let calls = Arc::new(AtomicUsize::new(0));
        let (tx, mut rx) = mpsc::unbounded_channel();
        let mut agent = Agent::new(
            Arc::new(RetryAfterProvider {
                calls: calls.clone(),
                retry_after: Some(std::time::Duration::from_millis(120)),
                always_fail: false,
            }),
            AgentConfig::default(),
            Arc::new(ToolRegistry::new()),
            Arc::new(ApprovalPolicy::AllowAll),
            ToolContext::new(std::env::temp_dir(), &[]).unwrap(),
            tx,
        );
        let end = agent
            .run("hello".to_string(), CancellationToken::new())
            .await
            .unwrap();
        assert!(matches!(end, RunEnd::Completed));
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        let mut notice = String::new();
        while let Ok(event) = rx.try_recv() {
            if let AgentEvent::Notice { message } = event {
                if message.contains("retrying in") {
                    notice = message;
                }
            }
        }
        let wait_ms: u128 = notice
            .split("retrying in ")
            .nth(1)
            .expect("retry notice")
            .split(" ms")
            .next()
            .unwrap()
            .parse()
            .unwrap();
        assert!((50..=200).contains(&wait_ms), "{notice}");
    }

    #[tokio::test]
    async fn cancel_interrupts_retry_backoff_before_the_wait_ends() {
        let calls = Arc::new(AtomicUsize::new(0));
        let (tx, _rx) = mpsc::unbounded_channel();
        let mut agent = Agent::new(
            Arc::new(RetryAfterProvider {
                calls: calls.clone(),
                retry_after: Some(std::time::Duration::from_secs(5)),
                always_fail: true,
            }),
            AgentConfig::default(),
            Arc::new(ToolRegistry::new()),
            Arc::new(ApprovalPolicy::AllowAll),
            ToolContext::new(std::env::temp_dir(), &[]).unwrap(),
            tx,
        );
        let cancel = CancellationToken::new();
        let child = cancel.clone();
        let canceller = tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            child.cancel();
        });
        let started = std::time::Instant::now();
        let end = agent.run("hello".to_string(), cancel).await.unwrap();
        canceller.await.unwrap();
        assert_eq!(end, RunEnd::Aborted);
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert!(
            started.elapsed() < std::time::Duration::from_secs(2),
            "cancel waited for the full retry-after delay"
        );
    }

    #[test]
    fn compaction_threshold_reserves_output_and_caps_large_windows() {
        let threshold = |window: usize| {
            compaction_agent(
                AgentConfig {
                    context_window_tokens: window,
                    ..Default::default()
                },
                Vec::new(),
            )
            .compact_threshold_tokens()
        };
        // 0.8 * 200k stays under the 15% reserve budget (170k).
        assert_eq!(threshold(200_000), 160_000);
        // A 1M window compacts at the absolute ceiling instead of 839k.
        assert_eq!(threshold(1_048_576), 690_000);
        // Tiny test windows still get a usable threshold below the window.
        assert_eq!(threshold(10), 8);
    }

    #[test]
    fn estimate_counts_replayed_reasoning_and_learns_calibration() {
        let reasoning = Message::assistant_blocks(
            vec![ContentBlock::Reasoning(Arc::from("r".repeat(4_000)))],
            Usage::default(),
            StopReason::Stop,
        );
        assert!(
            Agent::message_tokens(&reasoning) >= 1_000,
            "reasoning replay must count toward the context estimate"
        );

        let mut agent = compaction_agent(
            AgentConfig::default(),
            vec![
                Message::assistant(
                    "done",
                    Usage {
                        input: 5_000,
                        ..Default::default()
                    },
                    StopReason::Stop,
                ),
                Message::user("x".repeat(4_000)),
            ],
        );
        let before = agent.estimate_tokens();
        agent.learn_estimate_calibration(2_000, 3_000);
        assert!((agent.estimate_calibration - 1.5).abs() < 0.001);
        assert!(agent.estimate_tokens() > before);
        agent.learn_estimate_calibration(1_000, 9_000);
        assert_eq!(agent.estimate_calibration, 1.5);
    }

    struct TodoContinuationProvider {
        calls: Arc<AtomicUsize>,
    }

    #[async_trait::async_trait]
    impl Provider for TodoContinuationProvider {
        fn name(&self) -> &str {
            "todo-continuation-test"
        }

        async fn stream(
            &self,
            _request: CompletionRequest,
            _cancel: CancellationToken,
        ) -> Result<BoxStream<'static, Result<ProviderEvent, ProviderError>>, ProviderError>
        {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Ok(Box::pin(stream::iter(vec![
                Ok(ProviderEvent::Text(Arc::from("still working"))),
                Ok(ProviderEvent::Done {
                    stop: StopReason::Stop,
                }),
            ])))
        }
    }

    #[tokio::test]
    async fn incomplete_todos_trigger_a_bounded_auto_continuation() {
        let calls = Arc::new(AtomicUsize::new(0));
        let (tx, _rx) = mpsc::unbounded_channel();
        let context = ToolContext::new(std::env::temp_dir(), &[]).unwrap();
        context.with_state(|state| {
            state.todos = vec![
                TodoItem {
                    id: 1,
                    text: "finish implementation".to_string(),
                    status: TodoStatus::InProgress,
                    evidence: None,
                    waiting_on: None,
                },
                TodoItem {
                    id: 2,
                    text: "run checks".to_string(),
                    status: TodoStatus::Pending,
                    evidence: None,
                    waiting_on: None,
                },
            ];
        });
        let mut agent = Agent::new(
            Arc::new(TodoContinuationProvider {
                calls: calls.clone(),
            }),
            AgentConfig::default(),
            Arc::new(ToolRegistry::new()),
            Arc::new(ApprovalPolicy::AllowAll),
            context,
            tx,
        );
        let end = agent
            .run("finish the work".to_string(), CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(end, RunEnd::Completed);
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        let continuation = agent
            .messages()
            .iter()
            .find(|message| message.kind == Some(MessageKind::TodoContinuation))
            .expect("todo continuation message");
        let text = continuation.text();
        assert!(text.contains("2 incomplete todos"), "{text}");
        assert!(
            text.contains("[in_progress] 1. finish implementation"),
            "{text}"
        );
        assert!(text.contains("not a message from the user"), "{text}");
        assert!(
            agent
                .messages()
                .iter()
                .filter(|message| message.kind == Some(MessageKind::TodoContinuation))
                .count()
                == 1,
            "an unchanged todo list must not be poked again"
        );
    }

    #[tokio::test]
    async fn goal_lifecycle_pause_resume_budget_and_drop() {
        let dir = std::env::temp_dir().join(format!(
            "tcode-goal-lifecycle-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let (tx, mut rx) = mpsc::unbounded_channel();
        let mut agent = Agent::new(
            Arc::new(ImmediateProvider),
            AgentConfig {
                max_goal_token_budget: Some(200),
                ..Default::default()
            },
            Arc::new(ToolRegistry::new()),
            Arc::new(ApprovalPolicy::AllowAll),
            ToolContext::new(&dir, &[]).unwrap(),
            tx,
        );
        assert!(agent.goal_set("ship it", Some(201)).is_err());
        let goal = agent.goal_set("ship it", Some(100)).unwrap();
        assert_eq!(goal.status, GoalStatus::Active);
        assert!(agent.active_tools.contains("goal"));
        assert!(matches!(
            rx.try_recv(),
            Ok(AgentEvent::GoalUpdated { goal: Some(_) })
        ));

        assert_eq!(agent.goal_pause("test").unwrap().status, GoalStatus::Paused);
        assert_eq!(agent.goal_resume().unwrap().status, GoalStatus::Active);

        agent
            .tool_context
            .with_state(|state| state.goal.as_mut().unwrap().tokens_used = 100);
        assert!(agent.account_goal_progress());
        assert_eq!(
            agent.goal_snapshot().unwrap().status,
            GoalStatus::BudgetLimited
        );
        assert!(agent.goal_resume().is_err());
        assert_eq!(
            agent.goal_set_budget(Some(200)).unwrap().status,
            GoalStatus::Active
        );
        assert!(agent.goal_drop().unwrap().is_none());
        assert!(agent.goal_snapshot().is_none());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn goal_is_rejected_in_plan_mode() {
        let (tx, _rx) = mpsc::unbounded_channel();
        let mut agent = Agent::new(
            Arc::new(ImmediateProvider),
            AgentConfig::default(),
            Arc::new(ToolRegistry::new()),
            Arc::new(ApprovalPolicy::Plan),
            ToolContext::new(std::env::temp_dir(), &[]).unwrap(),
            tx,
        );
        let error = agent.goal_set("ship it", None).unwrap_err();
        assert!(error.contains("plan mode"), "{error}");
    }

    #[tokio::test]
    async fn goal_context_is_injected_as_synthetic_user_message() {
        let (tx, _rx) = mpsc::unbounded_channel();
        let mut agent = Agent::new(
            Arc::new(ImmediateProvider),
            AgentConfig::default(),
            Arc::new(ToolRegistry::new()),
            Arc::new(ApprovalPolicy::AllowAll),
            ToolContext::new(std::env::temp_dir(), &[]).unwrap(),
            tx,
        );
        agent.goal_set("verify the release", None).unwrap();
        let end = agent
            .run("start".to_string(), CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(end, RunEnd::Completed);
        let context = agent
            .messages()
            .iter()
            .find(|message| message.kind == Some(MessageKind::GoalContext))
            .expect("goal context message");
        assert!(context.is_synthetic());
        assert!(context.text().contains("verify the release"));
    }

    #[tokio::test]
    async fn goal_set_replaces_existing_goal_with_fresh_counters() {
        let (tx, _rx) = mpsc::unbounded_channel();
        let mut agent = Agent::new(
            Arc::new(ImmediateProvider),
            AgentConfig::default(),
            Arc::new(ToolRegistry::new()),
            Arc::new(ApprovalPolicy::AllowAll),
            ToolContext::new(std::env::temp_dir(), &[]).unwrap(),
            tx,
        );
        let original = agent.goal_set("old objective", Some(500)).unwrap();
        agent.tool_context.with_state(|state| {
            let goal = state.goal.as_mut().unwrap();
            goal.tokens_used = 42;
            goal.time_used_seconds = 9;
        });
        agent.total_usage.input = 30;
        let replacement = agent.goal_set("new objective", None).unwrap();
        assert_ne!(replacement.id, original.id);
        assert_eq!(replacement.objective, "new objective");
        assert_eq!(replacement.tokens_used, 0);
        assert_eq!(replacement.time_used_seconds, 0);
        assert_eq!(replacement.token_budget, None);
        assert_eq!(replacement.status, GoalStatus::Active);
        // Session-level usage is never reset by a goal replacement.
        assert_eq!(agent.total_usage.input, 30);

        agent
            .run("continue".to_string(), CancellationToken::new())
            .await
            .unwrap();
        let context = agent
            .messages()
            .iter()
            .rev()
            .find(|message| message.kind == Some(MessageKind::GoalContext))
            .expect("goal context message");
        assert!(context.text().contains("new objective"));
    }

    #[tokio::test]
    async fn goal_guards_block_on_failed_execution_and_no_progress() {
        let (tx, _rx) = mpsc::unbounded_channel();
        let mut agent = Agent::new(
            Arc::new(ImmediateProvider),
            AgentConfig::default(),
            Arc::new(ToolRegistry::new()),
            Arc::new(ApprovalPolicy::AllowAll),
            ToolContext::new(std::env::temp_dir(), &[]).unwrap(),
            tx,
        );
        let call = ToolCall {
            id: Arc::from("call-1"),
            name: Arc::from("bash"),
            arguments: Arc::from(r#"{"command":"false"}"#),
        };
        agent.goal_set("fix the build", None).unwrap();
        for _ in 0..GOAL_EXECUTION_FAILURE_TURNS {
            agent.begin_goal_turn(Some(MessageKind::GoalContinuation));
            agent.note_goal_tool_outcome(&call, true, "exit 1", "failed");
            agent.finish_goal_run(RunEnd::Completed);
        }
        let blocked = agent.goal_snapshot().unwrap();
        assert_eq!(blocked.status, GoalStatus::Blocked);
        assert!(
            blocked
                .stop_reason
                .as_deref()
                .is_some_and(|reason| reason.contains("bash execution failures")),
            "{:?}",
            blocked.stop_reason
        );

        agent.goal_set("finish the audit", None).unwrap();
        for _ in 0..GOAL_NO_PROGRESS_TURNS {
            agent.begin_goal_turn(Some(MessageKind::GoalContinuation));
            agent.finish_goal_run(RunEnd::Completed);
        }
        let blocked = agent.goal_snapshot().unwrap();
        assert_eq!(blocked.status, GoalStatus::Blocked);
        assert!(
            blocked
                .stop_reason
                .as_deref()
                .is_some_and(|reason| reason.contains("no progress")),
            "{:?}",
            blocked.stop_reason
        );
        // Resuming resets the guard counters.
        assert_eq!(agent.goal_resume().unwrap().status, GoalStatus::Active);
        agent.begin_goal_turn(Some(MessageKind::GoalContinuation));
        agent.finish_goal_run(RunEnd::Completed);
        assert_eq!(agent.goal_snapshot().unwrap().status, GoalStatus::Active);
    }

    #[tokio::test]
    async fn goal_run_end_statuses_map_to_paused_or_blocked() {
        let (tx, _rx) = mpsc::unbounded_channel();
        let mut agent = Agent::new(
            Arc::new(ImmediateProvider),
            AgentConfig::default(),
            Arc::new(ToolRegistry::new()),
            Arc::new(ApprovalPolicy::AllowAll),
            ToolContext::new(std::env::temp_dir(), &[]).unwrap(),
            tx,
        );
        agent.goal_set("ship it", None).unwrap();
        agent.finish_goal_run(RunEnd::MaxTurns);
        let paused = agent.goal_snapshot().unwrap();
        assert_eq!(paused.status, GoalStatus::Paused);
        assert_eq!(paused.stop_reason.as_deref(), Some("turn limit reached"));

        agent.goal_resume().unwrap();
        agent.finish_goal_run(RunEnd::Error);
        let blocked = agent.goal_snapshot().unwrap();
        assert_eq!(blocked.status, GoalStatus::Blocked);
        assert_eq!(blocked.stop_reason.as_deref(), Some("run error"));

        agent.goal_resume().unwrap();
        agent.finish_goal_run(RunEnd::Budget);
        let paused = agent.goal_snapshot().unwrap();
        assert_eq!(paused.status, GoalStatus::Paused);
        assert_eq!(paused.stop_reason.as_deref(), Some("run budget exceeded"));

        agent.goal_resume().unwrap();
        agent.finish_goal_run(RunEnd::Aborted);
        let paused = agent.goal_snapshot().unwrap();
        assert_eq!(paused.status, GoalStatus::Paused);
        assert_eq!(paused.stop_reason.as_deref(), Some("interrupted"));
    }

    #[tokio::test]
    async fn budget_limited_wrap_up_still_accounts_tokens() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let mut agent = Agent::new(
            Arc::new(ImmediateProvider),
            AgentConfig::default(),
            Arc::new(ToolRegistry::new()),
            Arc::new(ApprovalPolicy::AllowAll),
            ToolContext::new(std::env::temp_dir(), &[]).unwrap(),
            tx,
        );
        agent.goal_set("stay in budget", Some(10)).unwrap();
        agent.total_usage.input = 15;
        assert!(agent.account_goal_progress());
        assert_eq!(
            agent.goal_snapshot().unwrap().status,
            GoalStatus::BudgetLimited
        );
        assert_eq!(agent.goal_snapshot().unwrap().tokens_used, 15);

        agent.total_usage.input = 20;
        assert!(!agent.account_goal_progress());
        let goal = agent.goal_snapshot().unwrap();
        assert_eq!(goal.status, GoalStatus::BudgetLimited);
        assert_eq!(goal.tokens_used, 20);
        let mut saw_twenty = false;
        while let Ok(event) = rx.try_recv() {
            if let AgentEvent::GoalUpdated {
                goal: Some(snapshot),
            } = event
            {
                if snapshot.tokens_used == 20 {
                    saw_twenty = true;
                }
            }
        }
        assert!(saw_twenty);
    }

    #[tokio::test]
    async fn completed_todos_do_not_trigger_auto_continuation() {
        let calls = Arc::new(AtomicUsize::new(0));
        let (tx, _rx) = mpsc::unbounded_channel();
        let context = ToolContext::new(std::env::temp_dir(), &[]).unwrap();
        context.with_state(|state| {
            state.todos = vec![TodoItem {
                id: 1,
                text: "done already".to_string(),
                status: TodoStatus::Done,
                evidence: None,
                waiting_on: None,
            }];
        });
        let mut agent = Agent::new(
            Arc::new(TodoContinuationProvider {
                calls: calls.clone(),
            }),
            AgentConfig::default(),
            Arc::new(ToolRegistry::new()),
            Arc::new(ApprovalPolicy::AllowAll),
            context,
            tx,
        );
        agent
            .run("finish the work".to_string(), CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }
}
