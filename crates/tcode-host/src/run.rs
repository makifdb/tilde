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
