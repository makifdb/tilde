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
/// Hysteresis band under the compaction trigger (same 0.8 factor omp uses).
/// The kept tail and summary budget are sized so the compacted context can
/// land under this fraction of the trigger instead of re-firing at once.
const COMPACTION_RECOVERY_BAND: f32 = 0.8;
/// Maximum tokens of recent user messages re-inserted verbatim after
/// compaction (same budget Codex uses for its retained user messages).
const COMPACT_USER_MESSAGE_MAX_TOKENS: usize = 20_000;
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

enum StreamFailure {
    Aborted,
    Error(ProviderError),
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
            if !self.compact_if_due(&cancel).await {
                self.finish(RunEnd::Aborted);
                return Ok(RunEnd::Aborted);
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
            let streamed = match self
                .stream_turn_with_retries(&cancel, !last_turn, &mut overflow_retry_used)
                .await
            {
                Ok(streamed) => streamed,
                Err(StreamFailure::Aborted) => return Ok(RunEnd::Aborted),
                Err(StreamFailure::Error(error)) => return Err(error),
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

    async fn compact_if_due(&mut self, cancel: &CancellationToken) -> bool {
        let critical = self.critical_compaction_due();
        if critical || self.compaction_due() {
            let reason = if critical { "critical" } else { "threshold" };
            // Replaying the pinned prefix lets provider caching price the
            // summary against cached input; pruning old tool output first
            // would mutate that prefix and destroy the cache hit. Prune
            // only when no prefix can be replayed or nothing is compactable.
            if self.prompt_baseline.is_some() && self.can_compact() {
                if !self.compact(reason, None, cancel).await {
                    return false;
                }
            } else {
                let pruned = self.prune_old_tool_results();
                if (pruned == 0 || self.should_compact() || critical)
                    && !self.compact(reason, None, cancel).await
                {
                    return false;
                }
            }
        }
        true
    }

    async fn stream_turn_with_retries(
        &mut self,
        cancel: &CancellationToken,
        allow_tools: bool,
        overflow_retry_used: &mut bool,
    ) -> Result<StreamedTurn, StreamFailure> {
        let mut attempt = 0u32;
        let streamed = loop {
            attempt += 1;
            match self.stream_assistant(cancel, allow_tools).await {
                Ok(streamed) => break streamed,
                Err((error, emitted)) => {
                    if matches!(&error, ProviderError::Cancelled) || cancel.is_cancelled() {
                        self.finish(RunEnd::Aborted);
                        return Err(StreamFailure::Aborted);
                    }
                    if error.is_context_overflow() && !*overflow_retry_used {
                        *overflow_retry_used = true;
                        self.emit(AgentEvent::Notice {
                            message: "context overflow: compacting, then retrying once".to_string(),
                        });
                        if !self.compact("overflow", None, cancel).await {
                            self.finish(RunEnd::Aborted);
                            return Err(StreamFailure::Aborted);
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
                                return Err(StreamFailure::Aborted);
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
                    return Err(StreamFailure::Error(error));
                }
            }
        };
        Ok(streamed)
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

    fn compaction_recovery_band_tokens(&self) -> usize {
        if self.config.context_window_tokens == 0 {
            return 0;
        }
        ((self.compact_threshold_tokens() as f32) * COMPACTION_RECOVERY_BAND) as usize
    }

    /// Verbatim tail budget. Large windows keep the configured budget; small
    /// windows shrink it so tail + summary can land inside the recovery band
    /// under the trigger instead of re-compacting immediately.
    fn effective_keep_recent_tokens(&self) -> usize {
        let configured = self.config.keep_recent_tokens;
        if configured == 0 || self.config.context_window_tokens == 0 {
            return configured;
        }
        let band = self.compaction_recovery_band_tokens();
        let reserve = crate::config::compact_reserve_tokens(self.config.context_window_tokens);
        let tail_budget = if band > reserve {
            band - reserve
        } else {
            band / 2
        };
        configured.min(tail_budget.max(1))
    }

    fn retained_user_message_budget(&self, discarded_tokens: usize) -> usize {
        if self.config.context_window_tokens == 0 {
            return COMPACT_USER_MESSAGE_MAX_TOKENS;
        }
        let band = self.compaction_recovery_band_tokens();
        let tail = self.effective_keep_recent_tokens();
        let summary = self.compaction_summary_budget(discarded_tokens);
        band.saturating_sub(tail.saturating_add(summary))
            .min(COMPACT_USER_MESSAGE_MAX_TOKENS)
    }

    /// Indices of recent user-authored messages before `cut` to re-insert
    /// verbatim after compaction, newest first within `budget`, deduplicated
    /// against the kept tail, returned in chronological order.
    fn retained_user_message_indices(&self, cut: usize, budget: usize) -> Vec<usize> {
        if budget == 0 || cut == 0 {
            return Vec::new();
        }
        let mut seen: HashSet<String> = self.messages[cut..]
            .iter()
            .filter(|message| message.role == Role::User)
            .map(|message| message.text())
            .collect();
        let mut picked = Vec::new();
        let mut used = 0usize;
        for index in (0..cut).rev() {
            let message = &self.messages[index];
            if message.role != Role::User || message.kind.is_some() {
                continue;
            }
            let text = message.text();
            if text.starts_with(COMPACTED_SUMMARY_PREFIX) {
                continue;
            }
            if text.trim().is_empty() && message.attachments().next().is_none() {
                continue;
            }
            if seen.contains(&text) {
                continue;
            }
            let tokens = Self::message_tokens(message);
            if used.saturating_add(tokens) > budget {
                continue;
            }
            used += tokens;
            seen.insert(text);
            picked.push(index);
        }
        picked.reverse();
        picked
    }

    fn compaction_summary_budget(&self, discarded_tokens: usize) -> usize {
        let configured = if self.config.compact_summary_tokens > 0 {
            self.config.compact_summary_tokens
        } else {
            (discarded_tokens / SUMMARY_DISCARDED_PER_TOKEN)
                .clamp(SUMMARY_MIN_TOKENS, SUMMARY_MAX_TOKENS)
        };
        let window_capped = if self.config.context_window_tokens > 0 {
            let reserve = crate::config::compact_reserve_tokens(self.config.context_window_tokens);
            let reserve_cap = ((reserve as f32) * COMPACTION_RECOVERY_BAND) as usize;
            let band_cap = self
                .compaction_recovery_band_tokens()
                .saturating_sub(self.effective_keep_recent_tokens())
                .max(1);
            configured.min(reserve_cap.max(1)).min(band_cap)
        } else {
            configured
        };
        let limited = match self.config.max_tokens {
            Some(limit) => window_capped.min(limit as usize),
            None => window_capped,
        };
        limited.max(1)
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
        let tail_budget = self.effective_keep_recent_tokens();
        if tail_budget > 0 {
            let mut tokens = 0;
            let mut index = self.messages.len();
            let mut reached_budget = false;
            for (position, message) in self.messages.iter().enumerate().rev() {
                tokens += Self::message_tokens(message);
                index = position;
                if tokens >= tail_budget {
                    reached_budget = true;
                    break;
                }
            }
            // If the oldest message crosses the budget, keep the rest of the
            // tail instead of letting start become zero and disabling compaction.
            if reached_budget && index == 0 {
                index = 1;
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
        let kept_count = self.messages.len().saturating_sub(start);
        let trigger = if reason == "manual" { "manual" } else { "auto" };
        let session_path = self
            .session
            .as_ref()
            .map(|session| session.path().display().to_string());
        let pre_hook = run_hooks(
            &self.config.hooks,
            HookEvent::PreCompact,
            serde_json::json!({
                "reason": reason,
                "trigger": trigger,
                "model": self.config.model.as_str(),
                "tokens_before": tokens_before,
                "messages": self.messages.len(),
                "kept": kept_count,
                "session_path": session_path.as_deref(),
            }),
            self.tool_context.cwd(),
            cancel,
        )
        .await;
        self.emit_hook_outcome(&pre_hook);
        if let Some(deny_reason) = pre_hook.denied {
            let message = format!("compaction cancelled by pre_compact hook: {deny_reason}");
            self.emit(AgentEvent::CompactionFailed {
                reason: reason.to_string(),
                message,
            });
            return false;
        }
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
        let (summary, summary_failure) = match summary_result {
            Ok(Some(summary)) if !summary.trim().is_empty() => {
                let clean = parse_file_lists(&summary).0;
                (Some(format!("{}{file_lists}", clean.trim_end())), None)
            }
            Ok(Some(_)) => (None, Some("compaction summary was empty".to_string())),
            Ok(None) => (
                None,
                Some("compaction summary was truncated or unusable".to_string()),
            ),
            Err(error) => (None, Some(format!("compaction summary failed: {error}"))),
        };
        let (summary, fallback_used) = match summary {
            Some(summary) => (summary, false),
            None => {
                let failure =
                    summary_failure.unwrap_or_else(|| "compaction summary failed".to_string());
                // A failed summary must not silently discard history unless
                // context pressure makes compaction mandatory. This mirrors
                // pi and jcode, which keep the original messages when the
                // summarizer fails outside emergency recovery.
                if !matches!(reason, "critical" | "overflow") {
                    let message = format!("{failure}; conversation left unchanged");
                    self.emit(AgentEvent::CompactionFailed {
                        reason: reason.to_string(),
                        message,
                    });
                    return false;
                }
                self.emit(AgentEvent::Notice {
                    message: format!("{failure}; using deterministic fallback checkpoint"),
                });
                (fallback, true)
            }
        };
        let summary_message = format!("{COMPACTED_SUMMARY_PREFIX}{summary}");
        let retained_budget = self.retained_user_message_budget(discarded_tokens);
        let retained_indices = self.retained_user_message_indices(start, retained_budget);
        let retained_messages: Vec<Message> = retained_indices
            .iter()
            .map(|&index| old[index].clone())
            .collect();
        if let Some(session) = self.session.as_mut() {
            if let Err(error) =
                session.checkpoint_with_retained(&summary_message, kept_count, &retained_indices)
            {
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
        self.messages.extend(retained_messages);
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
            if let Err(error) = session.append_compaction(
                reason,
                tokens_before,
                tokens_after,
                kept_count,
                fallback_used,
            ) {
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
        let post_hook = run_hooks(
            &self.config.hooks,
            HookEvent::PostCompact,
            serde_json::json!({
                "reason": reason,
                "trigger": trigger,
                "model": self.config.model.as_str(),
                "tokens_before": tokens_before,
                "tokens_after": tokens_after,
                "kept": kept_count,
                "fallback": fallback_used,
                "session_path": session_path.as_deref(),
            }),
            self.tool_context.cwd(),
            cancel,
        )
        .await;
        self.emit_hook_outcome(&post_hook);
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
            let escaped_previous = previous.as_deref().map(escape_summary_boundary_tags);
            let escaped_chunk = escape_summary_boundary_tags(&chunk);
            let prompt = match (escaped_previous.as_deref(), focus) {
                (Some(previous), Some(focus)) => format!(
                    "Keep details relevant to: {focus}\n\nThe messages below are NEW conversation messages to incorporate into the existing summary provided in <previous-summary> tags.\n\n<previous-summary>\n{previous}\n</previous-summary>\n\n{detail}\n\n{escaped_chunk}"
                ),
                (Some(previous), None) => format!(
                    "The messages below are NEW conversation messages to incorporate into the existing summary provided in <previous-summary> tags.\n\n<previous-summary>\n{previous}\n</previous-summary>\n\n{detail}\n\n{escaped_chunk}"
                ),
                (None, Some(focus)) => format!(
                    "Summarize this conversation. Keep details relevant to: {focus}\n\n{detail}\n\n{escaped_chunk}"
                ),
                (None, None) => {
                    format!("Summarize this conversation:\n\n{detail}\n\n{escaped_chunk}")
                }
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
                preview: tool_preview(&review.summary),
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

const TOOL_PREVIEW_LIMIT: usize = 200;
const TOOL_PREVIEW_VALUE_LIMIT: usize = 64;

/// Bounds the `ToolStarted` preview. JSON argument summaries are compacted
/// instead of hard-truncated so UIs can still parse short fields like `path`;
/// plain-text summaries keep the previous truncation.
fn tool_preview(summary: &str) -> String {
    if summary.len() <= TOOL_PREVIEW_LIMIT {
        return summary.to_string();
    }
    let Ok(serde_json::Value::Object(object)) = serde_json::from_str(summary) else {
        return truncate(summary, TOOL_PREVIEW_LIMIT);
    };
    let mut preview = String::from("{");
    for (key, value) in object {
        let value = match value {
            serde_json::Value::String(text) => {
                serde_json::Value::String(truncate(&text, TOOL_PREVIEW_VALUE_LIMIT))
            }
            serde_json::Value::Array(_) | serde_json::Value::Object(_) => continue,
            value => value,
        };
        let entry = format!("{}:{}", serde_json::Value::String(key), value);
        let separator = usize::from(preview.len() > 1);
        if preview.len() + separator + entry.len() + 1 > TOOL_PREVIEW_LIMIT {
            continue;
        }
        if separator == 1 {
            preview.push(',');
        }
        preview.push_str(&entry);
    }
    preview.push('}');
    preview
}

mod summary;
pub use summary::normalized_messages;
use summary::*;

#[cfg(test)]
mod tests;
