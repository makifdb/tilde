//! Unit tests for the subagent manager.

use super::*;

#[test]
fn manager_tracks_progress_steering_and_cancel() {
    let manager = SubagentManager::new();
    let cancel = CancellationToken::new();
    let (id, steering) = manager.register(
        SubagentRole::Worker,
        "worker-1".to_string(),
        "fix parser".to_string(),
        true,
        "deepseek-flash".to_string(),
        Some("high".to_string()),
        cancel.clone(),
    );
    assert_eq!(id, 1);
    let entry = manager.get(id).unwrap();
    assert_eq!(entry.status, SubagentStatus::Queued);
    assert!(entry.background);
    assert_eq!(entry.model, "deepseek-flash");
    assert_eq!(entry.variant.as_deref(), Some("high"));
    assert_eq!(manager.running_count(), 1);

    manager.set_running(id);
    manager.set_turn(id, 2);
    manager.set_tool(id, Some("read: src/a.rs".to_string()));
    manager.add_usage(
        id,
        Usage {
            input: 10,
            output: 5,
            ..Usage::default()
        },
    );
    let entry = manager.get(id).unwrap();
    assert_eq!(entry.status, SubagentStatus::Running);
    assert_eq!(entry.turns, 2);
    assert_eq!(entry.current_tool.as_deref(), Some("read: src/a.rs"));
    assert_eq!(entry.usage.input, 10);

    manager.steer(id, "focus on the lexer").unwrap();
    {
        let queue = steering.lock().unwrap();
        assert_eq!(queue.len(), 1);
        assert_eq!(queue[0].text, "focus on the lexer");
    }
    assert!(manager.steer(id, "  ").is_err());

    assert!(manager.cancel(id));
    assert!(cancel.is_cancelled());
    assert_eq!(manager.get(id).unwrap().status, SubagentStatus::Cancelled);
    assert_eq!(manager.running_count(), 0);
    assert!(!manager.cancel(id));
    assert!(manager.steer(id, "too late").is_err());
    assert!(manager.claim_background_usage(id).is_some());
    assert!(manager.claim_background_usage(id).is_none());
}

#[tokio::test]
async fn wait_wakes_on_completion_and_usage_is_claimed_once() {
    let manager = Arc::new(SubagentManager::new());
    let usage = Usage {
        input: 10,
        output: 5,
        ..Usage::default()
    };
    let (id, _steering) = manager.register(
        SubagentRole::Worker,
        "worker-1".to_string(),
        "task".to_string(),
        true,
        "model".to_string(),
        None,
        CancellationToken::new(),
    );
    let waiter_manager = Arc::clone(&manager);
    let waiter = tokio::spawn(async move {
        let cancel = CancellationToken::new();
        waiter_manager.wait(id, &cancel).await
    });
    tokio::task::yield_now().await;
    manager.set_running(id);
    manager.complete(
        id,
        SubagentResult {
            content: "done".to_string(),
            summary: "worker: 1 turns · 15 tokens".to_string(),
            trailer: "files changed: none".to_string(),
            usage,
            changed_files: Vec::new(),
            worktree: None,
            partial: false,
        },
    );
    let entry = waiter.await.unwrap().unwrap();
    assert_eq!(entry.status, SubagentStatus::Completed);
    assert_eq!(entry.result.as_ref().unwrap().content, "done");
    assert_eq!(manager.claim_background_usage(id), Some(usage));
    assert_eq!(manager.claim_background_usage(id), None);
}

#[tokio::test]
async fn wait_can_be_cancelled_without_cancelling_the_task() {
    let manager = SubagentManager::new();
    let (id, _) = manager.register(
        SubagentRole::Worker,
        "worker-1".to_string(),
        "task".to_string(),
        true,
        "model".to_string(),
        None,
        CancellationToken::new(),
    );
    let cancel = CancellationToken::new();
    cancel.cancel();
    assert_eq!(
        manager.wait(id, &cancel).await.unwrap_err(),
        WaitError::Cancelled
    );
    assert_eq!(manager.get(id).unwrap().status, SubagentStatus::Queued);
}

#[test]
fn background_delivery_renders_automated_report_prompt() {
    let delivery = BackgroundDelivery {
        id: 3,
        role: SubagentRole::Worker,
        label: "worker-1 (fix parser)".to_string(),
        status: SubagentStatus::Completed,
        content: "Fixed the parser.\nTests pass.".to_string(),
        summary: "worker: 4 turns · 120 tokens".to_string(),
        trailer: "files changed: src/parser.rs".to_string(),
        error: None,
        usage: Usage::default(),
    };
    let notice = delivery.notice();
    assert!(notice.contains("background worker #3"), "{notice}");
    let prompt = delivery.prompt_text();
    assert!(prompt.starts_with("[background-task-result]"), "{prompt}");
    assert!(
        prompt.contains("automated event, not a user message"),
        "{prompt}"
    );
    assert!(prompt.contains("Fixed the parser."), "{prompt}");
    assert!(prompt.contains("files changed: src/parser.rs"), "{prompt}");
    assert!(prompt.contains("worker resume=3"), "{prompt}");

    let failed = BackgroundDelivery {
        status: SubagentStatus::Failed,
        error: Some("provider timeout".to_string()),
        content: String::new(),
        ..delivery
    };
    let prompt = failed.prompt_text();
    assert!(prompt.contains("status failed"), "{prompt}");
    assert!(prompt.contains("error: provider timeout"), "{prompt}");
    assert!(prompt.contains("resume=3"), "{prompt}");
}

#[tokio::test]
async fn awaiting_waiter_suppresses_duplicate_delivery() {
    let manager = Arc::new(SubagentManager::new());
    let delivered = Arc::new(Mutex::new(Vec::new()));
    let captured = Arc::clone(&delivered);
    manager.set_delivery_listener(Arc::new(move |delivery| {
        captured.lock().unwrap().push(delivery);
    }));
    let (id, _) = manager.register(
        SubagentRole::Explorer,
        "task-1".to_string(),
        "inspect".to_string(),
        true,
        "model".to_string(),
        None,
        CancellationToken::new(),
    );
    let waiting_manager = Arc::clone(&manager);
    let waiter = tokio::spawn(async move {
        waiting_manager
            .wait(id, &CancellationToken::new())
            .await
            .unwrap()
    });
    while manager.lock().awaited.get(&id).copied().unwrap_or(0) == 0 {
        tokio::task::yield_now().await;
    }
    let delivery = BackgroundDelivery {
        id,
        role: SubagentRole::Explorer,
        label: "task-1".to_string(),
        status: SubagentStatus::Completed,
        content: "inline".to_string(),
        summary: String::new(),
        trailer: String::new(),
        error: None,
        usage: Usage::default(),
    };
    assert!(manager.deliver_background(delivery));
    assert!(delivered.lock().unwrap().is_empty());
    manager.complete(
        id,
        SubagentResult {
            content: "inline".to_string(),
            summary: "task: 1 turns".to_string(),
            trailer: String::new(),
            usage: Usage::default(),
            changed_files: Vec::new(),
            worktree: None,
            partial: false,
        },
    );
    let entry = waiter.await.unwrap();
    assert_eq!(entry.result.unwrap().content, "inline");
}

#[test]
fn switch_session_cancels_old_runs_and_ignores_stale_updates() {
    let dir = tempfile::tempdir().unwrap();
    let old_blob = dir.path().join("old-blobs");
    let new_blob = dir.path().join("new-blobs");
    let cwd = dir.path().canonicalize().unwrap();
    let seed = SubagentManager::new();
    let seed_cancel = CancellationToken::new();
    let (id, _steer, seed_token) = seed.register_scoped(
        SubagentRole::Explorer,
        "task-1".to_string(),
        "persisted task".to_string(),
        true,
        "model".to_string(),
        None,
        seed_cancel,
    );
    seed.attach_meta(
        id,
        TaskMeta {
            search: false,
            notify_agent: "main".to_string(),
            context_window_tokens: 200_000,
            blob_dir: new_blob.clone(),
            cwd: cwd.clone(),
            scope: Vec::new(),
            worktree: None,
            profile: None,
        },
    );
    seed.set_running_for(id, seed_token);
    drop(seed);

    let manager = Arc::new(SubagentManager::new());
    let deliveries = Arc::new(Mutex::new(Vec::new()));
    let captured = Arc::clone(&deliveries);
    manager.set_delivery_listener(Arc::new(move |delivery| {
        captured.lock().unwrap().push(delivery);
    }));
    let old_cancel = CancellationToken::new();
    let (old_id, _old_steer, old_token) = manager.register_scoped(
        SubagentRole::Explorer,
        "task-1".to_string(),
        "old running".to_string(),
        true,
        "model".to_string(),
        None,
        old_cancel.clone(),
    );
    manager.attach_meta(
        old_id,
        TaskMeta {
            search: false,
            notify_agent: "main".to_string(),
            context_window_tokens: 200_000,
            blob_dir: old_blob,
            cwd: cwd.clone(),
            scope: Vec::new(),
            worktree: None,
            profile: None,
        },
    );
    manager.set_running_for(old_id, old_token);

    let new_ctx = ToolContext::new_with_blob_dir(&cwd, &[], &new_blob).unwrap();
    manager.switch_session(&new_ctx);
    assert!(old_cancel.is_cancelled());
    let entry = manager.get(1).expect("restored task");
    assert_eq!(entry.status, SubagentStatus::Interrupted);
    assert_eq!(entry.prompt, "persisted task");
    assert_eq!(entry.turns, 0);
    assert!(deliveries.lock().unwrap().is_empty());

    manager.set_turn_for(1, old_token, 77);
    manager.complete_for(
        1,
        old_token,
        SubagentResult {
            content: "stale result".to_string(),
            summary: "stale".to_string(),
            trailer: String::new(),
            usage: Usage::default(),
            changed_files: Vec::new(),
            worktree: None,
            partial: false,
        },
    );
    let entry = manager.get(1).expect("restored task");
    assert_eq!(entry.status, SubagentStatus::Interrupted);
    assert_eq!(entry.turns, 0);
    assert!(entry.result.is_none());
    assert!(deliveries.lock().unwrap().is_empty());
}

#[test]
fn clear_session_cancels_active_children_and_drops_tasks() {
    let manager = Arc::new(SubagentManager::new());
    let deliveries = Arc::new(Mutex::new(Vec::new()));
    let captured = Arc::clone(&deliveries);
    manager.set_delivery_listener(Arc::new(move |delivery| {
        captured.lock().unwrap().push(delivery);
    }));
    let cancel = CancellationToken::new();
    let (id, _steer, token) = manager.register_scoped(
        SubagentRole::Explorer,
        "task-1".to_string(),
        "old running".to_string(),
        true,
        "model".to_string(),
        None,
        cancel.clone(),
    );
    manager.set_running_for(id, token);
    manager.clear_session();
    assert!(cancel.is_cancelled());
    assert!(manager.list().is_empty());
    assert_eq!(manager.running_count(), 0);
    let stale = BackgroundDelivery {
        id,
        role: SubagentRole::Explorer,
        label: "task-1".to_string(),
        status: SubagentStatus::Failed,
        content: String::new(),
        summary: String::new(),
        trailer: String::new(),
        error: Some("stale".to_string()),
        usage: Usage::default(),
    };
    assert!(manager.deliver_background_for(token, stale));
    assert!(deliveries.lock().unwrap().is_empty());
}

#[tokio::test]
async fn task_result_tool_reports_progress_and_collects_results() {
    let manager = Arc::new(SubagentManager::new());
    let (id, _) = manager.register(
        SubagentRole::Explorer,
        "task-1".to_string(),
        "find it".to_string(),
        true,
        "model".to_string(),
        None,
        CancellationToken::new(),
    );
    let tool = TaskResultTool::new(Arc::clone(&manager));
    let ctx = ToolContext::new(std::env::temp_dir(), &[]).unwrap();
    manager.set_running(id);
    manager.set_turn(id, 1);
    let out = tool
        .execute(&ctx, json!({"id": id}), CancellationToken::new())
        .await
        .unwrap();
    assert!(out.content.contains("is running"), "{}", out.content);
    assert!(out.content.contains("turn 1"), "{}", out.content);

    let usage = Usage {
        input: 7,
        output: 3,
        ..Usage::default()
    };
    manager.complete(
        id,
        SubagentResult {
            content: "findings".to_string(),
            summary: "task: 1 turns · 10 tokens".to_string(),
            trailer: "files changed: none".to_string(),
            usage,
            changed_files: Vec::new(),
            worktree: None,
            partial: false,
        },
    );
    let out = tool
        .execute(&ctx, json!({"id": id}), CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(out.content, "findings");
    assert_eq!(out.trailer, "files changed: none");
    assert_eq!(out.usage, Some(usage));
    let again = tool
        .execute(&ctx, json!({"id": id}), CancellationToken::new())
        .await
        .unwrap();
    assert!(again.usage.is_none());

    let (failed_id, _) = manager.register(
        SubagentRole::Worker,
        "worker-2".to_string(),
        "bad".to_string(),
        true,
        "model".to_string(),
        None,
        CancellationToken::new(),
    );
    manager.fail(failed_id, "boom".to_string());
    let failed = tool
        .execute(&ctx, json!({"id": failed_id}), CancellationToken::new())
        .await
        .unwrap();
    assert!(
        failed.content.contains("failed: boom"),
        "{}",
        failed.content
    );

    let missing = tool
        .execute(&ctx, json!({"id": 999}), CancellationToken::new())
        .await
        .unwrap_err();
    assert!(missing.to_string().contains("no task #999"), "{missing}");
}

#[tokio::test]
async fn task_result_actions_list_wait_cancel_and_send() {
    let manager = Arc::new(SubagentManager::new());
    let (id, _steer) = manager.register(
        SubagentRole::Explorer,
        "task-1".to_string(),
        "find it".to_string(),
        true,
        "model".to_string(),
        None,
        CancellationToken::new(),
    );
    manager.set_running(id);
    let tool = TaskResultTool::new(Arc::clone(&manager));
    let ctx = ToolContext::new(std::env::temp_dir(), &[]).unwrap();
    let list = tool
        .execute(&ctx, json!({"action": "list"}), CancellationToken::new())
        .await
        .unwrap();
    assert!(list.content.contains("#1 task-1"), "{}", list.content);
    let cancel = tool
        .execute(
            &ctx,
            json!({"action": "cancel", "id": id}),
            CancellationToken::new(),
        )
        .await
        .unwrap();
    assert!(cancel.content.contains("cancelling task #1"));
    let entry = manager.get(id).unwrap();
    assert_eq!(entry.status, SubagentStatus::Cancelled);
}

#[tokio::test]
async fn cancelling_task_kills_its_owned_jobs() {
    let manager = SubagentManager::new();
    let jobs = Arc::new(crate::jobs::JobManager::new(None));
    manager.set_job_manager(Arc::clone(&jobs));
    let id = jobs
        .start_with_owner(
            &std::env::temp_dir(),
            "sleep 5",
            Some("worker-1".to_string()),
        )
        .unwrap();
    let (task_id, _) = manager.register(
        SubagentRole::Worker,
        "worker-1".to_string(),
        "p".to_string(),
        true,
        "model".to_string(),
        None,
        CancellationToken::new(),
    );
    manager.set_running(task_id);
    assert!(manager.cancel(task_id));
    assert_eq!(jobs.running_len(), 0);
    assert!(jobs.output(id).unwrap().contains("killed"));
}

#[test]
fn finished_tasks_are_pruned_but_running_tasks_stay_visible() {
    let manager = SubagentManager::new();
    let (_running_id, _) = manager.register(
        SubagentRole::Worker,
        "running".to_string(),
        "p".to_string(),
        false,
        "m".to_string(),
        None,
        CancellationToken::new(),
    );
    manager.set_running(1);
    for index in 0..20 {
        let (id, _) = manager.register(
            SubagentRole::Explorer,
            format!("explorer-{index}"),
            "p".to_string(),
            false,
            "m".to_string(),
            None,
            CancellationToken::new(),
        );
        manager.complete(
            id,
            SubagentResult {
                content: "ok".to_string(),
                summary: "task: 1 turns".to_string(),
                trailer: String::new(),
                usage: Usage::default(),
                changed_files: Vec::new(),
                worktree: None,
                partial: false,
            },
        );
    }
    let entries = manager.list();
    assert!(entries.len() <= MAX_FINISHED_TASKS + 1, "{}", entries.len());
    assert!(entries.iter().any(|entry| entry.id == 1));
    assert!(entries.iter().all(|entry| entry.id != 2));
}

#[test]
fn metadata_stays_small_and_transcript_restores_from_sidecar() {
    let dir = tempfile::tempdir().unwrap();
    let blob = dir.path().join("blobs");
    let cwd = dir.path().canonicalize().unwrap();
    let manager = SubagentManager::new();
    let cancel = CancellationToken::new();
    let (id, _steer, token) = manager.register_scoped(
        SubagentRole::Explorer,
        "task-1".to_string(),
        "inspect".to_string(),
        true,
        "model".to_string(),
        None,
        cancel,
    );
    manager.attach_meta(
        id,
        TaskMeta {
            search: false,
            notify_agent: "main".to_string(),
            context_window_tokens: 200_000,
            blob_dir: blob.clone(),
            cwd: cwd.clone(),
            scope: Vec::new(),
            worktree: None,
            profile: None,
        },
    );
    manager.set_running_for(id, token);
    let messages: Vec<Message> = (0..64)
        .map(|index| Message::user(format!("message {index} {}", "x".repeat(256))))
        .collect();
    let context = ToolContext::new_with_blob_dir(&cwd, &[], &blob).unwrap();
    manager.save_resume_for(
        id,
        token,
        ResumeState {
            role: SubagentRole::Explorer,
            label: "task-1".to_string(),
            model: "model".to_string(),
            variant: None,
            search: false,
            context,
            messages: messages.clone(),
            notify_agent: "main".to_string(),
            context_window_tokens: 200_000,
            worktree: None,
            profile: None,
        },
    );
    manager.set_turn_for(id, token, 7);
    manager.add_usage_for(
        id,
        token,
        Usage {
            input: 12,
            output: 3,
            ..Usage::default()
        },
    );
    manager.lock().writer.flush();

    let meta_path = blob.join("subagents").join("agent-1.json");
    let metadata: Value = serde_json::from_slice(&std::fs::read(&meta_path).unwrap()).unwrap();
    assert!(metadata.get("messages").is_none(), "{metadata}");
    assert_eq!(metadata["turns"], 7);
    let sidecar_path = blob.join("subagents").join("agent-1.messages.json");
    let first = std::fs::read(&sidecar_path).unwrap();
    let restored_messages: Vec<Message> = serde_json::from_slice(&first).unwrap();
    assert_eq!(restored_messages.len(), messages.len());

    manager.set_turn_for(id, token, 9);
    let second = std::fs::read(&sidecar_path).unwrap();
    assert_eq!(first, second, "turn updates must not rewrite transcript");
    drop(manager);

    let restored = SubagentManager::new();
    let parent = ToolContext::new_with_blob_dir(&cwd, &[], &blob).unwrap();
    restored.restore(&parent);
    let snapshot = restored.resume_snapshot(id).unwrap();
    assert_eq!(snapshot.messages.len(), messages.len());
    assert_eq!(snapshot.messages[63].role, Role::User);
}

#[test]
fn rapid_metadata_updates_leave_valid_json_without_temp_leftovers() {
    let dir = tempfile::tempdir().unwrap();
    let blob = dir.path().join("blobs");
    let cwd = dir.path().canonicalize().unwrap();
    let manager = SubagentManager::new();
    let (id, _steer, token) = manager.register_scoped(
        SubagentRole::Explorer,
        "task-1".to_string(),
        "inspect".to_string(),
        true,
        "model".to_string(),
        None,
        CancellationToken::new(),
    );
    manager.attach_meta(
        id,
        TaskMeta {
            search: false,
            notify_agent: "main".to_string(),
            context_window_tokens: 200_000,
            blob_dir: blob.clone(),
            cwd: cwd.clone(),
            scope: Vec::new(),
            worktree: None,
            profile: None,
        },
    );
    let meta_path = blob.join("subagents").join("agent-1.json");
    for turn in 0..100u32 {
        manager.set_turn_for(id, token, turn);
        if let Ok(bytes) = std::fs::read(&meta_path) {
            let _: Value = serde_json::from_slice(&bytes).expect("metadata must stay valid JSON");
        }
    }
    manager.lock().writer.flush();
    let entries: Vec<String> = std::fs::read_dir(blob.join("subagents"))
        .unwrap()
        .flatten()
        .filter_map(|entry| entry.file_name().into_string().ok())
        .collect();
    assert!(
        entries.iter().all(|name| !name.ends_with(".tmp")),
        "leftover temp files: {entries:?}"
    );
    let metadata: Value = serde_json::from_slice(&std::fs::read(&meta_path).unwrap()).unwrap();
    assert_eq!(metadata["turns"], 99);
    let _ = cwd;
}
