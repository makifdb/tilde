//! Main async run loop and mode dispatch.

use super::*;

pub(crate) async fn run(mut args: Args) -> Result<ExitCode, String> {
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
        eprintln!("tcode: config: {warning}");
        tcode_core::logging::warn(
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
        }
    }
    validate_args(&args, &loaded_config)?;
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
        eprintln!("tcode: yolo without an OS sandbox; bash can modify anything");
    }

    // Interactive sessions restore the saved mode (auto by default); headless
    // -p runs stay manual unless the caller opts in.
    let (mode, initial_mode) = resolve_initial_mode(&args, &loaded_config);
    let attachments = load_attachments(&args.attach)?;
    for attachment in &attachments {
        let modality = attachment.modality();
        if tcode_core::supports_modality(&settings.kind, &settings.model, modality) == Some(false) {
            return Err(format!(
                "model {} does not accept {} input; choose a capable model (see /models or --list-models)",
                settings.model,
                modality.label()
            ));
        }
    }
    let provider = build_provider(&args, &settings, auth_mode, api_key_helper.as_deref())?;
    let provider_slot = ProviderSlot::new(provider);
    let provider: Arc<dyn Provider> = Arc::new(provider_slot.clone());
    let rules = load_rules(&args, &cwd)?;
    let offline = settings.kind == "mock" || args.replay.is_some() || args.record.is_some();
    let reviewer_enabled = args.auto || (args.tui && !args.yes && !args.plan);
    let reviewer: Option<Arc<dyn ActionReviewer>> =
        if reviewer_enabled && !args.no_auto_review && !offline {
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
        } else {
            None
        };
    let mode_state = ModeState::new(initial_mode);
    let grants = tcode_tui::SessionGrants::default();
    let blocked = BlockedActions::default();
    let (approver_override, approvals) = if args.tui {
        let (approver, receiver) = tcode_tui::approval_channel_with_cwd(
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

    let wrap_restricted = approver_override.is_none() && rules.has_restricted_folders();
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
    if wrap_restricted {
        setup.approver = Arc::new(RestrictedApprover {
            inner: setup.approver.clone(),
            rules: rules.clone(),
            cwd: cwd.clone(),
        });
    }
    let _sessionless_guard = SessionlessStorage::new(setup.sessionless_root.clone());

    if args.gc {
        let session = setup
            .session
            .as_ref()
            .ok_or_else(|| "--gc requires --session, --resume or --fork".to_string())?;
        let removed = session
            .gc_blobs_all()
            .map_err(|error| format!("blob gc failed: {error}"))?;
        eprintln!("blob gc: removed {removed} orphan file(s)");
        if args.print.is_none() && !args.tui {
            return Ok(ExitCode::SUCCESS);
        }
    }

    if args.tui {
        let tui_model = setup.config.model.clone();
        let tui_variant = setup.config.reasoning_effort.clone();
        let tui_thinking_variant = setup.last_thinking_variant.clone();
        let tui_provider = setup.provider_kind.clone();
        let tui_sandbox = setup.sandbox_label.clone();
        let tui_session = setup
            .session
            .as_ref()
            .map(|session| session.path().display().to_string());
        let tui_context_window = setup.config.context_window_tokens;
        let tui_context_window_pinned = setup.config.context_window_pinned;
        let tui_compact_threshold = setup.config.compact_threshold;
        let tui_hot_swap = matches!(
            settings.kind.as_str(),
            "openai"
                | "deepseek"
                | "openrouter"
                | "opengateway"
                | "flyrouter"
                | "opencode"
                | "anthropic"
                | "gemini"
                | "openai-responses"
        ) && args.replay.is_none()
            && args.record.is_none();
        let tui_auth = TuiAuthConfig {
            slot: provider_slot.clone(),
            provider: settings.kind.clone(),
            base_url: settings.base_url.clone(),
            env_var: settings.api_key_env.clone(),
            hot_swap: tui_hot_swap,
            store_mode: auth_mode,
            helper: api_key_helper.clone(),
        };
        let delivery_manager = setup.subagent_manager.clone();
        let (handle, events) = if args.no_session {
            LocalHost::spawn_with(
                setup.provider,
                setup.config,
                setup.tools,
                setup.approver,
                setup.tool_context,
                setup.session,
                setup.messages,
            )
        } else {
            LocalHost::spawn_with_lazy_session(
                setup.provider,
                setup.config,
                setup.tools,
                setup.approver,
                setup.tool_context,
                setup.session,
                setup.messages,
            )
        };
        let delivery_handle = handle.clone();
        delivery_manager.set_delivery_listener(Arc::new(move |delivery| {
            let (prompt, notice) = delivery.prompt_parts();
            delivery_handle.synthetic(UserPrompt::text(prompt), notice, Some(delivery.usage));
        }));
        let job_handle = handle.clone();
        setup.job_manager.set_listener(Arc::new(move |notice| {
            let prompt = notice.prompt_text();
            let text = notice.notice();
            job_handle.synthetic(UserPrompt::text(prompt), text, None);
        }));
        let hook_manager = delivery_manager.clone();
        handle.set_session_switch_hook(Arc::new(move |path, context| {
            if path.is_some() {
                hook_manager.switch_session(context);
            } else {
                hook_manager.clear_session();
            }
        }));
        if let Some(objective) = args.goal.clone() {
            handle.goal(GoalCommand::Set {
                objective,
                token_budget: args.goal_budget,
            });
        }
        tcode_tui::run_tui(
            handle,
            events,
            approvals,
            TuiConfig {
                model: tui_model,
                variant: tui_variant,
                thinking_variant: tui_thinking_variant,
                provider: tui_provider,
                mode: mode.to_string(),
                show_reasoning: loaded_config.show_reasoning().unwrap_or(true),
                notify: loaded_config.notify().unwrap_or(true),
                interrupt_on_steer: loaded_config.interrupt_on_steer().unwrap_or(false),
                edit_diff_style: loaded_config.edit_diff_style(),
                mode_state: mode_state.clone(),
                mode_editable: !args.yes,
                sandbox: tui_sandbox,
                tool_output_tokens: args.tool_output_tokens,
                tasks: setup.subagent_manager.clone(),
                subagents: !args.no_subagent,
                grants,
                rules: rules.clone(),
                blocked: blocked.clone(),
                auto_review: reviewer.is_some(),
                session: tui_session,
                config_path: loaded_config.user_path.clone(),
                context_window: tui_context_window,
                context_window_pinned: tui_context_window_pinned,
                compact_threshold: tui_compact_threshold,
                max_cost_usd: args.max_cost_usd,
                max_wall_seconds: args.max_wall_seconds,
                jobs: setup.job_manager.clone(),
                auth: Some(tui_auth),
                catalog: Some(catalog_options.clone()),
            },
        )
        .await?;
        return Ok(ExitCode::SUCCESS);
    }

    let prompt = args.print.expect("validated above");
    let goal = args
        .goal
        .clone()
        .map(|objective| (objective, args.goal_budget));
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
        eprintln!("tcode: permissions: {warning}");
    }
    Ok(rules)
}
