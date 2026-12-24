//! Command type, handle and command-drain plumbing for the host loop.

use super::*;

/// A background subagent started by the user instead of by the model.
#[derive(Debug, Clone)]
pub struct SubagentLaunch {
    /// Registered subagent tool, for example `agent_reviewer`.
    pub tool: String,
    pub prompt: String,
    /// Short label for the task card.
    pub description: String,
    /// Told to the main agent once the subagent started, so it knows why the
    /// report arrives and what to do with it.
    pub context: String,
}

pub(crate) enum AgentCommand {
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
    /// Starts a background subagent on the user's behalf (`/review`).
    StartSubagent(SubagentLaunch),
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

pub(crate) struct PromptOutcome {
    pub(crate) shutdown: bool,
    pub(crate) shutdown_ack: Option<oneshot::Sender<()>>,
    pub(crate) model: Option<String>,
    pub(crate) reasoning_effort: Option<Option<String>>,
    pub(crate) completed: bool,
    pub(crate) promote_btw: Option<u64>,
    pub(crate) save_btw: Option<u64>,
    pub(crate) goal_commands: Vec<GoalCommand>,
}

pub(crate) struct QueuedPrompt {
    pub(crate) prompt: UserPrompt,
    pub(crate) synthetic: bool,
    pub(crate) notice: Option<String>,
    pub(crate) usage: Option<Usage>,
}

/// Coalesces pending synthetic deliveries (background reports) into one
/// automated prompt at the turn boundary, mirroring OpenCode's inbox batching
/// of queued `steer` items. No timer is added: only items already pending at
/// the boundary are grouped.
pub(crate) fn take_synthetic_batch(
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
    pub(crate) tx: mpsc::UnboundedSender<AgentCommand>,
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

    /// Starts a background subagent directly, also while a turn is running.
    /// The user asked for it, so no approval is requested; the subagent keeps
    /// its own tool restrictions. Its report arrives like any other background
    /// result.
    pub fn start_subagent(&self, launch: SubagentLaunch) {
        let _ = self.tx.send(AgentCommand::StartSubagent(launch));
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
    pub(crate) fn spawn(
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
