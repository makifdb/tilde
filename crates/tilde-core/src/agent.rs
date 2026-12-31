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
use crate::util::truncate_bytes;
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
/// Upper bound on a server-advised `Retry-After` wait before a retry.
const MAX_RETRY_AFTER_WAIT: std::time::Duration = std::time::Duration::from_secs(60);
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
        "<system-reminder>\nAutomated continuation from tilde, not a message from the user.\nYou have {count} incomplete todo{}. Keep working on them.\nActionable todos:\n",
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
    /// Live model/variant changes requested during an active run.
    pending_model_change: Arc<Mutex<PendingModelChange>>,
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
    /// Background speculative compaction summary in flight or ready to apply.
    pending_compaction: Option<compaction::PendingCompaction>,
    /// Message count at which a speculative summary failed, so idle ticks do
    /// not retry until the history changes.
    speculative_failed_len: Option<usize>,
}

enum StreamFailure {
    Aborted,
    Error(ProviderError),
}

/// Opaque reasoning item and where it arrived in the assistant message.
struct PlacedReasoning {
    text_len: usize,
    calls: usize,
    data: Arc<str>,
}

/// Rebuilds the assistant message in stream order: a signed item is only valid
/// at the position the model produced it.
fn assistant_message_blocks(
    origin: &str,
    reasoning: String,
    text: &str,
    items: Vec<PlacedReasoning>,
    tool_calls: &[ToolCall],
) -> Vec<ContentBlock> {
    let mut blocks = Vec::new();
    if text.is_empty() && tool_calls.is_empty() {
        return blocks;
    }
    if !reasoning.is_empty() {
        blocks.push(ContentBlock::Reasoning(Arc::from(reasoning)));
    }
    let origin: Arc<str> = Arc::from(origin);
    let (mut text_at, mut calls_at) = (0, 0);
    let mut advance = |blocks: &mut Vec<ContentBlock>, text_to: usize, calls_to: usize| {
        if text_to > text_at {
            blocks.push(ContentBlock::Text(Arc::from(&text[text_at..text_to])));
            text_at = text_to;
        }
        for call in &tool_calls[calls_at..calls_to.max(calls_at)] {
            blocks.push(ContentBlock::ToolCall(call.clone()));
        }
        calls_at = calls_at.max(calls_to);
    };
    for item in items {
        advance(&mut blocks, item.text_len, item.calls.min(tool_calls.len()));
        blocks.push(ContentBlock::ReasoningItem {
            origin: origin.clone(),
            data: item.data,
        });
    }
    advance(&mut blocks, text.len(), tool_calls.len());
    blocks
}

struct StreamedTurn {
    text: String,
    reasoning: String,
    reasoning_items: Vec<PlacedReasoning>,
    /// Digest of the request the reasoning items are bound to.
    reasoning_origin: String,
    usage: Usage,
    stop: StopReason,
    tool_calls: Vec<ToolCall>,
    /// True when the stream was cut short because a steer arrived and
    /// `interrupt_on_steer` is enabled.
    steer_interrupt: bool,
}

/// Model/variant changes requested while a run is active. The host writes to
/// the shared cell; the agent applies it at the next turn boundary, before
/// the next provider request.
#[derive(Debug, Default)]
pub struct PendingModelChange {
    model: Option<String>,
    reasoning_effort: Option<Option<String>>,
}

impl PendingModelChange {
    pub fn set_model(&mut self, model: String) {
        self.model = Some(model);
    }

    pub fn set_effort(&mut self, effort: Option<String>) {
        self.reasoning_effort = Some(effort);
    }

    pub fn is_empty(&self) -> bool {
        self.model.is_none() && self.reasoning_effort.is_none()
    }

    pub fn take(&mut self) -> (Option<String>, Option<Option<String>>) {
        (self.model.take(), self.reasoning_effort.take())
    }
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
        let pending_model_change = Arc::new(Mutex::new(PendingModelChange::default()));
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
            pending_model_change,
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
            pending_compaction: None,
            speculative_failed_len: None,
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
        self.clear_pending_compaction();
        self.speculative_failed_len = None;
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
        self.clear_pending_compaction();
        self.speculative_failed_len = None;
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

    /// Rewinds the live session leaf to the current in-memory history after
    /// an undo/retry truncation, re-anchoring goal/todo snapshots to the new
    /// leaf instead of copying the transcript into a new session file.
    pub fn rewind_session(&mut self) -> std::io::Result<()> {
        self.clear_pending_compaction();
        self.speculative_failed_len = None;
        let keep_len = self.messages.len();
        let live_goal = self.tool_context.with_state(|state| state.goal.clone());
        let live_todos = self.tool_context.with_state(|state| state.todos.clone());
        let (compaction_boundary, prompt_baseline, prompt_sent) = {
            let Some(session) = self.session.as_mut() else {
                return Ok(());
            };
            session.rewind_leaf(keep_len)?;
            session.record_goal(live_goal.as_ref())?;
            session.record_todos(&live_todos)?;
            (
                session.compaction_boundary(),
                session.prompt_baseline().cloned(),
                session.prompt_sent().cloned(),
            )
        };
        self.last_compaction_at = compaction_boundary;
        self.prompt_baseline = prompt_baseline;
        self.prompt_sent = prompt_sent;
        self.review_context = None;
        Ok(())
    }

    pub fn replace_session(&mut self, session: Option<Session>, messages: Vec<Message>) {
        self.clear_pending_compaction();
        self.speculative_failed_len = None;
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
        self.clear_pending_compaction();
        self.speculative_failed_len = None;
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
                user_messages.push(truncate_bytes(&text, 4_000));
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
        self.clear_pending_compaction();
        self.speculative_failed_len = None;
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
        self.clear_pending_compaction();
        self.speculative_failed_len = None;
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

    /// Shared cell for model/variant changes while a run holds `&mut Agent`.
    pub fn pending_model_change_handle(&self) -> Arc<Mutex<PendingModelChange>> {
        Arc::clone(&self.pending_model_change)
    }

    /// Applies a model/variant change requested during the active run. Called
    /// at the top of every turn, so the next provider request uses it.
    fn apply_pending_model_change(&mut self) {
        let (model, effort) = {
            let mut pending = self
                .pending_model_change
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            pending.take()
        };
        if let Some(model) = model {
            self.set_model(model);
        }
        if let Some(effort) = effort {
            self.set_reasoning_effort(effort);
        }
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
        let soft_budget = self.config.soft_turn_budget;
        let soft_stop = if soft_budget == 0 {
            0
        } else {
            soft_budget.saturating_add(soft_budget / 2).max(soft_budget)
        };
        let mut soft_budget_notified = false;
        for turn in 1..=max_turns {
            if cancel.is_cancelled() {
                self.finish(RunEnd::Aborted);
                return Ok(RunEnd::Aborted);
            }
            if self.check_budget(budget_started) {
                return Ok(RunEnd::Budget);
            }
            self.apply_pending_model_change();
            self.refresh_project_context();
            if !self.compact_if_due(&cancel).await {
                // A cancelled run is aborted; a failed compaction (summary
                // error or unwritable checkpoint) is an error, not a user
                // cancellation. Reporting both as `Aborted` hid the failure.
                let reason = if cancel.is_cancelled() {
                    RunEnd::Aborted
                } else {
                    RunEnd::Error
                };
                self.finish(reason);
                return Ok(reason);
            }
            self.inject_workspace_notices();
            self.inject_goal_context_if_pending();
            self.emit(AgentEvent::TurnStarted { turn });
            self.drain_steering();
            let soft_last_turn = soft_stop > 0 && turn >= soft_stop;
            let last_turn = (configured_turns > 0 && turn == max_turns) || soft_last_turn;
            if soft_budget > 0 && turn > soft_budget && !soft_budget_notified && !soft_last_turn {
                soft_budget_notified = true;
                self.emit(AgentEvent::Notice {
                    message: format!(
                        "soft turn budget reached: {turn} of {soft_budget} turns; asking the model to wrap up"
                    ),
                });
                self.append(Message::synthetic_user(
                    MessageKind::TurnLimit,
                    Arc::from(format!(
                        "Soft turn budget reached ({turn} of {soft_budget} turns). Finish the task with the work already done, summarize the outcome and clearly state anything left unfinished; avoid starting new investigations."
                    )),
                ));
            }
            if last_turn {
                let message = if soft_last_turn && !(configured_turns > 0 && turn == max_turns) {
                    "turn budget reached: final text-only summary turn"
                } else {
                    "turn limit reached: final text-only summary turn"
                };
                self.emit(AgentEvent::Notice {
                    message: message.to_string(),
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
                reasoning_items,
                reasoning_origin,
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
            let blocks = assistant_message_blocks(
                &reasoning_origin,
                reasoning,
                &text,
                reasoning_items,
                &tool_calls,
            );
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
                        // Server advice is honored but capped like the provider
                        // retry policy (goose, opencode, jcode and pi all cap
                        // Retry-After); an uncapped value let one header stall
                        // the run for an hour.
                        let now = tokio::time::Instant::now();
                        let deadline = error
                            .retry_after_deadline()
                            .map(|deadline| deadline.min(now + MAX_RETRY_AFTER_WAIT))
                            .unwrap_or_else(|| {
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
        let tools = if allow_tools {
            self.request_tool_specs()
        } else {
            Vec::new()
        };
        let fingerprint = request_prefix_fingerprint(&self.config.model, system.as_deref(), &tools);
        let (messages, reasoning_origin) =
            provider_messages(&self.messages, &self.reasoning_base(&fingerprint));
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
        let mut reasoning_items = Vec::new();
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
                    Some(Ok(ProviderEvent::ReasoningItem(data))) => {
                        reasoning_items.push(PlacedReasoning {
                            text_len: text.len(),
                            calls: calls.started(),
                            data,
                        });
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
            reasoning_items,
            reasoning_origin,
            usage,
            stop,
            tool_calls,
            steer_interrupt: steer_interrupted,
        })
    }

    /// Everything ahead of the messages that signed reasoning is bound to.
    fn reasoning_base(&self, prefix_fingerprint: &str) -> String {
        format!("{}/{prefix_fingerprint}", self.provider.resolved_name())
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
}

const TOOL_PREVIEW_LIMIT: usize = 200;
const TOOL_PREVIEW_VALUE_LIMIT: usize = 64;

mod compaction;
mod goal;
mod tool_calls;
use goal::*;
mod summary;
pub use summary::normalized_messages;
use summary::*;
#[cfg(test)]
use tool_calls::tool_preview;

#[cfg(test)]
mod tests;
