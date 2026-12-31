//! Resuming partial, completed and interrupted children.

use super::*;

pub(super) struct TaskLauncher {
    pub(super) role: SubagentRole,
    pub(super) provider: Arc<dyn Provider>,
    pub(super) config: Arc<StdMutex<AgentConfig>>,
    pub(super) permits: Arc<Semaphore>,
    pub(super) manager: Weak<SubagentManager>,
    pub(super) profile: Option<AgentProfile>,
    pub(super) shell: Option<ShellConfig>,
}

impl ResumeLauncher for TaskLauncher {
    fn launch(&self, id: u64, prompt: String) -> Result<(), String> {
        let manager = self
            .manager
            .upgrade()
            .ok_or_else(|| "task manager is no longer available".to_string())?;
        let launch = LaunchContext {
            role: self.role,
            provider: Arc::clone(&self.provider),
            config: lock_config(&self.config),
            manager,
            permits: Arc::clone(&self.permits),
            profile: self.profile.clone(),
            shell: self.shell.clone(),
        };
        let plan = prepare_resume(
            launch,
            id,
            prompt,
            true,
            ChildOverrides::default(),
            CancellationToken::new(),
        )
        .map_err(|error| error.to_string())?;
        tokio::spawn(async move {
            let _ = run_child(plan).await;
        });
        Ok(())
    }
}

/// Validates that a finished task can continue and returns the plan for it.
pub(super) fn prepare_resume(
    launch: LaunchContext,
    id: u64,
    prompt: String,
    background: bool,
    overrides: ChildOverrides,
    parent_cancel: CancellationToken,
) -> Result<ChildPlan, ToolError> {
    let LaunchContext {
        role,
        provider,
        mut config,
        manager,
        permits,
        profile: launcher_profile,
        shell,
    } = launch;
    match manager.get(id) {
        None => {
            return Err(ToolError::Message(format!("no task #{id}")));
        }
        Some(entry) if !entry.status.is_finished() => {
            return Err(ToolError::Message(format!(
                "task #{id} is {}; send it a steering message instead of resuming",
                entry.status.label()
            )));
        }
        Some(entry) if entry.status == SubagentStatus::Cancelled => {
            return Err(ToolError::Message(format!(
                "task #{id} was cancelled and cannot be resumed"
            )));
        }
        Some(_) => {}
    }
    let snapshot = manager
        .resume_snapshot(id)
        .ok_or_else(|| ToolError::Message(format!("task #{id} has no saved history to resume")))?;
    if snapshot.role != role {
        return Err(ToolError::Message(format!(
            "task #{id} is a {} task; use `{}` with resume={id}",
            snapshot.role.label_prefix(),
            snapshot.role.tool_name()
        )));
    }
    let snapshot_profile = snapshot
        .profile
        .as_ref()
        .map(|profile| profile.name.as_str());
    let launcher_profile_name = launcher_profile
        .as_ref()
        .map(|profile| profile.name.as_str());
    if snapshot_profile != launcher_profile_name {
        let expected = snapshot_profile
            .map(|name| format!("agent_{name}"))
            .unwrap_or_else(|| snapshot.role.tool_name().to_string());
        return Err(ToolError::Message(format!(
            "task #{id} belongs to `{expected}`; use `{expected}` with resume={id}"
        )));
    }
    let profile = snapshot.profile.clone().or(launcher_profile);
    if let Some(model) = overrides.model {
        apply_model_override(&mut config, &*provider, model);
    } else {
        config.model = snapshot.model.clone();
        config.context_window_tokens = snapshot.context_window_tokens;
    }
    if let Some(variant) = overrides.variant {
        config.reasoning_effort = Some(variant);
    } else {
        config.reasoning_effort = snapshot.variant.clone();
    }
    if let Some(thinking) = overrides
        .thinking
        .or_else(|| profile.as_ref().and_then(|profile| profile.thinking))
    {
        config.reasoning_effort = tcode_core::thinking_variant(
            &provider.resolved_name(),
            &config.model,
            config.reasoning_effort.as_deref(),
            thinking,
        );
    }
    config.max_turns = overrides
        .max_turns
        .or_else(|| profile.as_ref().and_then(|profile| profile.max_turns))
        .unwrap_or(0);
    config.soft_turn_budget = overrides
        .turn_budget
        .or_else(|| profile.as_ref().and_then(|profile| profile.turn_budget))
        .unwrap_or(DEFAULT_SUBAGENT_TURN_BUDGET);
    config.system = Some(if let Some(profile) = profile.as_ref() {
        child_system_with(role, Some(profile), config.system.as_deref())
    } else {
        child_system(role, config.system.as_deref())
    });
    config.auto_title = false;
    let meta_scope = snapshot
        .context
        .write_scope()
        .map(|scope| scope.patterns().to_vec())
        .unwrap_or_default();
    let meta_cwd = snapshot.context.cwd().to_path_buf();
    let meta_blob_dir = snapshot.context.blob_dir().to_path_buf();
    let meta_notify_agent = snapshot.notify_agent.clone();
    let meta_search = snapshot.search;
    let meta_context_window = snapshot.context_window_tokens;
    let meta_worktree = snapshot.worktree.clone();

    let ResumeState {
        label,
        search,
        context,
        messages: history,
        notify_agent,
        worktree,
        ..
    } = snapshot;
    let notify_activity = context.activity_handle();
    let workspace = match worktree {
        Some(info) => {
            let path = context.cwd().to_path_buf();
            if !path.exists() {
                return Err(ToolError::Message(format!(
                    "worktree for task #{id} no longer exists: {}",
                    path.display()
                )));
            }
            ChildWorkspace::WorktreeResume { context, info }
        }
        None => ChildWorkspace::Shared(context),
    };
    let run_cancel = child_cancel(background, &parent_cancel);
    let (steering, run_token) = manager
        .start_resume_scoped(id, background, prompt.clone(), run_cancel.clone())
        .map_err(ToolError::Message)?;
    manager.attach_meta(
        id,
        TaskMeta {
            search: meta_search,
            notify_agent: meta_notify_agent,
            context_window_tokens: meta_context_window,
            blob_dir: meta_blob_dir,
            cwd: meta_cwd,
            scope: meta_scope,
            worktree: meta_worktree,
            profile: profile.clone(),
        },
    );
    Ok(ChildPlan {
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
        cancel: run_cancel,
        steering,
        notify_activity,
        notify_agent,
        history,
        run_token,
        profile,
        shell,
    })
}
