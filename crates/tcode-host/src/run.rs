//! Goal, loop and prompt execution driving the agent.

use super::*;

pub(crate) fn goal_brief(goal: &Goal) -> String {
    let first_line = goal.objective.lines().next().unwrap_or("").trim();
    let mut brief: String = first_line.chars().take(80).collect();
    if first_line.chars().count() > 80 {
        brief.push_str("...");
    }
    brief
}

pub(crate) fn emit_goal_snapshot(agent: &Agent, events: &mpsc::UnboundedSender<AgentEvent>) {
    let _ = events.send(AgentEvent::GoalUpdated {
        goal: agent.goal_snapshot(),
    });
}

pub(crate) fn enqueue_goal_context(agent: &Agent, queue: &mut VecDeque<QueuedPrompt>, goal: &Goal) {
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

pub(crate) enum LoopStep {
    Run,
    Done(String),
}

pub(crate) async fn loop_next(spec: &mut LoopSpec) -> LoopStep {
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

pub(crate) async fn check_loop_condition(command: &str) -> Result<i32, String> {
    let (program, args) = tcode_core::shell::shell_invocation(command);
    let mut process = tokio::process::Command::new(program);
    process
        .args(args)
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

pub(crate) fn enqueue_goal_continuation(agent: &Agent, queue: &mut VecDeque<QueuedPrompt>) {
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

pub(crate) fn handle_goal_command(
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

pub(crate) fn drain_pending_commands(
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

/// Runs a subagent tool in background mode and returns the context message for
/// the main agent, or `None` when the subagent could not be started.
async fn start_subagent(
    tools: &ToolRegistry,
    context: &ToolContext,
    launch: SubagentLaunch,
    events: &mpsc::UnboundedSender<AgentEvent>,
) -> Option<Message> {
    let Some(tool) = tools.get(&launch.tool) else {
        emit_notice(events, format!("subagent {} is not available", launch.tool));
        return None;
    };
    let args = serde_json::json!({
        "prompt": launch.prompt,
        "description": launch.description,
        "background": true,
    });
    match tool.execute(context, args, CancellationToken::new()).await {
        Ok(output) => {
            emit_notice(events, output.summary);
            Some(Message::synthetic_user(
                MessageKind::SubagentLaunch,
                launch.context,
            ))
        }
        Err(error) => {
            emit_notice(events, format!("cannot start {}: {error}", launch.tool));
            None
        }
    }
}

struct LoopState {
    agent: Agent,
    steering: Arc<Mutex<VecDeque<UserPrompt>>>,
    queue: VecDeque<QueuedPrompt>,
    inbox: VecDeque<AgentCommand>,
    pending_context: VecDeque<Message>,
    session_hook: Option<SessionSwitchHook>,
    btw_host: BtwHost,
    fork_source: ForkSource,
    pending_new_session: Option<std::path::PathBuf>,
    shutdown_ack: Option<oneshot::Sender<()>>,
    goal_continue_pending: bool,
    loop_state: Option<LoopSpec>,
}

impl LoopState {
    async fn run_turn(
        &mut self,
        queued: QueuedPrompt,
        commands: &mut mpsc::UnboundedReceiver<AgentCommand>,
        event_tx: &mpsc::UnboundedSender<AgentEvent>,
        lazy_session: bool,
    ) -> bool {
        let mut queued = queued;
        if let Some(notice) = &queued.notice {
            emit_notice(event_tx, notice.clone());
        }
        if let Some(usage) = queued.usage.take() {
            self.agent.record_subagent_usage(usage);
        }
        let title_prompt = queued.prompt.title_text();
        let synthetic = queued.synthetic;
        let persist_goal_turn = matches!(
            queued.prompt.kind,
            Some(MessageKind::GoalContext | MessageKind::GoalContinuation)
        );
        if lazy_session && (!synthetic || persist_goal_turn) && self.agent.session_path().is_none()
        {
            ensure_lazy_session(
                &mut self.agent,
                event_tx,
                self.session_hook.as_ref(),
                &mut self.pending_new_session,
            );
        }
        self.fork_source = ForkSource::capture(&self.agent);
        let mut outcome = run_prompt(
            &mut self.agent,
            queued.prompt,
            &self.steering,
            commands,
            &mut self.queue,
            &mut self.inbox,
            event_tx,
            &self.fork_source,
            &mut self.btw_host,
            &mut self.pending_context,
        )
        .await;
        for message in self.pending_context.drain(..) {
            self.agent.inject_context_message(message);
        }
        if !outcome.shutdown {
            // Any steering left behind by an abort, a max-turn stop, or a
            // race at the final boundary runs next instead of stranding.
            requeue_steering(&self.steering, &mut self.queue);
        }
        if outcome.completed
            && !synthetic
            && self.agent.auto_title_enabled()
            && self.agent.session_title().is_none()
        {
            let _ = tokio::time::timeout(
                Duration::from_secs(10),
                self.agent
                    .generate_title(&title_prompt, &CancellationToken::new()),
            )
            .await;
        }
        if let Some(model) = outcome.model {
            self.agent.set_model(model);
        }
        if let Some(effort) = outcome.reasoning_effort {
            self.agent.set_reasoning_effort(effort);
        }
        if let Some(id) = outcome.save_btw {
            if drain_queued_btw_close(commands, &mut self.inbox, id) {
                handle_btw_close(id, &mut self.btw_host);
            } else {
                handle_btw_save(&self.agent, id, event_tx, &mut self.btw_host).await;
            }
        }
        if let Some(id) = outcome.promote_btw {
            if drain_queued_btw_close(commands, &mut self.inbox, id) {
                handle_btw_close(id, &mut self.btw_host);
            } else {
                handle_btw_promote(
                    &mut self.agent,
                    id,
                    event_tx,
                    &mut self.btw_host,
                    self.session_hook.as_ref(),
                )
                .await;
            }
        }
        for command in std::mem::take(&mut outcome.goal_commands) {
            handle_goal_command(&mut self.agent, event_tx, &mut self.queue, command);
        }
        self.goal_continue_pending =
            outcome.completed && self.agent.goal_should_continue() && self.loop_state.is_none();
        if self.loop_state.is_some() {
            if outcome.completed {
                if let Some(spec) = self.loop_state.as_mut() {
                    match loop_next(spec).await {
                        LoopStep::Run => {
                            let prompt = spec.prompt.clone();
                            let label = spec.label();
                            self.queue.push_back(QueuedPrompt {
                                prompt: UserPrompt::text(prompt),
                                synthetic: false,
                                notice: None,
                                usage: None,
                            });
                            let _ = event_tx.send(AgentEvent::LoopUpdated { label: Some(label) });
                        }
                        LoopStep::Done(reason) => {
                            self.loop_state = None;
                            emit_notice(event_tx, format!("loop stopped: {reason}"));
                            let _ = event_tx.send(AgentEvent::LoopUpdated { label: None });
                        }
                    }
                }
            } else {
                self.loop_state = None;
                emit_notice(event_tx, "loop stopped: run did not complete");
                let _ = event_tx.send(AgentEvent::LoopUpdated { label: None });
            }
        }
        self.fork_source = ForkSource::capture(&self.agent);
        if outcome.shutdown {
            self.shutdown_ack = outcome.shutdown_ack;
            return true;
        }
        false
    }

    async fn handle_command(
        &mut self,
        command: Option<AgentCommand>,
        commands: &mut mpsc::UnboundedReceiver<AgentCommand>,
        event_tx: &mpsc::UnboundedSender<AgentEvent>,
        lazy_session: bool,
    ) -> bool {
        let is_new_session = matches!(command, Some(AgentCommand::NewSession));
        if command.is_some() {
            self.fork_source = ForkSource::capture(&self.agent);
        }
        match command {
            Some(AgentCommand::Prompt(prompt)) | Some(AgentCommand::Steer(prompt)) => {
                self.queue.push_back(QueuedPrompt {
                    prompt,
                    synthetic: false,
                    notice: None,
                    usage: None,
                });
            }
            Some(AgentCommand::Synthetic {
                prompt,
                notice,
                usage,
            }) => self.queue.push_back(QueuedPrompt {
                prompt,
                synthetic: true,
                notice: Some(notice),
                usage,
            }),
            Some(AgentCommand::InjectContext { kind, text }) => {
                self.agent.inject_context(kind, text);
            }
            Some(AgentCommand::StartSubagent(launch)) => {
                // Attaching a session later would switch sessions and cancel
                // the child, so the session must exist before it starts.
                if lazy_session && self.agent.session_path().is_none() {
                    ensure_lazy_session(
                        &mut self.agent,
                        event_tx,
                        self.session_hook.as_ref(),
                        &mut self.pending_new_session,
                    );
                    self.fork_source = ForkSource::capture(&self.agent);
                }
                let source = &self.fork_source;
                if let Some(message) =
                    start_subagent(&source.tools, &source.tool_context, launch, event_tx).await
                {
                    self.agent.inject_context_message(message);
                }
            }
            Some(AgentCommand::Goal(command)) => {
                handle_goal_command(&mut self.agent, event_tx, &mut self.queue, command);
                if !self.agent.goal_should_continue() {
                    self.goal_continue_pending = false;
                }
            }
            Some(AgentCommand::RequestIdle) => {
                let _ = event_tx.send(AgentEvent::Idle);
            }
            Some(AgentCommand::Abort) => {}
            Some(AgentCommand::Dequeue { submission_id }) => {
                if let Some((prompt, kind)) =
                    dequeue_submission(submission_id, &mut self.queue, &self.steering)
                {
                    emit_prompt_dequeued(event_tx, submission_id, kind, &prompt);
                }
            }
            Some(AgentCommand::ClearQueue) => {
                let cleared = clear_queued_submissions(&mut self.queue, &self.steering);
                let _ = event_tx.send(AgentEvent::QueueCleared {
                    submission_ids: cleared,
                });
            }
            Some(AgentCommand::SetModel(model)) => self.agent.set_model(model),
            Some(AgentCommand::SeedTodos(steps)) => self.agent.seed_todos(steps),
            Some(AgentCommand::SetLoop(spec)) => {
                self.loop_state = spec;
                let _ = event_tx.send(AgentEvent::LoopUpdated {
                    label: self.loop_state.as_ref().map(LoopSpec::label),
                });
            }
            Some(AgentCommand::SetReasoningEffort(effort)) => {
                self.agent.set_reasoning_effort(effort)
            }
            Some(AgentCommand::SetInterruptOnSteer(enabled)) => {
                self.agent.set_interrupt_on_steer(enabled)
            }
            Some(AgentCommand::NewSession) if lazy_session => {
                clear_steering(&self.steering);
                self.pending_new_session =
                    handle_lazy_new_session(&mut self.agent, event_tx, self.session_hook.as_ref());
            }
            Some(AgentCommand::NewSession) => {
                clear_steering(&self.steering);
                handle_new_session(&mut self.agent, event_tx, self.session_hook.as_ref())
            }
            Some(AgentCommand::Undo) => {
                clear_steering(&self.steering);
                handle_undo(&mut self.agent, event_tx, self.session_hook.as_ref())
            }
            Some(AgentCommand::Resume(path)) => {
                clear_steering(&self.steering);
                handle_resume(&mut self.agent, event_tx, path, self.session_hook.as_ref())
            }
            Some(AgentCommand::Compact(focus)) => {
                if !self.agent.can_compact() {
                    emit_notice(event_tx, "nothing to compact");
                } else {
                    // A manual compaction used to run with an uncancellable
                    // token and blocked the host loop until it finished.
                    // Selecting on commands lets Abort stop it (codex passes
                    // its turn cancellation into the compact task).
                    let cancel = CancellationToken::new();
                    let compact = self.agent.compact_with_focus(focus.as_deref(), &cancel);
                    tokio::pin!(compact);
                    let mut shutdown = false;
                    let result = loop {
                        tokio::select! {
                            result = &mut compact => break result,
                            command = commands.recv() => match command {
                                Some(AgentCommand::Abort) => {
                                    cancel.cancel();
                                    break compact.await;
                                }
                                Some(AgentCommand::Shutdown { ack }) => {
                                    cancel.cancel();
                                    self.shutdown_ack = ack;
                                    shutdown = true;
                                    break compact.await;
                                }
                                Some(other) => self.inbox.push_back(other),
                                None => {
                                    cancel.cancel();
                                    break compact.await;
                                }
                            },
                        }
                    };
                    if !result {
                        emit_notice(event_tx, "compaction aborted");
                    }
                    if shutdown {
                        return true;
                    }
                }
            }
            Some(AgentCommand::Rename(title)) => {
                if lazy_session && self.agent.session_path().is_none() {
                    ensure_lazy_session(
                        &mut self.agent,
                        event_tx,
                        self.session_hook.as_ref(),
                        &mut self.pending_new_session,
                    );
                    self.fork_source = ForkSource::capture(&self.agent);
                }
                handle_rename(&mut self.agent, event_tx, title)
            }
            Some(AgentCommand::Export(path)) => handle_export(&self.agent, event_tx, path),
            Some(AgentCommand::Retry) => {
                clear_steering(&self.steering);
                if let Some(prompt) =
                    handle_retry(&mut self.agent, event_tx, self.session_hook.as_ref())
                {
                    self.queue.push_back(QueuedPrompt {
                        prompt,
                        synthetic: false,
                        notice: None,
                        usage: None,
                    });
                }
            }
            Some(AgentCommand::Fork) => {
                clear_steering(&self.steering);
                handle_fork(&mut self.agent, event_tx, self.session_hook.as_ref())
            }
            Some(AgentCommand::Leaf(id)) => {
                clear_steering(&self.steering);
                handle_leaf(&mut self.agent, event_tx, id, self.session_hook.as_ref())
            }
            Some(AgentCommand::ContextReport) => emit_notice(event_tx, self.agent.context_report()),
            Some(AgentCommand::HistoryPage {
                request_id,
                end_index,
                limit,
            }) => handle_history_page(&self.agent, request_id, end_index, limit, event_tx),
            Some(AgentCommand::BtwSnapshot { id }) => {
                handle_btw_snapshot(&self.fork_source, id, event_tx, &mut self.btw_host)
            }
            Some(AgentCommand::BtwHistoryPage {
                id,
                request_id,
                end_index,
                limit,
            }) => {
                handle_btw_history_page(&self.btw_host, id, request_id, end_index, limit, event_tx)
            }
            Some(AgentCommand::BtwStart { id, prompt }) => {
                handle_btw_start(&self.fork_source, id, prompt, event_tx, &mut self.btw_host)
            }
            Some(AgentCommand::BtwAsk { id, prompt }) => {
                handle_btw_ask(id, prompt, event_tx, &mut self.btw_host)
            }
            Some(AgentCommand::BtwCancel { id }) => handle_btw_cancel(id, &mut self.btw_host),
            Some(AgentCommand::BtwClose { id }) => handle_btw_close(id, &mut self.btw_host),
            Some(AgentCommand::BtwPromote { id }) => {
                if drain_queued_btw_close(commands, &mut self.inbox, id) {
                    handle_btw_close(id, &mut self.btw_host);
                } else {
                    handle_btw_promote(
                        &mut self.agent,
                        id,
                        event_tx,
                        &mut self.btw_host,
                        self.session_hook.as_ref(),
                    )
                    .await;
                }
            }
            Some(AgentCommand::BtwSave { id }) => {
                if drain_queued_btw_close(commands, &mut self.inbox, id) {
                    handle_btw_close(id, &mut self.btw_host);
                } else {
                    handle_btw_save(&self.agent, id, event_tx, &mut self.btw_host).await;
                }
            }
            Some(AgentCommand::SetSessionSwitchHook(hook)) => self.session_hook = Some(hook),
            Some(AgentCommand::Shutdown { ack }) => {
                self.shutdown_ack = ack;
                return true;
            }
            None => return true,
        }
        if !is_new_session && self.agent.session_path().is_some() {
            self.pending_new_session = None;
        }
        false
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn run_loop(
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
    let fork_source = ForkSource::capture(&agent);
    let mut state = LoopState {
        agent,
        steering,
        queue: VecDeque::new(),
        inbox: VecDeque::new(),
        pending_context: VecDeque::new(),
        session_hook: None,
        btw_host: BtwHost::default(),
        fork_source,
        pending_new_session: None,
        shutdown_ack: None,
        goal_continue_pending: false,
        loop_state: None,
    };

    loop {
        if state.queue.is_empty() && state.inbox.is_empty() && state.goal_continue_pending {
            drain_pending_commands(&mut commands, &mut state.queue, &mut state.inbox);
            if state.queue.is_empty() && state.inbox.is_empty() {
                state.goal_continue_pending = false;
                if state.agent.goal_should_continue() {
                    enqueue_goal_continuation(&state.agent, &mut state.queue);
                    if !state.queue.is_empty() {
                        continue;
                    }
                }
            } else {
                continue;
            }
        }
        if let Some(first) = state.queue.pop_front() {
            let queued = if first.synthetic {
                take_synthetic_batch(first, &mut state.queue, &mut commands, &mut state.inbox)
            } else {
                first
            };
            if state
                .run_turn(queued, &mut commands, &event_tx, lazy_session)
                .await
            {
                break;
            }
            continue;
        }

        let command = match state.inbox.pop_front() {
            Some(command) => Some(command),
            None => loop {
                if state.agent.wants_idle_compaction() {
                    state
                        .agent
                        .idle_compaction_tick(&CancellationToken::new())
                        .await;
                    if state.agent.has_pending_compaction() {
                        tokio::select! {
                            command = commands.recv() => break command,
                            _ = tokio::time::sleep(Duration::from_millis(100)) => continue,
                        }
                    }
                }
                break commands.recv().await;
            },
        };
        if state
            .handle_command(command, &mut commands, &event_tx, lazy_session)
            .await
        {
            break;
        }
    }
    state.btw_host.stop_all().await;
    if let Some(ack) = state.shutdown_ack {
        let _ = ack.send(());
    }
}

/// Runs one prompt while still accepting abort/shutdown/steer commands.
/// Returns `true` when the host should shut down.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn run_prompt(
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
    let pending_changes = agent.pending_model_change_handle();
    let run = agent.run_user(prompt, cancel.clone());
    tokio::pin!(run);
    let mut pending_promote = None;
    let mut pending_save = None;
    let mut pending_goals: Vec<GoalCommand> = Vec::new();

    loop {
        tokio::select! {
            result = &mut run => {
                // The agent already emitted the terminal event. Any change that
                // arrived too late to be applied at a turn boundary is applied
                // after the run finishes.
                let (model, reasoning_effort) = pending_changes
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .take();
                return PromptOutcome {
                    shutdown: false,
                    shutdown_ack: None,
                    model,
                    reasoning_effort,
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
                Some(AgentCommand::StartSubagent(launch)) => {
                    if let Some(message) = start_subagent(
                        &fork_source.tools,
                        &fork_source.tool_context,
                        launch,
                        events,
                    )
                    .await
                    {
                        pending_context.push_back(message);
                    }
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
                Some(AgentCommand::SetModel(model)) => {
                    pending_changes
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner())
                        .set_model(model);
                }
                Some(AgentCommand::SetReasoningEffort(effort)) => {
                    pending_changes
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner())
                        .set_effort(effort);
                }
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

pub(crate) fn requeue_steering(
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

pub(crate) fn clear_steering(steering: &Arc<Mutex<VecDeque<UserPrompt>>>) {
    if let Ok(mut pending) = steering.lock() {
        pending.clear();
    }
}

pub(crate) fn dequeue_submission(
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

pub(crate) fn clear_queued_submissions(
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

pub(crate) fn emit_prompt_dequeued(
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
