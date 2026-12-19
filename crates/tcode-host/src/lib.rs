use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use tcode_core::agent::{normalized_messages, Agent};
use tcode_core::approval::Approver;
use tcode_core::config::AgentConfig;
use tcode_core::event::{AgentEvent, RunEnd, UserPromptKind};
use tcode_core::goal::{Goal, GoalCommand};
use tcode_core::message::{conversation_usage, Message, MessageKind, Role, Usage, UserPrompt};
use tcode_core::output::tool_output_usage;
use tcode_core::provider::Provider;
use tcode_core::session::{
    copy_referenced_blobs, history_page_from_messages, history_page_start, HistoryPage, Session,
    HISTORY_SNAPSHOT_REQUEST_ID, INITIAL_HISTORY_MESSAGES,
};
use tcode_core::tool::{copy_undo_turns, ToolContext, ToolRegistry};
use tokio::sync::{mpsc, oneshot};
use tokio_util::sync::CancellationToken;

/// Invoked after any session switch (`/resume`, `/new`, `/fork`, `/undo`,
/// `/retry`, `/leaf`) with the newly active session path (if any) and the
/// freshly rebased tool context. Subagent state must be retired here so old
/// children cannot keep mutating the workspace or wake the new session.
pub type SessionSwitchHook = Arc<dyn Fn(Option<&Path>, &ToolContext) + Send + Sync>;

#[derive(Debug, Clone)]
pub enum LoopCondition {
    Until(String),
    While(String),
}

/// Re-submits `prompt` after each completed turn until the count, deadline or
/// shell condition stops the loop.
#[derive(Debug, Clone)]
pub struct LoopSpec {
    pub prompt: String,
    /// Additional automatic re-submissions after the first turn.
    pub remaining: Option<u32>,
    pub deadline: Option<std::time::Instant>,
    pub condition: Option<LoopCondition>,
}

impl LoopSpec {
    pub fn label(&self) -> String {
        if let Some(remaining) = self.remaining {
            return format!("loop: {remaining} left");
        }
        if let Some(condition) = &self.condition {
            let command = match condition {
                LoopCondition::Until(command) => format!("until `{command}`"),
                LoopCondition::While(command) => format!("while `{command}`"),
            };
            return format!("loop: {}", truncate_chars(&command, 32));
        }
        if let Some(deadline) = self.deadline {
            let left = deadline
                .saturating_duration_since(std::time::Instant::now())
                .as_secs();
            return format!("loop: {left}s left");
        }
        "loop: on".to_string()
    }
}

fn truncate_chars(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_string();
    }
    let mut out: String = text.chars().take(max.saturating_sub(1)).collect();
    out.push('…');
    out
}

enum AgentCommand {
    Prompt(UserPrompt),
    Steer(UserPrompt),
    /// Appends contextual user-role text without starting a model run.
    InjectContext {
        kind: MessageKind,
        text: String,
    },
    /// A synthetic automated event (for example a background subagent report)
    /// that wakes the agent and is not shown as a user-authored message.
    Synthetic {
        prompt: UserPrompt,
        notice: String,
        usage: Option<Usage>,
    },
    /// User-level goal lifecycle command (`/goal ...`).
    Goal(GoalCommand),
    /// Asks the host to emit `AgentEvent::Idle` once the queue is drained.
    RequestIdle,
    /// Installs a callback used after any session switch.
    SetSessionSwitchHook(SessionSwitchHook),
    Abort,
    /// Withdraws a still-queued submission from the follow-up or steering queue.
    Dequeue {
        submission_id: u64,
    },
    SetModel(String),
    SetReasoningEffort(Option<String>),
    /// Replaces the session todo list with pending items derived from an
    /// approved plan.
    SeedTodos(Vec<String>),
    /// Installs or clears the repeating `/loop` mode.
    SetLoop(Option<LoopSpec>),
    SetInterruptOnSteer(bool),
    /// Removes all queued user submissions (follow-ups and steers) without
    /// restoring them to the editor.
    ClearQueue,
    NewSession,
    Undo,
    Resume(PathBuf),
    Compact(Option<String>),
    Rename(String),
    Export(Option<PathBuf>),
    Retry,
    Fork,
    Leaf(u64),
    ContextReport,
    HistoryPage {
        request_id: u64,
        end_index: usize,
        limit: usize,
    },
    BtwSnapshot {
        id: u64,
    },
    BtwHistoryPage {
        id: u64,
        request_id: u64,
        end_index: usize,
        limit: usize,
    },
    BtwStart {
        id: u64,
        prompt: UserPrompt,
    },
    BtwAsk {
        id: u64,
        prompt: UserPrompt,
    },
    BtwCancel {
        id: u64,
    },
    BtwClose {
        id: u64,
    },
    BtwPromote {
        id: u64,
    },
    BtwSave {
        id: u64,
    },
    Shutdown {
        ack: Option<oneshot::Sender<()>>,
    },
}

struct PromptOutcome {
    shutdown: bool,
    shutdown_ack: Option<oneshot::Sender<()>>,
    model: Option<String>,
    reasoning_effort: Option<Option<String>>,
    completed: bool,
    promote_btw: Option<u64>,
    save_btw: Option<u64>,
    goal_commands: Vec<GoalCommand>,
}

enum BtwCtrl {
    Ask(UserPrompt),
    Cancel,
    Stop { keep: bool },
}

struct BtwRuntime {
    id: u64,
    tx: mpsc::UnboundedSender<BtwCtrl>,
    join: tokio::task::JoinHandle<Vec<Message>>,
    session_path: PathBuf,
    blob_dir: PathBuf,
    undo_root: PathBuf,
}

struct BtwHistorySnapshot {
    id: u64,
    messages: Arc<Vec<Message>>,
}

#[derive(Default)]
struct BtwHost {
    active: Option<BtwRuntime>,
    history: Option<BtwHistorySnapshot>,
}

impl BtwHost {
    async fn stop_all(&mut self) {
        if let Some(mut runtime) = self.active.take() {
            let _ = runtime.tx.send(BtwCtrl::Stop { keep: false });
            if tokio::time::timeout(Duration::from_millis(150), &mut runtime.join)
                .await
                .is_err()
            {
                runtime.join.abort();
            }
        }
        self.history = None;
    }

    fn set_history(&mut self, id: u64, messages: Arc<Vec<Message>>) {
        self.history = Some(BtwHistorySnapshot { id, messages });
    }

    fn history_for(&self, id: u64) -> Option<&[Message]> {
        self.history
            .as_ref()
            .filter(|snapshot| snapshot.id == id)
            .map(|snapshot| snapshot.messages.as_slice())
    }

    fn clear_history(&mut self, id: u64) {
        if self
            .history
            .as_ref()
            .is_some_and(|snapshot| snapshot.id == id)
        {
            self.history = None;
        }
    }
}

/// A snapshot of the main agent's construction inputs for `/btw` forks.
///
/// `messages` is a live shared view, so a fork started while the main turn is
/// running sees everything committed up to that instant. The remaining fields
/// only change at turn boundaries; the host refreshes this snapshot then.
#[derive(Clone)]
struct ForkSource {
    provider: Arc<dyn Provider>,
    config: AgentConfig,
    tools: Arc<ToolRegistry>,
    approver: Arc<dyn Approver>,
    tool_context: Arc<ToolContext>,
    messages: Arc<Mutex<Vec<Message>>>,
    session_path: Option<PathBuf>,
    title: Option<String>,
    prompt_baseline: Option<tcode_core::PromptSections>,
    prompt_sent: Option<tcode_core::PromptSections>,
}

impl ForkSource {
    fn capture(agent: &Agent) -> Self {
        Self {
            provider: agent.provider(),
            config: agent.config().clone(),
            tools: agent.tools(),
            approver: agent.approver(),
            tool_context: agent.tool_context_arc(),
            messages: agent.fork_messages_view(),
            session_path: agent.session_path().map(Path::to_path_buf),
            title: agent.session_title().map(ToString::to_string),
            prompt_baseline: agent.prompt_baseline().cloned(),
            prompt_sent: agent.prompt_sent().cloned(),
        }
    }

    fn snapshot_messages(&self) -> Vec<Message> {
        let guard = self
            .messages
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        normalized_messages(&guard)
    }
}

struct QueuedPrompt {
    prompt: UserPrompt,
    synthetic: bool,
    notice: Option<String>,
    usage: Option<Usage>,
}

/// Coalesces pending synthetic deliveries (background reports) into one
/// automated prompt at the turn boundary, mirroring OpenCode's inbox batching
/// of queued `steer` items. No timer is added: only items already pending at
/// the boundary are grouped.
fn take_synthetic_batch(
    first: QueuedPrompt,
    queue: &mut VecDeque<QueuedPrompt>,
    commands: &mut mpsc::UnboundedReceiver<AgentCommand>,
    inbox: &mut VecDeque<AgentCommand>,
) -> QueuedPrompt {
    if first.prompt.kind.is_some() {
        return first;
    }
    let mut batch = vec![first];
    while matches!(queue.front(), Some(queued) if queued.synthetic && queued.prompt.kind.is_none())
    {
        if let Some(queued) = queue.pop_front() {
            batch.push(queued);
        }
    }
    if queue.is_empty() {
        while let Ok(command) = commands.try_recv() {
            match command {
                AgentCommand::Synthetic {
                    prompt,
                    notice,
                    usage,
                } => {
                    if prompt.kind.is_some() {
                        queue.push_back(QueuedPrompt {
                            prompt,
                            synthetic: true,
                            notice: Some(notice),
                            usage,
                        });
                        break;
                    }
                    batch.push(QueuedPrompt {
                        prompt,
                        synthetic: true,
                        notice: Some(notice),
                        usage,
                    });
                }
                other => {
                    inbox.push_back(other);
                    break;
                }
            }
        }
    }
    if batch.len() == 1 {
        return batch.remove(0);
    }
    let mut text = String::new();
    let mut notices = Vec::new();
    let mut usage = Usage::default();
    let mut has_usage = false;
    for queued in batch {
        if !text.is_empty() {
            text.push_str("\n\n");
        }
        text.push_str(&queued.prompt.text);
        if let Some(notice) = queued.notice {
            notices.push(notice);
        }
        if let Some(next) = queued.usage {
            usage.merge(next);
            has_usage = true;
        }
    }
    QueuedPrompt {
        prompt: UserPrompt::text(text),
        synthetic: true,
        notice: (!notices.is_empty()).then(|| notices.join("\n")),
        usage: has_usage.then_some(usage),
    }
}

#[derive(Clone, Debug)]
pub struct AgentHandle {
    tx: mpsc::UnboundedSender<AgentCommand>,
}

impl AgentHandle {
    pub fn prompt(&self, prompt: impl Into<UserPrompt>) {
        let _ = self.tx.send(AgentCommand::Prompt(prompt.into()));
    }

    pub fn steer(&self, prompt: impl Into<UserPrompt>) {
        let _ = self.tx.send(AgentCommand::Steer(prompt.into()));
    }

    /// Adds contextual text for the model's next prompt without starting a
    /// turn immediately.
    pub fn inject_context(&self, kind: MessageKind, text: impl Into<String>) {
        let _ = self.tx.send(AgentCommand::InjectContext {
            kind,
            text: text.into(),
        });
    }

    /// Delivers an automated event that wakes the agent when idle or queues it
    /// as the next turn when the agent is busy. `usage` is account-level child
    /// usage to record with the delivery (never shown as user chat).
    pub fn synthetic(
        &self,
        prompt: impl Into<UserPrompt>,
        notice: impl Into<String>,
        usage: Option<Usage>,
    ) {
        let _ = self.tx.send(AgentCommand::Synthetic {
            prompt: prompt.into(),
            notice: notice.into(),
            usage,
        });
    }

    /// Applies a user-level goal lifecycle command.
    pub fn goal(&self, command: GoalCommand) {
        let _ = self.tx.send(AgentCommand::Goal(command));
    }

    /// Requests an `AgentEvent::Idle` once queued work has drained.
    pub fn request_idle(&self) {
        let _ = self.tx.send(AgentCommand::RequestIdle);
    }

    /// Registers a callback invoked after the active session changes (for
    /// example `/resume`, `/new`, `/fork`, `/undo`, `/retry`, `/leaf`), with
    /// the agent's freshly rebased tool context.
    pub fn set_session_switch_hook(&self, hook: SessionSwitchHook) {
        let _ = self.tx.send(AgentCommand::SetSessionSwitchHook(hook));
    }

    pub fn abort(&self) {
        let _ = self.tx.send(AgentCommand::Abort);
    }

    /// Withdraws a queued submission so the UI can restore it to the editor.
    pub fn dequeue(&self, submission_id: u64) {
        let _ = self.tx.send(AgentCommand::Dequeue { submission_id });
    }

    pub fn set_model(&self, model: impl Into<String>) {
        let _ = self.tx.send(AgentCommand::SetModel(model.into()));
    }

    /// Replaces the session todo list with pending items derived from an
    /// approved plan.
    pub fn seed_todos(&self, steps: Vec<String>) {
        let _ = self.tx.send(AgentCommand::SeedTodos(steps));
    }

    /// Installs or clears the repeating `/loop` mode.
    pub fn set_loop(&self, spec: Option<LoopSpec>) {
        let _ = self.tx.send(AgentCommand::SetLoop(spec));
    }

    pub fn set_reasoning_effort(&self, effort: Option<String>) {
        let _ = self.tx.send(AgentCommand::SetReasoningEffort(effort));
    }

    pub fn set_interrupt_on_steer(&self, enabled: bool) {
        let _ = self.tx.send(AgentCommand::SetInterruptOnSteer(enabled));
    }

    /// Drops all queued user submissions (follow-ups and steers).
    pub fn clear_queue(&self) {
        let _ = self.tx.send(AgentCommand::ClearQueue);
    }

    pub fn new_session(&self) {
        let _ = self.tx.send(AgentCommand::NewSession);
    }

    pub fn undo(&self) {
        let _ = self.tx.send(AgentCommand::Undo);
    }

    pub fn resume(&self, path: PathBuf) {
        let _ = self.tx.send(AgentCommand::Resume(path));
    }

    pub fn compact(&self, focus: Option<String>) {
        let _ = self.tx.send(AgentCommand::Compact(focus));
    }

    pub fn rename(&self, title: String) {
        let _ = self.tx.send(AgentCommand::Rename(title));
    }

    pub fn export(&self, path: Option<PathBuf>) {
        let _ = self.tx.send(AgentCommand::Export(path));
    }

    pub fn retry(&self) {
        let _ = self.tx.send(AgentCommand::Retry);
    }

    pub fn fork(&self) {
        let _ = self.tx.send(AgentCommand::Fork);
    }

    pub fn leaf(&self, id: u64) {
        let _ = self.tx.send(AgentCommand::Leaf(id));
    }

    pub fn context_report(&self) {
        let _ = self.tx.send(AgentCommand::ContextReport);
    }

    /// Requests a backward page of older transcript history. The response is
    /// an `AgentEvent::HistoryPage` tagged with `request_id`.
    pub fn history_page(&self, request_id: u64, end_index: usize, limit: usize) {
        let _ = self.tx.send(AgentCommand::HistoryPage {
            request_id,
            end_index,
            limit,
        });
    }

    pub fn btw_snapshot(&self, id: u64) {
        let _ = self.tx.send(AgentCommand::BtwSnapshot { id });
    }

    pub fn btw_history_page(&self, id: u64, request_id: u64, end_index: usize, limit: usize) {
        let _ = self.tx.send(AgentCommand::BtwHistoryPage {
            id,
            request_id,
            end_index,
            limit,
        });
    }

    pub fn btw_start(&self, id: u64, prompt: impl Into<UserPrompt>) {
        let _ = self.tx.send(AgentCommand::BtwStart {
            id,
            prompt: prompt.into(),
        });
    }

    pub fn btw_ask(&self, id: u64, prompt: impl Into<UserPrompt>) {
        let _ = self.tx.send(AgentCommand::BtwAsk {
            id,
            prompt: prompt.into(),
        });
    }

    pub fn btw_cancel(&self, id: u64) {
        let _ = self.tx.send(AgentCommand::BtwCancel { id });
    }

    pub fn btw_close(&self, id: u64) {
        let _ = self.tx.send(AgentCommand::BtwClose { id });
    }

    pub fn btw_promote(&self, id: u64) {
        let _ = self.tx.send(AgentCommand::BtwPromote { id });
    }

    /// Saves the active `/btw` side fork as a standalone sibling session
    /// without switching the main conversation to it.
    pub fn btw_save(&self, id: u64) {
        let _ = self.tx.send(AgentCommand::BtwSave { id });
    }

    pub fn shutdown(&self) {
        let _ = self.tx.send(AgentCommand::Shutdown { ack: None });
    }

    /// Asks the host to stop and waits up to `timeout` for its teardown to
    /// finish. Returns false when the host is still cleaning up at the deadline.
    pub async fn shutdown_and_wait(&self, timeout: Duration) -> bool {
        let (ack_tx, ack_rx) = oneshot::channel();
        if self
            .tx
            .send(AgentCommand::Shutdown { ack: Some(ack_tx) })
            .is_err()
        {
            return true;
        }
        matches!(tokio::time::timeout(timeout, ack_rx).await, Ok(Ok(())))
    }
}

pub struct LocalHost;

impl LocalHost {
    /// Starts a session with explicit tools, approval policy and optional persistence.
    pub fn spawn_with(
        provider: Arc<dyn Provider>,
        config: AgentConfig,
        tools: Arc<ToolRegistry>,
        approver: Arc<dyn Approver>,
        tool_context: ToolContext,
        session: Option<Session>,
        messages: Vec<Message>,
    ) -> (AgentHandle, mpsc::UnboundedReceiver<AgentEvent>) {
        Self::spawn(
            provider,
            config,
            tools,
            approver,
            tool_context,
            session,
            messages,
            false,
        )
    }

    /// Like `spawn_with`, but creates a new default session file lazily when
    /// the first prompt (or rename) needs persistence. Quitting an untouched
    /// TUI therefore leaves no empty session behind.
    pub fn spawn_with_lazy_session(
        provider: Arc<dyn Provider>,
        config: AgentConfig,
        tools: Arc<ToolRegistry>,
        approver: Arc<dyn Approver>,
        tool_context: ToolContext,
        session: Option<Session>,
        messages: Vec<Message>,
    ) -> (AgentHandle, mpsc::UnboundedReceiver<AgentEvent>) {
        Self::spawn(
            provider,
            config,
            tools,
            approver,
            tool_context,
            session,
            messages,
            true,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn spawn(
        provider: Arc<dyn Provider>,
        config: AgentConfig,
        tools: Arc<ToolRegistry>,
        approver: Arc<dyn Approver>,
        tool_context: ToolContext,
        session: Option<Session>,
        messages: Vec<Message>,
        lazy_session: bool,
    ) -> (AgentHandle, mpsc::UnboundedReceiver<AgentEvent>) {
        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        let (event_tx, event_rx) = mpsc::unbounded_channel();
        let handle = AgentHandle { tx: cmd_tx };

        tokio::spawn(async move {
            run_loop(
                provider,
                config,
                tools,
                approver,
                tool_context,
                session,
                messages,
                event_tx,
                cmd_rx,
                lazy_session,
            )
            .await;
        });

        (handle, event_rx)
    }
}

fn goal_brief(goal: &Goal) -> String {
    let first_line = goal.objective.lines().next().unwrap_or("").trim();
    let mut brief: String = first_line.chars().take(80).collect();
    if first_line.chars().count() > 80 {
        brief.push_str("...");
    }
    brief
}

fn emit_goal_snapshot(agent: &Agent, events: &mpsc::UnboundedSender<AgentEvent>) {
    let _ = events.send(AgentEvent::GoalUpdated {
        goal: agent.goal_snapshot(),
    });
}

fn enqueue_goal_context(agent: &Agent, queue: &mut VecDeque<QueuedPrompt>, goal: &Goal) {
    if queue
        .iter()
        .any(|queued| queued.prompt.kind == Some(MessageKind::GoalContext))
    {
        return;
    }
    let Some(prompt) = agent.goal_context_prompt() else {
        return;
    };
    queue.push_back(QueuedPrompt {
        prompt: UserPrompt::text(prompt).with_kind(MessageKind::GoalContext),
        synthetic: true,
        notice: Some(format!(
            "goal: {} — {}",
            goal.status.as_str(),
            goal_brief(goal)
        )),
        usage: None,
    });
}

enum LoopStep {
    Run,
    Done(String),
}

async fn loop_next(spec: &mut LoopSpec) -> LoopStep {
    if let Some(deadline) = spec.deadline {
        if std::time::Instant::now() >= deadline {
            return LoopStep::Done("duration elapsed".to_string());
        }
    }
    if let Some(remaining) = spec.remaining.as_mut() {
        if *remaining == 0 {
            return LoopStep::Done("iteration count reached".to_string());
        }
        *remaining -= 1;
    }
    if let Some(condition) = &spec.condition {
        let command = match condition {
            LoopCondition::Until(command) | LoopCondition::While(command) => command,
        };
        match check_loop_condition(command).await {
            Ok(0) => {
                if matches!(condition, LoopCondition::Until(_)) {
                    return LoopStep::Done("condition satisfied".to_string());
                }
            }
            Ok(1) => {
                if matches!(condition, LoopCondition::While(_)) {
                    return LoopStep::Done("condition became false".to_string());
                }
            }
            Ok(code) => {
                return LoopStep::Done(format!(
                    "condition command failed with exit {code}: {command}"
                ));
            }
            Err(error) => {
                return LoopStep::Done(format!("condition command failed: {error}"));
            }
        }
    }
    LoopStep::Run
}

async fn check_loop_condition(command: &str) -> Result<i32, String> {
    let mut process = tokio::process::Command::new("/bin/bash");
    process
        .arg("-lc")
        .arg(command)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let mut child = process.spawn().map_err(|error| error.to_string())?;
    match tokio::time::timeout(std::time::Duration::from_secs(30), child.wait()).await {
        Ok(Ok(status)) => Ok(status.code().unwrap_or(1)),
        Ok(Err(error)) => Err(error.to_string()),
        Err(_) => {
            let _ = child.kill().await;
            Err("condition timed out after 30s".to_string())
        }
    }
}

fn enqueue_goal_continuation(agent: &Agent, queue: &mut VecDeque<QueuedPrompt>) {
    if queue
        .iter()
        .any(|queued| queued.prompt.kind == Some(MessageKind::GoalContinuation))
    {
        return;
    }
    let Some(goal) = agent.goal_snapshot() else {
        return;
    };
    let Some(prompt) = agent.goal_continuation_prompt() else {
        return;
    };
    queue.push_back(QueuedPrompt {
        prompt: UserPrompt::text(prompt).with_kind(MessageKind::GoalContinuation),
        synthetic: true,
        notice: Some(format!("continuing goal: {}", goal_brief(&goal))),
        usage: None,
    });
}

fn handle_goal_command(
    agent: &mut Agent,
    events: &mpsc::UnboundedSender<AgentEvent>,
    queue: &mut VecDeque<QueuedPrompt>,
    command: GoalCommand,
) {
    let is_set = matches!(command, GoalCommand::Set { .. });
    let reactivating = matches!(command, GoalCommand::Resume | GoalCommand::SetBudget(_));
    let was_active = agent.goal_snapshot().is_some_and(|goal| goal.is_active());
    match agent.apply_goal_command(command) {
        Ok(goal) => {
            let now_active = goal.as_ref().is_some_and(Goal::is_active);
            let should_start = now_active && (is_set || (reactivating && !was_active));
            if should_start {
                if let Some(goal) = goal.as_ref() {
                    enqueue_goal_context(agent, queue, goal);
                }
            }
        }
        Err(error) => emit_notice(events, format!("goal: {error}")),
    }
}

fn drain_pending_commands(
    commands: &mut mpsc::UnboundedReceiver<AgentCommand>,
    queue: &mut VecDeque<QueuedPrompt>,
    inbox: &mut VecDeque<AgentCommand>,
) {
    while let Ok(command) = commands.try_recv() {
        match command {
            AgentCommand::Prompt(prompt) | AgentCommand::Steer(prompt) => {
                queue.push_back(QueuedPrompt {
                    prompt,
                    synthetic: false,
                    notice: None,
                    usage: None,
                });
            }
            other => inbox.push_back(other),
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_loop(
    provider: Arc<dyn Provider>,
    config: AgentConfig,
    tools: Arc<ToolRegistry>,
    approver: Arc<dyn Approver>,
    tool_context: ToolContext,
    session: Option<Session>,
    messages: Vec<Message>,
    events: mpsc::UnboundedSender<AgentEvent>,
    mut commands: mpsc::UnboundedReceiver<AgentCommand>,
    lazy_session: bool,
) {
    let event_tx = events.clone();
    let mut agent =
        Agent::new(provider, config, tools, approver, tool_context, events).with_messages(messages);
    if let Some(session) = session {
        agent = agent.with_session(session);
    }
    record_session_metadata(&mut agent, &event_tx);
    let steering = agent.steering_queue();
    if !agent.messages().is_empty() || agent.session_path().is_some() {
        emit_session_changed(&agent, &event_tx, "session");
    }
    let mut queue: VecDeque<QueuedPrompt> = VecDeque::new();
    let mut inbox: VecDeque<AgentCommand> = VecDeque::new();
    let mut pending_context: VecDeque<Message> = VecDeque::new();
    let mut session_hook: Option<SessionSwitchHook> = None;
    let mut btw_host = BtwHost::default();
    let mut fork_source = ForkSource::capture(&agent);
    let mut pending_new_session: Option<std::path::PathBuf> = None;
    let mut shutdown_ack: Option<oneshot::Sender<()>> = None;
    let mut goal_continue_pending = false;
    let mut loop_state: Option<LoopSpec> = None;

    loop {
        if queue.is_empty() && inbox.is_empty() && goal_continue_pending {
            drain_pending_commands(&mut commands, &mut queue, &mut inbox);
            if queue.is_empty() && inbox.is_empty() {
                goal_continue_pending = false;
                if agent.goal_should_continue() {
                    enqueue_goal_continuation(&agent, &mut queue);
                    if !queue.is_empty() {
                        continue;
                    }
                }
            } else {
                continue;
            }
        }
        if let Some(first) = queue.pop_front() {
            let mut queued = if first.synthetic {
                take_synthetic_batch(first, &mut queue, &mut commands, &mut inbox)
            } else {
                first
            };
            if let Some(notice) = &queued.notice {
                emit_notice(&event_tx, notice.clone());
            }
            if let Some(usage) = queued.usage.take() {
                agent.record_subagent_usage(usage);
            }
            let title_prompt = queued.prompt.title_text();
            let synthetic = queued.synthetic;
            let persist_goal_turn = matches!(
                queued.prompt.kind,
                Some(MessageKind::GoalContext | MessageKind::GoalContinuation)
            );
            if lazy_session && (!synthetic || persist_goal_turn) && agent.session_path().is_none() {
                ensure_lazy_session(
                    &mut agent,
                    &event_tx,
                    session_hook.as_ref(),
                    &mut pending_new_session,
                );
            }
            fork_source = ForkSource::capture(&agent);
            let mut outcome = run_prompt(
                &mut agent,
                queued.prompt,
                &steering,
                &mut commands,
                &mut queue,
                &mut inbox,
                &event_tx,
                &fork_source,
                &mut btw_host,
                &mut pending_context,
            )
            .await;
            for message in pending_context.drain(..) {
                agent.inject_context_message(message);
            }
            if !outcome.shutdown {
                // Any steering left behind by an abort, a max-turn stop, or a
                // race at the final boundary runs next instead of stranding.
                requeue_steering(&steering, &mut queue);
            }
            if outcome.completed
                && !synthetic
                && agent.auto_title_enabled()
                && agent.session_title().is_none()
            {
                let _ = tokio::time::timeout(
                    Duration::from_secs(10),
                    agent.generate_title(&title_prompt, &CancellationToken::new()),
                )
                .await;
            }
            if let Some(model) = outcome.model {
                agent.set_model(model);
            }
            if let Some(effort) = outcome.reasoning_effort {
                agent.set_reasoning_effort(effort);
            }
            if let Some(id) = outcome.save_btw {
                if drain_queued_btw_close(&mut commands, &mut inbox, id) {
                    handle_btw_close(id, &mut btw_host);
                } else {
                    handle_btw_save(&agent, id, &event_tx, &mut btw_host).await;
                }
            }
            if let Some(id) = outcome.promote_btw {
                if drain_queued_btw_close(&mut commands, &mut inbox, id) {
                    handle_btw_close(id, &mut btw_host);
                } else {
                    handle_btw_promote(
                        &mut agent,
                        id,
                        &event_tx,
                        &mut btw_host,
                        session_hook.as_ref(),
                    )
                    .await;
                }
            }
            for command in std::mem::take(&mut outcome.goal_commands) {
                handle_goal_command(&mut agent, &event_tx, &mut queue, command);
            }
            goal_continue_pending =
                outcome.completed && agent.goal_should_continue() && loop_state.is_none();
            if loop_state.is_some() {
                if outcome.completed {
                    if let Some(spec) = loop_state.as_mut() {
                        match loop_next(spec).await {
                            LoopStep::Run => {
                                let prompt = spec.prompt.clone();
                                let label = spec.label();
                                queue.push_back(QueuedPrompt {
                                    prompt: UserPrompt::text(prompt),
                                    synthetic: false,
                                    notice: None,
                                    usage: None,
                                });
                                let _ =
                                    event_tx.send(AgentEvent::LoopUpdated { label: Some(label) });
                            }
                            LoopStep::Done(reason) => {
                                loop_state = None;
                                emit_notice(&event_tx, format!("loop stopped: {reason}"));
                                let _ = event_tx.send(AgentEvent::LoopUpdated { label: None });
                            }
                        }
                    }
                } else {
                    loop_state = None;
                    emit_notice(&event_tx, "loop stopped: run did not complete");
                    let _ = event_tx.send(AgentEvent::LoopUpdated { label: None });
                }
            }
            fork_source = ForkSource::capture(&agent);
            if outcome.shutdown {
                shutdown_ack = outcome.shutdown_ack;
                break;
            }
            continue;
        }

        let command = match inbox.pop_front() {
            Some(command) => Some(command),
            None => commands.recv().await,
        };
        let is_new_session = matches!(command, Some(AgentCommand::NewSession));
        if command.is_some() {
            fork_source = ForkSource::capture(&agent);
        }
        match command {
            Some(AgentCommand::Prompt(prompt)) | Some(AgentCommand::Steer(prompt)) => queue
                .push_back(QueuedPrompt {
                    prompt,
                    synthetic: false,
                    notice: None,
                    usage: None,
                }),
            Some(AgentCommand::Synthetic {
                prompt,
                notice,
                usage,
            }) => queue.push_back(QueuedPrompt {
                prompt,
                synthetic: true,
                notice: Some(notice),
                usage,
            }),
            Some(AgentCommand::InjectContext { kind, text }) => {
                agent.inject_context(kind, text);
            }
            Some(AgentCommand::Goal(command)) => {
                handle_goal_command(&mut agent, &event_tx, &mut queue, command);
                if !agent.goal_should_continue() {
                    goal_continue_pending = false;
                }
            }
            Some(AgentCommand::RequestIdle) => {
                let _ = event_tx.send(AgentEvent::Idle);
            }
            Some(AgentCommand::Abort) => {}
            Some(AgentCommand::Dequeue { submission_id }) => {
                if let Some((prompt, kind)) =
                    dequeue_submission(submission_id, &mut queue, &steering)
                {
                    emit_prompt_dequeued(&event_tx, submission_id, kind, &prompt);
                }
            }
            Some(AgentCommand::ClearQueue) => {
                let cleared = clear_queued_submissions(&mut queue, &steering);
                let _ = event_tx.send(AgentEvent::QueueCleared {
                    submission_ids: cleared,
                });
            }
            Some(AgentCommand::SetModel(model)) => agent.set_model(model),
            Some(AgentCommand::SeedTodos(steps)) => agent.seed_todos(steps),
            Some(AgentCommand::SetLoop(spec)) => {
                loop_state = spec;
                let _ = event_tx.send(AgentEvent::LoopUpdated {
                    label: loop_state.as_ref().map(LoopSpec::label),
                });
            }
            Some(AgentCommand::SetReasoningEffort(effort)) => agent.set_reasoning_effort(effort),
            Some(AgentCommand::SetInterruptOnSteer(enabled)) => {
                agent.set_interrupt_on_steer(enabled)
            }
            Some(AgentCommand::NewSession) if lazy_session => {
                clear_steering(&steering);
                pending_new_session =
                    handle_lazy_new_session(&mut agent, &event_tx, session_hook.as_ref());
            }
            Some(AgentCommand::NewSession) => {
                clear_steering(&steering);
                handle_new_session(&mut agent, &event_tx, session_hook.as_ref())
            }
            Some(AgentCommand::Undo) => {
                clear_steering(&steering);
                handle_undo(&mut agent, &event_tx, session_hook.as_ref())
            }
            Some(AgentCommand::Resume(path)) => {
                clear_steering(&steering);
                handle_resume(&mut agent, &event_tx, path, session_hook.as_ref())
            }
            Some(AgentCommand::Compact(focus)) => {
                if !agent.can_compact() {
                    emit_notice(&event_tx, "nothing to compact");
                } else if !agent
                    .compact_with_focus(focus.as_deref(), &CancellationToken::new())
                    .await
                {
                    emit_notice(&event_tx, "compaction aborted");
                }
            }
            Some(AgentCommand::Rename(title)) => {
                if lazy_session && agent.session_path().is_none() {
                    ensure_lazy_session(
                        &mut agent,
                        &event_tx,
                        session_hook.as_ref(),
                        &mut pending_new_session,
                    );
                    fork_source = ForkSource::capture(&agent);
                }
                handle_rename(&mut agent, &event_tx, title)
            }
            Some(AgentCommand::Export(path)) => handle_export(&agent, &event_tx, path),
            Some(AgentCommand::Retry) => {
                clear_steering(&steering);
                if let Some(prompt) = handle_retry(&mut agent, &event_tx, session_hook.as_ref()) {
                    queue.push_back(QueuedPrompt {
                        prompt,
                        synthetic: false,
                        notice: None,
                        usage: None,
                    });
                }
            }
            Some(AgentCommand::Fork) => {
                clear_steering(&steering);
                handle_fork(&mut agent, &event_tx, session_hook.as_ref())
            }
            Some(AgentCommand::Leaf(id)) => {
                clear_steering(&steering);
                handle_leaf(&mut agent, &event_tx, id, session_hook.as_ref())
            }
            Some(AgentCommand::ContextReport) => emit_notice(&event_tx, agent.context_report()),
            Some(AgentCommand::HistoryPage {
                request_id,
                end_index,
                limit,
            }) => handle_history_page(&agent, request_id, end_index, limit, &event_tx),
            Some(AgentCommand::BtwSnapshot { id }) => {
                handle_btw_snapshot(&fork_source, id, &event_tx, &mut btw_host)
            }
            Some(AgentCommand::BtwHistoryPage {
                id,
                request_id,
                end_index,
                limit,
            }) => handle_btw_history_page(&btw_host, id, request_id, end_index, limit, &event_tx),
            Some(AgentCommand::BtwStart { id, prompt }) => {
                handle_btw_start(&fork_source, id, prompt, &event_tx, &mut btw_host)
            }
            Some(AgentCommand::BtwAsk { id, prompt }) => {
                handle_btw_ask(id, prompt, &event_tx, &mut btw_host)
            }
            Some(AgentCommand::BtwCancel { id }) => handle_btw_cancel(id, &mut btw_host),
            Some(AgentCommand::BtwClose { id }) => handle_btw_close(id, &mut btw_host),
            Some(AgentCommand::BtwPromote { id }) => {
                if drain_queued_btw_close(&mut commands, &mut inbox, id) {
                    handle_btw_close(id, &mut btw_host);
                } else {
                    handle_btw_promote(
                        &mut agent,
                        id,
                        &event_tx,
                        &mut btw_host,
                        session_hook.as_ref(),
                    )
                    .await;
                }
            }
            Some(AgentCommand::BtwSave { id }) => {
                if drain_queued_btw_close(&mut commands, &mut inbox, id) {
                    handle_btw_close(id, &mut btw_host);
                } else {
                    handle_btw_save(&agent, id, &event_tx, &mut btw_host).await;
                }
            }
            Some(AgentCommand::SetSessionSwitchHook(hook)) => session_hook = Some(hook),
            Some(AgentCommand::Shutdown { ack }) => {
                shutdown_ack = ack;
                break;
            }
            None => break,
        }
        if !is_new_session && agent.session_path().is_some() {
            pending_new_session = None;
        }
    }
    btw_host.stop_all().await;
    if let Some(ack) = shutdown_ack {
        let _ = ack.send(());
    }
}

/// Runs one prompt while still accepting abort/shutdown/steer commands.
/// Returns `true` when the host should shut down.
#[allow(clippy::too_many_arguments)]
async fn run_prompt(
    agent: &mut Agent,
    prompt: UserPrompt,
    steering: &Arc<Mutex<VecDeque<UserPrompt>>>,
    commands: &mut mpsc::UnboundedReceiver<AgentCommand>,
    queue: &mut VecDeque<QueuedPrompt>,
    inbox: &mut VecDeque<AgentCommand>,
    events: &mpsc::UnboundedSender<AgentEvent>,
    fork_source: &ForkSource,
    btw: &mut BtwHost,
    pending_context: &mut VecDeque<Message>,
) -> PromptOutcome {
    let cancel = CancellationToken::new();
    let interrupt_flag = agent.interrupt_on_steer_flag();
    let run = agent.run_user(prompt, cancel.clone());
    tokio::pin!(run);
    let mut pending_model = None;
    let mut pending_effort = None;
    let mut pending_promote = None;
    let mut pending_save = None;
    let mut pending_goals: Vec<GoalCommand> = Vec::new();

    loop {
        tokio::select! {
            result = &mut run => {
                // The agent already emitted the terminal event.
                return PromptOutcome {
                    shutdown: false,
                    shutdown_ack: None,
                    model: pending_model,
                    reasoning_effort: pending_effort,
                    completed: matches!(&result, Ok(RunEnd::Completed)),
                    promote_btw: pending_promote,
                    save_btw: pending_save,
                    goal_commands: pending_goals,
                };
            }
            command = commands.recv() => match command {
                Some(AgentCommand::Prompt(next)) => queue.push_back(QueuedPrompt {
                    prompt: next,
                    synthetic: false,
                    notice: None,
                    usage: None,
                }),
                Some(AgentCommand::Steer(next)) => {
                    if let Ok(mut queue) = steering.lock() {
                        queue.push_back(next);
                    }
                }
                Some(AgentCommand::Synthetic {
                    prompt,
                    notice,
                    usage,
                }) => {
                    queue.push_back(QueuedPrompt {
                        prompt,
                        synthetic: true,
                        notice: Some(notice),
                        usage,
                    });
                }
                Some(AgentCommand::InjectContext { kind, text }) => {
                    pending_context.push_back(Message::synthetic_user(kind, text));
                }
                Some(AgentCommand::Goal(command)) => {
                    if matches!(command, GoalCommand::Pause | GoalCommand::Drop) {
                        cancel.cancel();
                    }
                    pending_goals.push(command);
                }
                Some(AgentCommand::RequestIdle)
                | Some(AgentCommand::SetSessionSwitchHook(_)) => {}
                Some(AgentCommand::Abort) => cancel.cancel(),
                Some(AgentCommand::Dequeue { submission_id }) => {
                    if let Some((prompt, kind)) =
                        dequeue_submission(submission_id, queue, steering)
                    {
                        emit_prompt_dequeued(events, submission_id, kind, &prompt);
                    }
                }
                Some(AgentCommand::ClearQueue) => {
                    let cleared = clear_queued_submissions(queue, steering);
                    let _ = events.send(AgentEvent::QueueCleared {
                        submission_ids: cleared,
                    });
                }
                Some(AgentCommand::SetModel(model)) => pending_model = Some(model),
                Some(AgentCommand::SetReasoningEffort(effort)) => pending_effort = Some(effort),
                Some(AgentCommand::SetInterruptOnSteer(enabled)) => {
                    interrupt_flag.store(enabled, std::sync::atomic::Ordering::Relaxed)
                }
                Some(AgentCommand::HistoryPage {
                    request_id,
                    end_index,
                    limit,
                }) => {
                    // The agent run future holds a mutable borrow for the whole
                    // turn, so page from the live committed-message snapshot.
                    let guard = fork_source
                        .messages
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    let page = history_page_from_messages(&guard, end_index, limit);
                    drop(guard);
                    send_history_page(events, request_id, page);
                }
                Some(AgentCommand::BtwSnapshot { id }) => {
                    handle_btw_snapshot(fork_source, id, events, btw)
                }
                Some(AgentCommand::BtwHistoryPage {
                    id,
                    request_id,
                    end_index,
                    limit,
                }) => handle_btw_history_page(
                    btw,
                    id,
                    request_id,
                    end_index,
                    limit,
                    events,
                ),
                Some(AgentCommand::BtwStart { id, prompt }) => {
                    handle_btw_start(fork_source, id, prompt, events, btw)
                }
                Some(AgentCommand::BtwAsk { id, prompt }) => {
                    handle_btw_ask(id, prompt, events, btw)
                }
                Some(AgentCommand::BtwCancel { id }) => handle_btw_cancel(id, btw),
                Some(AgentCommand::BtwClose { id }) => {
                    if pending_promote == Some(id) {
                        pending_promote = None;
                    }
                    if pending_save == Some(id) {
                        pending_save = None;
                    }
                    handle_btw_close(id, btw);
                }
                Some(AgentCommand::BtwPromote { id }) => {
                    if btw.active.as_ref().is_some_and(|runtime| runtime.id == id) {
                        pending_promote = Some(id);
                        send_btw_event(
                            events,
                            id,
                            AgentEvent::Notice {
                                message: "main run finishes first; then this fork becomes the main conversation"
                                    .to_string(),
                            },
                        );
                    } else {
                        send_btw_error(events, id, "no active side fork to continue");
                    }
                }
                Some(AgentCommand::BtwSave { id }) => {
                    if btw.active.as_ref().is_some_and(|runtime| runtime.id == id) {
                        pending_save = Some(id);
                        send_btw_event(
                            events,
                            id,
                            AgentEvent::Notice {
                                message: "main run finishes first; then this fork will be saved as a new session"
                                    .to_string(),
                            },
                        );
                    } else {
                        send_btw_error(events, id, "no active side fork to save");
                    }
                }
                Some(command @ (AgentCommand::NewSession
                | AgentCommand::Undo
                | AgentCommand::Resume(_)
                | AgentCommand::Compact(_)
                | AgentCommand::Rename(_)
                | AgentCommand::Export(_)
                | AgentCommand::Retry
                | AgentCommand::Fork
                | AgentCommand::Leaf(_)
                | AgentCommand::SeedTodos(_)
                | AgentCommand::SetLoop(_)
                | AgentCommand::ContextReport)) => inbox.push_back(command),
                Some(AgentCommand::Shutdown { ack }) => {
                    cancel.cancel();
                    btw.stop_all().await;
                    let _ = tokio::time::timeout(Duration::from_millis(100), &mut run).await;
                    return PromptOutcome {
                        shutdown: true,
                        shutdown_ack: ack,
                        model: None,
                        reasoning_effort: None,
                        completed: false,
                        promote_btw: None,
                        save_btw: None,
                        goal_commands: pending_goals,
                    };
                }
                None => {
                    cancel.cancel();
                    btw.stop_all().await;
                    let _ = tokio::time::timeout(Duration::from_millis(100), &mut run).await;
                    return PromptOutcome {
                        shutdown: true,
                        shutdown_ack: None,
                        model: None,
                        reasoning_effort: None,
                        completed: false,
                        promote_btw: None,
                        save_btw: None,
                        goal_commands: pending_goals,
                    };
                }
            }
        }
    }
}

fn requeue_steering(
    steering: &Arc<Mutex<VecDeque<UserPrompt>>>,
    queue: &mut VecDeque<QueuedPrompt>,
) {
    let leftover: Vec<UserPrompt> = steering
        .lock()
        .map(|mut pending| pending.drain(..).collect())
        .unwrap_or_default();
    for prompt in leftover.into_iter().rev() {
        queue.push_front(QueuedPrompt {
            prompt,
            synthetic: false,
            notice: None,
            usage: None,
        });
    }
}

fn clear_steering(steering: &Arc<Mutex<VecDeque<UserPrompt>>>) {
    if let Ok(mut pending) = steering.lock() {
        pending.clear();
    }
}

fn dequeue_submission(
    submission_id: u64,
    queue: &mut VecDeque<QueuedPrompt>,
    steering: &Arc<Mutex<VecDeque<UserPrompt>>>,
) -> Option<(UserPrompt, UserPromptKind)> {
    if let Some(index) = queue
        .iter()
        .position(|queued| !queued.synthetic && queued.prompt.submission_id == Some(submission_id))
    {
        return queue
            .remove(index)
            .map(|queued| (queued.prompt, UserPromptKind::Prompt));
    }
    let mut pending = steering.lock().ok()?;
    let index = pending
        .iter()
        .position(|prompt| prompt.submission_id == Some(submission_id))?;
    pending
        .remove(index)
        .map(|prompt| (prompt, UserPromptKind::Steer))
}

fn clear_queued_submissions(
    queue: &mut VecDeque<QueuedPrompt>,
    steering: &Arc<Mutex<VecDeque<UserPrompt>>>,
) -> Vec<u64> {
    let mut cleared = Vec::new();
    queue.retain(|queued| {
        if !queued.synthetic {
            if let Some(id) = queued.prompt.submission_id {
                cleared.push(id);
                return false;
            }
        }
        true
    });
    if let Ok(mut pending) = steering.lock() {
        pending.retain(|prompt| {
            if let Some(id) = prompt.submission_id {
                cleared.push(id);
                return false;
            }
            true
        });
    }
    cleared
}

fn emit_prompt_dequeued(
    events: &mpsc::UnboundedSender<AgentEvent>,
    submission_id: u64,
    kind: UserPromptKind,
    prompt: &UserPrompt,
) {
    let _ = events.send(AgentEvent::PromptDequeued {
        submission_id: Some(submission_id),
        kind,
        text: prompt.text.clone(),
        attachments: prompt.attachments.clone(),
    });
}

fn send_history_page(
    events: &mpsc::UnboundedSender<AgentEvent>,
    request_id: u64,
    page: tcode_core::HistoryPage,
) {
    let _ = events.send(AgentEvent::HistoryPage {
        request_id,
        start_index: page.start_index,
        end_index: page.end_index,
        total: page.total,
        has_more: page.has_more,
        messages: page.messages,
    });
}

fn handle_history_page(
    agent: &Agent,
    request_id: u64,
    end_index: usize,
    limit: usize,
    events: &mpsc::UnboundedSender<AgentEvent>,
) {
    let page = match agent.history_page(end_index, limit) {
        Some(Ok(page)) => page,
        Some(Err(error)) => {
            emit_notice(events, format!("cannot read older history: {error}"));
            history_page_from_messages(agent.messages(), end_index, limit)
        }
        None => history_page_from_messages(agent.messages(), end_index, limit),
    };
    send_history_page(events, request_id, page);
}

fn emit_session_changed(agent: &Agent, events: &mpsc::UnboundedSender<AgentEvent>, reason: &str) {
    let messages = agent.messages();
    let start = history_page_start(messages, messages.len(), INITIAL_HISTORY_MESSAGES);
    let window = messages[start..].to_vec();
    let (_, last_usage) = conversation_usage(messages);
    let session_usage = agent.total_usage();
    let tool_usage = tool_output_usage(messages);
    let last_assistant_text = messages
        .iter()
        .rev()
        .find(|message| message.role == Role::Assistant)
        .map(Message::text)
        .filter(|text| !text.trim().is_empty())
        .unwrap_or_default();
    let _ = events.send(AgentEvent::SessionWindow {
        reason: reason.to_string(),
        path: agent.session_path().map(|path| path.display().to_string()),
        title: agent.session_title().map(ToString::to_string),
        variant: agent.reasoning_effort().map(str::to_string),
        messages: window,
        history_start_index: start,
        total_messages: messages.len(),
        session_usage,
        last_usage,
        tool_usage,
        last_assistant_text,
        subagent_usage: agent.subagent_usage(),
    });
    emit_goal_snapshot(agent, events);
}

fn record_session_metadata(agent: &mut Agent, events: &mpsc::UnboundedSender<AgentEvent>) {
    if let Err(error) = agent.record_session_metadata() {
        emit_notice(events, format!("session metadata append failed: {error}"));
    }
}

fn emit_notice(events: &mpsc::UnboundedSender<AgentEvent>, message: impl Into<String>) {
    let _ = events.send(AgentEvent::Notice {
        message: message.into(),
    });
}

fn sibling_session_path(path: &Path, suffix: &str) -> PathBuf {
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    let stem = path
        .file_stem()
        .and_then(|stem| stem.to_str())
        .unwrap_or("session");
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis();
    parent.join(format!("{stem}-{suffix}-{stamp}.jsonl"))
}

fn notify_session_switch(agent: &Agent, hook: Option<&SessionSwitchHook>) {
    if let Some(hook) = hook {
        hook(agent.session_path(), agent.tool_context());
    }
}

fn send_btw_event(events: &mpsc::UnboundedSender<AgentEvent>, id: u64, event: AgentEvent) {
    let _ = events.send(AgentEvent::Btw {
        id,
        event: Box::new(event),
    });
}

fn send_btw_error(events: &mpsc::UnboundedSender<AgentEvent>, id: u64, message: impl Into<String>) {
    send_btw_event(
        events,
        id,
        AgentEvent::Error {
            message: message.into(),
            retryable: false,
        },
    );
}

fn drain_queued_btw_close(
    commands: &mut mpsc::UnboundedReceiver<AgentCommand>,
    inbox: &mut VecDeque<AgentCommand>,
    id: u64,
) -> bool {
    let mut cancelled = false;
    let mut deferred = VecDeque::new();
    while let Ok(queued) = commands.try_recv() {
        match queued {
            AgentCommand::BtwClose { id: close_id } if close_id == id => cancelled = true,
            other => deferred.push_back(other),
        }
    }
    for queued in deferred.into_iter().rev() {
        inbox.push_front(queued);
    }
    cancelled
}

fn cleanup_btw_files(session_path: &Path, blob_dir: &Path, undo_root: &Path) {
    let _ = tcode_core::session::remove_session_files(session_path);
    let _ = std::fs::remove_dir_all(blob_dir);
    let _ = std::fs::remove_dir_all(undo_root);
}

fn btw_session_path(parent: Option<&Path>, cwd: &Path) -> PathBuf {
    let base = match parent {
        Some(path) => sibling_session_path(path, "btw"),
        None => {
            let stamp = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_millis();
            tcode_core::session::project_session_dir(cwd).join(format!("session-btw-{stamp}.jsonl"))
        }
    };
    if !base.exists() {
        return base;
    }
    let parent_dir = base.parent().unwrap_or_else(|| Path::new("."));
    let stem = base
        .file_stem()
        .and_then(|stem| stem.to_str())
        .unwrap_or("session-btw");
    let mut suffix = 1u64;
    loop {
        let candidate = parent_dir.join(format!("{stem}-{suffix}.jsonl"));
        if !candidate.exists() {
            return candidate;
        }
        suffix += 1;
    }
}

fn send_btw_history_page(
    events: &mpsc::UnboundedSender<AgentEvent>,
    id: u64,
    request_id: u64,
    page: HistoryPage,
) {
    send_btw_event(
        events,
        id,
        AgentEvent::HistoryPage {
            request_id,
            start_index: page.start_index,
            end_index: page.end_index,
            total: page.total,
            has_more: page.has_more,
            messages: page.messages,
        },
    );
}

fn empty_history_page(end_index: usize) -> HistoryPage {
    HistoryPage {
        messages: Vec::new(),
        start_index: end_index,
        end_index,
        total: 0,
        has_more: false,
    }
}

fn handle_btw_snapshot(
    source: &ForkSource,
    id: u64,
    events: &mpsc::UnboundedSender<AgentEvent>,
    btw: &mut BtwHost,
) {
    let snapshot = Arc::new(source.snapshot_messages());
    let page = history_page_from_messages(
        snapshot.as_slice(),
        snapshot.len(),
        INITIAL_HISTORY_MESSAGES,
    );
    btw.set_history(id, snapshot);
    send_btw_history_page(events, id, HISTORY_SNAPSHOT_REQUEST_ID, page);
}

fn handle_btw_history_page(
    btw: &BtwHost,
    id: u64,
    request_id: u64,
    end_index: usize,
    limit: usize,
    events: &mpsc::UnboundedSender<AgentEvent>,
) {
    let page = match btw.history_for(id) {
        Some(messages) => history_page_from_messages(messages, end_index, limit),
        None => empty_history_page(end_index),
    };
    send_btw_history_page(events, id, request_id, page);
}

fn handle_btw_start(
    source: &ForkSource,
    id: u64,
    prompt: UserPrompt,
    events: &mpsc::UnboundedSender<AgentEvent>,
    btw: &mut BtwHost,
) {
    if let Some(previous) = btw.active.take() {
        let _ = previous.tx.send(BtwCtrl::Stop { keep: false });
    }
    if prompt.text.trim().is_empty() {
        send_btw_error(events, id, "empty side question");
        return;
    }
    let session_path = btw_session_path(source.session_path.as_deref(), source.tool_context.cwd());
    let snapshot = source.snapshot_messages();
    let history_messages = Arc::new(snapshot.clone());
    let history_page = history_page_from_messages(
        history_messages.as_slice(),
        history_messages.len(),
        INITIAL_HISTORY_MESSAGES,
    );
    let mut session = match Session::open(&session_path) {
        Ok((session, _)) => session,
        Err(error) => {
            send_btw_error(
                events,
                id,
                format!("cannot open side fork session: {error}"),
            );
            return;
        }
    };
    if let Some(title) = &source.title {
        let _ = session.set_title(&format!("{title} (btw)"));
    }
    let _ = session.record_model(&source.config.model);
    let _ = session.record_variant(source.config.reasoning_effort.as_deref());
    let _ = session.record_prompt_baseline(source.prompt_baseline.clone());
    let _ = session.record_prompt_sent(source.prompt_sent.clone());
    let session_blob_dir = session.blob_dir();
    if let Err(error) = copy_referenced_blobs(
        history_messages.as_slice(),
        source.tool_context.blob_dir(),
        &session_blob_dir,
    ) {
        drop(session);
        let _ = tcode_core::session::remove_session_files(&session_path);
        let _ = std::fs::remove_dir_all(&session_blob_dir);
        send_btw_error(events, id, format!("cannot copy side fork blobs: {error}"));
        return;
    }
    let side_context = match source.tool_context.fork_context(&session_blob_dir, "btw") {
        Ok(context) => context,
        Err(error) => {
            drop(session);
            let _ = tcode_core::session::remove_session_files(&session_path);
            let _ = std::fs::remove_dir_all(&session_blob_dir);
            send_btw_error(
                events,
                id,
                format!("cannot create side fork storage: {error}"),
            );
            return;
        }
    };
    let blob_dir = side_context.blob_dir().to_path_buf();
    let undo_root = side_context.snapshots().root().to_path_buf();
    let config = source.config.clone();
    let provider = Arc::clone(&source.provider);
    let tools = Arc::new(source.tools.without(&["task", "worker", "task_result"]));
    let approver = source
        .approver
        .for_side_fork("btw")
        .unwrap_or_else(|| Arc::clone(&source.approver));
    let (side_tx, mut side_rx) = mpsc::unbounded_channel::<AgentEvent>();
    let collector_events = events.clone();
    let collector = tokio::spawn(async move {
        while let Some(event) = side_rx.recv().await {
            let _ = collector_events.send(AgentEvent::Btw {
                id,
                event: Box::new(event),
            });
        }
    });
    let mut side_agent = Agent::new(provider, config, tools, approver, side_context, side_tx)
        .with_messages(snapshot)
        .with_session(session);
    btw.set_history(id, Arc::clone(&history_messages));
    send_btw_history_page(events, id, HISTORY_SNAPSHOT_REQUEST_ID, history_page);
    let (tx, mut rx) = mpsc::unbounded_channel::<BtwCtrl>();
    let cleanup_session = session_path.clone();
    let cleanup_blob = blob_dir.clone();
    let cleanup_undo = undo_root.clone();
    let inherited_messages = Arc::clone(&history_messages);
    let join = tokio::spawn(async move {
        let mut pending: VecDeque<UserPrompt> = VecDeque::new();
        pending.push_back(prompt);
        let mut keep = false;
        'outer: loop {
            if let Some(next) = pending.pop_front() {
                let cancel = CancellationToken::new();
                let run = side_agent.run_user(next, cancel.clone());
                tokio::pin!(run);
                loop {
                    tokio::select! {
                        _ = &mut run => break,
                        command = rx.recv() => match command {
                            Some(BtwCtrl::Ask(prompt)) => pending.push_back(prompt),
                            Some(BtwCtrl::Cancel) => cancel.cancel(),
                            Some(BtwCtrl::Stop { keep: keep_session }) => {
                                keep = keep_session;
                                cancel.cancel();
                                let _ = tokio::time::timeout(
                                    Duration::from_millis(150),
                                    &mut run,
                                )
                                .await;
                                break 'outer;
                            }
                            None => {
                                cancel.cancel();
                                let _ = tokio::time::timeout(
                                    Duration::from_millis(150),
                                    &mut run,
                                )
                                .await;
                                break 'outer;
                            }
                        }
                    }
                }
                continue;
            }
            match rx.recv().await {
                Some(BtwCtrl::Ask(prompt)) => pending.push_back(prompt),
                Some(BtwCtrl::Cancel) => {}
                Some(BtwCtrl::Stop { keep: keep_session }) => {
                    keep = keep_session;
                    break;
                }
                None => break,
            }
        }
        // Without a compaction the side session log holds the raw appended
        // side turns. Combine it with the immutable inherited snapshot so
        // in-memory pruning never materializes into the promoted transcript.
        let final_messages = if keep {
            if side_agent.compaction_count() > 0 {
                side_agent.messages().to_vec()
            } else {
                let mut full = inherited_messages.as_ref().clone();
                match Session::peek(&cleanup_session) {
                    Ok((_, side_turns)) => full.extend(side_turns),
                    Err(_) => {
                        let messages = side_agent.messages();
                        let start = inherited_messages.len().min(messages.len());
                        full.extend_from_slice(&messages[start..]);
                    }
                }
                full
            }
        } else {
            Vec::new()
        };
        drop(side_agent);
        let _ = collector.await;
        if !keep {
            cleanup_btw_files(&cleanup_session, &cleanup_blob, &cleanup_undo);
        }
        final_messages
    });
    btw.active = Some(BtwRuntime {
        id,
        tx,
        join,
        session_path,
        blob_dir,
        undo_root,
    });
}

fn handle_btw_ask(
    id: u64,
    prompt: UserPrompt,
    events: &mpsc::UnboundedSender<AgentEvent>,
    btw: &mut BtwHost,
) {
    match btw.active.as_ref() {
        Some(runtime) if runtime.id == id => {
            if runtime.tx.send(BtwCtrl::Ask(prompt)).is_err() {
                send_btw_error(events, id, "side fork has ended");
            }
        }
        _ => send_btw_error(events, id, "no active side fork"),
    }
}

fn handle_btw_cancel(id: u64, btw: &mut BtwHost) {
    if let Some(runtime) = btw.active.as_ref() {
        if runtime.id == id {
            let _ = runtime.tx.send(BtwCtrl::Cancel);
        }
    }
}

fn handle_btw_close(id: u64, btw: &mut BtwHost) {
    if btw.active.as_ref().is_some_and(|runtime| runtime.id == id) {
        if let Some(runtime) = btw.active.take() {
            let _ = runtime.tx.send(BtwCtrl::Stop { keep: false });
        }
    }
    btw.clear_history(id);
}

struct MaterializedBtwFork {
    session: Session,
    full_messages: Vec<Message>,
    title: Option<String>,
    variant: Option<String>,
}

async fn materialize_btw_fork(
    agent: &Agent,
    id: u64,
    events: &mpsc::UnboundedSender<AgentEvent>,
    btw: &mut BtwHost,
    action: &str,
) -> Option<MaterializedBtwFork> {
    if btw.active.as_ref().is_none_or(|runtime| runtime.id != id) {
        send_btw_error(events, id, format!("no active side fork to {action}"));
        return None;
    }
    let runtime = btw.active.take().expect("checked above");
    btw.clear_history(id);
    let _ = runtime.tx.send(BtwCtrl::Stop { keep: true });
    let full_messages = match runtime.join.await {
        Ok(messages) => messages,
        Err(error) => {
            cleanup_btw_files(&runtime.session_path, &runtime.blob_dir, &runtime.undo_root);
            send_btw_error(events, id, format!("cannot finish side fork task: {error}"));
            return None;
        }
    };
    let metadata = match Session::open(&runtime.session_path) {
        Ok((session, _)) => session,
        Err(error) => {
            cleanup_btw_files(&runtime.session_path, &runtime.blob_dir, &runtime.undo_root);
            send_btw_error(events, id, format!("cannot {action} side fork: {error}"));
            return None;
        }
    };
    let title = metadata.title().map(str::to_string);
    let model = metadata.recorded_model().map(str::to_string);
    let variant = metadata.recorded_variant().map(str::to_string);
    let prompt_baseline = metadata.prompt_baseline().cloned();
    let prompt_sent = metadata.prompt_sent().cloned();
    drop(metadata);
    if let Err(error) = tcode_core::session::remove_session_files(&runtime.session_path) {
        cleanup_btw_files(&runtime.session_path, &runtime.blob_dir, &runtime.undo_root);
        send_btw_error(
            events,
            id,
            format!("cannot prepare {action} session: {error}"),
        );
        return None;
    }
    let mut session = match Session::open(&runtime.session_path) {
        Ok((session, _)) => session,
        Err(error) => {
            cleanup_btw_files(&runtime.session_path, &runtime.blob_dir, &runtime.undo_root);
            send_btw_error(events, id, format!("cannot {action} side fork: {error}"));
            return None;
        }
    };
    for message in &full_messages {
        if let Err(error) = session.append(message) {
            drop(session);
            cleanup_btw_files(&runtime.session_path, &runtime.blob_dir, &runtime.undo_root);
            send_btw_error(events, id, format!("cannot persist {action} fork: {error}"));
            return None;
        }
    }
    if let Some(title) = title.as_deref() {
        let _ = session.set_title(title);
    }
    if let Some(model) = model {
        let _ = session.record_model(&model);
    }
    let _ = session.record_variant(variant.as_deref());
    let _ = session.record_prompt_baseline(prompt_baseline);
    let _ = session.record_prompt_sent(prompt_sent);
    let carried_usage = agent.subagent_usage();
    if carried_usage != Usage::default() {
        if let Err(error) = session.record_subagent_usage(carried_usage) {
            drop(session);
            cleanup_btw_files(&runtime.session_path, &runtime.blob_dir, &runtime.undo_root);
            send_btw_error(
                events,
                id,
                format!("cannot persist {action} fork usage: {error}"),
            );
            return None;
        }
    }
    let main_undo_root = agent.tool_context().snapshots().root().to_path_buf();
    if let Err(error) = copy_undo_turns(
        &[main_undo_root.as_path(), runtime.undo_root.as_path()],
        &runtime.undo_root,
    ) {
        drop(session);
        cleanup_btw_files(&runtime.session_path, &runtime.blob_dir, &runtime.undo_root);
        send_btw_error(
            events,
            id,
            format!("cannot persist {action} undo history: {error}"),
        );
        return None;
    }
    Some(MaterializedBtwFork {
        session,
        full_messages,
        title,
        variant,
    })
}

async fn handle_btw_promote(
    agent: &mut Agent,
    id: u64,
    events: &mpsc::UnboundedSender<AgentEvent>,
    btw: &mut BtwHost,
    hook: Option<&SessionSwitchHook>,
) {
    let Some(materialized) = materialize_btw_fork(agent, id, events, btw, "promote").await else {
        return;
    };
    let MaterializedBtwFork {
        session,
        full_messages,
        variant,
        ..
    } = materialized;
    agent.replace_session(Some(session), full_messages);
    if let Some(variant) = variant {
        if agent.reasoning_effort() != Some(variant.as_str()) {
            agent.set_reasoning_effort(Some(variant));
        }
    }
    record_session_metadata(agent, events);
    notify_session_switch(agent, hook);
    emit_session_changed(agent, events, "btw-promote");
}

async fn handle_btw_save(
    agent: &Agent,
    id: u64,
    events: &mpsc::UnboundedSender<AgentEvent>,
    btw: &mut BtwHost,
) {
    let Some(materialized) = materialize_btw_fork(agent, id, events, btw, "save").await else {
        return;
    };
    let MaterializedBtwFork {
        mut session, title, ..
    } = materialized;
    let path = session.path().display().to_string();
    let _ = session.sync();
    drop(session);
    send_btw_event(events, id, AgentEvent::BtwSaved { path, title });
}

fn ensure_lazy_session(
    agent: &mut Agent,
    events: &mpsc::UnboundedSender<AgentEvent>,
    hook: Option<&SessionSwitchHook>,
    pending: &mut Option<std::path::PathBuf>,
) {
    let path = pending
        .take()
        .unwrap_or_else(|| tcode_core::session::new_session_path(agent.tool_context().cwd()));
    let (mut session, _) = match Session::open(&path) {
        Ok(opened) => opened,
        Err(error) => {
            emit_notice(events, format!("cannot create session: {error}"));
            return;
        }
    };
    if let Some(notice) = session.take_recovery_notice() {
        emit_notice(events, notice);
    }
    match agent.attach_session(session) {
        Ok(()) => {
            record_session_metadata(agent, events);
            notify_session_switch(agent, hook);
            let _ = events.send(AgentEvent::SessionAttached {
                path: path.display().to_string(),
                title: agent.session_title().map(str::to_string),
            });
        }
        Err(error) => {
            let _ = tcode_core::session::remove_session_files(&path);
            emit_notice(events, format!("cannot persist session: {error}"));
        }
    }
}

fn handle_lazy_new_session(
    agent: &mut Agent,
    events: &mpsc::UnboundedSender<AgentEvent>,
    hook: Option<&SessionSwitchHook>,
) -> Option<std::path::PathBuf> {
    let target = agent
        .session_path()
        .map(|path| sibling_session_path(path, "new"));
    agent.reset_session(None);
    notify_session_switch(agent, hook);
    emit_session_changed(agent, events, "new");
    target
}

fn handle_new_session(
    agent: &mut Agent,
    events: &mpsc::UnboundedSender<AgentEvent>,
    hook: Option<&SessionSwitchHook>,
) {
    let target = agent
        .session_path()
        .map(|path| sibling_session_path(path, "new"));
    let session = match target {
        Some(path) => match Session::open(&path) {
            Ok((session, _)) => Some(session),
            Err(error) => {
                emit_notice(events, format!("cannot create session: {error}"));
                return;
            }
        },
        None => None,
    };
    agent.reset_session(session);
    record_session_metadata(agent, events);
    notify_session_switch(agent, hook);
    emit_session_changed(agent, events, "new");
}

fn rotate_session(
    agent: &mut Agent,
    events: &mpsc::UnboundedSender<AgentEvent>,
    suffix: &str,
) -> bool {
    let Some(current) = agent.session_path() else {
        return true;
    };
    let title = agent.session_title().map(ToString::to_string);
    let path = sibling_session_path(current, suffix);
    let (mut session, _) = match Session::open(&path) {
        Ok(opened) => opened,
        Err(error) => {
            emit_notice(events, format!("cannot create session: {error}"));
            return false;
        }
    };
    let messages = agent.messages().to_vec();
    for message in &messages {
        if let Err(error) = session.append(message) {
            emit_notice(events, format!("cannot persist session: {error}"));
            return false;
        }
    }
    if let Some(title) = title {
        if let Err(error) = session.set_title(&title) {
            emit_notice(events, format!("cannot persist title: {error}"));
        }
    }
    if let Err(error) = agent.copy_prompt_state_to(&mut session) {
        emit_notice(events, format!("cannot persist prompt state: {error}"));
        return false;
    }
    if let Some(goal) = agent.goal_snapshot() {
        if let Err(error) = session.record_goal(Some(&goal)) {
            emit_notice(events, format!("cannot persist goal: {error}"));
            return false;
        }
    }
    let source_undo = agent.tool_context().snapshots().root().to_path_buf();
    let target_undo = agent.tool_context().snapshot_root_for(&session.blob_dir());
    if let Err(error) = copy_undo_turns(&[source_undo.as_path()], &target_undo) {
        drop(session);
        let _ = tcode_core::session::remove_session_files(&path);
        let _ = std::fs::remove_dir_all(path.with_extension("blobs"));
        let _ = std::fs::remove_dir_all(&target_undo);
        emit_notice(events, format!("cannot copy undo history: {error}"));
        return false;
    }
    agent.replace_session(Some(session), messages);
    record_session_metadata(agent, events);
    true
}

fn handle_undo(
    agent: &mut Agent,
    events: &mpsc::UnboundedSender<AgentEvent>,
    hook: Option<&SessionSwitchHook>,
) {
    if !agent.undo_last_turn() {
        emit_notice(events, "nothing to undo");
        return;
    }
    if !rotate_session(agent, events, "undo") {
        return;
    }
    notify_session_switch(agent, hook);
    let restored = agent.last_undo_restored();
    if restored > 0 {
        emit_notice(events, format!("restored {restored} file(s)"));
    }
    let errors = agent.last_undo_errors();
    if !errors.is_empty() {
        emit_notice(
            events,
            format!(
                "undo failed for {} file(s): {}",
                errors.len(),
                errors.join("; ")
            ),
        );
    }
    emit_session_changed(agent, events, "undo");
}

fn handle_leaf(
    agent: &mut Agent,
    events: &mpsc::UnboundedSender<AgentEvent>,
    id: u64,
    hook: Option<&SessionSwitchHook>,
) {
    match agent.switch_leaf(id) {
        Ok(_) => {
            agent.clear_file_snapshots();
            notify_session_switch(agent, hook);
            emit_session_changed(agent, events, "leaf");
        }
        Err(error) => emit_notice(events, format!("cannot switch leaf: {error}")),
    }
}

fn handle_fork(
    agent: &mut Agent,
    events: &mpsc::UnboundedSender<AgentEvent>,
    hook: Option<&SessionSwitchHook>,
) {
    let Some(current) = agent.session_path() else {
        emit_notice(events, "fork needs an active session");
        return;
    };
    let path = sibling_session_path(current, "fork");
    let title = agent.session_title().map(ToString::to_string);
    let source_undo = agent.tool_context().snapshots().root().to_path_buf();
    match Session::fork(current, &path, None) {
        Ok((session, messages)) => {
            let target_undo = agent.tool_context().snapshot_root_for(&session.blob_dir());
            if let Err(error) = copy_undo_turns(&[source_undo.as_path()], &target_undo) {
                drop(session);
                let _ = tcode_core::session::remove_session_files(&path);
                let _ = std::fs::remove_dir_all(path.with_extension("blobs"));
                let _ = std::fs::remove_dir_all(&target_undo);
                emit_notice(events, format!("cannot copy undo history: {error}"));
                return;
            }
            agent.replace_session(Some(session), messages);
            record_session_metadata(agent, events);
            if let Some(title) = title {
                let fork_title = format!("{title} (fork)");
                if let Err(error) = agent.rename_session(&fork_title) {
                    emit_notice(events, format!("cannot rename fork: {error}"));
                }
            }
            notify_session_switch(agent, hook);
            emit_session_changed(agent, events, "fork");
        }
        Err(error) => emit_notice(events, format!("cannot fork session: {error}")),
    }
}

fn handle_retry(
    agent: &mut Agent,
    events: &mpsc::UnboundedSender<AgentEvent>,
    hook: Option<&SessionSwitchHook>,
) -> Option<UserPrompt> {
    let Some(prompt) = agent.last_user_prompt() else {
        emit_notice(events, "nothing to retry");
        return None;
    };
    if !agent.undo_last_turn() {
        emit_notice(events, "nothing to retry");
        return None;
    }
    if !rotate_session(agent, events, "retry") {
        return None;
    }
    notify_session_switch(agent, hook);
    emit_session_changed(agent, events, "retry");
    Some(prompt)
}

fn handle_resume(
    agent: &mut Agent,
    events: &mpsc::UnboundedSender<AgentEvent>,
    path: PathBuf,
    hook: Option<&SessionSwitchHook>,
) {
    if !path.exists() {
        emit_notice(events, format!("session not found: {}", path.display()));
        return;
    }
    match Session::open(&path) {
        Ok((mut session, messages)) => {
            if let Some(notice) = session.take_recovery_notice() {
                emit_notice(events, notice);
            }
            let variant = session.recorded_variant().map(str::to_string);
            agent.replace_session(Some(session), messages.clone());
            // Sessions without a recorded variant keep the current selection
            // instead of silently falling back to the model default.
            if let Some(variant) = variant {
                if agent.reasoning_effort() != Some(variant.as_str()) {
                    agent.set_reasoning_effort(Some(variant));
                }
            }
            record_session_metadata(agent, events);
            notify_session_switch(agent, hook);
            emit_session_changed(agent, events, "resume");
        }
        Err(error) => emit_notice(events, format!("cannot resume session: {error}")),
    }
}

fn handle_rename(agent: &mut Agent, events: &mpsc::UnboundedSender<AgentEvent>, title: String) {
    let title = title.trim();
    if title.is_empty() {
        emit_notice(events, "usage: /rename <title>");
        return;
    }
    match agent.rename_session(title) {
        Ok(()) => {
            let _ = events.send(AgentEvent::SessionTitle {
                title: title.to_string(),
                auto: false,
            });
        }
        Err(error) => emit_notice(events, format!("cannot rename session: {error}")),
    }
}

fn handle_export(agent: &Agent, events: &mpsc::UnboundedSender<AgentEvent>, path: Option<PathBuf>) {
    let path = path.unwrap_or_else(|| {
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        PathBuf::from(format!("tcode-export-{stamp}.md"))
    });
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            if let Err(error) = std::fs::create_dir_all(parent) {
                emit_notice(events, format!("cannot create export directory: {error}"));
                return;
            }
        }
    }
    let body = export_markdown(agent);
    match std::fs::write(&path, body) {
        Ok(()) => emit_notice(
            events,
            format!(
                "exported {} messages to {}",
                agent.messages().len(),
                path.display()
            ),
        ),
        Err(error) => emit_notice(events, format!("cannot export transcript: {error}")),
    }
}

fn export_markdown(agent: &Agent) -> String {
    let mut out = String::from("# tcode transcript\n\n");
    if let Some(title) = agent.session_title() {
        out.push_str(&format!("**Session:** {title}\n\n"));
    }
    if let Some(path) = agent.session_path() {
        out.push_str(&format!("**Path:** {}\n\n", path.display()));
    }
    for message in agent.messages() {
        match message.role {
            tcode_core::Role::User => {
                out.push_str("## User\n\n");
                let text = message.text();
                if !text.trim().is_empty() {
                    out.push_str(text.trim());
                    out.push_str("\n\n");
                }
                let attachments: Vec<_> = message.attachments().collect();
                if !attachments.is_empty() {
                    for (index, attachment) in attachments.iter().enumerate() {
                        out.push_str(&format!("{}\n", attachment.card_line(index)));
                    }
                    out.push('\n');
                }
            }
            tcode_core::Role::Assistant => {
                let text = message.text();
                if !text.trim().is_empty() {
                    out.push_str("## Assistant\n\n");
                    out.push_str(text.trim());
                    out.push_str("\n\n");
                }
                for call in message.tool_calls() {
                    out.push_str(&format!("### Tool call: {}\n\n", call.name));
                    out.push_str("```json\n");
                    out.push_str(&call.arguments);
                    out.push_str("\n```\n\n");
                }
            }
            tcode_core::Role::Tool => {
                for result in message.tool_results() {
                    out.push_str(&format!("### Tool result: {}\n\n", result.call_id));
                    out.push_str("```text\n");
                    out.push_str(&result.content);
                    out.push_str("\n```\n\n");
                    if !result.attachments.is_empty() {
                        for (index, attachment) in result.attachments.iter().enumerate() {
                            out.push_str(&format!("{}\n", attachment.card_line(index)));
                        }
                        out.push('\n');
                    }
                }
            }
            tcode_core::Role::System => {}
        }
    }
    out
}
