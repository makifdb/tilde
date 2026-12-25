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

/// Everything one child run needs, fixed before it is spawned.
pub(super) struct ChildPlan {
    pub(super) role: SubagentRole,
    pub(super) provider: Arc<dyn Provider>,
    pub(super) config: AgentConfig,
    pub(super) search: bool,
    pub(super) label: String,
    pub(super) prompt: String,
    pub(super) workspace: ChildWorkspace,
    pub(super) manager: Arc<SubagentManager>,
    pub(super) id: u64,
    pub(super) background: bool,
    pub(super) permits: Arc<Semaphore>,
    pub(super) cancel: CancellationToken,
    pub(super) steering: Arc<StdMutex<VecDeque<UserPrompt>>>,
    pub(super) notify_activity: Arc<WorkspaceActivity>,
    pub(super) notify_agent: String,
    pub(super) history: Vec<Message>,
    pub(super) run_token: u64,
    pub(super) profile: Option<AgentProfile>,
    pub(super) shell: Option<ShellConfig>,
}

pub(super) async fn run_child(plan: ChildPlan) -> Result<SubagentResult, RunFailure> {
    let ChildPlan {
        role,
        provider,
        config,
        search,
        label,
        prompt,
        workspace,
        manager,
        id,
        background,
        permits,
        cancel,
        steering,
        notify_activity,
        notify_agent,
        history,
        run_token,
        profile,
        shell,
    } = plan;
    let reporter = ChildReporter {
        manager: Arc::clone(&manager),
        activity: notify_activity,
        notify_agent: notify_agent.clone(),
        role,
        label: label.clone(),
        id,
        run_token,
        background,
    };
    let _permit = tokio::select! {
        _ = cancel.cancelled() => return Err(reporter.cancelled("", Usage::default())),
        permit = permits.acquire() => match permit {
            Ok(permit) => permit,
            Err(_) => {
                let message = "subagent concurrency pool is closed".to_string();
                return Err(reporter.failed(message, Usage::default()));
            }
        },
    };
    manager.set_running_for(id, run_token);
    let (child_context, mut worktree) = match open_workspace(workspace, &label, id) {
        Ok(opened) => opened,
        Err(error) => {
            reporter.report_failure(error.to_string(), Usage::default());
            return Err(RunFailure::new(error, Usage::default()));
        }
    };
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
    let mut resume_state = ResumeState {
        role,
        label: label.clone(),
        model: config.model.clone(),
        variant: config.reasoning_effort.clone(),
        search,
        context: child_context.child_context(label.clone()),
        messages: Vec::new(),
        notify_agent,
        context_window_tokens: config.context_window_tokens,
        worktree: resume_worktree,
        profile: profile.clone(),
    };
    let (tools, approver) = child_tools(role, profile.as_ref(), search, shell.as_ref());
    let (tx, rx) = mpsc::unbounded_channel();
    let mut agent = Agent::new(provider, config, tools, approver, child_context, tx)
        .with_own_undo_turn(false)
        .with_steering(steering);
    if !history.is_empty() {
        agent = agent.with_messages(history);
    }
    let collector = tokio::spawn(collect_events(rx, Arc::clone(&manager), id, run_token));

    let status = agent.run(prompt, cancel).await;
    resume_state.messages = agent.messages().to_vec();
    drop(agent);
    let child = match collector.await {
        Ok(child) => child,
        Err(error) => {
            let worktree_note = worktree
                .as_mut()
                .and_then(|session| session.finish().path)
                .map(|path| format!("; partial changes kept at {path}"))
                .unwrap_or_default();
            let message = format!("subagent join failed: {error}{worktree_note}");
            return Err(reporter.failed(message, Usage::default()));
        }
    };
    let activity_changed = child_activity.changed_files_by(&label);
    let worktree_outcome = worktree.as_mut().map(|session| session.finish());
    let worktree_note = worktree_outcome
        .as_ref()
        .and_then(|outcome| outcome.path.as_ref())
        .map(|path| format!("; changes kept at {path}"))
        .unwrap_or_default();
    // A worktree that was cleaned up leaves nothing to resume in.
    let resumable = worktree_outcome
        .as_ref()
        .is_none_or(|outcome| outcome.path.is_some());

    let end = match status {
        Ok(RunEnd::Aborted) => {
            return Err(reporter.cancelled(&worktree_note, child.usage));
        }
        Ok(RunEnd::Completed) => Ok(false),
        Ok(RunEnd::MaxTurns) => Ok(true),
        Ok(RunEnd::Budget) => Err("subagent budget exceeded".to_string()),
        Ok(RunEnd::Error) => Err(child
            .error
            .clone()
            .unwrap_or_else(|| "subagent failed".to_string())),
        Err(error) => Err(format!("subagent failed: {error}")),
    };
    let result = end.map(|partial| {
        build_result(
            role,
            id,
            &child,
            &resume_state.messages,
            activity_changed,
            worktree_outcome,
            partial,
        )
    });
    if resumable {
        manager.save_resume_for(id, run_token, resume_state);
    }
    match result {
        Ok(result) => {
            drop(cleanup);
            reporter.finished(&result);
            Ok(result)
        }
        Err(message) => Err(reporter.failed(format!("{message}{worktree_note}"), child.usage)),
    }
}

fn open_workspace(
    workspace: ChildWorkspace,
    label: &str,
    id: u64,
) -> Result<(ToolContext, Option<WorktreeSession>), ToolError> {
    match workspace {
        ChildWorkspace::Shared(context) => Ok((context, None)),
        ChildWorkspace::Worktree(spec) => {
            let (context, session) = WorktreeSession::create(spec, label, id)?;
            Ok((context, Some(session)))
        }
        ChildWorkspace::WorktreeResume { context, info } => {
            let path = context.cwd().to_path_buf();
            Ok((context, Some(WorktreeSession::resume(path, info))))
        }
    }
}

fn child_tools(
    role: SubagentRole,
    profile: Option<&AgentProfile>,
    search: bool,
    shell: Option<&ShellConfig>,
) -> (Arc<ToolRegistry>, Arc<dyn Approver>) {
    let tools = match profile {
        Some(profile) => Arc::new(profile_registry(profile, search, shell)),
        None => role.registry_with_shell(search, shell),
    };
    let approver = if profile.is_some_and(AgentProfile::read_only) {
        Arc::new(ApprovalPolicy::ReadOnly) as Arc<dyn Approver>
    } else {
        role.approver()
    };
    (tools, approver)
}

/// Mirrors the child's events into the task manager and keeps its last message.
async fn collect_events(
    mut rx: mpsc::UnboundedReceiver<AgentEvent>,
    manager: Arc<SubagentManager>,
    id: u64,
    run_token: u64,
) -> ChildRun {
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
                    manager.record_assistant_for(id, run_token, turns, text.clone());
                    last = text;
                } else {
                    current.clear();
                }
            }
            AgentEvent::Usage(next) => {
                usage.merge(next);
                manager.add_usage_for(id, run_token, next);
            }
            AgentEvent::TurnStarted { turn } => {
                turns = turn;
                manager.set_turn_for(id, run_token, turn);
            }
            AgentEvent::ToolStarted {
                call_id,
                name,
                preview,
            } => {
                manager.record_tool_start_for(
                    id,
                    run_token,
                    turns,
                    call_id.to_string(),
                    name.to_string(),
                    preview.clone(),
                );
                manager.set_tool_for(
                    id,
                    run_token,
                    Some(format!("{name}: {}", truncate_bytes(&preview, 60))),
                );
            }
            AgentEvent::ToolOutput { call_id, content } => {
                manager.record_tool_output_for(id, run_token, &call_id, content);
            }
            AgentEvent::ToolFinished {
                call_id,
                ok,
                summary,
                duration_ms,
                ..
            } => {
                manager.record_tool_finish_for(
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
                manager.record_error_for(id, run_token, turns, message.clone());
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
}

fn build_result(
    role: SubagentRole,
    id: u64,
    child: &ChildRun,
    messages: &[Message],
    activity_changed: Vec<String>,
    worktree: Option<WorktreeOutcome>,
    partial: bool,
) -> SubagentResult {
    let prefix = role.label_prefix();
    let text = child.text.trim();
    let content = if !text.is_empty() {
        text.to_string()
    } else if partial {
        fallback_partial_summary(messages).unwrap_or_else(|| {
            "partial result: max turns reached before a final summary was produced".to_string()
        })
    } else {
        "subagent returned no findings".to_string()
    };
    let tokens = child.usage.input.saturating_add(child.usage.output);
    let partial_mark = if partial { " (partial)" } else { "" };
    let summary = format!(
        "{prefix}: {} turns{partial_mark} · {tokens} tokens",
        child.turns
    );
    let (worktree_path, worktree_files, worktree_trailer) = match worktree {
        Some(outcome) => (outcome.path, outcome.changed_files, outcome.trailer),
        None => (None, None, None),
    };
    let changed_files = worktree_files.unwrap_or(activity_changed);
    let mut trailers = Vec::new();
    if role == SubagentRole::Worker {
        if changed_files.is_empty() {
            trailers.push("files changed: none".to_string());
        } else {
            trailers.push(format!("files changed: {}", changed_files.join(", ")));
        }
    }
    trailers.extend(worktree_trailer);
    if partial {
        trailers.push(format!(
            "partial: max turns reached; resume with {prefix} resume={id}"
        ));
    }
    SubagentResult {
        content,
        summary,
        trailer: trailers.join("\n"),
        usage: child.usage,
        changed_files,
        worktree: worktree_path,
        partial,
    }
}

/// Reports how one child run ended: to the parent agent when it runs in the
/// background, then to the task manager.
struct ChildReporter {
    manager: Arc<SubagentManager>,
    activity: Arc<WorkspaceActivity>,
    notify_agent: String,
    role: SubagentRole,
    label: String,
    id: u64,
    run_token: u64,
    background: bool,
}

impl ChildReporter {
    /// `note` is a "; "-prefixed suffix, empty when there is nothing to add.
    fn cancelled(&self, note: &str, usage: Usage) -> RunFailure {
        let error = note.trim_start_matches("; ");
        self.notify(
            BackgroundDelivery {
                error: (!error.is_empty()).then(|| error.to_string()),
                ..self.delivery(SubagentStatus::Cancelled, usage)
            },
            &format!("was cancelled{note}"),
        );
        self.manager.mark_cancelled_for(self.id, self.run_token);
        RunFailure::new(ToolError::Cancelled, usage)
    }

    fn failed(&self, message: String, usage: Usage) -> RunFailure {
        self.report_failure(message.clone(), usage);
        RunFailure::new(ToolError::Message(message), usage)
    }

    fn report_failure(&self, message: String, usage: Usage) {
        self.notify(
            BackgroundDelivery {
                error: Some(message.clone()),
                ..self.delivery(SubagentStatus::Failed, usage)
            },
            &format!(
                "failed: {message}; use task_result id={} for details",
                self.id
            ),
        );
        self.manager.fail_for(self.id, self.run_token, message);
    }

    fn finished(&self, result: &SubagentResult) {
        let id = self.id;
        let (status, outcome) = if result.partial {
            let prefix = self.role.label_prefix();
            (
                SubagentStatus::Partial,
                format!(
                    "finished partially (max turns reached); use task_result id={id} or resume it with {prefix} resume={id}"
                ),
            )
        } else {
            (
                SubagentStatus::Completed,
                format!("completed; use task_result id={id} to collect its findings"),
            )
        };
        self.notify(
            BackgroundDelivery {
                content: result.content.clone(),
                summary: result.summary.clone(),
                trailer: result.trailer.clone(),
                ..self.delivery(status, result.usage)
            },
            &outcome,
        );
        if result.partial {
            self.manager
                .complete_partial_for(id, self.run_token, result.clone());
        } else {
            self.manager
                .complete_for(id, self.run_token, result.clone());
        }
    }

    fn delivery(&self, status: SubagentStatus, usage: Usage) -> BackgroundDelivery {
        BackgroundDelivery {
            id: self.id,
            role: self.role,
            label: self.label.clone(),
            status,
            content: String::new(),
            summary: String::new(),
            trailer: String::new(),
            error: None,
            usage,
        }
    }

    /// Falls back to an activity notice when no delivery listener is attached.
    fn notify(&self, delivery: BackgroundDelivery, outcome: &str) {
        if !self.background
            || self
                .manager
                .deliver_background_for(self.run_token, delivery)
        {
            return;
        }
        self.activity.push_notice(
            &self.notify_agent,
            format!(
                "background {} #{} ({}) {outcome}",
                self.role.label_prefix(),
                self.id,
                self.label
            ),
        );
    }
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
