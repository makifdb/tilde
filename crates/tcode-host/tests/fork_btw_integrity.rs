use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use serde_json::{json, Value};
use tcode_core::{
    AgentConfig, AgentEvent, ApprovalPolicy, AttachmentBlock, ContentBlock, Message, ProviderEvent,
    Role, RunEnd, Session, StopReason, Tool, ToolCall, ToolContext, ToolError, ToolOutput,
    ToolRegistry, ToolResult, ToolTier, Usage,
};
use tcode_host::LocalHost;
use tcode_providers::ScriptedProvider;
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

fn temp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "tcode-fork-integrity-{tag}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn text_script(text: &str) -> Vec<ProviderEvent> {
    vec![
        ProviderEvent::Text(Arc::from(text)),
        ProviderEvent::Done {
            stop: StopReason::Stop,
        },
    ]
}

fn tool_script(call_id: &str, tool: &str, args: &str) -> Vec<ProviderEvent> {
    vec![
        ProviderEvent::ToolCallDelta {
            index: 0,
            id: Some(Arc::from(call_id)),
            name: Some(Arc::from(tool)),
            arguments: Arc::from(args),
        },
        ProviderEvent::Done {
            stop: StopReason::Stop,
        },
    ]
}

struct GateTool {
    started: Arc<Notify>,
    release: Arc<Notify>,
}

#[async_trait]
impl Tool for GateTool {
    fn name(&self) -> &str {
        "gate"
    }

    fn description(&self) -> &str {
        "blocks until released"
    }

    fn schema(&self) -> Value {
        json!({"type": "object", "properties": {}, "additionalProperties": false})
    }

    fn tier(&self) -> ToolTier {
        ToolTier::Read
    }

    async fn execute(
        &self,
        _ctx: &ToolContext,
        _args: Value,
        _cancel: CancellationToken,
    ) -> Result<ToolOutput, ToolError> {
        self.started.notify_one();
        self.release.notified().await;
        Ok(ToolOutput::new("released", "released"))
    }
}

struct SnapshotWrite;

#[async_trait]
impl Tool for SnapshotWrite {
    fn name(&self) -> &str {
        "write_file"
    }

    fn description(&self) -> &str {
        "test file writer that records undo snapshots"
    }

    fn schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "path": { "type": "string" },
                "content": { "type": "string" },
            },
            "required": ["path", "content"],
        })
    }

    fn tier(&self) -> ToolTier {
        ToolTier::Write
    }

    async fn execute(
        &self,
        ctx: &ToolContext,
        args: Value,
        _cancel: CancellationToken,
    ) -> Result<ToolOutput, ToolError> {
        let path = args.get("path").and_then(Value::as_str).unwrap_or("");
        let content = args.get("content").and_then(Value::as_str).unwrap_or("");
        let resolved = ctx.resolve(path, true)?;
        ctx.snapshots().snapshot_before_write(&resolved)?;
        if let Some(parent) = resolved.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|error| ToolError::Message(error.to_string()))?;
        }
        std::fs::write(&resolved, content)
            .map_err(|error| ToolError::Message(error.to_string()))?;
        Ok(ToolOutput::new(format!("wrote {path}"), "wrote file"))
    }
}

async fn wait_session_reason(
    events: &mut tokio::sync::mpsc::UnboundedReceiver<AgentEvent>,
    reason: &str,
) -> PathBuf {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        let Some(event) = tokio::time::timeout(remaining, events.recv())
            .await
            .expect("session event timed out")
        else {
            panic!("event channel closed before {reason}");
        };
        if let AgentEvent::SessionWindow {
            reason: event_reason,
            path,
            ..
        } = event
        {
            if event_reason == reason {
                return PathBuf::from(path.expect("session path"));
            }
        }
    }
}

async fn wait_prompt_restored(
    events: &mut tokio::sync::mpsc::UnboundedReceiver<AgentEvent>,
) -> (String, Vec<AttachmentBlock>) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        let Some(event) = tokio::time::timeout(remaining, events.recv())
            .await
            .expect("prompt restore event timed out")
        else {
            panic!("event channel closed before PromptRestored");
        };
        if let AgentEvent::PromptRestored { text, attachments } = event {
            return (text, attachments);
        }
    }
}

async fn wait_btw_saved(
    events: &mut tokio::sync::mpsc::UnboundedReceiver<AgentEvent>,
    id: u64,
) -> (String, Option<String>) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        let Some(event) = tokio::time::timeout(remaining, events.recv())
            .await
            .expect("btw saved event timed out")
        else {
            panic!("event channel closed before btw saved");
        };
        if let AgentEvent::Btw {
            id: event_id,
            event,
        } = event
        {
            if event_id == id {
                match *event {
                    AgentEvent::BtwSaved { path, title } => return (path, title),
                    AgentEvent::Error { message, .. } => {
                        panic!("btw save failed: {message}")
                    }
                    _ => {}
                }
            }
        }
    }
}

async fn wait_btw_notice(
    events: &mut tokio::sync::mpsc::UnboundedReceiver<AgentEvent>,
    id: u64,
    needle: &str,
) -> String {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        let Some(event) = tokio::time::timeout(remaining, events.recv())
            .await
            .expect("btw notice timed out")
        else {
            panic!("event channel closed before btw notice");
        };
        if let AgentEvent::Btw {
            id: event_id,
            event,
        } = event
        {
            if event_id == id {
                if let AgentEvent::Notice { message } = *event {
                    if message.contains(needle) {
                        return message;
                    }
                }
            }
        }
    }
}

async fn wait_run_finished(
    events: &mut tokio::sync::mpsc::UnboundedReceiver<AgentEvent>,
) -> RunEnd {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        let Some(event) = tokio::time::timeout(remaining, events.recv())
            .await
            .expect("run event timed out")
        else {
            panic!("event channel closed before RunFinished");
        };
        if let AgentEvent::RunFinished { reason } = event {
            return reason;
        }
    }
}

async fn wait_btw_finished(
    events: &mut tokio::sync::mpsc::UnboundedReceiver<AgentEvent>,
    id: u64,
) -> RunEnd {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        let Some(event) = tokio::time::timeout(remaining, events.recv())
            .await
            .expect("btw event timed out")
        else {
            panic!("event channel closed before btw RunFinished");
        };
        if let AgentEvent::Btw {
            id: event_id,
            event,
        } = event
        {
            if event_id == id {
                if let AgentEvent::RunFinished { reason } = *event {
                    return reason;
                }
            }
        }
    }
}

#[derive(Debug)]
struct Promoted {
    path: PathBuf,
    title: Option<String>,
    messages: Vec<Message>,
    subagent_usage: Usage,
}

async fn wait_promoted(events: &mut tokio::sync::mpsc::UnboundedReceiver<AgentEvent>) -> Promoted {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        let Some(event) = tokio::time::timeout(remaining, events.recv())
            .await
            .expect("promote event timed out")
        else {
            panic!("event channel closed before btw-promote");
        };
        if let AgentEvent::SessionWindow {
            reason,
            path,
            title,
            messages,
            subagent_usage,
            ..
        } = event
        {
            if reason == "btw-promote" {
                return Promoted {
                    path: PathBuf::from(path.expect("promoted path")),
                    title,
                    messages,
                    subagent_usage,
                };
            }
        }
    }
}

#[tokio::test]
async fn fork_keeps_context_metadata_and_continues_the_branch() {
    let dir = temp_dir("fork");
    let source = dir.join("base.jsonl");
    let usage = Usage {
        input: 7,
        output: 3,
        ..Usage::default()
    };
    {
        let (mut session, _) = Session::open(&source).unwrap();
        session.set_title("base").unwrap();
        session.record_model("model-a").unwrap();
        session.record_variant(Some("high")).unwrap();
        session
            .record_tool_change(&["search".to_string()], &[])
            .unwrap();
        session.record_subagent_usage(usage).unwrap();
        session.append(&Message::user("question")).unwrap();
        session
            .append(&Message::assistant_blocks(
                vec![ContentBlock::ToolCall(ToolCall {
                    id: Arc::from("call_1"),
                    name: Arc::from("read"),
                    arguments: Arc::from(r#"{"path":"README.md"}"#),
                })],
                Usage::default(),
                StopReason::Stop,
            ))
            .unwrap();
        session
            .append(&Message::tool(ToolResult {
                call_id: Arc::from("call_1"),
                content: "file contents".to_string(),
                is_error: false,
                usage: None,
                attachments: Vec::new(),
            }))
            .unwrap();
        session
            .append(&Message::assistant(
                "answer",
                Usage::default(),
                StopReason::Stop,
            ))
            .unwrap();
    }
    let (session, messages) = Session::open(&source).unwrap();
    let blob_dir = session.blob_dir();
    let context = ToolContext::new_with_blob_dir(&dir, &[], &blob_dir).unwrap();
    let provider = Arc::new(ScriptedProvider::new(vec![text_script("after fork")]));
    let (handle, mut events) = LocalHost::spawn_with(
        provider.clone(),
        AgentConfig::default(),
        Arc::new(ToolRegistry::new()),
        Arc::new(ApprovalPolicy::AllowAll),
        context,
        Some(session),
        messages,
    );

    handle.fork();
    let fork_path = loop {
        match tokio::time::timeout(Duration::from_secs(3), events.recv())
            .await
            .expect("fork event timed out")
        {
            Some(AgentEvent::SessionWindow {
                reason,
                path,
                title,
                messages,
                subagent_usage,
                ..
            }) if reason == "fork" => {
                assert_eq!(title.as_deref(), Some("base (fork)"));
                assert_eq!(messages.len(), 4);
                assert_eq!(subagent_usage, usage);
                break PathBuf::from(path.expect("fork path"));
            }
            Some(_) => {}
            None => panic!("event channel closed before fork event"),
        }
    };

    handle.prompt("continue");
    assert_eq!(wait_run_finished(&mut events).await, RunEnd::Completed);
    let requests = provider.requests();
    assert_eq!(requests.len(), 1);
    let request = &requests[0];
    assert_eq!(request.messages.len(), 5);
    assert_eq!(request.messages[0].text(), "question");
    assert!(request.messages[1].tool_calls().next().is_some());
    assert_eq!(
        request.messages[2].tool_results().next().unwrap().content,
        "file contents"
    );
    assert_eq!(request.messages[3].text(), "answer");
    assert_eq!(request.messages[4].text(), "continue");

    let (title, fork_messages) = Session::peek(&fork_path).unwrap();
    assert_eq!(title.as_deref(), Some("base (fork)"));
    assert_eq!(fork_messages.len(), 6);
    assert_eq!(fork_messages.last().unwrap().text(), "after fork");

    handle.shutdown();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    let (fork_session, loaded) = loop {
        match Session::open(&fork_path) {
            Ok(opened) => break opened,
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                assert!(
                    tokio::time::Instant::now() < deadline,
                    "host did not release fork session lock"
                );
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            Err(error) => panic!("cannot reopen fork: {error}"),
        }
    };
    assert_eq!(loaded.len(), 6);
    assert_eq!(fork_session.recorded_model(), Some("model-a"));
    assert_eq!(fork_session.recorded_variant(), Some("high"));
    assert!(fork_session.recorded_tools().contains("search"));
    assert_eq!(fork_session.subagent_usage(), usage);
    drop(fork_session);
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn btw_promote_keeps_unpruned_history_blobs_and_usage() {
    let dir = temp_dir("btw");
    let main_path = dir.join("main.jsonl");
    let hash = "a".repeat(64);
    let attachment = AttachmentBlock {
        mime: Arc::from("image/png"),
        data: Arc::from("QUJD"),
        name: Some(Arc::from("shot.png")),
        width: Some(4),
        height: Some(3),
        bytes: 3,
    };
    let long_content = format!("head {} [full output: blob://{hash}]", "x".repeat(9000));
    let usage = Usage {
        input: 5,
        output: 2,
        ..Usage::default()
    };
    let main_blob_dir = main_path.with_extension("blobs");
    std::fs::create_dir_all(&main_blob_dir).unwrap();
    std::fs::write(main_blob_dir.join(&hash), "full tool output").unwrap();
    {
        let (mut session, _) = Session::open(&main_path).unwrap();
        session.set_title("base").unwrap();
        session.record_model("model-a").unwrap();
        session.record_variant(Some("high")).unwrap();
        session.record_subagent_usage(usage).unwrap();
        session.append(&Message::user("old question")).unwrap();
        session
            .append(&Message::assistant_blocks(
                vec![ContentBlock::ToolCall(ToolCall {
                    id: Arc::from("call_1"),
                    name: Arc::from("read"),
                    arguments: Arc::from(format!(r#"{{"path":"blob://{hash}"}}"#)),
                })],
                Usage::default(),
                StopReason::Stop,
            ))
            .unwrap();
        session
            .append(&Message::tool(ToolResult {
                call_id: Arc::from("call_1"),
                content: long_content.clone(),
                is_error: false,
                usage: None,
                attachments: vec![attachment.clone()],
            }))
            .unwrap();
        session
            .append(&Message::assistant(
                "old answer",
                Usage::default(),
                StopReason::Stop,
            ))
            .unwrap();
        session.append(&Message::user("recent question")).unwrap();
        session
            .append(&Message::assistant(
                "recent answer",
                Usage::default(),
                StopReason::Stop,
            ))
            .unwrap();
    }
    let (session, messages) = Session::open(&main_path).unwrap();
    let context = ToolContext::new_with_blob_dir(&dir, &[], &main_blob_dir).unwrap();
    let config = AgentConfig {
        context_window_tokens: 2_000,
        compact_threshold: 0.8,
        // Keep compaction off (7 messages fit the message-count tail) so the
        // tiny window exercises pruning, which is what this test covers.
        keep_recent: 6,
        ..AgentConfig::default()
    };
    let provider = Arc::new(ScriptedProvider::new(vec![text_script("side answer")]));
    let (handle, mut events) = LocalHost::spawn_with(
        provider.clone(),
        config,
        Arc::new(ToolRegistry::new()),
        Arc::new(ApprovalPolicy::AllowAll),
        context,
        Some(session),
        messages,
    );

    let id = 41;
    handle.btw_start(id, "side question");
    assert_eq!(wait_btw_finished(&mut events, id).await, RunEnd::Completed);
    let side_request = &provider.requests()[0];
    let pruned_result = side_request
        .messages
        .iter()
        .flat_map(Message::tool_results)
        .next()
        .expect("inherited tool result");
    assert!(
        pruned_result.content.contains("[tool output pruned"),
        "side run should prune old tool output before the model call"
    );
    assert!(
        pruned_result.attachments.is_empty(),
        "side run should prune old attachments in memory"
    );
    let side_blob_dir = std::fs::read_dir(&dir)
        .unwrap()
        .flatten()
        .map(|entry| entry.path())
        .find(|path| {
            path.to_string_lossy().contains("-btw-")
                && path.extension().and_then(|ext| ext.to_str()) == Some("blobs")
        })
        .expect("side fork blob dir");
    assert_eq!(
        std::fs::read_to_string(side_blob_dir.join(&hash)).unwrap(),
        "full tool output"
    );

    handle.btw_promote(id);
    let promoted = wait_promoted(&mut events).await;
    assert_eq!(promoted.title.as_deref(), Some("base (btw)"));
    assert_eq!(promoted.subagent_usage, usage);
    assert_eq!(promoted.messages.len(), 8);
    let inherited_result = promoted.messages[2]
        .tool_results()
        .next()
        .expect("promoted inherited tool result");
    assert_eq!(inherited_result.content, long_content);
    assert_eq!(inherited_result.attachments, vec![attachment]);
    assert_eq!(promoted.messages[6].text(), "side question");
    assert_eq!(promoted.messages[7].text(), "side answer");
    assert_eq!(
        std::fs::read_to_string(promoted.path.with_extension("blobs").join(&hash)).unwrap(),
        "full tool output"
    );
    let (_, persisted) = Session::peek(&promoted.path).unwrap();
    assert_eq!(persisted.len(), 8);
    assert_eq!(
        persisted[2].tool_results().next().unwrap().content,
        long_content
    );
    assert_eq!(
        persisted[2]
            .tool_results()
            .next()
            .unwrap()
            .attachments
            .len(),
        1
    );
    assert!(persisted.iter().any(|message| message.role == Role::Tool));

    handle.shutdown();
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn fork_and_rotated_sessions_keep_undo_history() {
    let dir = temp_dir("fork-undo");
    let workspace = dir.join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let file = workspace.join("a.txt");
    std::fs::write(&file, "zero").unwrap();
    let session_path = dir.join("sessions").join("main.jsonl");
    std::fs::create_dir_all(session_path.parent().unwrap()).unwrap();
    let (session, _) = Session::open(&session_path).unwrap();
    let blob_dir = session.blob_dir();
    let context = ToolContext::new_with_blob_dir(&workspace, &[], &blob_dir).unwrap();
    let mut tools = ToolRegistry::new();
    tools.register(SnapshotWrite);
    let provider = Arc::new(ScriptedProvider::new(vec![
        tool_script(
            "call_1",
            "write_file",
            r#"{"path":"a.txt","content":"one"}"#,
        ),
        text_script("done one"),
        tool_script(
            "call_2",
            "write_file",
            r#"{"path":"a.txt","content":"two"}"#,
        ),
        text_script("done two"),
    ]));
    let (handle, mut events) = LocalHost::spawn_with(
        provider,
        AgentConfig::default(),
        Arc::new(tools),
        Arc::new(ApprovalPolicy::AllowAll),
        context,
        Some(session),
        Vec::new(),
    );

    handle.prompt("write one");
    assert_eq!(wait_run_finished(&mut events).await, RunEnd::Completed);
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "one");
    handle.prompt("write two");
    assert_eq!(wait_run_finished(&mut events).await, RunEnd::Completed);
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "two");

    handle.fork();
    let fork_path = wait_session_reason(&mut events, "fork").await;
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "two");

    handle.undo();
    let undo_path = wait_session_reason(&mut events, "undo").await;
    assert_eq!(undo_path, fork_path);
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "one");
    handle.undo();
    let undo_path = wait_session_reason(&mut events, "undo").await;
    assert_eq!(undo_path, fork_path);
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "zero");

    handle.shutdown();
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn undo_restores_the_removed_prompt() {
    let dir = temp_dir("undo-prompt");
    let workspace = dir.join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let context = ToolContext::new_with_blob_dir(&workspace, &[], dir.join("blobs")).unwrap();
    let provider = Arc::new(ScriptedProvider::new(vec![text_script("done")]));
    let (handle, mut events) = LocalHost::spawn_with(
        provider,
        AgentConfig::default(),
        Arc::new(ToolRegistry::new()),
        Arc::new(ApprovalPolicy::AllowAll),
        context,
        None,
        Vec::new(),
    );

    handle.prompt("rename the widget");
    assert_eq!(wait_run_finished(&mut events).await, RunEnd::Completed);
    handle.undo();
    let (text, attachments) = wait_prompt_restored(&mut events).await;
    assert_eq!(text, "rename the widget");
    assert!(attachments.is_empty());

    handle.undo();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        let Some(event) = tokio::time::timeout(remaining, events.recv())
            .await
            .expect("notice event timed out")
        else {
            panic!("event channel closed before notice");
        };
        match event {
            AgentEvent::Notice { message } if message == "nothing to undo" => break,
            AgentEvent::PromptRestored { .. } => panic!("prompt restored with nothing to undo"),
            _ => {}
        }
    }

    handle.shutdown();
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn btw_promote_undoes_side_writes_before_main_writes() {
    let dir = temp_dir("btw-undo");
    let workspace = dir.join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let file = workspace.join("a.txt");
    std::fs::write(&file, "zero").unwrap();
    let session_path = dir.join("sessions").join("main.jsonl");
    std::fs::create_dir_all(session_path.parent().unwrap()).unwrap();
    let (session, _) = Session::open(&session_path).unwrap();
    let blob_dir = session.blob_dir();
    let context = ToolContext::new_with_blob_dir(&workspace, &[], &blob_dir).unwrap();
    let mut tools = ToolRegistry::new();
    tools.register(SnapshotWrite);
    let provider = Arc::new(ScriptedProvider::new(vec![
        tool_script(
            "main_call",
            "write_file",
            r#"{"path":"a.txt","content":"main"}"#,
        ),
        text_script("main done"),
        tool_script(
            "side_call",
            "write_file",
            r#"{"path":"a.txt","content":"side"}"#,
        ),
        text_script("side done"),
    ]));
    let (handle, mut events) = LocalHost::spawn_with(
        provider,
        AgentConfig::default(),
        Arc::new(tools),
        Arc::new(ApprovalPolicy::AllowAll),
        context,
        Some(session),
        Vec::new(),
    );

    handle.prompt("main prompt");
    assert_eq!(wait_run_finished(&mut events).await, RunEnd::Completed);
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "main");

    let id = 51;
    handle.btw_start(id, "side prompt");
    assert_eq!(wait_btw_finished(&mut events, id).await, RunEnd::Completed);
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "side");

    handle.btw_promote(id);
    let _promoted = wait_promoted(&mut events).await;
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "side");

    handle.undo();
    let _undo_path = wait_session_reason(&mut events, "undo").await;
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "main");
    handle.undo();
    let _undo_path = wait_session_reason(&mut events, "undo").await;
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "zero");

    handle.shutdown();
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn resume_preserves_the_session_undo_history() {
    let dir = temp_dir("resume-undo");
    let workspace = dir.join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let file = workspace.join("a.txt");
    std::fs::write(&file, "zero").unwrap();
    let session_path = dir.join("sessions").join("main.jsonl");
    std::fs::create_dir_all(session_path.parent().unwrap()).unwrap();
    let (session, _) = Session::open(&session_path).unwrap();
    let blob_dir = session.blob_dir();
    let context = ToolContext::new_with_blob_dir(&workspace, &[], &blob_dir).unwrap();
    let mut tools = ToolRegistry::new();
    tools.register(SnapshotWrite);
    let provider = Arc::new(ScriptedProvider::new(vec![
        tool_script(
            "call_1",
            "write_file",
            r#"{"path":"a.txt","content":"one"}"#,
        ),
        text_script("done"),
    ]));
    let (handle, mut events) = LocalHost::spawn_with(
        provider,
        AgentConfig::default(),
        Arc::new(tools),
        Arc::new(ApprovalPolicy::AllowAll),
        context,
        Some(session),
        Vec::new(),
    );

    handle.prompt("write one");
    assert_eq!(wait_run_finished(&mut events).await, RunEnd::Completed);
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "one");

    handle.new_session();
    let _new_path = wait_session_reason(&mut events, "new").await;
    handle.resume(session_path);
    let _resumed_path = wait_session_reason(&mut events, "resume").await;
    handle.undo();
    let _undo_path = wait_session_reason(&mut events, "undo").await;
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "zero");

    handle.shutdown();
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn btw_save_materializes_a_sibling_session_without_switching_main() {
    let dir = temp_dir("btw-save");
    let workspace = dir.join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let session_path = dir.join("sessions").join("main.jsonl");
    std::fs::create_dir_all(session_path.parent().unwrap()).unwrap();
    let usage = Usage {
        input: 4,
        output: 2,
        ..Usage::default()
    };
    let (mut session, _) = Session::open(&session_path).unwrap();
    session.set_title("base").unwrap();
    session.record_subagent_usage(usage).unwrap();
    let blob_dir = session.blob_dir();
    let context = ToolContext::new_with_blob_dir(&workspace, &[], &blob_dir).unwrap();
    let provider = Arc::new(ScriptedProvider::new(vec![
        text_script("main answer"),
        text_script("side answer"),
        text_script("main again"),
    ]));
    let config = AgentConfig {
        model: "model-a".to_string(),
        reasoning_effort: Some("high".to_string()),
        ..AgentConfig::default()
    };
    let (handle, mut events) = LocalHost::spawn_with(
        provider.clone(),
        config,
        Arc::new(ToolRegistry::new()),
        Arc::new(ApprovalPolicy::AllowAll),
        context,
        Some(session),
        Vec::new(),
    );

    handle.prompt("main question");
    assert_eq!(wait_run_finished(&mut events).await, RunEnd::Completed);
    let id = 61;
    handle.btw_start(id, "side question");
    assert_eq!(wait_btw_finished(&mut events, id).await, RunEnd::Completed);
    handle.btw_save(id);
    let (saved_path, title) = wait_btw_saved(&mut events, id).await;
    let saved_path = PathBuf::from(saved_path);
    assert_eq!(title.as_deref(), Some("base (btw)"));
    assert_ne!(saved_path, session_path);
    assert!(saved_path.to_string_lossy().contains("-btw-"));
    assert!(saved_path.exists());

    let (_, saved_messages) = Session::peek(&saved_path).unwrap();
    assert_eq!(
        saved_messages.iter().map(Message::text).collect::<Vec<_>>(),
        [
            "main question",
            "main answer",
            "side question",
            "side answer"
        ]
    );
    let (saved_session, loaded) = Session::open(&saved_path).unwrap();
    assert_eq!(loaded.len(), 4);
    assert_eq!(saved_session.recorded_model(), Some("model-a"));
    assert_eq!(saved_session.recorded_variant(), Some("high"));
    assert_eq!(saved_session.subagent_usage(), usage);
    drop(saved_session);

    handle.prompt("main again");
    assert_eq!(wait_run_finished(&mut events).await, RunEnd::Completed);
    let requests = provider.requests();
    assert_eq!(requests.len(), 3);
    assert_eq!(
        requests[2]
            .messages
            .iter()
            .map(Message::text)
            .collect::<Vec<_>>(),
        ["main question", "main answer", "main again"]
    );
    let (_, main_messages) = Session::peek(&session_path).unwrap();
    assert_eq!(main_messages.len(), 4);
    assert!(
        saved_path.exists(),
        "saved fork must survive closing the modal"
    );

    handle.shutdown();
    assert!(saved_path.exists());
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn btw_save_defers_until_the_active_main_run_finishes() {
    let dir = temp_dir("btw-save-defer");
    let workspace = dir.join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let session_path = dir.join("sessions").join("main.jsonl");
    std::fs::create_dir_all(session_path.parent().unwrap()).unwrap();
    let (mut session, _) = Session::open(&session_path).unwrap();
    session.set_title("base").unwrap();
    let blob_dir = session.blob_dir();
    let context = ToolContext::new_with_blob_dir(&workspace, &[], &blob_dir).unwrap();
    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let mut tools = ToolRegistry::new();
    tools.register(GateTool {
        started: Arc::clone(&started),
        release: Arc::clone(&release),
    });
    let provider = Arc::new(ScriptedProvider::new(vec![
        tool_script("gate_call", "gate", "{}"),
        text_script("side answer"),
        text_script("main done"),
    ]));
    let (handle, mut events) = LocalHost::spawn_with(
        provider,
        AgentConfig::default(),
        Arc::new(tools),
        Arc::new(ApprovalPolicy::AllowAll),
        context,
        Some(session),
        Vec::new(),
    );

    handle.prompt("main prompt");
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            match events.recv().await {
                Some(AgentEvent::ToolStarted { name, .. }) if name.as_ref() == "gate" => break,
                Some(_) => {}
                None => panic!("event channel closed before gate started"),
            }
        }
    })
    .await
    .expect("main gate tool did not start");

    let id = 62;
    handle.btw_start(id, "side question");
    assert_eq!(wait_btw_finished(&mut events, id).await, RunEnd::Completed);
    handle.btw_save(id);
    wait_btw_notice(&mut events, id, "saved as a new session").await;

    let side_path = std::fs::read_dir(session_path.parent().unwrap())
        .unwrap()
        .flatten()
        .map(|entry| entry.path())
        .find(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.contains("-btw-") && name.ends_with(".jsonl"))
        })
        .expect("side fork session path");
    let (_, before) = Session::peek(&side_path).unwrap();
    assert_eq!(
        before.iter().map(Message::text).collect::<Vec<_>>(),
        ["side question", "side answer"],
        "save must wait for the main run before materializing"
    );

    release.notify_one();
    let (saved_path, _) = wait_btw_saved(&mut events, id).await;
    assert_eq!(PathBuf::from(&saved_path), side_path);
    let (_, saved) = Session::peek(&saved_path).unwrap();
    assert_eq!(
        saved.iter().map(Message::text).collect::<Vec<_>>(),
        ["main prompt", "side question", "side answer"]
    );
    let (_, main_messages) = Session::peek(&session_path).unwrap();
    assert_eq!(main_messages.len(), 4);

    handle.shutdown();
    let _ = std::fs::remove_dir_all(&dir);
}
