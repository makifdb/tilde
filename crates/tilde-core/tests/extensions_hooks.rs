#![cfg(unix)]

use futures_util::stream;
use serde_json::json;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};
use tilde_core::{
    diagnostics_for, run_hooks, Agent, AgentConfig, AgentEvent, ApprovalPolicy, CompletionRequest,
    HookEvent, HooksConfig, LspServerConfig, Provider, ProviderError, ProviderEvent, RunEnd,
    ToolContext, ToolRegistry, UserPrompt,
};
use tokio_util::sync::CancellationToken;

fn temp_dir(label: &str) -> PathBuf {
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!("tilde-it-{label}-{}-{stamp}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[tokio::test]
async fn hook_receives_json_and_deny_exit_two_blocks() {
    let cwd = temp_dir("hooks-deny");
    let config = HooksConfig {
        pre_tool_use: vec![
            "cat >/dev/null; printf '{\"message\":\"checked\"}'".to_string(),
            "printf 'blocked by policy' >&2; exit 2".to_string(),
        ],
        ..HooksConfig::default()
    };
    let outcome = run_hooks(
        &config,
        HookEvent::PreToolUse,
        json!({"tool": "bash", "args": {"command": "ls"}}),
        &cwd,
        &CancellationToken::new(),
    )
    .await;
    assert_eq!(outcome.denied.as_deref(), Some("blocked by policy"));
    assert_eq!(outcome.messages, ["checked"]);
    let _ = std::fs::remove_dir_all(cwd);
}

#[tokio::test]
async fn json_decision_and_stdin_payload_work() {
    let cwd = temp_dir("hooks-json");
    let config = HooksConfig {
        user_prompt_submit: vec![
            "grep -q '\"prompt\":\"hello\"' && printf '{\"decision\":\"allow\",\"message\":\"ok\"}'"
                .to_string(),
        ],
        ..HooksConfig::default()
    };
    let outcome = run_hooks(
        &config,
        HookEvent::UserPromptSubmit,
        json!({"prompt": "hello"}),
        &cwd,
        &CancellationToken::new(),
    )
    .await;
    assert!(outcome.is_allowed());
    assert_eq!(outcome.messages, ["ok"]);

    let config = HooksConfig {
        pre_tool_use: vec!["printf '{\"decision\":\"deny\",\"reason\":\"no writes\"}'".to_string()],
        ..HooksConfig::default()
    };
    let outcome = run_hooks(
        &config,
        HookEvent::PreToolUse,
        json!({"tool": "write"}),
        &cwd,
        &CancellationToken::new(),
    )
    .await;
    assert_eq!(outcome.denied.as_deref(), Some("no writes"));
    let _ = std::fs::remove_dir_all(cwd);
}

#[cfg(unix)]
#[tokio::test]
async fn prompt_hook_denies_before_the_provider_runs() {
    struct NeverProvider;
    #[async_trait::async_trait]
    impl Provider for NeverProvider {
        fn name(&self) -> &str {
            "never"
        }
        async fn stream(
            &self,
            _request: CompletionRequest,
            _cancel: CancellationToken,
        ) -> Result<
            futures_util::stream::BoxStream<'static, Result<ProviderEvent, ProviderError>>,
            ProviderError,
        > {
            Ok(Box::pin(stream::iter(vec![Ok(ProviderEvent::Text(
                std::sync::Arc::from("should not run"),
            ))])))
        }
    }
    let cwd = temp_dir("agent-hook-deny");
    let config = AgentConfig {
        hooks: HooksConfig {
            session_start: vec!["printf 'session started'".to_string()],
            user_prompt_submit: vec![
                "printf '{\"decision\":\"deny\",\"reason\":\"prompt blocked\"}'".to_string(),
            ],
            ..HooksConfig::default()
        },
        ..AgentConfig::default()
    };
    let ctx = ToolContext::new(&cwd, &[]).unwrap();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let mut agent = Agent::new(
        std::sync::Arc::new(NeverProvider),
        config,
        std::sync::Arc::new(ToolRegistry::new()),
        std::sync::Arc::new(ApprovalPolicy::AllowAll),
        ctx,
        tx,
    );
    let end = agent
        .run_user(UserPrompt::text("hello"), CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(end, RunEnd::Aborted);
    assert!(agent.messages().is_empty());
    let mut notices = Vec::new();
    while let Ok(event) = rx.try_recv() {
        if let AgentEvent::Notice { message } = event {
            notices.push(message);
        }
    }
    assert!(
        notices.iter().any(|text| text.contains("session started")),
        "{notices:?}"
    );
    assert!(
        notices.iter().any(|text| text.contains("prompt blocked")),
        "{notices:?}"
    );
    let _ = std::fs::remove_dir_all(cwd);
}

#[cfg(unix)]
#[tokio::test]
async fn collects_publish_diagnostics_from_mock_server() {
    if std::process::Command::new("python3")
        .arg("--version")
        .output()
        .is_err()
    {
        return;
    }
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/mock_lsp.py");
    let dir = temp_dir("lsp");
    let file = dir.join("broken.rs");
    std::fs::write(&file, "fn main() { let x = ; }\n").unwrap();
    let servers = vec![(
        "mock-lsp".to_string(),
        LspServerConfig {
            command: "python3".to_string(),
            args: vec![fixture.to_string_lossy().to_string()],
            extensions: vec!["rs".to_string()],
            language_id: Some("rust".to_string()),
            cwd: None,
        },
    )];
    let result = diagnostics_for(&file, "fn main() { let x = ; }\n", &dir, &servers)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(result.0, "mock-lsp");
    assert_eq!(result.1.len(), 1);
    assert_eq!(result.1[0].severity, "error");
    assert!(result.1[0].message.contains("mock error"));
    let _ = std::fs::remove_dir_all(dir);
}
