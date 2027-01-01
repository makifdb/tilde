//! Main async run loop and mode dispatch.

use super::*;

use std::io::IsTerminal;

/// Whether a bare `tilde` invocation should open the TUI instead of erroring.
pub(crate) fn defaults_to_tui(args: &Args, interactive: bool) -> bool {
    interactive
        && args.print.is_none()
        && !args.tui
        && !args.gc
        && !args.tree
        && !args.list_models
        && args.goal.is_none()
        && args.command.is_none()
}

pub(crate) async fn run(mut args: Args) -> Result<ExitCode, String> {
    // A bare `tilde` in an interactive terminal opens the TUI, matching the
    // release-install quick start; piped invocations keep the explicit error.
    if defaults_to_tui(
        &args,
        io::stdin().is_terminal() && io::stdout().is_terminal(),
    ) {
        args.tui = true;
    }
    let cwd = std::env::current_dir().map_err(|error| error.to_string())?;
    let loaded_config = LoadedConfig::load_with(&cwd, args.trust_project_hooks)?;
    if args.goal.is_some()
        && args.print.is_none()
        && !args.tui
        && !args.gc
        && !args.tree
        && !args.list_models
        && args.command.is_none()
    {
        args.tui = true;
    }
    for warning in &loaded_config.warnings {
        eprintln!("tilde: config: {warning}");
        tilde_core::logging::warn(
            "config",
            warning,
            serde_json::json!({"cwd": cwd.display().to_string()}),
        );
    }
    let auth_mode = resolve_auth_mode(&args, &loaded_config)?;
    let api_key_helper = resolve_api_key_helper(&loaded_config);
    if let Some(command) = args.command {
        match command {
            Command::Auth(auth) => {
                return auth_cmd::run(auth, auth_mode, api_key_helper.as_deref()).await;
            }
            Command::Mcp(mcp) => return mcp_command(mcp),
            Command::Sessions(sessions) => return sessions_command(sessions),
            Command::Update(update) => return update_cmd::run(update).await,
        }
    }
    validate_args(&args, &loaded_config)?;
    if args.tree {
        let path = args
            .session
            .as_ref()
            .or(args.resume.as_ref())
            .expect("validated --tree path");
        print!(
            "{}",
            Session::tree(path).map_err(|error| format!("{}: {error}", path.display()))?
        );
        return Ok(ExitCode::SUCCESS);
    }

    let provider_name = loaded_config.provider(args.provider.as_deref());
    let model = loaded_config.model(args.model.as_deref(), &provider_name);
    let settings = provider_settings(&args, &loaded_config, &provider_name, model.as_deref())?;
    let catalog_options = resolve_catalog_options(
        &args,
        &loaded_config,
        &settings,
        &cwd,
        auth_mode,
        api_key_helper.as_deref(),
    )?;
    let snapshot = load_catalog_snapshot(&catalog_options);
    set_catalog_snapshot(snapshot);
    if args.list_models {
        print!(
            "{}",
            model_catalog(&args, &settings, &catalog_options).await?
        );
        return Ok(ExitCode::SUCCESS);
    }

    let sandbox_status = resolve_sandbox(&args)?;
    if args.yes && !sandbox_status.available() {
        eprintln!("tilde: yolo without an OS sandbox; bash can modify anything");
    }

    // Interactive sessions restore the saved mode (auto by default); headless
    // -p runs stay manual unless the caller opts in.
    let (mode, initial_mode) = resolve_initial_mode(&args, &loaded_config);
    let attachments = supported_attachments(&args, &settings)?;
    let provider = build_provider(&args, &settings, auth_mode, api_key_helper.as_deref())?;
    let provider_slot = ProviderSlot::new(provider);
    let provider: Arc<dyn Provider> = Arc::new(provider_slot.clone());
    let rules = load_rules(&args, &cwd)?;
    let reviewer = build_reviewer(&args, &settings, &provider);
    let mode_state = ModeState::new(initial_mode);
    let grants = tilde_tui::SessionGrants::default();
    let blocked = BlockedActions::default();
    let (approver_override, approvals) = if args.tui {
        let (approver, receiver) = tilde_tui::approval_channel_with_cwd(
            mode_state.clone(),
            grants.clone(),
            rules.clone(),
            blocked.clone(),
            reviewer.clone(),
            cwd.clone(),
        );
        let approver: Arc<dyn Approver> = approver;
        (Some(approver), Some(receiver))
    } else if args.auto {
        (
            Some(Arc::new(AutoApprover {
                rules: rules.clone(),
                reviewer: reviewer.clone(),
                cwd: cwd.clone(),
            }) as Arc<dyn Approver>),
            None,
        )
    } else {
        (None, None)
    };

    let wrap_rules = approver_override.is_none();
    let mut setup = build_setup(
        &args,
        &settings,
        provider,
        approver_override,
        &sandbox_status,
        &cwd,
        &loaded_config,
    )
    .await?;
    if wrap_rules {
        setup.approver = Arc::new(RuleGuardApprover {
            inner: setup.approver.clone(),
            rules: rules.clone(),
            cwd: cwd.clone(),
        });
    }
    let _sessionless_guard = SessionlessStorage::new(setup.sessionless_root.clone());

    if args.gc {
        gc_blobs(&setup)?;
        if args.print.is_none() && !args.tui {
            return Ok(ExitCode::SUCCESS);
        }
    }

    let deterministic = settings.kind == "mock" || args.replay.is_some() || args.record.is_some();
    // Explicit offline flags disable manual `/update` too; deterministic runs
    // (mock/replay) only skip the automatic startup check.
    let explicit_offline =
        args.offline || std::env::var_os(OFFLINE_ENV).is_some() || loaded_config.catalog_offline();
    let offline = explicit_offline || deterministic;
    let update_checks = update::update_check_enabled() && !offline;
    if update_checks {
        tokio::spawn(update::refresh_cache_if_stale());
    }
    let update_notice = if update_checks {
        update::notice_from_cache()
    } else {
        None
    };
    let update_notice = match std::env::var("TILDE_UPDATED_FROM") {
        Ok(from) if !from.trim().is_empty() => {
            // Only the relaunched process shows the line; children it spawns
            // must not inherit it.
            std::env::remove_var("TILDE_UPDATED_FROM");
            Some(format!(
                "updated tilde {from} -> {}",
                update::current_version()
            ))
        }
        _ => update_notice,
    };

    if args.tui {
        let auth = TuiAuthConfig {
            slot: provider_slot,
            provider: settings.kind.clone(),
            base_url: settings.base_url.clone(),
            env_var: settings.api_key_env.clone(),
            hot_swap: hot_swappable(&settings.kind)
                && args.replay.is_none()
                && args.record.is_none(),
            store_mode: auth_mode,
            helper: api_key_helper,
        };
        let config = TuiConfig {
            mcp: Some(setup.mcp.clone()),
            theme: loaded_config.theme().to_string(),
            update_notice: update_notice.clone(),
            model: setup.config.model.clone(),
            variant: setup.config.reasoning_effort.clone(),
            thinking_variant: setup.last_thinking_variant.clone(),
            provider: setup.provider_kind.clone(),
            mode: mode.to_string(),
            show_reasoning: loaded_config.show_reasoning().unwrap_or(true),
            notify: loaded_config.notify().unwrap_or(true),
            interrupt_on_steer: loaded_config.interrupt_on_steer().unwrap_or(false),
            edit_diff_style: loaded_config.edit_diff_style(),
            mode_state,
            mode_editable: !args.yes,
            sandbox: setup.sandbox_label.clone(),
            tool_output_tokens: args.tool_output_tokens,
            tasks: setup.subagent_manager.clone(),
            subagents: !args.no_subagent,
            grants,
            rules,
            blocked,
            auto_review: reviewer.is_some(),
            session: setup
                .session
                .as_ref()
                .map(|session| session.path().display().to_string()),
            config_path: loaded_config.user_path.clone(),
            context_window: setup.config.context_window_tokens,
            context_window_pinned: setup.config.context_window_pinned,
            compact_threshold: setup.config.compact_threshold,
            max_cost_usd: args.max_cost_usd,
            max_wall_seconds: args.max_wall_seconds,
            jobs: setup.job_manager.clone(),
            auth: Some(auth),
            catalog: Some(catalog_options),
            recent_models: loaded_config.recent_models(),
            update: (!explicit_offline)
                .then(|| Arc::new(update_cmd::CliUpdater) as Arc<dyn tilde_tui::Updater>),
        };
        let goal = args.goal.map(|objective| GoalCommand::Set {
            objective,
            token_budget: args.goal_budget,
        });
        return tui_mode(setup, config, approvals, !args.no_session, goal).await;
    }

    let prompt = args.print.expect("validated above");
    let goal = args.goal.map(|objective| (objective, args.goal_budget));
    if let Some(notice) = &update_notice {
        if !args.json {
            eprintln!("{notice}");
        }
    }
    print_mode(setup, prompt, args.json, attachments, goal).await
}

fn validate_args(args: &Args, loaded_config: &LoadedConfig) -> Result<(), String> {
    if args.tui && args.print.is_some() {
        return Err("--tui and --print cannot be used together".to_string());
    }
    if args.goal.is_some() && args.print.is_none() && !args.tui {
        return Err("--goal requires --tui or -p/--print".to_string());
    }
    if args.goal.is_some() && args.plan {
        return Err("--goal cannot be used with --plan".to_string());
    }
    if let Some(objective) = args.goal.as_deref() {
        if objective.trim().is_empty() {
            return Err("--goal objective must not be empty".to_string());
        }
    }
    if args.goal_budget == Some(0) {
        return Err("--goal-budget must be greater than 0".to_string());
    }
    if let (Some(budget), Some(max)) = (args.goal_budget, loaded_config.max_goal_token_budget()) {
        if budget > max {
            return Err(format!(
                "--goal-budget {budget} exceeds max_goal_token_budget {max} in config"
            ));
        }
    }
    if args.tui && args.json {
        return Err("--json is not available with --tui".to_string());
    }
    if args.print.is_none() && !args.tui && !args.gc && !args.tree && !args.list_models {
        return Err(
            "nothing to do: pass -p/--print PROMPT, --tui, --gc, --tree or --list-models"
                .to_string(),
        );
    }
    if args.session.is_some() && args.resume.is_some() {
        return Err("--session and --resume cannot be used together".to_string());
    }
    if args.continue_session
        && (args.session.is_some() || args.resume.is_some() || args.fork.is_some())
    {
        return Err("--continue cannot be combined with --session, --resume or --fork".to_string());
    }
    if args.continue_session && args.no_session {
        return Err("--continue cannot be combined with --no-session".to_string());
    }
    if args.fork.is_some() && args.resume.is_some() {
        return Err("--fork and --resume cannot be used together".to_string());
    }
    if args.at.is_some() && args.fork.is_none() {
        return Err("--at requires --fork".to_string());
    }
    if args.entry.is_some() && args.fork.is_none() {
        return Err("--entry requires --fork".to_string());
    }
    if args.tree {
        if args.fork.is_some() {
            return Err("--tree cannot be used with --fork".to_string());
        }
        if args.session.is_none() && args.resume.is_none() {
            return Err("--tree requires --session or --resume".to_string());
        }
    }
    if args.leaf.is_some() {
        if args.fork.is_some() {
            return Err("--leaf cannot be used with --fork".to_string());
        }
        if args.tree {
            return Err("--leaf cannot be used with --tree".to_string());
        }
        if args.session.is_none() && args.resume.is_none() {
            return Err("--leaf requires --session or --resume".to_string());
        }
    }
    if args.max_turns.is_some_and(|turns| turns > 1000) {
        return Err("--max-turns must be 0 (unlimited) or at most 1000".to_string());
    }
    if args
        .max_cost_usd
        .is_some_and(|cost| !cost.is_finite() || cost <= 0.0)
    {
        return Err("--max-cost-usd must be a positive finite number".to_string());
    }
    if args.max_wall_seconds == Some(0) {
        return Err("--max-wall-seconds must be greater than 0".to_string());
    }
    let policy_flags = [args.yes, args.auto, args.plan]
        .into_iter()
        .filter(|flag| *flag)
        .count();
    if policy_flags > 1 {
        return Err("choose at most one of --yes, --auto, --plan".to_string());
    }
    if args.auto_review_timeout_ms == 0 {
        return Err("--auto-review-timeout-ms must be greater than 0".to_string());
    }
    if args.tool_output_tokens < 256 {
        return Err("--tool-output-tokens must be at least 256".to_string());
    }
    if !args.attach.is_empty() {
        if args.tui {
            return Err(
                "--attach is only available with -p/--print; use Ctrl+V or paste a file path in the TUI"
                    .to_string(),
            );
        }
        if args.print.is_none() {
            return Err("--attach requires -p/--print PROMPT".to_string());
        }
    }
    Ok(())
}

fn load_rules(args: &Args, cwd: &std::path::Path) -> Result<RuleStore, String> {
    let rules = RuleStore::load_default(cwd);
    for raw in &args.allow {
        rules
            .add_user(RuleEffect::Allow, raw.clone())
            .map_err(|error| format!("--allow: {error}"))?;
    }
    for raw in &args.ask {
        rules
            .add_user(RuleEffect::Ask, raw.clone())
            .map_err(|error| format!("--ask: {error}"))?;
    }
    for raw in &args.deny {
        rules
            .add_user(RuleEffect::Deny, raw.clone())
            .map_err(|error| format!("--deny: {error}"))?;
    }
    for warning in rules.warnings() {
        eprintln!("tilde: permissions: {warning}");
    }
    Ok(rules)
}

fn supported_attachments(
    args: &Args,
    settings: &ProviderSettings,
) -> Result<Vec<AttachmentBlock>, String> {
    let attachments = load_attachments(&args.attach)?;
    for attachment in &attachments {
        let modality = attachment.modality();
        if tilde_core::supports_modality(&settings.kind, &settings.model, modality) == Some(false) {
            return Err(format!(
                "model {} does not accept {} input; choose a capable model (see /models or --list-models)",
                settings.model,
                modality.label()
            ));
        }
    }
    Ok(attachments)
}

fn build_reviewer(
    args: &Args,
    settings: &ProviderSettings,
    provider: &Arc<dyn Provider>,
) -> Option<Arc<dyn ActionReviewer>> {
    let offline = settings.kind == "mock" || args.replay.is_some() || args.record.is_some();
    let enabled = args.auto || (args.tui && !args.yes && !args.plan);
    if !enabled || args.no_auto_review || offline {
        return None;
    }
    let model = args
        .auto_review_model
        .clone()
        .unwrap_or_else(|| settings.model.clone());
    Some(Arc::new(ModelReviewer::new(
        provider.clone(),
        model,
        Duration::from_millis(args.auto_review_timeout_ms),
        args.auto_review_max_calls,
    )))
}

fn gc_blobs(setup: &RunSetup) -> Result<(), String> {
    let session = setup
        .session
        .as_ref()
        .ok_or_else(|| "--gc requires --session, --resume or --fork".to_string())?;
    let removed = session
        .gc_blobs_all()
        .map_err(|error| format!("blob gc failed: {error}"))?;
    eprintln!("blob gc: removed {removed} orphan file(s)");
    Ok(())
}

/// Providers whose credentials and endpoint can change inside a running TUI.
fn hot_swappable(kind: &str) -> bool {
    matches!(
        kind,
        "openai"
            | "deepseek"
            | "openrouter"
            | "opengateway"
            | "flyrouter"
            | "opencode"
            | "fireworks"
            | "anthropic"
            | "gemini"
            | "openai-responses"
    )
}
