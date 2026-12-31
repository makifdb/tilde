use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tilde_core::{
    AgentConfig, AgentEvent, ApprovalPolicy, AttachmentBlock, ContentBlock, Message, ProviderEvent,
    Role, RunEnd, Session, StopReason, ToolCall, ToolContext, ToolRegistry, ToolResult, Usage,
    UserPrompt,
};
use tilde_host::LocalHost;
use tilde_providers::{MockProvider, ScriptedProvider};

type HookCall = (Option<PathBuf>, PathBuf);

#[tokio::test]
async fn events_flow_one_way_from_agent_to_subscriber() {
    let provider = Arc::new(MockProvider::new("hello from mock"));
    let context = ToolContext::new(std::env::temp_dir(), &[]).unwrap();
    let (handle, mut events) = LocalHost::spawn_with(
        provider,
        AgentConfig::default(),
        Arc::new(ToolRegistry::new()),
        Arc::new(ApprovalPolicy::DenyAll),
        context,
        None,
        Vec::new(),
    );

    handle.prompt("hi");

    let mut deltas = String::new();
    let mut saw_run_started = false;
    let mut saw_completed = false;
    let mut run_end = None;

    while let Some(event) = events.recv().await {
        match event {
            AgentEvent::RunStarted => saw_run_started = true,
            AgentEvent::MessageDelta { delta } => deltas.push_str(&delta),
            AgentEvent::MessageCompleted { stop } => {
                assert_eq!(stop, StopReason::Stop);
                saw_completed = true;
            }
            AgentEvent::RunFinished { reason } => {
                run_end = Some(reason);
                break;
            }
            _ => {}
        }
    }

    assert!(saw_run_started);
    assert!(saw_completed);
    assert_eq!(deltas, "hello from mock");
    assert_eq!(run_end, Some(RunEnd::Completed));

    handle.shutdown();
}

fn attachment(name: &str) -> AttachmentBlock {
    AttachmentBlock {
        mime: Arc::from("image/png"),
        data: Arc::from("QUJD"),
        name: Some(Arc::from(name)),
        width: Some(4),
        height: Some(3),
        bytes: 3,
    }
}

async fn wait_for_run_finished(
    events: &mut tokio::sync::mpsc::UnboundedReceiver<AgentEvent>,
) -> RunEnd {
    loop {
        if let AgentEvent::RunFinished { reason } = events.recv().await.expect("event channel") {
            return reason;
        }
    }
}

#[tokio::test]
async fn retry_preserves_attachments_in_provider_requests() {
    let provider = Arc::new(ScriptedProvider::new(vec![
        vec![
            ProviderEvent::Text("ok".into()),
            ProviderEvent::Done {
                stop: StopReason::Stop,
            },
        ],
        vec![
            ProviderEvent::Text("ok".into()),
            ProviderEvent::Done {
                stop: StopReason::Stop,
            },
        ],
    ]));
    let context = ToolContext::new(std::env::temp_dir(), &[]).unwrap();
    let (handle, mut events) = LocalHost::spawn_with(
        provider.clone(),
        AgentConfig::default(),
        Arc::new(ToolRegistry::new()),
        Arc::new(ApprovalPolicy::AllowAll),
        context,
        None,
        Vec::new(),
    );
    let image = attachment("shot.png");
    handle.prompt(UserPrompt::with_attachments("look", vec![image.clone()]));
    assert_eq!(wait_for_run_finished(&mut events).await, RunEnd::Completed);

    handle.retry();
    assert_eq!(wait_for_run_finished(&mut events).await, RunEnd::Completed);

    let requests = provider.requests();
    assert_eq!(requests.len(), 2);
    for request in &requests {
        let user = request
            .messages
            .iter()
            .rev()
            .find(|message| message.role == Role::User)
            .expect("user message");
        assert_eq!(
            user.attachments().cloned().collect::<Vec<_>>(),
            vec![image.clone()]
        );
    }
    handle.shutdown();
}

#[tokio::test]
async fn export_markdown_includes_tool_result_attachments() {
    let provider = Arc::new(MockProvider::new("ok"));
    let context = ToolContext::new(std::env::temp_dir(), &[]).unwrap();
    let messages = vec![
        Message::assistant_blocks(
            vec![ContentBlock::ToolCall(ToolCall {
                id: Arc::from("call_1"),
                name: Arc::from("read"),
                arguments: Arc::from("{\"path\":\"shot.png\"}"),
            })],
            Usage::default(),
            StopReason::Stop,
        ),
        Message::tool(ToolResult {
            call_id: Arc::from("call_1"),
            content: "Read image file [image/png]".to_string(),
            is_error: false,
            usage: None,
            attachments: vec![attachment("shot.png")],
        }),
    ];
    let (handle, mut events) = LocalHost::spawn_with(
        provider,
        AgentConfig::default(),
        Arc::new(ToolRegistry::new()),
        Arc::new(ApprovalPolicy::AllowAll),
        context,
        None,
        messages,
    );
    let path = std::env::temp_dir().join(format!(
        "tilde-export-tool-attachment-{}.md",
        std::process::id()
    ));
    let _ = std::fs::remove_file(&path);
    handle.export(Some(path.clone()));
    loop {
        if let AgentEvent::Notice { message } = events.recv().await.expect("event channel") {
            if message.contains("exported") {
                break;
            }
        }
    }
    let exported = std::fs::read_to_string(&path).unwrap();
    assert!(
        exported.contains("[attachment 1: shot.png 4×3 3 B]"),
        "{exported}"
    );
    assert!(!exported.contains("QUJD"), "base64 leaked into export");
    let _ = std::fs::remove_file(path);
    handle.shutdown();
}

#[tokio::test]
async fn resume_rebases_tool_context_and_calls_hook() {
    let dir = std::env::temp_dir().join(format!(
        "tilde-resume-hook-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let cwd = dir.join("workspace");
    std::fs::create_dir_all(&cwd).unwrap();
    let session_path = dir.join("resume-target.jsonl");
    {
        let (mut session, _) = Session::open(&session_path).unwrap();
        session.append(&Message::user("old prompt")).unwrap();
    }
    let provider = Arc::new(MockProvider::new("hello"));
    let old_blob = dir.join("old.blobs");
    let context = ToolContext::new_with_blob_dir(&cwd, &[], &old_blob).unwrap();
    let (handle, mut events) = LocalHost::spawn_with(
        provider,
        AgentConfig::default(),
        Arc::new(ToolRegistry::new()),
        Arc::new(ApprovalPolicy::DenyAll),
        context,
        None,
        Vec::new(),
    );
    let observed: Arc<Mutex<Option<(bool, bool)>>> = Arc::new(Mutex::new(None));
    let captured = Arc::clone(&observed);
    let expected = session_path.clone();
    handle.set_session_switch_hook(Arc::new(move |path: Option<&Path>, ctx: &ToolContext| {
        let path = path.expect("resume has a session path");
        *captured.lock().unwrap() = Some((
            path == expected,
            ctx.blob_dir() == expected.with_extension("blobs"),
        ));
    }));
    handle.resume(session_path.clone());
    let mut saw_resume = false;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while !saw_resume {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        let Some(event) = tokio::time::timeout(remaining, events.recv())
            .await
            .expect("resume event timed out")
        else {
            break;
        };
        let reason = match &event {
            AgentEvent::SessionChanged { reason, .. }
            | AgentEvent::SessionWindow { reason, .. } => Some(reason.as_str()),
            _ => None,
        };
        if reason == Some("resume") {
            saw_resume = true;
        }
    }
    assert!(saw_resume, "expected a resume SessionChanged event");
    let observed = (*observed.lock().unwrap()).expect("resume hook ran");
    assert_eq!(observed, (true, true));
    handle.shutdown();
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn resume_keeps_selected_variant_when_session_has_none() {
    let dir = std::env::temp_dir().join(format!(
        "tilde-resume-variant-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let session_path = dir.join("resume-variant.jsonl");
    {
        let (mut session, _) = Session::open(&session_path).unwrap();
        session.append(&Message::user("old prompt")).unwrap();
    }
    let provider = Arc::new(ScriptedProvider::new(vec![vec![
        ProviderEvent::Text("ok".into()),
        ProviderEvent::Done {
            stop: StopReason::Stop,
        },
    ]]));
    let context =
        ToolContext::new_with_blob_dir(&dir, &[], session_path.with_extension("blobs")).unwrap();
    let config = AgentConfig {
        reasoning_effort: Some("max".to_string()),
        ..AgentConfig::default()
    };
    let (handle, mut events) = LocalHost::spawn_with(
        provider.clone(),
        config,
        Arc::new(ToolRegistry::new()),
        Arc::new(ApprovalPolicy::DenyAll),
        context,
        None,
        Vec::new(),
    );

    handle.resume(session_path.clone());
    let variant = loop {
        match events.recv().await.expect("event channel") {
            AgentEvent::SessionWindow {
                reason, variant, ..
            } if reason == "resume" => break variant,
            _ => {}
        }
    };
    assert_eq!(variant.as_deref(), Some("max"));

    handle.prompt("next");
    assert_eq!(wait_for_run_finished(&mut events).await, RunEnd::Completed);
    let requests = provider.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].reasoning_effort.as_deref(), Some("max"));
    handle.shutdown();

    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    let reopened = loop {
        match Session::open(&session_path) {
            Ok((session, _)) => break session,
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                assert!(tokio::time::Instant::now() < deadline);
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            Err(error) => panic!("cannot reopen session: {error}"),
        }
    };
    assert_eq!(reopened.recorded_variant(), Some("max"));
    drop(reopened);
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn resume_restores_recorded_variant() {
    let dir = std::env::temp_dir().join(format!(
        "tilde-resume-recorded-variant-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let session_path = dir.join("resume-recorded.jsonl");
    {
        let (mut session, _) = Session::open(&session_path).unwrap();
        session.record_variant(Some("high")).unwrap();
        session.append(&Message::user("old prompt")).unwrap();
    }
    let provider = Arc::new(ScriptedProvider::new(vec![vec![
        ProviderEvent::Text("ok".into()),
        ProviderEvent::Done {
            stop: StopReason::Stop,
        },
    ]]));
    let context =
        ToolContext::new_with_blob_dir(&dir, &[], session_path.with_extension("blobs")).unwrap();
    let config = AgentConfig {
        reasoning_effort: Some("max".to_string()),
        ..AgentConfig::default()
    };
    let (handle, mut events) = LocalHost::spawn_with(
        provider.clone(),
        config,
        Arc::new(ToolRegistry::new()),
        Arc::new(ApprovalPolicy::DenyAll),
        context,
        None,
        Vec::new(),
    );

    handle.resume(session_path);
    let variant = loop {
        match events.recv().await.expect("event channel") {
            AgentEvent::SessionWindow {
                reason, variant, ..
            } if reason == "resume" => break variant,
            _ => {}
        }
    };
    assert_eq!(variant.as_deref(), Some("high"));
    handle.prompt("next");
    assert_eq!(wait_for_run_finished(&mut events).await, RunEnd::Completed);
    let requests = provider.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].reasoning_effort.as_deref(), Some("high"));
    handle.shutdown();
    let _ = std::fs::remove_dir_all(&dir);
}

async fn wait_for_session_reason(
    events: &mut tokio::sync::mpsc::UnboundedReceiver<AgentEvent>,
    reason: &str,
) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        let Some(event) = tokio::time::timeout(remaining, events.recv())
            .await
            .unwrap_or_else(|_| panic!("session event timed out waiting for {reason}"))
        else {
            panic!("event channel closed while waiting for {reason}");
        };
        let observed = match event {
            AgentEvent::SessionChanged {
                reason: observed, ..
            }
            | AgentEvent::SessionWindow {
                reason: observed, ..
            } => Some(observed),
            _ => None,
        };
        if observed.as_deref() == Some(reason) {
            return;
        }
    }
}

#[tokio::test]
async fn session_switch_hook_fires_for_undo_fork_and_new() {
    let dir = std::env::temp_dir().join(format!(
        "tilde-switch-hook-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let cwd = dir.join("workspace");
    std::fs::create_dir_all(&cwd).unwrap();
    let source = dir.join("base.jsonl");
    {
        let (mut session, _) = Session::open(&source).unwrap();
        session.append(&Message::user("u1")).unwrap();
        session
            .append(&Message::assistant(
                "a1",
                Usage::default(),
                StopReason::Stop,
            ))
            .unwrap();
        session.append(&Message::user("u2")).unwrap();
        session
            .append(&Message::assistant(
                "a2",
                Usage::default(),
                StopReason::Stop,
            ))
            .unwrap();
    }
    let (session, messages) = Session::open(&source).unwrap();
    let provider = Arc::new(MockProvider::new("hello"));
    let context = ToolContext::new_with_blob_dir(&cwd, &[], dir.join("old.blobs")).unwrap();
    let (handle, mut events) = LocalHost::spawn_with(
        provider,
        AgentConfig::default(),
        Arc::new(ToolRegistry::new()),
        Arc::new(ApprovalPolicy::DenyAll),
        context,
        Some(session),
        messages,
    );
    let calls: Arc<Mutex<Vec<HookCall>>> = Arc::new(Mutex::new(Vec::new()));
    let captured = Arc::clone(&calls);
    handle.set_session_switch_hook(Arc::new(move |path, ctx| {
        captured
            .lock()
            .unwrap()
            .push((path.map(Path::to_path_buf), ctx.blob_dir().to_path_buf()));
    }));

    handle.undo();
    wait_for_session_reason(&mut events, "undo").await;
    handle.fork();
    wait_for_session_reason(&mut events, "fork").await;
    handle.new_session();
    wait_for_session_reason(&mut events, "new").await;

    let calls = calls.lock().unwrap().clone();
    assert_eq!(calls.len(), 3, "{calls:?}");
    let source_blob = source.with_extension("blobs");
    assert_eq!(calls[0].0.as_deref(), Some(source.as_path()));
    assert_eq!(calls[0].1, source_blob);
    let fork_path = calls[1].0.as_ref().expect("fork session path");
    assert!(
        fork_path.to_string_lossy().contains("-fork-"),
        "fork path missing -fork-: {}",
        fork_path.display()
    );
    assert_eq!(calls[1].1, fork_path.with_extension("blobs"));
    let new_path = calls[2].0.as_ref().expect("new session path");
    let new_name = new_path
        .file_name()
        .and_then(|name| name.to_str())
        .expect("new session file name");
    assert!(
        new_name.starts_with("session-") && !new_name.contains("-new-"),
        "new session should use a fresh path, got {}",
        new_path.display()
    );
    assert_eq!(calls[2].1, new_path.with_extension("blobs"));
    assert_ne!(calls[0].0, calls[1].0);
    assert_ne!(calls[1].0, calls[2].0);
    handle.shutdown();
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn undo_rewinds_the_existing_session_file_in_place() {
    let dir = std::env::temp_dir().join(format!(
        "tilde-undo-in-place-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let cwd = dir.join("workspace");
    std::fs::create_dir_all(&cwd).unwrap();
    let source = dir.join("main.jsonl");
    let (session, messages) = Session::open(&source).unwrap();
    let provider = Arc::new(MockProvider::new("ok"));
    let context =
        ToolContext::new_with_blob_dir(&cwd, &[], source.with_extension("blobs")).unwrap();
    let (handle, mut events) = LocalHost::spawn_with(
        provider,
        AgentConfig::default(),
        Arc::new(ToolRegistry::new()),
        Arc::new(ApprovalPolicy::DenyAll),
        context,
        Some(session),
        messages,
    );

    handle.prompt("first prompt");
    assert_eq!(wait_for_run_finished(&mut events).await, RunEnd::Completed);
    handle.prompt("second prompt");
    assert_eq!(wait_for_run_finished(&mut events).await, RunEnd::Completed);
    handle.undo();
    wait_for_session_reason(&mut events, "undo").await;

    let jsonl: Vec<PathBuf> = std::fs::read_dir(&dir)
        .unwrap()
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| path.extension().and_then(|ext| ext.to_str()) == Some("jsonl"))
        .collect();
    assert_eq!(jsonl, vec![source.clone()], "undo created a session copy");
    let (_, messages) = Session::peek(&source).unwrap();
    assert_eq!(messages.len(), 2);
    assert_eq!(messages[0].text(), "first prompt");

    handle.shutdown();
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn session_switch_hook_fires_for_leaf_and_retry() {
    let dir = std::env::temp_dir().join(format!(
        "tilde-switch-hook-leaf-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let cwd = dir.join("workspace");
    std::fs::create_dir_all(&cwd).unwrap();
    let source = dir.join("branch.jsonl");
    let (session, messages) = {
        let (mut session, _) = Session::open(&source).unwrap();
        session.append(&Message::user("u1")).unwrap();
        session
            .append(&Message::assistant(
                "a1",
                Usage::default(),
                StopReason::Stop,
            ))
            .unwrap();
        drop(session);
        Session::open(&source).unwrap()
    };
    let provider = Arc::new(MockProvider::new("hello"));
    let context = ToolContext::new_with_blob_dir(&cwd, &[], dir.join("old.blobs")).unwrap();
    let (handle, mut events) = LocalHost::spawn_with(
        provider,
        AgentConfig::default(),
        Arc::new(ToolRegistry::new()),
        Arc::new(ApprovalPolicy::DenyAll),
        context,
        Some(session),
        messages,
    );
    let calls: Arc<Mutex<Vec<HookCall>>> = Arc::new(Mutex::new(Vec::new()));
    let captured = Arc::clone(&calls);
    handle.set_session_switch_hook(Arc::new(move |path, ctx| {
        captured
            .lock()
            .unwrap()
            .push((path.map(Path::to_path_buf), ctx.blob_dir().to_path_buf()));
    }));

    handle.leaf(1);
    wait_for_session_reason(&mut events, "leaf").await;
    handle.retry();
    wait_for_session_reason(&mut events, "retry").await;

    let calls = calls.lock().unwrap().clone();
    assert_eq!(calls.len(), 2, "{calls:?}");
    assert_eq!(calls[0].0.as_deref(), Some(source.as_path()));
    assert_eq!(calls[0].1, source.with_extension("blobs"));
    assert_eq!(calls[1].0.as_deref(), Some(source.as_path()));
    assert_eq!(calls[1].1, source.with_extension("blobs"));
    handle.shutdown();
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn export_markdown_uses_attachment_placeholders() {
    let provider = Arc::new(MockProvider::new("ok"));
    let context = ToolContext::new(std::env::temp_dir(), &[]).unwrap();
    let (handle, mut events) = LocalHost::spawn_with(
        provider,
        AgentConfig::default(),
        Arc::new(ToolRegistry::new()),
        Arc::new(ApprovalPolicy::DenyAll),
        context,
        None,
        Vec::new(),
    );
    handle.prompt(UserPrompt::with_attachments(
        "look",
        vec![attachment("shot.png")],
    ));
    assert_eq!(wait_for_run_finished(&mut events).await, RunEnd::Completed);

    let path =
        std::env::temp_dir().join(format!("tilde-export-attachment-{}.md", std::process::id()));
    let _ = std::fs::remove_file(&path);
    handle.export(Some(path.clone()));
    loop {
        if let AgentEvent::Notice { message } = events.recv().await.expect("event channel") {
            if message.contains("exported") {
                break;
            }
        }
    }
    let exported = std::fs::read_to_string(&path).unwrap();
    assert!(
        exported.contains("[attachment 1: shot.png 4×3 3 B]"),
        "{exported}"
    );
    assert!(!exported.contains("QUJD"), "base64 leaked into export");
    let _ = std::fs::remove_file(path);
    handle.shutdown();
}
