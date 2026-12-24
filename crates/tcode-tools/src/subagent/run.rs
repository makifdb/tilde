//! Runs one child agent and delivers its report.

use super::*;

fn fallback_partial_summary(messages: &[Message]) -> Option<String> {
    let mut parts = Vec::new();
    for message in messages.iter().rev() {
        for result in message.tool_results() {
            let text = result.content.trim();
            if !text.is_empty() {
                parts.push(truncate_bytes(text, 600));
                if parts.len() == 2 {
                    break;
                }
            }
        }
        if parts.len() == 2 {
            break;
        }
    }
    (!parts.is_empty()).then(|| {
        format!(
            "partial result (max turns reached; no final summary):\n{}",
            parts.join("\n---\n")
        )
    })
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn run_child(
    role: SubagentRole,
    provider: Arc<dyn Provider>,
    config: AgentConfig,
    search: bool,
    label: String,
    prompt: String,
    workspace: ChildWorkspace,
    manager: Arc<SubagentManager>,
    id: u64,
    background: bool,
    permits: Arc<Semaphore>,
    cancel: CancellationToken,
    steering: Arc<StdMutex<VecDeque<UserPrompt>>>,
    notify_activity: Arc<WorkspaceActivity>,
    notify_agent: String,
    history: Vec<Message>,
    run_token: u64,
    profile: Option<AgentProfile>,
    shell: Option<ShellConfig>,
) -> Result<SubagentResult, RunFailure> {
    let prefix = role.label_prefix();
    let permit = tokio::select! {
        _ = cancel.cancelled() => {
            notify_background(
                &manager,
                run_token,
                &notify_activity,
                &notify_agent,
                background,
                delivery_cancelled(role, id, &label, "", Usage::default()),
                format!("background {prefix} #{id} ({label}) was cancelled"),
            );
            manager.mark_cancelled_for(id, run_token);
            return Err(RunFailure::new(ToolError::Cancelled, Usage::default()));
        }
        permit = permits.acquire() => match permit {
            Ok(permit) => permit,
            Err(_) => {
                let message = "subagent concurrency pool is closed".to_string();
                notify_background(
                    &manager,
                    run_token,
                    &notify_activity,
                    &notify_agent,
                    background,
                    delivery_failed(
                        role,
                        id,
                        &label,
                        SubagentStatus::Failed,
                        &message,
                        Usage::default(),
                    ),
                    format!(
                        "background {prefix} #{id} ({label}) failed: {message}; use task_result id={id} for details"
                    ),
                );
                manager.fail_for(id, run_token, message.clone());
                return Err(RunFailure::new(
                    ToolError::Message(message),
                    Usage::default(),
                ));
            }
        },
    };
    let _permit = permit;
    manager.set_running_for(id, run_token);
    let (child_context, mut worktree) = match workspace {
        ChildWorkspace::Shared(ctx) => (ctx, None),
        ChildWorkspace::Worktree(spec) => match WorktreeSession::create(spec, &label, id) {
            Ok((ctx, session)) => (ctx, Some(session)),
            Err(error) => {
                let message = error.to_string();
                notify_background(
                    &manager,
                    run_token,
                    &notify_activity,
                    &notify_agent,
                    background,
                    delivery_failed(
                        role,
                        id,
                        &label,
                        SubagentStatus::Failed,
                        &message,
                        Usage::default(),
                    ),
                    format!(
                        "background {prefix} #{id} ({label}) failed: {message}; use task_result id={id} for details"
                    ),
                );
                manager.fail_for(id, run_token, message);
                return Err(RunFailure::new(error, Usage::default()));
            }
        },
        ChildWorkspace::WorktreeResume { context, info } => {
            let path = context.cwd().to_path_buf();
            (context, Some(WorktreeSession::resume(path, info)))
        }
    };
    let resume_model = config.model.clone();
    let resume_variant = config.reasoning_effort.clone();
    let resume_context_window = config.context_window_tokens;
    let resume_worktree = worktree.as_ref().map(|session| ResumeWorktree {
        repo_root: session.repo_root.clone(),
        base_sha: session.base_sha.clone(),
        main_dirty: session.main_dirty,
    });
    let child_activity = child_context.activity_handle();
    let cleanup = ChildActivityGuard {
        activity: Arc::clone(&child_activity),
        agent: label.clone(),
    };
    if let Some(info) = resume_worktree.clone() {
        manager.set_worktree_meta_for(id, run_token, child_context.cwd().to_path_buf(), info);
    }
    let resume_template = child_context.child_context(label.clone());
    let tools = if let Some(profile) = profile.as_ref() {
        Arc::new(profile_registry(profile, search, shell.as_ref()))
    } else {
        role.registry_with_shell(search, shell.as_ref())
    };
    let approver = if profile.as_ref().is_some_and(AgentProfile::read_only) {
        Arc::new(ApprovalPolicy::ReadOnly) as Arc<dyn Approver>
    } else {
        role.approver()
    };
    let (tx, mut rx) = mpsc::unbounded_channel();
    let mut agent = Agent::new(provider, config, tools, approver, child_context, tx)
        .with_own_undo_turn(false)
        .with_steering(steering);
    if !history.is_empty() {
        agent = agent.with_messages(history);
    }
    let collector_manager = Arc::clone(&manager);
    let collector = tokio::spawn(async move {
        let mut current = String::new();
        let mut last = String::new();
        let mut usage = Usage::default();
        let mut turns = 0u32;
        let mut error = None;
        while let Some(event) = rx.recv().await {
            match event {
                AgentEvent::MessageDelta { delta } => current.push_str(&delta),
                AgentEvent::MessageCompleted { .. } => {
                    if !current.trim().is_empty() {
                        let text = std::mem::take(&mut current);
                        collector_manager.record_assistant_for(id, run_token, turns, text.clone());
                        last = text;
                    } else {
                        current.clear();
                    }
                }
                AgentEvent::Usage(next) => {
                    usage.merge(next);
                    collector_manager.add_usage_for(id, run_token, next);
                }
                AgentEvent::TurnStarted { turn } => {
                    turns = turn;
                    collector_manager.set_turn_for(id, run_token, turn);
                }
                AgentEvent::ToolStarted {
                    call_id,
                    name,
                    preview,
                } => {
                    collector_manager.record_tool_start_for(
                        id,
                        run_token,
                        turns,
                        call_id.to_string(),
                        name.to_string(),
                        preview.clone(),
                    );
                    collector_manager.set_tool_for(
                        id,
                        run_token,
                        Some(format!("{name}: {}", truncate_bytes(&preview, 60))),
                    );
                }
                AgentEvent::ToolOutput { call_id, content } => {
                    collector_manager.record_tool_output_for(id, run_token, &call_id, content);
                }
                AgentEvent::ToolFinished {
                    call_id,
                    ok,
                    summary,
                    duration_ms,
                    ..
                } => {
                    collector_manager.record_tool_finish_for(
                        id,
                        run_token,
                        turns,
                        &call_id,
                        ok,
                        summary,
                        duration_ms,
                    );
                }
                AgentEvent::Error { message, .. } => {
                    collector_manager.record_error_for(id, run_token, turns, message.clone());
                    error = Some(message);
                }
                AgentEvent::RunFinished { .. } => break,
                _ => {}
            }
        }
        ChildRun {
            text: if current.trim().is_empty() {
                last
            } else {
                current
            },
            usage,
            turns,
            error,
        }
    });

    let status = agent.run(prompt, cancel).await;
    let child_messages = agent.messages().to_vec();
    drop(agent);
    let child = match collector.await {
        Ok(child) => child,
        Err(error) => {
            let worktree_note = worktree
                .as_mut()
                .map(|session| session.finish())
                .and_then(|outcome| outcome.path)
                .map(|path| format!("; partial changes kept at {path}"))
                .unwrap_or_default();
            let message = format!("subagent join failed: {error}{worktree_note}");
            notify_background(
                &manager,
                run_token,
                &notify_activity,
                &notify_agent,
                background,
                delivery_failed(
                    role,
                    id,
                    &label,
                    SubagentStatus::Failed,
                    &message,
                    Usage::default(),
                ),
                format!(
                    "background {prefix} #{id} ({label}) failed: {message}; use task_result id={id} for details"
                ),
            );
            manager.fail_for(id, run_token, message.clone());
            drop(cleanup);
            return Err(RunFailure::new(
                ToolError::Message(message),
                Usage::default(),
            ));
        }
    };
    let activity_changed = child_activity.changed_files_by(&label);
    let worktree_outcome = worktree.as_mut().map(|session| session.finish());
    let changed_files = worktree_outcome
        .as_ref()
        .and_then(|outcome| outcome.changed_files.clone())
        .unwrap_or(activity_changed);
    let worktree_note = worktree_outcome
        .as_ref()
        .and_then(|outcome| outcome.path.as_ref())
        .map(|path| format!("; changes kept at {path}"))
        .unwrap_or_default();
    let resume_allowed = resume_worktree.is_none()
        || worktree_outcome
            .as_ref()
            .is_some_and(|outcome| outcome.path.is_some());
    let mut resume_state = resume_allowed.then(|| ResumeState {
        role,
        label: label.clone(),
        model: resume_model,
        variant: resume_variant,
        search,
        context: resume_template,
        messages: child_messages.clone(),
        notify_agent: notify_agent.clone(),
        context_window_tokens: resume_context_window,
        worktree: resume_worktree,
        profile: profile.clone(),
    });
    let partial = match status {
        Ok(RunEnd::Completed) => false,
        Ok(RunEnd::MaxTurns) => true,
        Ok(RunEnd::Aborted) => {
            notify_background(
                &manager,
                run_token,
                &notify_activity,
                &notify_agent,
                background,
                delivery_cancelled(
                    role,
                    id,
                    &label,
                    worktree_note.trim_start_matches("; "),
                    child.usage,
                ),
                format!("background {prefix} #{id} ({label}) was cancelled{worktree_note}"),
            );
            manager.mark_cancelled_for(id, run_token);
            drop(cleanup);
            return Err(RunFailure::new(ToolError::Cancelled, child.usage));
        }
        Ok(RunEnd::Budget) => {
            if let Some(state) = resume_state.take() {
                manager.save_resume_for(id, run_token, state);
            }
            let message = format!("subagent budget exceeded{worktree_note}");
            notify_background(
                &manager,
                run_token,
                &notify_activity,
                &notify_agent,
                background,
                delivery_failed(
                    role,
                    id,
                    &label,
                    SubagentStatus::Failed,
                    &message,
                    child.usage,
                ),
                format!(
                    "background {prefix} #{id} ({label}) failed: {message}; use task_result id={id} for details"
                ),
            );
            manager.fail_for(id, run_token, message.clone());
            drop(cleanup);
            return Err(RunFailure::new(ToolError::Message(message), child.usage));
        }
        Ok(RunEnd::Error) => {
            if let Some(state) = resume_state.take() {
                manager.save_resume_for(id, run_token, state);
            }
            let message = format!(
                "{}{worktree_note}",
                child.error.unwrap_or_else(|| "subagent failed".to_string())
            );
            notify_background(
                &manager,
                run_token,
                &notify_activity,
                &notify_agent,
                background,
                delivery_failed(
                    role,
                    id,
                    &label,
                    SubagentStatus::Failed,
                    &message,
                    child.usage,
                ),
                format!(
                    "background {prefix} #{id} ({label}) failed: {message}; use task_result id={id} for details"
                ),
            );
            manager.fail_for(id, run_token, message.clone());
            drop(cleanup);
            return Err(RunFailure::new(ToolError::Message(message), child.usage));
        }
        Err(error) => {
            if let Some(state) = resume_state.take() {
                manager.save_resume_for(id, run_token, state);
            }
            let message = format!("subagent failed: {error}{worktree_note}");
            notify_background(
                &manager,
                run_token,
                &notify_activity,
                &notify_agent,
                background,
                delivery_failed(
                    role,
                    id,
                    &label,
                    SubagentStatus::Failed,
                    &message,
                    child.usage,
                ),
                format!(
                    "background {prefix} #{id} ({label}) failed: {message}; use task_result id={id} for details"
                ),
            );
            manager.fail_for(id, run_token, message.clone());
            drop(cleanup);
            return Err(RunFailure::new(ToolError::Message(message), child.usage));
        }
    };

    let mut text = child.text.trim().to_string();
    if text.is_empty() && partial {
        text = fallback_partial_summary(&child_messages).unwrap_or_else(|| {
            "partial result: max turns reached before a final summary was produced".to_string()
        });
    }
    let content = if text.is_empty() {
        "subagent returned no findings".to_string()
    } else {
        text
    };
    drop(cleanup);
    let tokens = child.usage.input.saturating_add(child.usage.output);
    let summary = if partial {
        format!(
            "{prefix}: {} turns (partial) · {tokens} tokens",
            child.turns
        )
    } else {
        format!("{prefix}: {} turns · {tokens} tokens", child.turns)
    };
    let mut trailers = Vec::new();
    if role == SubagentRole::Worker {
        if changed_files.is_empty() {
            trailers.push("files changed: none".to_string());
        } else {
            trailers.push(format!("files changed: {}", changed_files.join(", ")));
        }
    }
    let worktree_path = worktree_outcome
        .as_ref()
        .and_then(|outcome| outcome.path.clone());
    if let Some(outcome) = worktree_outcome {
        if let Some(extra) = outcome.trailer {
            trailers.push(extra);
        }
    }
    if partial {
        trailers.push(format!(
            "partial: max turns reached; resume with {prefix} resume={id}"
        ));
    }
    let trailer = trailers.join("\n");
    let result = SubagentResult {
        content,
        summary,
        trailer,
        usage: child.usage,
        changed_files,
        worktree: worktree_path,
        partial,
    };
    if let Some(state) = resume_state.take() {
        manager.save_resume_for(id, run_token, state);
    }
    if partial {
        notify_background(
            &manager,
            run_token,
            &notify_activity,
            &notify_agent,
            background,
            delivery_from_result(role, id, &label, SubagentStatus::Partial, &result),
            format!(
                "background {prefix} #{id} ({label}) finished partially (max turns reached); use task_result id={id} or resume it with {prefix} resume={id}"
            ),
        );
        manager.complete_partial_for(id, run_token, result.clone());
    } else {
        notify_background(
            &manager,
            run_token,
            &notify_activity,
            &notify_agent,
            background,
            delivery_from_result(role, id, &label, SubagentStatus::Completed, &result),
            format!(
                "background {prefix} #{id} ({label}) completed; use task_result id={id} to collect its findings"
            ),
        );
        manager.complete_for(id, run_token, result.clone());
    }
    Ok(result)
}

fn delivery_failed(
    role: SubagentRole,
    id: u64,
    label: &str,
    status: SubagentStatus,
    message: &str,
    usage: Usage,
) -> BackgroundDelivery {
    BackgroundDelivery {
        id,
        role,
        label: label.to_string(),
        status,
        content: String::new(),
        summary: String::new(),
        trailer: String::new(),
        error: Some(message.to_string()),
        usage,
    }
}

fn delivery_cancelled(
    role: SubagentRole,
    id: u64,
    label: &str,
    note: &str,
    usage: Usage,
) -> BackgroundDelivery {
    BackgroundDelivery {
        id,
        role,
        label: label.to_string(),
        status: SubagentStatus::Cancelled,
        content: String::new(),
        summary: String::new(),
        trailer: String::new(),
        error: (!note.is_empty()).then(|| note.to_string()),
        usage,
    }
}

fn delivery_from_result(
    role: SubagentRole,
    id: u64,
    label: &str,
    status: SubagentStatus,
    result: &SubagentResult,
) -> BackgroundDelivery {
    BackgroundDelivery {
        id,
        role,
        label: label.to_string(),
        status,
        content: result.content.clone(),
        summary: result.summary.clone(),
        trailer: result.trailer.clone(),
        error: None,
        usage: result.usage,
    }
}

fn notify_background(
    manager: &SubagentManager,
    run_token: u64,
    activity: &WorkspaceActivity,
    agent: &str,
    background: bool,
    delivery: BackgroundDelivery,
    fallback: String,
) {
    if !background {
        return;
    }
    if manager.deliver_background_for(run_token, delivery) {
        return;
    }
    activity.push_notice(agent, fallback);
}

struct ChildActivityGuard {
    pub(super) activity: Arc<WorkspaceActivity>,
    pub(super) agent: String,
}

impl Drop for ChildActivityGuard {
    fn drop(&mut self) {
        self.activity.clear_agent(&self.agent);
    }
}

struct ChildRun {
    pub(super) text: String,
    pub(super) usage: Usage,
    pub(super) turns: u32,
    pub(super) error: Option<String>,
}
