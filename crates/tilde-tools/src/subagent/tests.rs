//! Unit tests for the subagent tools.

use super::*;
use tilde_core::{CompletionRequest, ProviderError, ProviderEvent, StopReason};
use tilde_providers::ScriptedProvider;

struct NamedProvider {
    name: &'static str,
}

#[async_trait::async_trait]
impl Provider for NamedProvider {
    fn name(&self) -> &str {
        self.name
    }

    async fn stream(
        &self,
        _request: CompletionRequest,
        _cancel: CancellationToken,
    ) -> Result<
        futures_util::stream::BoxStream<'static, Result<ProviderEvent, ProviderError>>,
        ProviderError,
    > {
        Ok(Box::pin(futures_util::stream::empty()))
    }
}

fn read_turns(count: usize) -> Vec<Vec<ProviderEvent>> {
    (0..count)
        .map(|index| scripted_tool("read", &format!("c{index}"), r#"{"path":"a.txt"}"#))
        .collect()
}

fn provider(response: &str) -> Arc<dyn Provider> {
    Arc::new(ScriptedProvider::new(vec![vec![
        ProviderEvent::Usage(Usage {
            input: 10,
            output: 5,
            cache_read: 2,
            cache_write: 0,
            cost_usd: None,
        }),
        ProviderEvent::Text(Arc::from(response)),
        ProviderEvent::Done {
            stop: StopReason::Stop,
        },
    ]]))
}

fn scripted_tool(name: &str, id: &str, args: &str) -> Vec<ProviderEvent> {
    vec![
        ProviderEvent::ToolCallDelta {
            index: 0,
            id: Some(Arc::from(id)),
            name: Some(Arc::from(name)),
            arguments: Arc::from(args),
        },
        ProviderEvent::Done {
            stop: StopReason::Stop,
        },
    ]
}

fn scripted_text(text: &str) -> Vec<ProviderEvent> {
    vec![
        ProviderEvent::Text(Arc::from(text)),
        ProviderEvent::Done {
            stop: StopReason::Stop,
        },
    ]
}

#[tokio::test]
async fn returns_child_findings_and_usage() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("README.md"), "hello\n").unwrap();
    let ctx = ToolContext::new(dir.path(), &[]).unwrap();
    let tool = TaskTool::new(
        provider("Found it.\nREADME.md:1"),
        AgentConfig::default(),
        false,
    );
    let out = tool
        .execute(
            &ctx,
            json!({"prompt": "find the readme", "description": "readme hunt", "background": false}),
            CancellationToken::new(),
        )
        .await
        .unwrap();
    assert!(
        out.content.contains("Found it.\nREADME.md:1"),
        "{}",
        out.content
    );
    assert_eq!(out.summary, "task: 1 turns · 15 tokens");
    assert_eq!(
        out.usage,
        Some(Usage {
            input: 10,
            output: 5,
            cache_read: 2,
            cache_write: 0,
            cost_usd: None,
        })
    );
}

#[tokio::test]
async fn rejects_empty_prompt() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = ToolContext::new(dir.path(), &[]).unwrap();
    let tool = TaskTool::new(provider("unused"), AgentConfig::default(), false);
    let error = tool
        .execute(&ctx, json!({"prompt": "  "}), CancellationToken::new())
        .await
        .unwrap_err();
    assert!(error.to_string().contains("prompt"));
}

#[test]
fn review_uses_description() {
    let tool = TaskTool::new(provider("unused"), AgentConfig::default(), false);
    let review = tool
        .review(&json!({"prompt": "long prompt", "description": "short"}))
        .unwrap();
    assert_eq!(review.summary, "task: short");
    assert_eq!(review.risk, RiskLevel::Low);
    assert!(tool.parallel_safe());
}

#[test]
fn worker_tool_metadata_and_review() {
    let tool = TaskTool::worker(provider("unused"), AgentConfig::default(), false);
    assert_eq!(tool.name(), "worker");
    assert_eq!(tool.tier(), ToolTier::Write);
    assert!(tool.parallel_safe());
    let review = tool
        .review(&json!({"prompt": "long prompt", "description": "fix parser"}))
        .unwrap();
    assert_eq!(review.summary, "worker: fix parser");
    assert_eq!(review.risk, RiskLevel::Confirm);
}

#[tokio::test]
async fn worker_edits_shared_file_and_undo_restores_it() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("a.txt");
    std::fs::write(&path, "hello\n").unwrap();
    let ctx = ToolContext::new(dir.path(), &[]).unwrap();
    let scripted = Arc::new(ScriptedProvider::new(vec![
        scripted_tool("read", "c1", r#"{"path":"a.txt"}"#),
        scripted_tool(
            "edit",
            "c2",
            r#"{"path":"a.txt","edits":[{"oldText":"hello","newText":"world"}]}"#,
        ),
        scripted_text("edited a.txt"),
    ]));
    let provider: Arc<dyn Provider> = scripted;
    let tool = TaskTool::worker(provider, AgentConfig::default(), false);
    let out = tool
        .execute(
            &ctx,
            json!({"prompt": "edit a.txt", "description": "edit a", "background": false}),
            CancellationToken::new(),
        )
        .await
        .unwrap();
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "world\n");
    assert!(out.content.contains("edited a.txt"), "{}", out.content);
    assert_eq!(out.trailer, "files changed: a.txt");
    assert_eq!(out.summary, "worker: 3 turns · 0 tokens");
    assert_eq!(ctx.snapshots().undo_last_turn(), 1);
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "hello\n");
}

#[tokio::test]
async fn worker_scope_is_enforced_and_passed_to_child() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(dir.path().join("src")).unwrap();
    std::fs::write(dir.path().join("README.md"), "hello\n").unwrap();
    let ctx = ToolContext::new(dir.path(), &[]).unwrap();
    let scripted = Arc::new(ScriptedProvider::new(vec![
        scripted_tool("read", "c1", r#"{"path":"README.md"}"#),
        scripted_tool(
            "write",
            "c2",
            r#"{"path":"README.md","content":"blocked\n"}"#,
        ),
        scripted_tool(
            "write",
            "c3",
            r#"{"path":"src/new.txt","content":"allowed\n"}"#,
        ),
        scripted_text("done"),
    ]));
    let provider: Arc<dyn Provider> = scripted.clone();
    let tool = TaskTool::worker(provider, AgentConfig::default(), false);
    let out = tool
        .execute(
            &ctx,
            json!({"prompt": "update files", "scope": ["src/**"], "background": false}),
            CancellationToken::new(),
        )
        .await
        .unwrap();
    assert!(out.content.contains("done"), "{}", out.content);
    assert_eq!(
        std::fs::read_to_string(dir.path().join("README.md")).unwrap(),
        "hello\n"
    );
    assert_eq!(
        std::fs::read_to_string(dir.path().join("src/new.txt")).unwrap(),
        "allowed\n"
    );
    assert!(
        out.trailer.contains("files changed: src/new.txt"),
        "{}",
        out.trailer
    );
    let requests = scripted.requests();
    let first_prompt = requests[0]
        .messages
        .iter()
        .filter(|message| message.role == tilde_core::Role::User)
        .map(tilde_core::Message::text)
        .collect::<Vec<_>>()
        .join("\n");
    assert!(first_prompt.contains("Write scope:"), "{first_prompt}");
    assert!(
        requests
            .iter()
            .flat_map(|request| request.messages.iter())
            .flat_map(|message| message.tool_results())
            .any(|result| result.is_error && result.content.contains("write scope")),
        "scope denial should reach the child"
    );
}

#[tokio::test]
async fn worker_cannot_write_protected_files() {
    let dir = tempfile::tempdir().unwrap();
    // `.git` is protected metadata; project manifests are ordinary files.
    std::fs::create_dir_all(dir.path().join(".git")).unwrap();
    let path = dir.path().join(".git/config");
    std::fs::write(&path, "[core]\nrepositoryformatversion = 0\n").unwrap();
    let ctx = ToolContext::new(dir.path(), &[]).unwrap();
    let scripted = Arc::new(ScriptedProvider::new(vec![
        scripted_tool("read", "c1", r#"{"path":".git/config"}"#),
        scripted_tool(
            "write",
            "c2",
            r#"{"path":".git/config","content":"[core]\nrepositoryformatversion = 9\n"}"#,
        ),
        scripted_text("blocked"),
    ]));
    let provider: Arc<dyn Provider> = scripted.clone();
    let tool = TaskTool::worker(provider, AgentConfig::default(), false);
    let out = tool
        .execute(
            &ctx,
            json!({"prompt": "edit .git/config", "background": false}),
            CancellationToken::new(),
        )
        .await
        .unwrap();
    assert!(out.content.contains("blocked"), "{}", out.content);
    assert_eq!(
        std::fs::read_to_string(&path).unwrap(),
        "[core]\nrepositoryformatversion = 0\n"
    );
    assert!(
        out.trailer.contains("files changed: none"),
        "{}",
        out.trailer
    );
    let requests = scripted.requests();
    let denied = requests
        .iter()
        .flat_map(|request| request.messages.iter())
        .flat_map(|message| message.tool_results())
        .any(|result| result.is_error && result.content.contains("protected"));
    assert!(denied, "worker should see a protected-path denial");
}

#[tokio::test]
async fn subagent_runs_in_background_by_default_and_delivers_report() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = ToolContext::new(dir.path(), &[]).unwrap();
    let scripted = Arc::new(ScriptedProvider::new(vec![scripted_text(
        "default background report",
    )]));
    let provider: Arc<dyn Provider> = scripted;
    let manager = Arc::new(SubagentManager::new());
    let delivered = Arc::new(StdMutex::new(Vec::new()));
    let captured = Arc::clone(&delivered);
    manager.set_delivery_listener(Arc::new(move |delivery| {
        captured.lock().unwrap().push(delivery);
    }));
    let tool =
        TaskTool::new(provider, AgentConfig::default(), false).with_manager(Arc::clone(&manager));
    let out = tool
        .execute(
            &ctx,
            json!({"prompt": "default background check", "description": "bg check"}),
            CancellationToken::new(),
        )
        .await
        .unwrap();
    assert!(
        out.content.contains("started background task #1"),
        "{}",
        out.content
    );
    assert!(out.content.contains("automatically"), "{}", out.content);
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(2);
    loop {
        let done = manager
            .get(1)
            .is_some_and(|entry| entry.status == SubagentStatus::Completed);
        if done && !delivered.lock().unwrap().is_empty() {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "background task timed out"
        );
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    let entry = manager.get(1).expect("task entry");
    assert!(entry.background);
    assert_eq!(entry.status, SubagentStatus::Completed);
    let delivered = delivered.lock().unwrap();
    assert_eq!(delivered.len(), 1);
    assert_eq!(delivered[0].id, 1);
    assert_eq!(delivered[0].status, SubagentStatus::Completed);
    assert!(delivered[0].content.contains("default background report"));
    assert!(delivered[0]
        .prompt_text()
        .contains("[background-task-result]"));
    drop(delivered);
    assert!(ctx.take_workspace_notices().is_empty());
}

#[tokio::test]
async fn background_task_completes_queues_notice_and_collects_usage_once() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = ToolContext::new(dir.path(), &[]).unwrap();
    let scripted = Arc::new(ScriptedProvider::new(vec![vec![
        ProviderEvent::Usage(Usage {
            input: 7,
            output: 3,
            cache_read: 0,
            cache_write: 0,
            cost_usd: None,
        }),
        ProviderEvent::Text(Arc::from("background done")),
        ProviderEvent::Done {
            stop: StopReason::Stop,
        },
    ]]));
    let provider: Arc<dyn Provider> = scripted;
    let manager = Arc::new(SubagentManager::new());
    let tool = TaskTool::worker(provider, AgentConfig::default(), false)
        .with_manager(Arc::clone(&manager));
    let out = tool
        .execute(
            &ctx,
            json!({"prompt": "work in background", "background": true}),
            CancellationToken::new(),
        )
        .await
        .unwrap();
    assert!(
        out.content.contains("started background worker #1"),
        "{}",
        out.content
    );
    let entry = tokio::time::timeout(
        std::time::Duration::from_secs(2),
        manager.wait(1, &CancellationToken::new()),
    )
    .await
    .expect("background task timed out")
    .unwrap();
    assert_eq!(entry.status.label(), "completed");
    assert_eq!(entry.result.as_ref().unwrap().content, "background done");
    let notices = ctx.take_workspace_notices();
    assert!(
        notices.iter().any(|notice| {
            notice.contains("background worker #1") && notice.contains("completed")
        }),
        "{notices:?}"
    );

    let result_tool = crate::subagents::TaskResultTool::new(Arc::clone(&manager));
    let collected = result_tool
        .execute(&ctx, json!({"id": 1}), CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(collected.content, "background done");
    assert_eq!(collected.trailer, "files changed: none");
    assert_eq!(
        collected.usage,
        Some(Usage {
            input: 7,
            output: 3,
            cache_read: 0,
            cache_write: 0,
            cost_usd: None,
        })
    );
    let again = result_tool
        .execute(&ctx, json!({"id": 1}), CancellationToken::new())
        .await
        .unwrap();
    assert!(again.usage.is_none());
}

#[tokio::test]
async fn background_task_failure_is_reported_and_collected() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = ToolContext::new(dir.path(), &[]).unwrap();
    let scripted = Arc::new(ScriptedProvider::new(Vec::new()));
    let provider: Arc<dyn Provider> = scripted;
    let manager = Arc::new(SubagentManager::new());
    let tool =
        TaskTool::new(provider, AgentConfig::default(), false).with_manager(Arc::clone(&manager));
    tool.execute(
        &ctx,
        json!({"prompt": "will fail", "background": true}),
        CancellationToken::new(),
    )
    .await
    .unwrap();
    let entry = tokio::time::timeout(
        std::time::Duration::from_secs(3),
        manager.wait(1, &CancellationToken::new()),
    )
    .await
    .expect("failed task timed out")
    .unwrap();
    assert_eq!(entry.status.label(), "failed");
    let notices = ctx.take_workspace_notices();
    assert!(
        notices
            .iter()
            .any(|notice| notice.contains("background task #1") && notice.contains("failed")),
        "{notices:?}"
    );
    let result_tool = crate::subagents::TaskResultTool::new(Arc::clone(&manager));
    let failed = result_tool
        .execute(&ctx, json!({"id": 1}), CancellationToken::new())
        .await
        .unwrap();
    assert!(failed.content.contains("failed"), "{}", failed.content);
}

#[tokio::test]
async fn queued_background_task_can_be_steered_before_start() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = ToolContext::new(dir.path(), &[]).unwrap();
    let permits = Arc::new(Semaphore::new(0));
    let scripted = Arc::new(ScriptedProvider::new(vec![scripted_text("steered")]));
    let provider: Arc<dyn Provider> = scripted.clone();
    let manager = Arc::new(SubagentManager::new());
    let tool = TaskTool::new(provider, AgentConfig::default(), false)
        .with_permits(Arc::clone(&permits))
        .with_manager(Arc::clone(&manager));
    tool.execute(
        &ctx,
        json!({"prompt": "FIRST prompt", "background": true}),
        CancellationToken::new(),
    )
    .await
    .unwrap();
    manager.steer(1, "focus on parser").unwrap();
    permits.add_permits(1);
    let entry = tokio::time::timeout(
        std::time::Duration::from_secs(2),
        manager.wait(1, &CancellationToken::new()),
    )
    .await
    .expect("steered task timed out")
    .unwrap();
    assert_eq!(entry.status.label(), "completed");
    let requests = scripted.requests();
    let user_text = requests[0]
        .messages
        .iter()
        .filter(|message| message.role == tilde_core::Role::User)
        .map(tilde_core::Message::text)
        .collect::<Vec<_>>()
        .join("\n");
    assert!(user_text.contains("focus on parser"), "{user_text}");
}

#[tokio::test]
async fn queued_background_task_can_be_cancelled() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = ToolContext::new(dir.path(), &[]).unwrap();
    let permits = Arc::new(Semaphore::new(0));
    let scripted = Arc::new(ScriptedProvider::new(vec![scripted_text("never")]));
    let provider: Arc<dyn Provider> = scripted.clone();
    let manager = Arc::new(SubagentManager::new());
    let tool = TaskTool::new(provider, AgentConfig::default(), false)
        .with_permits(Arc::clone(&permits))
        .with_manager(Arc::clone(&manager));
    tool.execute(
        &ctx,
        json!({"prompt": "queued", "background": true}),
        CancellationToken::new(),
    )
    .await
    .unwrap();
    assert!(manager.cancel(1));
    let entry = tokio::time::timeout(
        std::time::Duration::from_secs(2),
        manager.wait(1, &CancellationToken::new()),
    )
    .await
    .expect("cancelled task timed out")
    .unwrap();
    assert_eq!(entry.status.label(), "cancelled");
    assert!(scripted.requests().is_empty());
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(1);
    let mut notices = Vec::new();
    loop {
        notices.extend(ctx.take_workspace_notices());
        if notices
            .iter()
            .any(|notice| notice.contains("background task #1") && notice.contains("cancelled"))
        {
            break;
        }
        if tokio::time::Instant::now() >= deadline {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    assert!(
        notices
            .iter()
            .any(|notice| notice.contains("background task #1"))
            && notices.iter().any(|notice| notice.contains("cancelled")),
        "{notices:?}"
    );
}

fn git(dir: &std::path::Path, args: &[&str]) {
    let output = std::process::Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .expect("run git");
    assert!(
        output.status.success(),
        "git {args:?} failed: {}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

fn init_git_repo(dir: &std::path::Path) {
    git(dir, &["init", "-q"]);
    git(dir, &["config", "user.email", "test@example.com"]);
    git(dir, &["config", "user.name", "Test"]);
    std::fs::write(dir.join("a.txt"), "old\n").unwrap();
    git(dir, &["add", "a.txt"]);
    git(dir, &["commit", "-q", "-m", "init"]);
}

#[tokio::test]
async fn worker_worktree_isolates_changes_and_reports_path() {
    let repo = tempfile::tempdir().unwrap();
    init_git_repo(repo.path());
    let ctx = ToolContext::new(repo.path(), &[]).unwrap();
    let scripted = Arc::new(ScriptedProvider::new(vec![
        scripted_tool("read", "c1", r#"{"path":"a.txt"}"#),
        scripted_tool("write", "c2", r#"{"path":"a.txt","content":"new\n"}"#),
        scripted_text("edited in worktree"),
    ]));
    let provider: Arc<dyn Provider> = scripted;
    let manager = Arc::new(SubagentManager::new());
    let tool = TaskTool::worker(provider, AgentConfig::default(), false)
        .with_manager(Arc::clone(&manager));
    let out = tool
        .execute(
            &ctx,
            json!({
                "prompt": "edit a.txt",
                "isolation": "worktree",
                "description": "isolated edit",
                "background": false
            }),
            CancellationToken::new(),
        )
        .await
        .unwrap();
    assert!(
        out.content.contains("edited in worktree"),
        "{}",
        out.content
    );
    assert_eq!(
        std::fs::read_to_string(repo.path().join("a.txt")).unwrap(),
        "old\n"
    );
    assert!(
        out.trailer.contains("files changed: a.txt"),
        "{}",
        out.trailer
    );
    assert!(out.trailer.contains("base: "), "{}", out.trailer);
    let worktree = out
        .trailer
        .lines()
        .find_map(|line| line.strip_prefix("worktree: "))
        .map(std::path::PathBuf::from)
        .expect("worktree path in trailer");
    assert_eq!(
        std::fs::read_to_string(worktree.join("a.txt")).unwrap(),
        "new\n"
    );
    let entry = manager.get(1).unwrap();
    assert_eq!(
        entry.result.as_ref().unwrap().worktree.as_deref(),
        Some(worktree.to_string_lossy().as_ref())
    );
    git(
        repo.path(),
        &["worktree", "remove", "--force", worktree.to_str().unwrap()],
    );
}

#[tokio::test]
async fn clean_worktree_is_removed_after_worker_finishes() {
    let repo = tempfile::tempdir().unwrap();
    init_git_repo(repo.path());
    let ctx = ToolContext::new(repo.path(), &[]).unwrap();
    let scripted = Arc::new(ScriptedProvider::new(vec![scripted_text("only read")]));
    let provider: Arc<dyn Provider> = scripted;
    let tool = TaskTool::worker(provider, AgentConfig::default(), false);
    let out = tool
        .execute(
            &ctx,
            json!({"prompt": "inspect only", "isolation": "worktree", "background": false}),
            CancellationToken::new(),
        )
        .await
        .unwrap();
    assert!(
        out.trailer.contains("files changed: none"),
        "{}",
        out.trailer
    );
    assert!(!out.trailer.contains("worktree:"), "{}", out.trailer);
    let list = std::process::Command::new("git")
        .arg("-C")
        .arg(repo.path())
        .args(["worktree", "list"])
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&list.stdout);
    assert_eq!(text.lines().count(), 1, "{text}");
}

#[tokio::test]
async fn worktree_isolation_requires_git_repository() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = ToolContext::new(dir.path(), &[]).unwrap();
    let scripted = Arc::new(ScriptedProvider::new(Vec::new()));
    let provider: Arc<dyn Provider> = scripted;
    let tool = TaskTool::worker(provider, AgentConfig::default(), false);
    let error = tool
        .execute(
            &ctx,
            json!({"prompt": "edit", "isolation": "worktree", "background": false}),
            CancellationToken::new(),
        )
        .await
        .unwrap_err();
    assert!(
        error.to_string().contains("requires a git repository"),
        "{error}"
    );
}

#[tokio::test]
async fn per_call_model_and_variant_overrides_apply() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = ToolContext::new(dir.path(), &[]).unwrap();
    let scripted = Arc::new(ScriptedProvider::new(vec![scripted_text("ok")]));
    let provider: Arc<dyn Provider> = scripted.clone();
    let tool = TaskTool::new(
        provider,
        AgentConfig {
            model: "base-model".to_string(),
            reasoning_effort: Some("low".to_string()),
            ..Default::default()
        },
        false,
    );
    tool.execute(
        &ctx,
        json!({
            "prompt": "cheap scan",
            "model": "cheap-model",
            "variant": "off",
            "background": false
        }),
        CancellationToken::new(),
    )
    .await
    .unwrap();
    let requests = scripted.requests();
    assert_eq!(requests[0].model, "cheap-model");
    assert_eq!(requests[0].reasoning_effort.as_deref(), Some("off"));
    let error = tool
        .execute(
            &ctx,
            json!({"prompt": "x", "model": "   "}),
            CancellationToken::new(),
        )
        .await
        .unwrap_err();
    assert!(
        error.to_string().contains("model must not be empty"),
        "{error}"
    );
}

#[tokio::test]
async fn model_changes_propagate_to_worker_requests() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = ToolContext::new(dir.path(), &[]).unwrap();
    let scripted = Arc::new(ScriptedProvider::new(vec![scripted_text("ok")]));
    let provider: Arc<dyn Provider> = scripted.clone();
    let tool = TaskTool::worker(
        provider,
        AgentConfig {
            model: "old-model".to_string(),
            reasoning_effort: Some("low".to_string()),
            ..Default::default()
        },
        false,
    );
    tool.on_model_change("new-model", Some("high"));
    tool.execute(
        &ctx,
        json!({"prompt": "check", "background": false}),
        CancellationToken::new(),
    )
    .await
    .unwrap();
    let requests = scripted.requests();
    assert_eq!(requests[0].model, "new-model");
    assert_eq!(requests[0].reasoning_effort.as_deref(), Some("high"));
}

#[test]
fn child_prompts_inherit_base_and_append_role() {
    let default_base = tilde_core::base_system_prompt(None);
    let explorer = child_system(SubagentRole::Explorer, None);
    assert!(explorer.starts_with(default_base));
    assert!(explorer.ends_with(CHILD_ROLE));
    let custom = child_system(SubagentRole::Worker, Some("custom parent"));
    assert!(custom.starts_with("custom parent\n\n"));
    assert!(custom.ends_with(WORKER_ROLE));
    assert!(!custom.starts_with(default_base));
}

#[test]
fn child_config_applies_thinking_toggle() {
    let base = AgentConfig {
        model: "deepseek-flash".to_string(),
        reasoning_effort: Some("low".to_string()),
        ..Default::default()
    };
    let provider = NamedProvider { name: "deepseek" };
    let config = build_child_config(
        &base,
        SubagentRole::Explorer,
        None,
        &provider,
        ChildOverrides {
            thinking: Some(true),
            ..Default::default()
        },
    );
    assert_eq!(config.reasoning_effort.as_deref(), Some("low"));
    let config = build_child_config(
        &base,
        SubagentRole::Explorer,
        None,
        &provider,
        ChildOverrides {
            thinking: Some(false),
            ..Default::default()
        },
    );
    assert_eq!(config.reasoning_effort.as_deref(), Some("off"));
    let mut off = base.clone();
    off.reasoning_effort = Some("off".to_string());
    let config = build_child_config(
        &off,
        SubagentRole::Explorer,
        None,
        &provider,
        ChildOverrides {
            thinking: Some(true),
            ..Default::default()
        },
    );
    assert_eq!(config.reasoning_effort.as_deref(), Some("high"));
}

#[test]
fn child_config_has_no_hardcoded_context_or_turn_caps() {
    let base = AgentConfig {
        model: "deepseek-flash".to_string(),
        system_append: Some("append rules".to_string()),
        context_window_tokens: 321_000,
        keep_recent: 9,
        keep_recent_tokens: 44_000,
        max_turns: 100,
        ..Default::default()
    };
    let provider = NamedProvider { name: "deepseek" };
    let config = build_child_config(
        &base,
        SubagentRole::Explorer,
        None,
        &provider,
        ChildOverrides::default(),
    );
    assert_eq!(config.max_turns, 0);
    assert_eq!(config.soft_turn_budget, DEFAULT_SUBAGENT_TURN_BUDGET);
    assert_eq!(config.context_window_tokens, 321_000);
    assert_eq!(config.keep_recent, 9);
    assert_eq!(config.keep_recent_tokens, 44_000);
    assert_eq!(config.system_append.as_deref(), Some("append rules"));
    let config = build_child_config(
        &base,
        SubagentRole::Explorer,
        None,
        &provider,
        ChildOverrides {
            max_turns: Some(5),
            model: Some("deepseek-flash".to_string()),
            ..Default::default()
        },
    );
    assert_eq!(config.max_turns, 5);
    assert_eq!(config.context_window_tokens, 1_048_576);
}

#[tokio::test]
async fn subagent_runs_past_the_old_eight_turn_cap_by_default() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("a.txt"), "hello\n").unwrap();
    let ctx = ToolContext::new(dir.path(), &[]).unwrap();
    let mut scripts = read_turns(12);
    scripts.push(scripted_text("finished audit"));
    let scripted = Arc::new(ScriptedProvider::new(scripts));
    let provider: Arc<dyn Provider> = scripted.clone();
    let manager = Arc::new(SubagentManager::new());
    let tool =
        TaskTool::new(provider, AgentConfig::default(), false).with_manager(Arc::clone(&manager));
    let out = tool
        .execute(
            &ctx,
            json!({"prompt": "audit", "background": false}),
            CancellationToken::new(),
        )
        .await
        .unwrap();
    assert_eq!(out.content, "finished audit");
    assert!(out.summary.starts_with("task: 13 turns"), "{}", out.summary);
    assert!(!out.trailer.contains("partial:"), "{}", out.trailer);
    assert_eq!(scripted.requests().len(), 13);
    let entry = manager.get(1).expect("task entry");
    assert_eq!(entry.status, SubagentStatus::Completed);
    assert!(!entry.result.unwrap().partial);
}

#[tokio::test]
async fn soft_turn_budget_wraps_up_and_forces_partial_result() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("a.txt"), "hello\n").unwrap();
    let ctx = ToolContext::new(dir.path(), &[]).unwrap();
    let mut scripts = read_turns(5);
    scripts.push(scripted_text("soft summary"));
    let scripted = Arc::new(ScriptedProvider::new(scripts));
    let provider: Arc<dyn Provider> = scripted.clone();
    let manager = Arc::new(SubagentManager::new());
    let tool =
        TaskTool::new(provider, AgentConfig::default(), false).with_manager(Arc::clone(&manager));
    let out = tool
        .execute(
            &ctx,
            json!({"prompt": "audit", "turn_budget": 4, "background": false}),
            CancellationToken::new(),
        )
        .await
        .unwrap();
    assert_eq!(out.content, "soft summary");
    assert!(out.summary.contains("(partial)"), "{}", out.summary);
    let requests = scripted.requests();
    assert_eq!(requests.len(), 6);
    assert!(
        requests[4]
            .messages
            .last()
            .is_some_and(|message| message.text().contains("Soft turn budget reached")),
        "turn 5 should carry the wrap-up prompt"
    );
    assert!(
        requests[5].tools.is_empty(),
        "the 1.5x budget turn must disable tools"
    );
    let entry = manager.get(1).expect("task entry");
    assert_eq!(entry.status, SubagentStatus::Partial);
}

#[tokio::test]
async fn max_turns_forces_final_text_summary_and_returns_partial_result() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("a.txt"), "hello\n").unwrap();
    let ctx = ToolContext::new(dir.path(), &[]).unwrap();
    let mut scripts = read_turns(7);
    scripts.push(scripted_text("partial summary"));
    let scripted = Arc::new(ScriptedProvider::new(scripts));
    let provider: Arc<dyn Provider> = scripted.clone();
    let manager = Arc::new(SubagentManager::new());
    let tool =
        TaskTool::new(provider, AgentConfig::default(), false).with_manager(Arc::clone(&manager));
    let out = tool
        .execute(
            &ctx,
            json!({"prompt": "audit", "max_turns": 8, "background": false}),
            CancellationToken::new(),
        )
        .await
        .unwrap();
    assert_eq!(out.content, "partial summary");
    assert!(out.summary.contains("(partial)"), "{}", out.summary);
    assert!(
        out.trailer
            .contains("partial: max turns reached; resume with task resume=1"),
        "{}",
        out.trailer
    );
    let requests = scripted.requests();
    assert_eq!(requests.len(), 8);
    assert!(
        requests[7].tools.is_empty(),
        "final turn must not advertise tools"
    );
    assert!(
        requests[7]
            .messages
            .last()
            .is_some_and(|message| message.text().contains("Tools are disabled")),
        "final turn should instruct a text-only summary"
    );
    let entry = manager.get(1).expect("task entry");
    assert_eq!(entry.status, SubagentStatus::Partial);
    assert!(entry.result.as_ref().unwrap().partial);
}

#[tokio::test]
async fn resume_keeps_history_and_continues_the_same_task() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("a.txt"), "hello\n").unwrap();
    let ctx = ToolContext::new(dir.path(), &[]).unwrap();
    let scripted = Arc::new(ScriptedProvider::new(vec![
        scripted_tool("read", "c1", r#"{"path":"a.txt"}"#),
        scripted_text("partial summary"),
        scripted_text("follow up done"),
    ]));
    let provider: Arc<dyn Provider> = scripted.clone();
    let manager = Arc::new(SubagentManager::new());
    let tool =
        TaskTool::new(provider, AgentConfig::default(), false).with_manager(Arc::clone(&manager));
    let first = tool
        .execute(
            &ctx,
            json!({"prompt": "first prompt", "max_turns": 2, "background": false}),
            CancellationToken::new(),
        )
        .await
        .unwrap();
    assert!(first.trailer.contains("partial:"), "{}", first.trailer);
    let second = tool
        .execute(
            &ctx,
            json!({"prompt": "follow up question", "resume": 1, "background": false}),
            CancellationToken::new(),
        )
        .await
        .unwrap();
    assert_eq!(second.content, "follow up done");
    assert!(!second.trailer.contains("partial:"), "{}", second.trailer);
    let requests = scripted.requests();
    assert_eq!(requests.len(), 3);
    let resumed = &requests[2];
    assert!(!resumed.tools.is_empty(), "resume should have tools again");
    let texts: Vec<String> = resumed.messages.iter().map(Message::text).collect();
    assert!(
        texts.iter().any(|text| text.contains("partial summary")),
        "{texts:?}"
    );
    assert!(
        texts.iter().any(|text| text.contains("follow up question")),
        "{texts:?}"
    );
    let entry = manager.get(1).expect("task entry");
    assert_eq!(entry.status, SubagentStatus::Completed);
    assert_eq!(entry.result.unwrap().content, "follow up done");
}

#[tokio::test]
async fn finished_task_follow_up_resumes_in_background() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = ToolContext::new(dir.path(), &[]).unwrap();
    let scripted = Arc::new(ScriptedProvider::new(vec![
        scripted_text("first result"),
        scripted_text("second result"),
    ]));
    let provider: Arc<dyn Provider> = scripted.clone();
    let manager = Arc::new(SubagentManager::new());
    let tool =
        TaskTool::new(provider, AgentConfig::default(), false).with_manager(Arc::clone(&manager));
    tool.execute(
        &ctx,
        json!({"prompt": "first prompt", "background": false}),
        CancellationToken::new(),
    )
    .await
    .unwrap();
    let message = manager.follow_up(1, "second prompt").unwrap();
    assert!(
        message.contains("resumed task #1 in background"),
        "{message}"
    );
    let entry = tokio::time::timeout(
        std::time::Duration::from_secs(2),
        manager.wait(1, &CancellationToken::new()),
    )
    .await
    .expect("background resume timed out")
    .unwrap();
    assert_eq!(entry.status, SubagentStatus::Completed);
    assert_eq!(entry.result.as_ref().unwrap().content, "second result");
    let requests = scripted.requests();
    assert_eq!(requests.len(), 2);
    let texts: Vec<String> = requests[1].messages.iter().map(Message::text).collect();
    assert!(
        texts.iter().any(|text| text.contains("first result")),
        "{texts:?}"
    );
    assert!(
        texts.iter().any(|text| text.contains("second prompt")),
        "{texts:?}"
    );
}

#[tokio::test]
async fn running_task_restores_interrupted_without_restart_and_resumes_explicitly() {
    let dir = tempfile::tempdir().unwrap();
    let blob_dir = dir.path().join("blobs");
    let ctx = ToolContext::new_with_blob_dir(dir.path(), &[], &blob_dir).unwrap();
    let old = Arc::new(SubagentManager::new());
    let cancel = CancellationToken::new();
    let (id, _steer, token) = old.register_scoped(
        SubagentRole::Explorer,
        "task-1".to_string(),
        "original task".to_string(),
        true,
        "mock-model".to_string(),
        None,
        cancel,
    );
    old.attach_meta(
        id,
        crate::subagents::TaskMeta {
            search: false,
            notify_agent: "main".to_string(),
            context_window_tokens: 200_000,
            blob_dir: blob_dir.clone(),
            cwd: ctx.cwd().to_path_buf(),
            scope: Vec::new(),
            worktree: None,
            profile: None,
        },
    );
    old.set_running_for(id, token);
    old.set_turn_for(id, token, 2);
    old.add_usage_for(
        id,
        token,
        Usage {
            input: 5,
            output: 2,
            ..Usage::default()
        },
    );
    let persisted = blob_dir.join("subagents").join("agent-1.json");
    assert!(persisted.exists(), "{}", persisted.display());
    assert!(
        std::fs::read_to_string(&persisted)
            .unwrap()
            .contains("\"Running\""),
        "persisted task should still be marked running"
    );
    drop(old);

    let restored = Arc::new(SubagentManager::new());
    let deliveries = Arc::new(std::sync::Mutex::new(Vec::new()));
    let captured = Arc::clone(&deliveries);
    restored.set_delivery_listener(Arc::new(move |delivery| {
        captured.lock().unwrap().push(delivery);
    }));
    restored.restore(&ctx);
    let entry = restored.get(1).expect("restored interrupted task");
    assert_eq!(entry.status, SubagentStatus::Interrupted);
    assert_eq!(entry.prompt, "original task");
    assert_eq!(entry.turns, 2);
    assert_eq!(entry.usage.input, 5);
    assert_eq!(entry.usage.output, 2);
    assert!(entry.result.is_none());
    assert!(entry
        .error
        .as_deref()
        .is_some_and(|error| error.contains("not restarted")));
    assert_eq!(restored.running_count(), 0);
    assert!(deliveries.lock().unwrap().is_empty());

    let scripted = Arc::new(ScriptedProvider::new(vec![scripted_text(
        "explicitly resumed",
    )]));
    let provider: Arc<dyn Provider> = scripted.clone();
    let tool =
        TaskTool::new(provider, AgentConfig::default(), false).with_manager(Arc::clone(&restored));
    let out = tool
        .execute(
            &ctx,
            json!({"prompt": "continue now", "resume": 1, "background": false}),
            CancellationToken::new(),
        )
        .await
        .unwrap();
    assert_eq!(out.content, "explicitly resumed");
    let requests = scripted.requests();
    assert_eq!(requests.len(), 1);
    let history = requests[0]
        .messages
        .iter()
        .map(Message::text)
        .collect::<Vec<_>>()
        .join("\n");
    assert!(history.contains("original task"), "{history}");
    assert!(history.contains("continue now"), "{history}");
    assert_eq!(restored.get(1).unwrap().status, SubagentStatus::Completed);
    assert!(deliveries.lock().unwrap().is_empty());
}

#[tokio::test]
async fn partial_transcript_restores_and_resumes_after_restart() {
    let dir = tempfile::tempdir().unwrap();
    let blob_dir = dir.path().join("blobs");
    let ctx = ToolContext::new_with_blob_dir(dir.path(), &[], &blob_dir).unwrap();
    let first = Arc::new(ScriptedProvider::new(vec![scripted_text("partial first")]));
    let first_provider: Arc<dyn Provider> = first;
    let first_manager = Arc::new(SubagentManager::new());
    let first_tool = TaskTool::new(first_provider, AgentConfig::default(), false)
        .with_manager(Arc::clone(&first_manager));
    let partial = first_tool
        .execute(
            &ctx,
            json!({"prompt": "first question", "max_turns": 1, "background": false}),
            CancellationToken::new(),
        )
        .await
        .unwrap();
    assert!(partial.trailer.contains("partial: max turns reached"));
    assert_eq!(
        first_manager.get(1).unwrap().status,
        SubagentStatus::Partial
    );
    let persisted = ctx.blob_dir().join("subagents").join("agent-1.json");
    assert!(persisted.exists(), "{}", persisted.display());
    drop(first_tool);
    drop(first_manager);

    let restored = Arc::new(SubagentManager::new());
    restored.restore(&ctx);
    let entry = restored.get(1).expect("restored task");
    assert_eq!(entry.status, SubagentStatus::Partial);
    assert_eq!(entry.result.as_ref().unwrap().content, "partial first");

    let second = Arc::new(ScriptedProvider::new(vec![scripted_text("second result")]));
    let second_provider: Arc<dyn Provider> = second.clone();
    let second_tool = TaskTool::new(second_provider, AgentConfig::default(), false)
        .with_manager(Arc::clone(&restored));
    let resumed = second_tool
        .execute(
            &ctx,
            json!({"prompt": "finish it", "resume": 1, "background": false}),
            CancellationToken::new(),
        )
        .await
        .unwrap();
    assert_eq!(resumed.content, "second result");
    let requests = second.requests();
    assert_eq!(requests.len(), 1);
    let history = requests[0]
        .messages
        .iter()
        .map(Message::text)
        .collect::<Vec<_>>()
        .join("\n");
    assert!(history.contains("first question"), "{history}");
    assert!(history.contains("partial first"), "{history}");
    assert!(history.contains("finish it"), "{history}");
    assert_eq!(restored.get(1).unwrap().status, SubagentStatus::Completed);
}

#[tokio::test]
async fn partial_background_task_is_collectable_via_task_result() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = ToolContext::new(dir.path(), &[]).unwrap();
    let scripted = Arc::new(ScriptedProvider::new(vec![scripted_text("bg partial")]));
    let provider: Arc<dyn Provider> = scripted;
    let manager = Arc::new(SubagentManager::new());
    let tool =
        TaskTool::new(provider, AgentConfig::default(), false).with_manager(Arc::clone(&manager));
    let started = tool
        .execute(
            &ctx,
            json!({"prompt": "background audit", "max_turns": 1, "background": true}),
            CancellationToken::new(),
        )
        .await
        .unwrap();
    assert!(
        started.content.contains("started background task #1"),
        "{}",
        started.content
    );
    let entry = tokio::time::timeout(
        std::time::Duration::from_secs(2),
        manager.wait(1, &CancellationToken::new()),
    )
    .await
    .expect("background task timed out")
    .unwrap();
    assert_eq!(entry.status, SubagentStatus::Partial);
    let result_tool = crate::subagents::TaskResultTool::new(Arc::clone(&manager));
    let collected = result_tool
        .execute(&ctx, json!({"id": 1}), CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(collected.content, "bg partial");
    assert!(
        collected.trailer.contains("partial: max turns reached"),
        "{}",
        collected.trailer
    );
}

#[tokio::test]
async fn subagent_activity_records_user_tool_and_assistant_steps() {
    use crate::subagents::SubagentStepKind;
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("README.md"), "hello from readme\n").unwrap();
    let ctx =
        ToolContext::new_with_blob_dir(dir.path(), &[], dir.path().join("activity-blobs")).unwrap();
    let scripted = Arc::new(ScriptedProvider::new(vec![
        scripted_tool("read", "c1", r#"{"path":"README.md"}"#),
        scripted_text("Found the README."),
    ]));
    let provider: Arc<dyn Provider> = scripted;
    let manager = Arc::new(SubagentManager::new());
    let tool =
        TaskTool::new(provider, AgentConfig::default(), false).with_manager(Arc::clone(&manager));
    let out = tool
        .execute(
            &ctx,
            json!({"prompt": "audit the readme", "background": false}),
            CancellationToken::new(),
        )
        .await
        .unwrap();
    assert_eq!(out.content, "Found the README.");
    let steps = manager.steps(1).expect("live activity");
    assert!(steps.iter().any(|step| matches!(
        &step.kind,
        SubagentStepKind::User { text } if text == "audit the readme"
    )));
    assert!(steps.iter().any(|step| matches!(
        &step.kind,
        SubagentStepKind::Tool {
            name,
            output: Some(output),
            ok: Some(true),
            ..
        } if name == "read" && output.contains("hello from readme")
    )));
    assert!(steps.iter().any(|step| matches!(
        &step.kind,
        SubagentStepKind::Assistant { text } if text.contains("Found the README.")
    )));

    let restored = Arc::new(SubagentManager::new());
    restored.restore(&ctx);
    let restored_steps = restored.steps(1).expect("restored activity");
    assert!(restored_steps.iter().any(|step| matches!(
        &step.kind,
        SubagentStepKind::Tool {
            name,
            output: Some(output),
            ok: Some(true),
            ..
        } if name == "read" && output.contains("hello from readme")
    )));
    assert!(restored_steps.iter().any(|step| matches!(
        &step.kind,
        SubagentStepKind::Assistant { text } if text.contains("Found the README.")
    )));
}
