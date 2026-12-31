//! Run setup: sandbox, attachments, session storage, system prompt and setup assembly.

use super::*;

pub(crate) struct RunSetup {
    pub(crate) provider: Arc<dyn Provider>,
    pub(crate) provider_kind: String,
    pub(crate) config: AgentConfig,
    pub(crate) tools: Arc<ToolRegistry>,
    pub(crate) approver: Arc<dyn Approver>,
    pub(crate) tool_context: ToolContext,
    pub(crate) session: Option<Session>,
    pub(crate) messages: Vec<Message>,
    pub(crate) sandbox_label: String,
    pub(crate) job_manager: std::sync::Arc<JobManager>,
    pub(crate) subagent_manager: std::sync::Arc<SubagentManager>,
    pub(crate) sessionless_root: Option<PathBuf>,
    /// Last non-off variant level, used by the TUI to re-enable thinking.
    pub(crate) last_thinking_variant: Option<String>,
    /// Live MCP server state for the TUI `/mcp` command.
    pub(crate) mcp: std::sync::Arc<tilde_tools::mcp::McpRuntime>,
}

/// Removes a sessionless run's blob/undo directory when the process exits.
/// Disarmed when ownership moves into `RunSetup`, then re-armed in `main` so
/// it outlives every consumer of the tool context.
pub(crate) struct SessionlessStorage {
    pub(crate) root: Option<PathBuf>,
}

impl SessionlessStorage {
    pub(crate) fn new(root: Option<PathBuf>) -> Self {
        Self { root }
    }

    pub(crate) fn disarm(&mut self) -> Option<PathBuf> {
        self.root.take()
    }
}

impl Drop for SessionlessStorage {
    fn drop(&mut self) {
        if let Some(root) = self.root.take() {
            let _ = std::fs::remove_dir_all(root);
        }
    }
}

pub(crate) fn load_attachments(paths: &[PathBuf]) -> Result<Vec<AttachmentBlock>, String> {
    let mut attachments = Vec::with_capacity(paths.len());
    let mut base64_total = 0usize;
    for path in paths {
        if attachments.len() >= tilde_media::MAX_ATTACHMENTS_PER_MESSAGE {
            return Err(format!(
                "--attach: too many attachments (max {} per prompt)",
                tilde_media::MAX_ATTACHMENTS_PER_MESSAGE
            ));
        }
        let normalized = tilde_media::load_attachment_file(path)
            .map_err(|error| format!("--attach {}: {error}", path.display()))?;
        tilde_media::check_attachment_budget(
            attachments.len(),
            base64_total,
            normalized.block.data.len(),
        )
        .map_err(|error| format!("--attach: {error}"))?;
        base64_total += normalized.block.data.len();
        for hint in normalized.hints {
            eprintln!("tilde: {}: {hint}", path.display());
        }
        attachments.push(normalized.block);
    }
    Ok(attachments)
}

pub(crate) fn resolve_sandbox(args: &Args) -> Result<sandbox::SandboxStatus, String> {
    if !args.sandbox {
        return Ok(sandbox::SandboxStatus {
            kind: sandbox::SandboxKind::None,
            detail: "disabled (opt-in with --sandbox)".to_string(),
        });
    }
    let status = sandbox::probe();
    if !status.available() {
        return Err(format!(
            "sandbox requested but unavailable: {}",
            status.detail
        ));
    }
    Ok(status)
}

pub(crate) async fn build_setup(
    args: &Args,
    settings: &ProviderSettings,
    provider: Arc<dyn Provider>,
    approver_override: Option<Arc<dyn Approver>>,
    sandbox_status: &sandbox::SandboxStatus,
    cwd: &std::path::Path,
    loaded_config: &LoadedConfig,
) -> Result<RunSetup, String> {
    let policy = if args.yes {
        ApprovalPolicy::AllowAll
    } else if args.plan {
        ApprovalPolicy::Plan
    } else {
        ApprovalPolicy::DenyAll
    };

    let (session, messages) = open_initial_session(args, cwd)?;
    let (blob_dir, sessionless_root) = match session.as_ref() {
        Some(session) => (session.blob_dir(), None),
        None => {
            let root = tilde_core::session::new_sessionless_dir()
                .map_err(|error| format!("cannot create sessionless storage: {error}"))?;
            (root.join("blobs"), Some(root))
        }
    };
    let mut sessionless_storage = SessionlessStorage::new(sessionless_root);
    let lsp_servers = loaded_config.lsp_servers();
    let has_lsp = !lsp_servers.is_empty();
    let tool_context = ToolContext::new_with_blob_dir(cwd, &args.add_dir, blob_dir)
        .map_err(|error| error.to_string())?
        .with_tool_output_tokens(args.tool_output_tokens)
        .with_lsp_servers(lsp_servers);
    let sandbox = if sandbox_status.available() {
        Some(
            sandbox::Sandbox::new(
                sandbox_status.kind,
                tool_context.cwd(),
                tool_context.roots(),
            )
            .with_network(args.sandbox_network),
        )
    } else {
        None
    };
    let sandbox_label = if sandbox_status.available() {
        format!(
            "{} (bash, network {})",
            sandbox_status.label(),
            if args.sandbox_network {
                "allowed"
            } else {
                "denied"
            }
        )
    } else {
        "none".to_string()
    };
    let job_manager = std::sync::Arc::new(JobManager::new(sandbox.clone()));

    let session_variant = session
        .as_ref()
        .and_then(|session| session.recorded_variant().map(str::to_string));
    let thinking = configured_thinking(args, loaded_config, &settings.kind);
    let selection = resolve_reasoning(
        &settings.kind,
        &settings.model,
        settings.variant.clone(),
        args.variant.is_some(),
        session_variant,
        thinking,
    )?;
    let reasoning_effort = selection.effort;
    let last_thinking_variant = selection.last_level;
    let (base_system, system_append) = resolve_system_prompt(cwd, args.system.as_deref());
    let config = AgentConfig {
        model: settings.model.clone(),
        system: plan_system_prompt(base_system.as_deref(), args.plan && !args.tui),
        system_append,
        project_context: if args.no_project_context {
            None
        } else {
            Some(tilde_core::ProjectContext::discover(cwd))
        },
        max_tokens: args.max_tokens,
        temperature: args.temperature,
        reasoning_effort,
        max_turns: args.max_turns.unwrap_or(if args.tui { 0 } else { 100 }),
        soft_turn_budget: 0,
        context_window_tokens: tilde_core::context_window_tokens(
            &settings.kind,
            &settings.model,
            args.context_window,
        ),
        context_window_pinned: args.context_window.is_some(),
        compact_threshold: loaded_config.compaction_threshold().unwrap_or(0.8),
        keep_recent: args.keep_recent,
        keep_recent_tokens: args.keep_recent_tokens,
        compact_summary_tokens: args.compact_summary_tokens,
        compaction_model: loaded_config.compaction_model().map(str::to_string),
        compaction_threshold_overrides: loaded_config.compaction_threshold_overrides(),
        auto_title: args.tui,
        max_cost_usd: args.max_cost_usd,
        max_wall_seconds: args.max_wall_seconds,
        max_goal_token_budget: loaded_config.max_goal_token_budget(),
        hooks: loaded_config.hooks(),
        interrupt_on_steer: loaded_config.interrupt_on_steer().unwrap_or(false),
    };
    let sandbox_for_children = sandbox.clone();
    let web = Arc::new(tilde_tools::WebService::from_config(
        &loaded_config.web_config(),
    ));
    let mut tools = tilde_tools::default_registry_with_sandbox_search_jobs_web(
        sandbox,
        args.retrieval,
        Some(job_manager.clone()),
        web.clone(),
    );
    if has_lsp {
        tools.register(tilde_tools::diagnostics::DiagnosticsTool);
    }
    let subagent_manager = std::sync::Arc::new(SubagentManager::new());
    tools.register(tilde_tools::goal::GoalTool::with_tasks(
        subagent_manager.clone(),
    ));
    subagent_manager.restore(&tool_context);
    register_subagent_tools(
        args,
        &provider,
        &config,
        &mut tools,
        &subagent_manager,
        &job_manager,
        &sandbox_for_children,
        cwd,
        &web,
    );
    let mcp_outcome = tilde_tools::mcp::register_mcp_servers_from_configs(
        &mut tools,
        args.mcp_config.as_deref(),
        args.trust_mcp,
        None,
        sandbox_for_children.as_ref(),
        cwd,
    )
    .await?;
    if mcp_outcome.tools > 0 {
        eprintln!("mcp: registered {} tool(s)", mcp_outcome.tools);
    }
    for warning in &mcp_outcome.warnings {
        eprintln!("tilde: mcp: {warning}");
    }
    let mcp_runtime = mcp_outcome.runtime;
    if !tools.lazy_tool_names().is_empty() {
        tilde_tools::tool_search::register_tool_search(&mut tools);
    }

    Ok(RunSetup {
        provider,
        provider_kind: settings.kind.clone(),
        config,
        tools: Arc::new(tools),
        approver: approver_override.unwrap_or_else(|| Arc::new(policy)),
        tool_context,
        session,
        messages,
        sandbox_label,
        job_manager,
        subagent_manager,
        sessionless_root: sessionless_storage.disarm(),
        last_thinking_variant,
        mcp: mcp_runtime,
    })
}

pub(crate) fn open_session(
    path: &PathBuf,
    leaf: Option<u64>,
) -> std::io::Result<(Session, Vec<tilde_core::Message>)> {
    let (mut session, messages) = match leaf {
        Some(entry) => Session::open_at(path, entry),
        None => Session::open(path),
    }?;
    if let Some(notice) = session.take_recovery_notice() {
        eprintln!("tilde: {notice}");
    }
    Ok((session, messages))
}

pub(crate) fn default_fork_path(source: &std::path::Path) -> PathBuf {
    let stem = source
        .file_stem()
        .and_then(|stem| stem.to_str())
        .unwrap_or("session");
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    source.with_file_name(format!("{stem}.fork-{stamp}.jsonl"))
}

pub(crate) fn resolve_system_prompt(
    cwd: &Path,
    cli_system: Option<&str>,
) -> (Option<String>, Option<String>) {
    resolve_system_prompt_with(cli_system, tilde_core::load_prompt_files(cwd))
}

pub(crate) fn resolve_system_prompt_with(
    cli_system: Option<&str>,
    files: tilde_core::PromptFiles,
) -> (Option<String>, Option<String>) {
    let base = cli_system
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(str::to_string)
        .or(files.system);
    (base, files.append)
}

pub(crate) fn plan_system_prompt(system: Option<&str>, plan: bool) -> Option<String> {
    if !plan {
        return system.map(ToString::to_string);
    }
    Some(format!(
        "{}\n\n{}",
        tilde_core::base_system_prompt(system),
        tilde_core::PLAN_MODE_INSTRUCTION
    ))
}

fn open_initial_session(
    args: &Args,
    cwd: &std::path::Path,
) -> Result<(Option<Session>, Vec<Message>), String> {
    let (session, messages) = if let Some(source) = &args.fork {
        let target = args
            .session
            .clone()
            .unwrap_or_else(|| default_fork_path(source));
        let (session, messages) = if let Some(entry) = args.entry {
            Session::fork_entry(source, &target, entry)
        } else {
            Session::fork(source, &target, args.at)
        }
        .map_err(|error| format!("{}: {error}", source.display()))?;
        eprintln!("forked session: {}", target.display());
        (Some(session), messages)
    } else {
        match (&args.session, &args.resume) {
            _ if args.continue_session => {
                let path = tilde_core::session::latest_session(cwd)
                    .ok_or_else(|| format!("no saved session to continue in {}", cwd.display()))?;
                let (session, messages) = open_session(&path, args.leaf)
                    .map_err(|error| format!("{}: {error}", path.display()))?;
                eprintln!("continuing session: {}", path.display());
                (Some(session), messages)
            }
            (Some(path), _) => {
                let (session, messages) = open_session(path, args.leaf)
                    .map_err(|error| format!("{}: {error}", path.display()))?;
                (Some(session), messages)
            }
            (_, Some(path)) => {
                if !path.exists() {
                    return Err(format!(
                        "cannot resume {}: file does not exist",
                        path.display()
                    ));
                }
                let (session, messages) = open_session(path, args.leaf)
                    .map_err(|error| format!("{}: {error}", path.display()))?;
                (Some(session), messages)
            }
            _ => (None, Vec::new()),
        }
    };
    Ok((session, messages))
}

#[allow(clippy::too_many_arguments)]
fn register_subagent_tools(
    args: &Args,
    provider: &Arc<dyn Provider>,
    config: &AgentConfig,
    tools: &mut ToolRegistry,
    manager: &Arc<SubagentManager>,
    job_manager: &Arc<JobManager>,
    sandbox: &Option<sandbox::Sandbox>,
    cwd: &std::path::Path,
    web: &Arc<tilde_tools::WebService>,
) {
    if args.no_subagent {
        return;
    }
    let permits = Arc::new(tokio::sync::Semaphore::new(
        DEFAULT_MAX_CONCURRENT_SUBAGENTS,
    ));
    let shell = ShellConfig {
        sandbox: sandbox.clone(),
        jobs: Some(job_manager.clone()),
        web: Some(web.clone()),
    };
    tools.register(
        TaskTool::new(provider.clone(), config.clone(), args.retrieval)
            .with_permits(permits.clone())
            .with_manager(manager.clone())
            .with_shell(shell.clone()),
    );
    tools.register(
        TaskTool::worker(provider.clone(), config.clone(), args.retrieval)
            .with_permits(permits.clone())
            .with_manager(manager.clone())
            .with_shell(shell.clone()),
    );
    for profile in tilde_core::available_agents(cwd) {
        tools.register(
            TaskTool::custom(profile, provider.clone(), config.clone(), args.retrieval)
                .with_permits(permits.clone())
                .with_manager(manager.clone())
                .with_shell(shell.clone()),
        );
    }
    tools.register(TaskResultTool::new(manager.clone()));
}
