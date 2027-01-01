//! CLI tests.

use super::*;
use serde_json::json;
use tilde_core::{
    ApprovalDecision, ProviderEvent, ReviewContext, ReviewOutcome, StopReason, Usage,
};
use tokio_util::sync::CancellationToken;

#[test]
fn help_groups_options_by_heading() {
    use clap::CommandFactory;
    let help = Args::command().render_help().to_string();
    for heading in [
        "Prompt & session:",
        "Model & provider:",
        "Approval & sandbox:",
        "Tools & context:",
        "Limits & logging:",
        "Debug & maintenance:",
    ] {
        assert!(help.contains(heading), "missing {heading} in:\n{help}");
    }
}

#[test]
fn bare_tilde_defaults_to_tui_only_in_a_terminal() {
    let args = Args::parse_from(["tilde", "--provider", "mock"]);
    assert!(defaults_to_tui(&args, true));
    assert!(!defaults_to_tui(&args, false));
    let args = Args::parse_from(["tilde", "-p", "hello"]);
    assert!(!defaults_to_tui(&args, true));
    let args = Args::parse_from(["tilde", "--list-models"]);
    assert!(!defaults_to_tui(&args, true));
    let args = Args::parse_from(["tilde", "auth", "login"]);
    assert!(!defaults_to_tui(&args, true));
}

#[test]
fn prompt_files_resolve_with_cli_override_and_append() {
    let files = tilde_core::PromptFiles {
        system: Some("file base".to_string()),
        append: Some("file append".to_string()),
    };
    assert_eq!(
        resolve_system_prompt_with(Some("cli base"), files.clone()),
        (
            Some("cli base".to_string()),
            Some("file append".to_string())
        )
    );
    assert_eq!(
        resolve_system_prompt_with(None, files),
        (
            Some("file base".to_string()),
            Some("file append".to_string())
        )
    );
}

#[test]
fn plan_prompt_is_appended_to_base_system() {
    assert_eq!(
        plan_system_prompt(Some("base"), false),
        Some("base".to_string())
    );
    let planned = plan_system_prompt(Some("base"), true).expect("plan prompt");
    assert!(planned.starts_with("base"));
    assert!(planned.contains("PLAN MODE"));
    let default_planned = plan_system_prompt(None, true).expect("default plan prompt");
    assert!(default_planned.starts_with(tilde_core::base_system_prompt(None)));
    assert!(default_planned.contains("PLAN MODE"));
    assert_eq!(plan_system_prompt(None, false), None);
}

#[test]
fn stale_configured_variant_falls_back_but_cli_variant_errors() {
    let effort = |selection: ReasoningSelection| selection.effort;
    assert_eq!(
        effort(
            resolve_reasoning(
                "deepseek",
                "deepseek-flash",
                Some("bogus".to_string()),
                false,
                Some("high".to_string()),
                None,
            )
            .unwrap()
        ),
        Some("high".to_string())
    );
    assert_eq!(
        effort(
            resolve_reasoning(
                "deepseek",
                "deepseek-flash",
                Some("bogus".to_string()),
                false,
                None,
                None,
            )
            .unwrap()
        ),
        None
    );
    assert!(resolve_reasoning(
        "deepseek",
        "deepseek-flash",
        Some("bogus".to_string()),
        true,
        None,
        None,
    )
    .is_err());
    assert_eq!(
        effort(
            resolve_reasoning(
                "deepseek",
                "deepseek-flash",
                Some("max".to_string()),
                false,
                Some("low".to_string()),
                None,
            )
            .unwrap()
        ),
        Some("max".to_string())
    );
    assert_eq!(
        effort(
            resolve_reasoning(
                "deepseek",
                "deepseek-flash",
                None,
                false,
                Some("bogus".to_string()),
                None,
            )
            .unwrap()
        ),
        None
    );
}

#[test]
fn thinking_toggle_applies_over_variant_selection() {
    let selection = resolve_reasoning(
        "deepseek",
        "deepseek-flash",
        Some("high".to_string()),
        false,
        None,
        Some(false),
    )
    .unwrap();
    assert_eq!(selection.effort.as_deref(), Some("off"));
    assert_eq!(selection.last_level.as_deref(), Some("high"));

    let selection = resolve_reasoning(
        "deepseek",
        "deepseek-flash",
        Some("off".to_string()),
        false,
        Some("low".to_string()),
        Some(true),
    )
    .unwrap();
    assert_eq!(selection.effort.as_deref(), Some("low"));
    assert_eq!(selection.last_level.as_deref(), Some("low"));

    let selection = resolve_reasoning(
        "deepseek",
        "deepseek-flash",
        Some("off".to_string()),
        false,
        None,
        Some(true),
    )
    .unwrap();
    assert_eq!(selection.effort.as_deref(), Some("high"));

    let selection = resolve_reasoning(
        "mock",
        "mock-model",
        None,
        false,
        Some("high".to_string()),
        Some(false),
    )
    .unwrap();
    assert_eq!(selection.effort.as_deref(), Some("off"));
}

#[test]
fn cli_flags_outrank_config_thinking() {
    let config = LoadedConfig {
        user: tilde_core::FileConfig {
            provider: Some("deepseek".to_string()),
            variant: Some("high".to_string()),
            thinking: Some(false),
            ..Default::default()
        },
        ..Default::default()
    };
    let args = Args::parse_from(["tilde", "--variant", "max"]);
    assert_eq!(configured_thinking(&args, &config, "deepseek"), None);
    let args = Args::parse_from(["tilde", "--thinking", "off"]);
    assert_eq!(configured_thinking(&args, &config, "deepseek"), Some(false));
    let args = Args::parse_from(["tilde", "--thinking", "off", "--variant", "max"]);
    assert_eq!(configured_thinking(&args, &config, "deepseek"), Some(false));
    let args = Args::parse_from(["tilde", "--tui"]);
    assert_eq!(configured_thinking(&args, &config, "deepseek"), Some(false));
}

#[test]
fn project_variant_keeps_saved_thinking_disabled() {
    let config = LoadedConfig {
        user: tilde_core::FileConfig {
            provider: Some("deepseek".to_string()),
            thinking: Some(false),
            ..Default::default()
        },
        project: tilde_core::FileConfig {
            variant: Some("max".to_string()),
            ..Default::default()
        },
        ..Default::default()
    };
    let args = Args::parse_from(["tilde", "--tui"]);
    assert_eq!(configured_thinking(&args, &config, "deepseek"), Some(false));
}

#[test]
fn fireworks_provider_defaults_to_auto_and_accepts_base_url_override() {
    let config = LoadedConfig::default();
    let args = Args::parse_from(["tilde", "--provider", "fireworks"]);
    let settings = provider_settings(&args, &config, "fireworks", None).unwrap();
    assert_eq!(settings.kind, "fireworks");
    assert_eq!(settings.model, "auto");
    assert_eq!(settings.base_url, "https://api.fireworks.ai/inference/v1");
    assert_eq!(settings.api_key_env, "FIREWORKS_API_KEY");

    let args = Args::parse_from([
        "tilde",
        "--provider",
        "fireworks",
        "--base-url",
        "https://us.api.fireworks.ai/inference/v1",
    ]);
    let settings = provider_settings(&args, &config, "fireworks", Some("glm-latest")).unwrap();
    assert_eq!(settings.model, "glm-latest");
    assert_eq!(
        settings.base_url,
        "https://us.api.fireworks.ai/inference/v1"
    );
}

#[test]
fn saved_mode_restores_only_for_tui_and_cli_flags_win() {
    let mut config = LoadedConfig {
        user: tilde_core::FileConfig {
            mode: Some("manual".to_string()),
            ..Default::default()
        },
        ..Default::default()
    };
    let args = Args::parse_from(["tilde", "--tui"]);
    assert_eq!(
        resolve_initial_mode(&args, &config),
        ("manual", ApprovalMode::Manual)
    );
    let args = Args::parse_from(["tilde", "-p", "hi"]);
    assert_eq!(
        resolve_initial_mode(&args, &config),
        ("manual", ApprovalMode::Manual)
    );

    config.user.mode = Some("yolo".to_string());
    let args = Args::parse_from(["tilde", "--tui"]);
    assert_eq!(
        resolve_initial_mode(&args, &config),
        ("yolo", ApprovalMode::Yolo)
    );
    let args = Args::parse_from(["tilde", "-p", "hi"]);
    assert_eq!(
        resolve_initial_mode(&args, &config),
        ("manual", ApprovalMode::Manual)
    );
    let args = Args::parse_from(["tilde", "--tui", "--auto"]);
    assert_eq!(
        resolve_initial_mode(&args, &config),
        ("auto", ApprovalMode::Auto)
    );
    let args = Args::parse_from(["tilde", "--tui", "--manual"]);
    assert_eq!(
        resolve_initial_mode(&args, &config),
        ("manual", ApprovalMode::Manual)
    );

    config.user.mode = Some("plan".to_string());
    let args = Args::parse_from(["tilde", "--tui"]);
    assert_eq!(
        resolve_initial_mode(&args, &config),
        ("plan", ApprovalMode::Plan)
    );
}

fn exec(command: &str) -> ApprovalRequest {
    ApprovalRequest {
        tool: "bash".to_string(),
        tier: ToolTier::Exec,
        args: json!({"command": command}),
        summary: format!("bash: {command}"),
        risk: tilde_core::RiskLevel::Confirm,
        protected: false,
        context: Some(Arc::new(ReviewContext {
            user_messages: vec!["run it".to_string()],
            recent_actions: Vec::new(),
            project: None,
            cwd: PathBuf::from("/tmp"),
        })),
    }
}

struct FixedReviewer(ReviewOutcome);

#[async_trait::async_trait]
impl ActionReviewer for FixedReviewer {
    async fn review(
        &self,
        _request: &ApprovalRequest,
        _cancel: tokio_util::sync::CancellationToken,
    ) -> ReviewOutcome {
        self.0.clone()
    }
}

fn approver(rules: RuleStore, outcome: Option<ReviewOutcome>) -> AutoApprover {
    AutoApprover {
        rules,
        reviewer: outcome
            .map(|outcome| Arc::new(FixedReviewer(outcome)) as Arc<dyn ActionReviewer>),
        cwd: std::path::PathBuf::from("/tmp"),
    }
}

#[tokio::test]
async fn allow_rule_permits_a_risky_command() {
    let rules = RuleStore::default();
    rules
        .add_user(RuleEffect::Allow, "Bash(git push:*)")
        .unwrap();
    let outcome = approver(rules, None)
        .approve(exec("git push origin main"), CancellationToken::new())
        .await;
    assert_eq!(outcome.decision, ApprovalDecision::Allow);
}

#[tokio::test]
async fn ask_rule_denies_in_headless_mode() {
    let rules = RuleStore::default();
    rules.add_user(RuleEffect::Ask, "Bash(*:*)").unwrap();
    let outcome = approver(rules, None)
        .approve(exec("python3 -c 'print(1)'"), CancellationToken::new())
        .await;
    assert_eq!(outcome.decision, ApprovalDecision::Deny);
}

#[tokio::test]
async fn reviewer_allow_is_used_and_usage_is_returned() {
    let mut review = ReviewOutcome::allow("safe");
    review.usage = Some(Usage {
        input: 7,
        output: 2,
        ..Usage::default()
    });
    let outcome = approver(RuleStore::default(), Some(review))
        .approve(exec("python3 -c 'print(1)'"), CancellationToken::new())
        .await;
    assert_eq!(outcome.decision, ApprovalDecision::Allow);
    assert_eq!(outcome.usage.unwrap().input, 7);
}

#[tokio::test]
async fn reviewer_ask_or_deny_fails_closed() {
    let outcome = approver(
        RuleStore::default(),
        Some(ReviewOutcome::ask("needs a human")),
    )
    .approve(exec("python3 -c 'print(1)'"), CancellationToken::new())
    .await;
    assert_eq!(outcome.decision, ApprovalDecision::Deny);
    assert!(outcome.reason.unwrap().contains("needs a human"));
}

#[tokio::test]
async fn workspace_cd_chain_is_allowed_without_reviewer() {
    let outcome = approver(RuleStore::default(), None)
        .approve(
            exec("cd /tmp && ls -la && cat README.md"),
            CancellationToken::new(),
        )
        .await;
    assert_eq!(outcome.decision, ApprovalDecision::Allow);
    let outcome = approver(RuleStore::default(), None)
        .approve(exec("cd /tmp && ls -la"), CancellationToken::new())
        .await;
    assert_eq!(outcome.decision, ApprovalDecision::Allow);
    let outcome = approver(RuleStore::default(), None)
        .approve(exec("cd /etc && ls -la"), CancellationToken::new())
        .await;
    assert_eq!(outcome.decision, ApprovalDecision::Deny);
    let outcome = approver(RuleStore::default(), None)
        .approve(exec("cd /etc && touch proof"), CancellationToken::new())
        .await;
    assert_eq!(outcome.decision, ApprovalDecision::Deny);
}

#[tokio::test]
async fn protected_write_is_not_approved_by_an_allow_rule() {
    let rules = RuleStore::default();
    rules
        .add_user(RuleEffect::Allow, "Write(AGENTS.md)")
        .unwrap();
    let mut request = exec("true");
    request.tool = "write".to_string();
    request.tier = ToolTier::Write;
    request.args = json!({"path": "AGENTS.md"});
    request.protected = true;
    let outcome = approver(rules, None)
        .approve(request, CancellationToken::new())
        .await;
    assert_eq!(outcome.decision, ApprovalDecision::Deny);

    let mut request = exec("true");
    request.tool = "write".to_string();
    request.tier = ToolTier::Write;
    request.args = json!({"path": "AGENTS.md"});
    request.protected = true;
    let outcome = approver(
        RuleStore::default(),
        Some(ReviewOutcome::allow("requested instruction update")),
    )
    .approve(request, CancellationToken::new())
    .await;
    assert_eq!(outcome.decision, ApprovalDecision::Allow);
}

#[test]
fn print_output_strips_escape_sequences_and_controls() {
    assert_eq!(
        sanitize_terminal_text("hello\x1b[31mred\x1b[0m\nnext"),
        "hellored\nnext"
    );
    // OSC 52 clipboard write and OSC 8 hyperlink are dropped entirely.
    assert_eq!(sanitize_terminal_text("a\x1b]52;c;c2VjcmV0\x07b"), "ab");
    assert_eq!(
        sanitize_terminal_text("\x1b]8;;https://evil.example\x1b\\link\x1b]8;;\x1b\\"),
        "link"
    );
    // DCS, APC and PM strings are terminated by ST and dropped.
    assert_eq!(sanitize_terminal_text("x\x1bP1;2payload\x1b\\y"), "xy");
    assert_eq!(sanitize_terminal_text("x\x1b_payload\x1b\\y"), "xy");
    // Bare control bytes vanish; CR overwrites the buffered line.
    assert_eq!(sanitize_terminal_text("a\x07\x08\x7fb"), "ab");
    assert_eq!(sanitize_terminal_text("progress 10%\rfinal"), "final");
    assert_eq!(sanitize_terminal_text("keep\nold\rnew"), "keep\nnew");
    assert_eq!(sanitize_terminal_text("a\tb"), "a       b");
    assert_eq!(sanitize_terminal_text("\u{9b}31mred"), "31mred");
}

fn goal_test_setup(provider: Arc<dyn Provider>, dir: &Path) -> RunSetup {
    RunSetup {
        provider,
        provider_kind: "mock".to_string(),
        config: AgentConfig::default(),
        tools: Arc::new(tilde_tools::default_registry_with_sandbox_search_jobs(
            None, false, None,
        )),
        approver: Arc::new(ApprovalPolicy::AllowAll),
        tool_context: ToolContext::new(dir, &[]).unwrap(),
        session: None,
        messages: Vec::new(),
        sandbox_label: "none".to_string(),
        job_manager: Arc::new(JobManager::new(None)),
        subagent_manager: Arc::new(SubagentManager::new()),
        sessionless_root: None,
        last_thinking_variant: None,
        mcp: Arc::new(tilde_tools::mcp::McpRuntime::new()),
    }
}

fn cli_text_script(text: &str) -> Vec<ProviderEvent> {
    vec![
        ProviderEvent::Text(text.into()),
        ProviderEvent::Done {
            stop: StopReason::Stop,
        },
    ]
}

#[test]
fn goal_cli_flags_parse_and_validate_requires() {
    let args = Args::parse_from(["tilde", "--goal", "ship it", "--goal-budget", "100"]);
    assert_eq!(args.goal.as_deref(), Some("ship it"));
    assert_eq!(args.goal_budget, Some(100));
    assert!(Args::try_parse_from(["tilde", "--goal-budget", "10"]).is_err());
}

#[tokio::test]
async fn print_mode_waits_for_goal_completion_and_returns_success() {
    let provider = Arc::new(tilde_providers::ScriptedProvider::new(vec![
        cli_text_script("starting"),
        vec![
            ProviderEvent::ToolCallDelta {
                index: 0,
                id: Some(Arc::from("goal-1")),
                name: Some(Arc::from("goal")),
                arguments: Arc::from(r#"{"op":"complete","evidence":"tests passed"}"#),
            },
            ProviderEvent::Done {
                stop: StopReason::Stop,
            },
        ],
        cli_text_script("verified done"),
    ]));
    let dir = std::env::temp_dir().join(format!(
        "tilde-cli-goal-success-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let setup = goal_test_setup(provider.clone(), &dir);
    let code = print_mode(
        setup,
        "go".to_string(),
        false,
        Vec::new(),
        Some(("ship it".to_string(), Some(1_000))),
    )
    .await
    .unwrap();
    assert_eq!(code, ExitCode::SUCCESS);
    assert_eq!(provider.requests().len(), 3);
    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test]
async fn print_mode_returns_failure_for_budget_limited_goal() {
    let provider = Arc::new(tilde_providers::ScriptedProvider::new(vec![
        vec![
            ProviderEvent::Usage(Usage {
                input: 50,
                output: 1,
                ..Usage::default()
            }),
            ProviderEvent::Text("working".into()),
            ProviderEvent::Done {
                stop: StopReason::Stop,
            },
        ],
        cli_text_script("wrapped up"),
        cli_text_script("user prompt done"),
    ]));
    let dir = std::env::temp_dir().join(format!(
        "tilde-cli-goal-budget-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let setup = goal_test_setup(provider.clone(), &dir);
    let code = print_mode(
        setup,
        "go".to_string(),
        false,
        Vec::new(),
        Some(("stay within budget".to_string(), Some(20))),
    )
    .await
    .unwrap();
    assert_eq!(code, ExitCode::FAILURE);
    assert_eq!(provider.requests().len(), 3);
    assert!(provider.requests()[1]
        .messages
        .iter()
        .any(|message| { message.kind == Some(tilde_core::MessageKind::GoalBudgetLimit) }));
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn print_sanitizer_carries_escape_sequences_across_deltas() {
    let mut sanitizer = TerminalSanitizer::default();
    assert_eq!(sanitizer.push_str("start\x1b"), "start");
    assert_eq!(sanitizer.push_str("[31m"), "");
    assert_eq!(sanitizer.push_str("red\x1b]52;c;"), "red");
    assert_eq!(sanitizer.push_str("c2VjcmV0\x07 end"), " end");
    assert_eq!(sanitizer.push_str("x\x1b]8;;url"), "x");
    assert_eq!(sanitizer.push_str("\x1b\\"), "");
    assert_eq!(sanitizer.push_str("y"), "y");
    // An unterminated trailing escape sequence emits nothing.
    assert_eq!(sanitizer.push_str("z\x1b["), "z");
}

fn os_args(args: &[&str]) -> Vec<std::ffi::OsString> {
    args.iter().map(std::ffi::OsString::from).collect()
}

fn args_text(args: &[std::ffi::OsString]) -> Vec<String> {
    args.iter()
        .map(|arg| arg.to_string_lossy().to_string())
        .collect()
}

#[test]
fn restart_args_keep_flags_and_resume_the_live_session() {
    let args = os_args(&[
        "--provider",
        "deepseek",
        "--model",
        "deepseek-flash",
        "--tui",
        "--resume",
        "/tmp/old.jsonl",
        "--goal",
        "ship it",
        "--allow",
        "Bash(cargo test:*)",
    ]);
    assert_eq!(
        args_text(&restart_args(&args, Some("/tmp/new.jsonl"))),
        [
            "--provider",
            "deepseek",
            "--model",
            "deepseek-flash",
            "--allow",
            "Bash(cargo test:*)",
            "--tui",
            "--resume",
            "/tmp/new.jsonl",
        ]
    );
    // A sessionless TUI restarts without --resume.
    assert_eq!(
        args_text(&restart_args(&args, None)),
        [
            "--provider",
            "deepseek",
            "--model",
            "deepseek-flash",
            "--allow",
            "Bash(cargo test:*)",
            "--tui",
        ]
    );
}

#[test]
fn offline_catalog_options_skip_remote_provider_credentials() {
    let config = LoadedConfig::default();
    let args = Args::parse_from(["tilde", "--provider", "mock", "--offline"]);
    let settings = provider_settings(&args, &config, "mock", None).unwrap();
    let options = resolve_catalog_options(
        &args,
        &config,
        &settings,
        std::env::temp_dir().as_path(),
        AuthStoreMode::File,
        None,
    )
    .unwrap();
    assert!(options.offline);
    assert!(options.openrouter_base_url.is_none());
    assert!(options.opengateway_base_url.is_none());
    assert!(options.flyrouter_base_url.is_none());
    assert!(options.opencode_base_url.is_none());
    assert!(options.fireworks.is_none());
}

#[test]
fn restart_args_drop_session_selection_and_goal_forms() {
    let args = os_args(&[
        "--session",
        "/tmp/a.jsonl",
        "--fork=/tmp/b.jsonl",
        "--at",
        "3",
        "--entry=7",
        "--leaf",
        "9",
        "--continue",
        "--goal-budget",
        "5000",
        "--yes",
    ]);
    assert_eq!(
        args_text(&restart_args(&args, Some("/tmp/live.jsonl"))),
        ["--yes", "--tui", "--resume", "/tmp/live.jsonl"]
    );
    // --tui is added once even when it was already present.
    let args = os_args(&["--tui"]);
    assert_eq!(
        args_text(&restart_args(&args, None)),
        ["--tui"],
        "no duplicate --tui"
    );
}
