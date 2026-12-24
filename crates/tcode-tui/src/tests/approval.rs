//! TUI tests: approval.

use super::*;

#[test]
fn permission_modal_keeps_the_full_command() {
    let mut request = request(ToolTier::Exec);
    request.tool = "bash".to_string();
    let command = format!("bash: echo {}", "q".repeat(240));
    request.summary = command.clone();
    let screen = permission_modal_screen(&request, ApprovalChoice::Deny, 80, 20);
    assert_eq!(screen.matches('q').count(), 240, "{screen}");
    assert!(screen.contains("$ echo q"), "{screen}");
    assert!(screen.contains("risk: Confirm"), "{screen}");
    assert!(screen.contains("tier: Exec"), "{screen}");
    assert!(screen.contains("Allow once"), "{screen}");
    assert!(screen.contains("[y]"), "{screen}");
}

#[test]
fn permission_modal_fits_a_short_viewport() {
    let allowed = bash_request(&format!("echo {}", "q".repeat(240)));
    let screen = permission_modal_screen(&allowed, ApprovalChoice::Deny, 100, 8);
    assert_eq!(screen.matches('q').count(), 240, "{screen}");
    assert!(screen.contains("risk: Confirm"), "{screen}");
    assert!(screen.contains("Allow for session"), "{screen}");
    assert!(screen.contains("Always allow"), "{screen}");
    assert!(screen.contains("Deny"), "{screen}");
}

#[test]
fn session_grant_option_is_only_offered_for_grantable_commands() {
    let allowed = bash_request("cargo test");
    assert_eq!(grantable_key(&allowed).as_deref(), Some("bash:cargo test"));
    let screen = permission_modal_screen(&allowed, ApprovalChoice::Deny, 80, 20);
    assert!(screen.contains("Allow for session"), "{screen}");
    assert!(screen.contains("Always allow"), "{screen}");
    assert!(screen.contains("[a]"), "{screen}");
    assert!(screen.contains("[A]"), "{screen}");

    let denied = bash_request("rm -rf target");
    assert!(grantable_key(&denied).is_none());
    let screen = permission_modal_screen(&denied, ApprovalChoice::Deny, 80, 20);
    assert!(!screen.contains("[a]"), "{screen}");
    assert!(!screen.contains("Allow for session"), "{screen}");
    assert!(!screen.contains("Always allow"), "{screen}");
    assert!(screen.contains("Allow once"), "{screen}");
    assert!(screen.contains("Deny"), "{screen}");

    let mut mcp = request(ToolTier::Exec);
    mcp.tool = "mcp__echo__say".to_string();
    assert_eq!(grantable_key(&mcp).as_deref(), Some("tool:mcp__echo__say"));
}

#[tokio::test]
async fn permission_modal_selection_defaults_to_allow_once_and_confirms_with_enter() {
    let mut app = auth_test_app(None);
    let (reply, decision) = oneshot::channel();
    open_settled_approval(
        &mut app,
        ApprovalPrompt {
            request: bash_request("cargo test"),
            reply,
            source: None,
        },
    );
    assert_eq!(
        app.pending_approvals
            .front()
            .map(|pending| pending.selected),
        Some(ApprovalChoice::AllowOnce)
    );
    app.on_input(Event::Key(KeyEvent::new(
        KeyCode::Enter,
        KeyModifiers::NONE,
    )));
    assert_eq!(decision.await.unwrap(), ApprovalDecision::Allow);
    assert!(app.pending_approvals.is_empty());

    let (reply, decision) = oneshot::channel();
    open_settled_approval(
        &mut app,
        ApprovalPrompt {
            request: bash_request("cargo test"),
            reply,
            source: None,
        },
    );
    app.on_input(Event::Key(KeyEvent::new(KeyCode::Up, KeyModifiers::NONE)));
    assert_eq!(
        app.pending_approvals
            .front()
            .map(|pending| pending.selected),
        Some(ApprovalChoice::Deny)
    );
    app.on_input(Event::Key(KeyEvent::new(
        KeyCode::Enter,
        KeyModifiers::NONE,
    )));
    assert_eq!(decision.await.unwrap(), ApprovalDecision::Deny);
    assert!(app.pending_approvals.is_empty());

    let (reply, decision) = oneshot::channel();
    open_settled_approval(
        &mut app,
        ApprovalPrompt {
            request: bash_request("cargo test"),
            reply,
            source: None,
        },
    );
    app.on_input(Event::Key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE)));
    assert_eq!(
        app.pending_approvals
            .front()
            .map(|pending| pending.selected),
        Some(ApprovalChoice::AllowSession)
    );
    app.on_input(Event::Key(KeyEvent::new(
        KeyCode::Char('n'),
        KeyModifiers::NONE,
    )));
    assert_eq!(decision.await.unwrap(), ApprovalDecision::Deny);
    assert!(app.pending_approvals.is_empty());
}

#[test]
fn approval_modes_cycle_safely() {
    assert_eq!(ApprovalMode::Manual.next(), ApprovalMode::Auto);
    assert_eq!(ApprovalMode::Auto.next(), ApprovalMode::Yolo);
    assert_eq!(ApprovalMode::Yolo.next(), ApprovalMode::Plan);
    assert_eq!(ApprovalMode::Plan.next(), ApprovalMode::Manual);
}

#[tokio::test]
async fn mode_palette_includes_yolo_and_selects_it() {
    let mut app = auth_test_app(None);
    app.mode_editable = true;
    app.open_mode_palette();
    let palette = app.palette.as_ref().expect("mode palette");
    assert_eq!(palette.items.len(), 4);
    assert!(palette.items.iter().all(|item| item.value != "readonly"));
    let index = palette
        .items
        .iter()
        .position(|item| item.value == "yolo")
        .expect("yolo mode in palette");
    app.palette.as_mut().expect("mode palette").selected = index;
    app.select_palette();
    assert_eq!(app.mode_state.get(), ApprovalMode::Yolo);
    assert_eq!(app.mode, "yolo");
}

#[tokio::test]
async fn mode_cycle_and_palette_work_while_run_is_active() {
    let mut app = auth_test_app(None);
    app.mode_editable = true;
    app.active = true;
    app.on_input(Event::Key(KeyEvent::new(
        KeyCode::BackTab,
        KeyModifiers::SHIFT,
    )));
    assert_eq!(app.mode_state.get(), ApprovalMode::Auto);
    assert_eq!(app.mode, "auto");

    app.run_command("/mode");
    assert_eq!(
        app.palette.as_ref().map(|palette| palette.kind),
        Some(PaletteKind::Modes)
    );
}

#[tokio::test]
async fn mode_switch_re_evaluates_pending_approval_prompt() {
    let mode = ModeState::new(ApprovalMode::Manual);
    let (approver, mut rx) = approval_channel(mode.clone(), SessionGrants::default());
    let task = tokio::spawn(async move {
        approver
            .approve(request(ToolTier::Write), CancellationToken::new())
            .await
    });
    let _prompt = rx.recv().await.expect("approval prompt");
    mode.set(ApprovalMode::Auto);
    let decision = task.await.unwrap();
    assert_eq!(decision.decision, ApprovalDecision::Allow);
    assert!(rx.try_recv().is_err());
}

#[tokio::test]
async fn mode_cycle_while_approval_pending_revokes_the_card() {
    let mut app = auth_test_app(None);
    app.mode_editable = true;
    app.active = true;
    let (reply, decision) = oneshot::channel();
    open_settled_approval(
        &mut app,
        ApprovalPrompt {
            request: request(ToolTier::Write),
            reply,
            source: None,
        },
    );
    assert_eq!(app.state, "approval");
    app.on_input(Event::Key(KeyEvent::new(
        KeyCode::BackTab,
        KeyModifiers::SHIFT,
    )));
    assert_eq!(app.mode_state.get(), ApprovalMode::Auto);
    assert!(app.pending_approvals.is_empty());
    assert_eq!(app.state, "running");
    assert!(decision.await.is_err());
}

#[tokio::test]
async fn yolo_mode_bypasses_prompts_but_honors_deny_rules() {
    let rules = RuleStore::default();
    rules.add_user(RuleEffect::Deny, "Bash(rm -rf /*)").unwrap();
    rules.add_user(RuleEffect::Ask, "Bash(git push:*)").unwrap();
    let mode = ModeState::new(ApprovalMode::Manual);
    let (approver, mut rx) = approval_channel_with(
        mode.clone(),
        SessionGrants::default(),
        rules,
        BlockedActions::default(),
        None,
    );
    mode.set(ApprovalMode::Yolo);
    assert_eq!(
        approver.system_instruction().map(str::to_string),
        Some(YOLO_MODE_INSTRUCTION.to_string())
    );
    let decision = approver
        .approve(bash_request("cargo test"), CancellationToken::new())
        .await;
    assert_eq!(decision.decision, ApprovalDecision::Allow);
    let decision = approver
        .approve(
            bash_request("git push origin main"),
            CancellationToken::new(),
        )
        .await;
    assert_eq!(decision.decision, ApprovalDecision::Allow);
    let decision = approver
        .approve(bash_request("rm -rf /tmp/x"), CancellationToken::new())
        .await;
    assert_eq!(decision.decision, ApprovalDecision::Deny);
    assert!(rx.try_recv().is_err());
}

#[tokio::test]
async fn plan_mode_denies_writes_but_allows_the_plan_tool() {
    let (approver, mut rx) =
        approval_channel(ModeState::new(ApprovalMode::Plan), SessionGrants::default());
    assert_eq!(
        approver.system_instruction().map(str::to_string),
        Some(tcode_core::PLAN_MODE_INSTRUCTION.to_string())
    );
    let decision = approver
        .approve(request(ToolTier::Write), CancellationToken::new())
        .await;
    assert_eq!(decision.decision, ApprovalDecision::Deny);
    let mut plan_request = request(ToolTier::Write);
    plan_request.tool = "plan".to_string();
    let decision = approver
        .approve(plan_request, CancellationToken::new())
        .await;
    assert_eq!(decision.decision, ApprovalDecision::Allow);
    let decision = approver
        .approve(request(ToolTier::Exec), CancellationToken::new())
        .await;
    assert_eq!(decision.decision, ApprovalDecision::Deny);
    assert!(rx.try_recv().is_err());
}

#[tokio::test]
async fn auto_allows_writes_and_safe_dev_commands() {
    let (approver, mut rx) =
        approval_channel(ModeState::new(ApprovalMode::Auto), SessionGrants::default());
    let decision = approver
        .approve(request(ToolTier::Write), CancellationToken::new())
        .await;
    assert_eq!(decision.decision, ApprovalDecision::Allow);
    let decision = approver
        .approve(bash_request("cargo test"), CancellationToken::new())
        .await;
    assert_eq!(decision.decision, ApprovalDecision::Allow);
    assert!(rx.try_recv().is_err());
}

#[tokio::test]
async fn auto_denies_risky_commands_without_a_prompt() {
    let (approver, mut rx) =
        approval_channel(ModeState::new(ApprovalMode::Auto), SessionGrants::default());
    let decision = approver
        .approve(
            bash_request("git push origin main"),
            CancellationToken::new(),
        )
        .await;
    assert_eq!(decision.decision, ApprovalDecision::Deny);
    assert!(decision.reason.unwrap().contains("reviewer unavailable"));
    assert!(rx.try_recv().is_err());
}

#[tokio::test]
async fn session_grant_skips_the_repeated_prompt() {
    let grants = SessionGrants::default();
    grants.insert("bash:cargo test");
    let (approver, mut rx) = approval_channel(ModeState::new(ApprovalMode::Manual), grants);
    let decision = approver
        .approve(bash_request("cargo test"), CancellationToken::new())
        .await;
    assert_eq!(decision.decision, ApprovalDecision::Allow);
    assert!(rx.try_recv().is_err());
}

#[tokio::test]
async fn read_is_allowed_without_a_prompt() {
    let (approver, mut rx) = approval_channel(
        ModeState::new(ApprovalMode::Manual),
        SessionGrants::default(),
    );
    let decision = approver
        .approve(request(ToolTier::Read), CancellationToken::new())
        .await;
    assert_eq!(decision.decision, ApprovalDecision::Allow);
    assert!(rx.try_recv().is_err());
}

#[tokio::test]
async fn write_waits_for_the_ui_decision() {
    let (approver, mut rx) = approval_channel(
        ModeState::new(ApprovalMode::Manual),
        SessionGrants::default(),
    );
    let task = tokio::spawn(async move {
        approver
            .approve(request(ToolTier::Write), CancellationToken::new())
            .await
    });
    let prompt = rx.recv().await.expect("approval prompt");
    prompt.reply.send(ApprovalDecision::Allow).unwrap();
    assert_eq!(task.await.unwrap().decision, ApprovalDecision::Allow);
}

#[tokio::test]
async fn rules_allow_deny_and_ask_before_mode_logic() {
    let rules = RuleStore::default();
    rules
        .add_user(RuleEffect::Allow, "Bash(git push:*)")
        .unwrap();
    let (approver, mut rx) = approval_channel_with(
        ModeState::new(ApprovalMode::Manual),
        SessionGrants::default(),
        rules,
        BlockedActions::default(),
        None,
    );
    let decision = approver
        .approve(
            bash_request("git push origin main"),
            CancellationToken::new(),
        )
        .await;
    assert_eq!(decision.decision, ApprovalDecision::Allow);
    assert!(rx.try_recv().is_err());

    let denied = RuleStore::default();
    denied
        .add_user(RuleEffect::Deny, "Bash(cargo test:*)")
        .unwrap();
    let (approver, mut rx) = approval_channel_with(
        ModeState::new(ApprovalMode::Auto),
        SessionGrants::default(),
        denied,
        BlockedActions::default(),
        None,
    );
    let decision = approver
        .approve(bash_request("cargo test"), CancellationToken::new())
        .await;
    assert_eq!(decision.decision, ApprovalDecision::Deny);
    assert!(rx.try_recv().is_err());

    let ask = RuleStore::default();
    ask.add_user(RuleEffect::Ask, "Bash(cargo test:*)").unwrap();
    let (approver, mut rx) = approval_channel_with(
        ModeState::new(ApprovalMode::Auto),
        SessionGrants::default(),
        ask,
        BlockedActions::default(),
        None,
    );
    let task = tokio::spawn(async move {
        approver
            .approve(bash_request("cargo test"), CancellationToken::new())
            .await
    });
    let prompt = rx.recv().await.expect("ask rule prompt");
    prompt.reply.send(ApprovalDecision::Deny).unwrap();
    assert_eq!(task.await.unwrap().decision, ApprovalDecision::Deny);
}

#[tokio::test]
async fn restrictive_mode_beats_an_ask_rule() {
    let rules = RuleStore::default();
    rules
        .add_user(RuleEffect::Ask, "Bash(python3 -c *)")
        .unwrap();
    let (approver, mut rx) = approval_channel_with(
        ModeState::new(ApprovalMode::Plan),
        SessionGrants::default(),
        rules,
        BlockedActions::default(),
        None,
    );
    let decision = approver
        .approve(
            bash_request("python3 -c 'print(1)'"),
            CancellationToken::new(),
        )
        .await;
    assert_eq!(decision.decision, ApprovalDecision::Deny);
    assert!(rx.try_recv().is_err());
}

#[tokio::test]
async fn reviewer_can_allow_without_a_prompt() {
    let usage = Usage {
        input: 12,
        output: 3,
        ..Usage::default()
    };
    let mut outcome = ReviewOutcome::allow("safe local script");
    outcome.usage = Some(usage);
    let (approver, mut rx) = approval_channel_with(
        ModeState::new(ApprovalMode::Auto),
        SessionGrants::default(),
        RuleStore::default(),
        BlockedActions::default(),
        Some(reviewer(outcome, Duration::ZERO)),
    );
    let decision = approver
        .approve(
            with_context(bash_request("python3 -c 'print(1)'")),
            CancellationToken::new(),
        )
        .await;
    assert_eq!(decision.decision, ApprovalDecision::Allow);
    assert_eq!(decision.usage.unwrap().input, 12);
    assert!(rx.try_recv().is_err());
}

#[tokio::test]
async fn reviewer_deny_records_the_blocked_action() {
    let blocked = BlockedActions::default();
    let (approver, mut rx) = approval_channel_with(
        ModeState::new(ApprovalMode::Auto),
        SessionGrants::default(),
        RuleStore::default(),
        blocked.clone(),
        Some(reviewer(
            ReviewOutcome::deny("force push is not authorized"),
            Duration::ZERO,
        )),
    );
    let decision = approver
        .approve(
            with_context(bash_request("git push --force origin main")),
            CancellationToken::new(),
        )
        .await;
    assert_eq!(decision.decision, ApprovalDecision::Deny);
    assert!(decision.reason.unwrap().contains("force push"));
    assert!(!blocked.list().is_empty());
    assert!(rx.try_recv().is_err());
}

#[tokio::test]
async fn reviewer_ask_falls_back_to_a_user_prompt() {
    let blocked = BlockedActions::default();
    let (approver, mut rx) = approval_channel_with(
        ModeState::new(ApprovalMode::Auto),
        SessionGrants::default(),
        RuleStore::default(),
        blocked.clone(),
        Some(reviewer(
            ReviewOutcome::ask("needs a human"),
            Duration::ZERO,
        )),
    );
    let task = tokio::spawn(async move {
        approver
            .approve(
                with_context(bash_request("python3 script.py")),
                CancellationToken::new(),
            )
            .await
    });
    let prompt = rx.recv().await.expect("undecided review prompt");
    prompt.reply.send(ApprovalDecision::Allow).unwrap();
    let decision = task.await.unwrap();
    assert_eq!(decision.decision, ApprovalDecision::Allow);
    assert!(blocked.list().is_empty());
}

#[tokio::test]
async fn auto_reviews_protected_writes_without_a_prompt() {
    let mut request = request(ToolTier::Write);
    request.protected = true;
    request.summary = "write AGENTS.md".to_string();
    let (approver, mut rx) = approval_channel_with(
        ModeState::new(ApprovalMode::Auto),
        SessionGrants::default(),
        RuleStore::default(),
        BlockedActions::default(),
        Some(reviewer(
            ReviewOutcome::allow("requested instruction update"),
            Duration::ZERO,
        )),
    );
    let decision = approver
        .approve(with_context(request), CancellationToken::new())
        .await;
    assert_eq!(decision.decision, ApprovalDecision::Allow);
    assert!(rx.try_recv().is_err());
}

#[tokio::test]
async fn slow_review_allows_without_showing_a_prompt() {
    let (approver, mut rx) = approval_channel_with(
        ModeState::new(ApprovalMode::Auto),
        SessionGrants::default(),
        RuleStore::default(),
        BlockedActions::default(),
        Some(reviewer(
            ReviewOutcome::allow("safe"),
            Duration::from_millis(300),
        )),
    );
    let decision = approver
        .approve(
            with_context(bash_request("python3 script.py")),
            CancellationToken::new(),
        )
        .await;
    assert_eq!(decision.decision, ApprovalDecision::Allow);
    assert!(rx.try_recv().is_err());
}

#[tokio::test]
async fn approval_queue_keeps_side_fork_prompts_when_main_run_finishes() {
    let mut app = auth_test_app(None);
    let (main_reply, main_decision) = oneshot::channel();
    open_settled_approval(
        &mut app,
        ApprovalPrompt {
            request: bash_request("cargo test"),
            reply: main_reply,
            source: None,
        },
    );
    let (btw_reply, btw_decision) = oneshot::channel();
    open_settled_approval(
        &mut app,
        ApprovalPrompt {
            request: bash_request("cargo build"),
            reply: btw_reply,
            source: Some("btw".to_string()),
        },
    );
    assert_eq!(app.pending_approvals.len(), 2);
    app.on_event(AgentEvent::RunFinished {
        reason: RunEnd::Completed,
    });
    assert_eq!(main_decision.await.unwrap(), ApprovalDecision::Deny);
    {
        let front = app
            .pending_approvals
            .front()
            .expect("side fork approval stays queued");
        assert_eq!(front.prompt.source.as_deref(), Some("btw"));
        assert_eq!(front.prompt.request.summary, "bash: cargo build");
    }
    app.on_input(Event::Key(KeyEvent::new(
        KeyCode::Enter,
        KeyModifiers::NONE,
    )));
    assert_eq!(btw_decision.await.unwrap(), ApprovalDecision::Allow);
    assert!(app.pending_approvals.is_empty());
}

#[tokio::test]
async fn mode_and_reasoning_visibility_persist_to_user_config() {
    let path = temp_config_file("mode-visibility");
    let mut app = auth_test_app(None);
    app.mode_editable = true;
    app.config_path = Some(path.clone());

    app.set_mode(ApprovalMode::Plan);
    assert_eq!(app.mode_state.get(), ApprovalMode::Plan);
    let text = std::fs::read_to_string(&path).unwrap();
    assert!(text.contains("mode = \"plan\""), "{text}");
    assert!(!text.contains("variant"), "{text}");
    assert!(!text.contains("thinking"), "{text}");
    assert!(!text.contains("provider"), "{text}");

    app.run_command("/thinking hide");
    assert!(!app.show_reasoning);
    let text = std::fs::read_to_string(&path).unwrap();
    assert!(text.contains("mode = \"plan\""), "{text}");
    assert!(text.contains("show_reasoning = false"), "{text}");
    assert!(!text.contains("variant"), "{text}");

    app.run_command("/thinking show");
    assert!(app.show_reasoning);
    let text = std::fs::read_to_string(&path).unwrap();
    assert!(text.contains("show_reasoning = true"), "{text}");

    app.set_mode(ApprovalMode::Manual);
    let text = std::fs::read_to_string(&path).unwrap();
    assert!(text.contains("mode = \"manual\""), "{text}");
    assert!(text.contains("show_reasoning = true"), "{text}");

    let _ = std::fs::remove_dir_all(path.parent().unwrap());
}

fn key(app: &mut App, code: KeyCode) {
    app.on_input(Event::Key(KeyEvent::new(code, KeyModifiers::NONE)));
}

fn type_text(app: &mut App, text: &str) {
    for ch in text.chars() {
        key(app, KeyCode::Char(ch));
    }
}

fn end_typing_guard(app: &mut App) {
    assert!(app.typing_guard_until.is_some());
    app.typing_guard_until = Some(Instant::now());
    app.expire_typing_guard();
    assert!(app.typing_guard_until.is_none());
}

#[tokio::test]
async fn typing_when_a_permission_card_opens_does_not_answer_it() {
    let mut app = auth_test_app(None);
    type_text(&mut app, "m");
    let (reply, mut decision) = oneshot::channel();
    app.on_approval(ApprovalPrompt {
        request: bash_request("cargo test"),
        reply,
        source: None,
    });
    type_text(&mut app, "ay An");
    key(&mut app, KeyCode::Enter);
    assert!(decision.try_recv().is_err());
    assert_eq!(app.pending_approvals.len(), 1);
    assert_eq!(app.input, "may An");
    let screen = render_screen(&mut app, 90, 24).join("\n");
    assert!(screen.contains("typing goes to your draft"), "{screen}");

    end_typing_guard(&mut app);
    key(&mut app, KeyCode::Char('y'));
    assert_eq!(decision.await.unwrap(), ApprovalDecision::Allow);
    assert_eq!(app.input, "may An");
}

#[tokio::test]
async fn paused_draft_still_guards_a_new_permission_card() {
    let mut app = auth_test_app(None);
    app.input = "half a thought".to_string();
    app.cursor = app.input.len();
    let (reply, mut decision) = oneshot::channel();
    app.on_approval(ApprovalPrompt {
        request: bash_request("cargo test"),
        reply,
        source: None,
    });
    type_text(&mut app, "y");
    assert!(decision.try_recv().is_err());
    key(&mut app, KeyCode::Esc);
    assert_eq!(decision.await.unwrap(), ApprovalDecision::Deny);
}

#[tokio::test]
async fn typing_after_sending_a_prompt_does_not_answer_the_card() {
    let mut app = auth_test_app(None);
    type_text(&mut app, "run");
    key(&mut app, KeyCode::Enter);
    let (reply, decision) = oneshot::channel();
    app.on_approval(ApprovalPrompt {
        request: bash_request("cargo test"),
        reply,
        source: None,
    });
    // A sentence started right after Enter belongs to the draft.
    type_text(&mut app, "y");
    assert_eq!(app.input, "y");
    end_typing_guard(&mut app);
    // So does one whose first letter is no shortcut of the card.
    type_text(&mut app, "may");
    assert_eq!(app.input, "ymay");
    assert_eq!(app.pending_approvals.len(), 1);
    end_typing_guard(&mut app);
    key(&mut app, KeyCode::Char('y'));
    assert_eq!(decision.await.unwrap(), ApprovalDecision::Allow);
}

#[tokio::test]
async fn typing_when_the_plan_opens_neither_approves_nor_discards_it() {
    let mut app = auth_test_app(None);
    type_text(&mut app, "a");
    app.plan_modal = Some(PlanModal {
        path: PathBuf::from("plan.md"),
        content: "1. step".to_string(),
        scroll_back: 0,
        comments: Vec::new(),
        typing_comment: false,
        comment_input: String::new(),
    });
    app.arm_typing_guard();
    type_text(&mut app, "dyrx");
    key(&mut app, KeyCode::Enter);
    assert!(app.plan_modal.is_some());
    assert!(!app.active);
    assert_eq!(app.input, "adyrx");
    end_typing_guard(&mut app);
    key(&mut app, KeyCode::Char('a'));
    assert!(app.plan_modal.as_ref().unwrap().typing_comment);
}

#[tokio::test]
async fn long_permission_body_scrolls_and_keeps_the_risk_line() {
    let mut app = auth_test_app(None);
    let command = (1..=40)
        .map(|line| format!("echo row-{line};"))
        .collect::<Vec<_>>()
        .join("\n");
    let (reply, _decision) = oneshot::channel();
    app.on_approval(ApprovalPrompt {
        request: bash_request(&command),
        reply,
        source: None,
    });
    let screen = render_screen(&mut app, 90, 24).join("\n");
    assert!(screen.contains("row-1;"), "{screen}");
    assert!(!screen.contains("row-40;"), "{screen}");
    assert!(screen.contains("more lines · PgDn"), "{screen}");
    assert!(screen.contains("risk: Confirm"), "{screen}");

    key(&mut app, KeyCode::PageDown);
    let screen = render_screen(&mut app, 90, 24).join("\n");
    assert!(screen.contains("… 10 lines above"), "{screen}");

    key(&mut app, KeyCode::End);
    let screen = render_screen(&mut app, 90, 24).join("\n");
    assert!(screen.contains("row-40;"), "{screen}");
    assert!(screen.contains("lines above · PgUp"), "{screen}");
    assert!(screen.contains("risk: Confirm"), "{screen}");

    key(&mut app, KeyCode::Home);
    let screen = render_screen(&mut app, 90, 24).join("\n");
    assert!(screen.contains("row-1;"), "{screen}");
}
