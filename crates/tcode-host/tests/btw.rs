use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use serde_json::{json, Value};
use tcode_core::{
    AgentConfig, AgentEvent, ApprovalPolicy, ProviderEvent, RunEnd, Session, StopReason, Tool,
    ToolContext, ToolError, ToolOutput, ToolRegistry, ToolTier,
};
use tcode_host::LocalHost;
use tcode_providers::ScriptedProvider;
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

#[derive(Clone)]
struct NamedEcho(&'static str);

#[async_trait]
impl Tool for NamedEcho {
    fn name(&self) -> &str {
        self.0
    }

    fn description(&self) -> &str {
        "test echo tool"
    }

    fn schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": { "value": { "type": "string" } },
            "required": ["value"]
        })
    }

    fn tier(&self) -> ToolTier {
        ToolTier::Read
    }

    async fn execute(
        &self,
        _ctx: &ToolContext,
        args: Value,
        _cancel: CancellationToken,
    ) -> Result<ToolOutput, ToolError> {
        let value = args.get("value").and_then(Value::as_str).unwrap_or("");
        Ok(ToolOutput::new(format!("echo: {value}"), "echoed"))
    }
}

struct GateTool {
    started: Arc<Notify>,
    release: Arc<Notify>,
    ran: Arc<AtomicBool>,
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
        json!({ "type": "object", "properties": {}, "additionalProperties": false })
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
        self.ran.store(true, Ordering::SeqCst);
        Ok(ToolOutput::new("released", "released"))
    }
}

fn temp_workspace(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "tcode-btw-{tag}-{}-{}",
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

struct BtwObservation {
    answer: String,
    tools_started: Vec<String>,
    tools_finished: Vec<(String, bool)>,
    run_end: RunEnd,
    leak_into_main: Vec<String>,
    history: Option<Vec<String>>,
}

async fn wait_btw_run(
    events: &mut tokio::sync::mpsc::UnboundedReceiver<AgentEvent>,
    id: u64,
) -> BtwObservation {
    let mut observation = BtwObservation {
        answer: String::new(),
        tools_started: Vec::new(),
        tools_finished: Vec::new(),
        run_end: RunEnd::Completed,
        leak_into_main: Vec::new(),
        history: None,
    };
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        let Some(event) = tokio::time::timeout(remaining, events.recv())
            .await
            .expect("side fork event timed out")
        else {
            panic!("event channel closed before side fork finished");
        };
        match event {
            AgentEvent::Btw {
                id: event_id,
                event,
            } if event_id == id => match *event {
                AgentEvent::MessageDelta { delta } => observation.answer.push_str(&delta),
                AgentEvent::ToolStarted { name, .. } => {
                    observation.tools_started.push(name.to_string())
                }
                AgentEvent::ToolFinished {
                    call_id,
                    ok,
                    summary,
                    ..
                } => observation
                    .tools_finished
                    .push((format!("{call_id}:{summary}"), ok)),
                AgentEvent::RunFinished { reason } => {
                    observation.run_end = reason;
                    return observation;
                }
                AgentEvent::HistoryPage {
                    request_id,
                    messages,
                    ..
                } if request_id == tcode_core::HISTORY_SNAPSHOT_REQUEST_ID => {
                    observation.history = Some(
                        messages
                            .iter()
                            .map(tcode_core::Message::text)
                            .filter(|text| !text.is_empty())
                            .collect(),
                    );
                }
                _ => {}
            },
            AgentEvent::MessageDelta { delta } => {
                observation.leak_into_main.push(delta.to_string())
            }
            AgentEvent::ToolStarted { name, .. } => {
                observation.leak_into_main.push(format!("tool:{name}"))
            }
            _ => {}
        }
    }
}

async fn wait_btw_snapshot(
    events: &mut tokio::sync::mpsc::UnboundedReceiver<AgentEvent>,
    id: u64,
) -> Vec<String> {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        let Some(event) = tokio::time::timeout(remaining, events.recv())
            .await
            .expect("snapshot event timed out")
        else {
            panic!("event channel closed before snapshot");
        };
        if let AgentEvent::Btw {
            id: event_id,
            event,
        } = event
        {
            if event_id == id {
                if let AgentEvent::HistoryPage {
                    request_id,
                    messages,
                    ..
                } = *event
                {
                    if request_id == tcode_core::HISTORY_SNAPSHOT_REQUEST_ID {
                        return messages
                            .iter()
                            .map(tcode_core::Message::text)
                            .filter(|text| !text.is_empty())
                            .collect();
                    }
                }
            }
        }
    }
}

fn tool_names(request: &tcode_core::CompletionRequest) -> Vec<&str> {
    request
        .tools
        .iter()
        .map(|tool| tool.name.as_str())
        .collect()
}

async fn wait_for_side_cleanup(dir: &Path) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    loop {
        let leftovers: Vec<String> = std::fs::read_dir(dir)
            .unwrap()
            .flatten()
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .filter(|name| name.contains("-btw-"))
            .collect();
        if leftovers.is_empty() {
            return;
        }
        if tokio::time::Instant::now() >= deadline {
            panic!("side fork files were not cleaned up: {leftovers:?}");
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

#[tokio::test]
async fn btw_forks_context_runs_tools_follows_up_and_leaves_main_clean() {
    let dir = temp_workspace("fork");
    let main_path = dir.join("main.jsonl");
    let (session, _) = Session::open(&main_path).unwrap();
    let blob_dir = session.blob_dir();
    let tool_context = ToolContext::new_with_blob_dir(&dir, &[], &blob_dir).unwrap();
    let mut tools = ToolRegistry::new();
    tools.register(NamedEcho("echo_test"));
    tools.register(NamedEcho("task"));
    tools.register(NamedEcho("worker"));
    tools.register(NamedEcho("task_result"));
    let provider = Arc::new(ScriptedProvider::new(vec![
        text_script("main answer"),
        tool_script("side_call", "echo_test", r#"{"value":"ping"}"#),
        text_script("side answer"),
        text_script("follow answer"),
    ]));
    let (handle, mut events) = LocalHost::spawn_with(
        provider.clone(),
        AgentConfig::default(),
        Arc::new(tools),
        Arc::new(ApprovalPolicy::AllowAll),
        tool_context,
        Some(session),
        Vec::new(),
    );

    handle.prompt("hi");
    assert_eq!(wait_run_finished(&mut events).await, RunEnd::Completed);

    handle.btw_snapshot(55);
    assert_eq!(
        wait_btw_snapshot(&mut events, 55).await,
        ["hi", "main answer"]
    );

    let id = 7;
    handle.btw_start(id, "side question");
    let first = wait_btw_run(&mut events, id).await;
    assert_eq!(first.run_end, RunEnd::Completed);
    assert_eq!(first.answer, "side answer");
    assert_eq!(first.history, Some(vec!["hi".into(), "main answer".into()]));
    assert_eq!(first.tools_started, ["echo_test"]);
    assert!(first.tools_finished.iter().any(|(_, ok)| *ok));
    assert!(
        first.leak_into_main.is_empty(),
        "{:?}",
        first.leak_into_main
    );

    let requests = provider.requests();
    assert_eq!(requests.len(), 3);
    assert_eq!(requests[0].messages.last().unwrap().text(), "hi");
    assert!(tool_names(&requests[0]).contains(&"task"));
    // Side fork sees the main history plus its question and can use normal
    // tools, but nested subagent tools are excluded to avoid leaking into the
    // main /tasks view and delivery stream.
    let side_messages: Vec<String> = requests[1]
        .messages
        .iter()
        .map(tcode_core::Message::text)
        .collect();
    assert_eq!(side_messages, ["hi", "main answer", "side question"]);
    let side_tools = tool_names(&requests[1]);
    assert!(side_tools.contains(&"echo_test"));
    assert!(!side_tools.contains(&"task"));
    assert!(!side_tools.contains(&"worker"));
    assert!(!side_tools.contains(&"task_result"));
    assert!(requests[2].messages.iter().any(|message| message
        .tool_results()
        .any(|result| result.content.contains("echo: ping"))));

    handle.btw_ask(id, "follow up?");
    let second = wait_btw_run(&mut events, id).await;
    assert_eq!(second.run_end, RunEnd::Completed);
    assert_eq!(second.answer, "follow answer");
    assert!(
        second.leak_into_main.is_empty(),
        "{:?}",
        second.leak_into_main
    );
    let requests = provider.requests();
    assert_eq!(requests.len(), 4);
    let follow_messages: Vec<String> = requests[3]
        .messages
        .iter()
        .map(tcode_core::Message::text)
        .filter(|text| !text.is_empty())
        .collect();
    assert_eq!(
        follow_messages,
        [
            "hi",
            "main answer",
            "side question",
            "side answer",
            "follow up?"
        ]
    );

    let (_, main_messages) = Session::peek(&main_path).unwrap();
    assert_eq!(main_messages.len(), 2);
    assert_eq!(main_messages[1].text(), "main answer");

    handle.btw_close(id);
    wait_for_side_cleanup(&dir).await;
    let (_, main_messages) = Session::peek(&main_path).unwrap();
    assert_eq!(main_messages.len(), 2);
    handle.shutdown();
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn btw_promotes_fork_into_main_conversation() {
    let dir = temp_workspace("promote");
    let main_path = dir.join("main.jsonl");
    let (mut session, _) = Session::open(&main_path).unwrap();
    session.set_title("base").unwrap();
    let blob_dir = session.blob_dir();
    let tool_context = ToolContext::new_with_blob_dir(&dir, &[], &blob_dir).unwrap();
    let provider = Arc::new(ScriptedProvider::new(vec![
        text_script("main answer"),
        text_script("side answer"),
        text_script("after promote"),
    ]));
    let (handle, mut events) = LocalHost::spawn_with(
        provider.clone(),
        AgentConfig::default(),
        Arc::new(ToolRegistry::new()),
        Arc::new(ApprovalPolicy::AllowAll),
        tool_context,
        Some(session),
        Vec::new(),
    );

    handle.prompt("hi");
    assert_eq!(wait_run_finished(&mut events).await, RunEnd::Completed);

    let id = 9;
    handle.btw_start(id, "side q");
    assert_eq!(
        wait_btw_run(&mut events, id).await.run_end,
        RunEnd::Completed
    );
    let side_path = std::fs::read_dir(&dir)
        .unwrap()
        .flatten()
        .map(|entry| entry.path())
        .find(|path| {
            path.is_file()
                && path.file_name().is_some_and(|name| {
                    let name = name.to_string_lossy();
                    name.contains("-btw-") && name.ends_with(".jsonl")
                })
        })
        .expect("side fork session file");
    let (_, side_messages) = Session::peek(&side_path).unwrap();
    let side_texts: Vec<String> = side_messages
        .iter()
        .map(tcode_core::Message::text)
        .collect();
    assert_eq!(
        side_texts,
        ["side q", "side answer"],
        "side session must record only fork turns before promotion"
    );
    handle.btw_promote(id);

    let promoted_path = loop {
        match tokio::time::timeout(Duration::from_secs(3), events.recv())
            .await
            .expect("promote timed out")
        {
            Some(AgentEvent::SessionWindow {
                reason,
                path,
                title,
                messages,
                ..
            }) if reason == "btw-promote" => {
                assert_eq!(title.as_deref(), Some("base (btw)"));
                let texts: Vec<String> = messages.iter().map(tcode_core::Message::text).collect();
                assert_eq!(texts, ["hi", "main answer", "side q", "side answer"]);
                break PathBuf::from(path.expect("promoted path"));
            }
            Some(_) => {}
            None => panic!("event channel closed before promote"),
        }
    };
    assert_ne!(promoted_path, main_path);
    assert!(promoted_path
        .file_name()
        .unwrap()
        .to_string_lossy()
        .contains("-btw-"));
    let (_, base_messages) = Session::peek(&main_path).unwrap();
    assert_eq!(base_messages.len(), 2);

    handle.prompt("next");
    assert_eq!(wait_run_finished(&mut events).await, RunEnd::Completed);
    let requests = provider.requests();
    assert_eq!(requests.len(), 3);
    let promoted_messages: Vec<String> = requests[2]
        .messages
        .iter()
        .map(tcode_core::Message::text)
        .collect();
    assert_eq!(
        promoted_messages,
        ["hi", "main answer", "side q", "side answer", "next"]
    );
    let (_, fork_messages) = Session::peek(&promoted_path).unwrap();
    assert_eq!(fork_messages.len(), 6);
    assert_eq!(fork_messages[5].text(), "after promote");

    handle.shutdown();
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn btw_deferred_promote_can_be_cancelled_before_main_run_ends() {
    let dir = temp_workspace("promote-cancel");
    let main_path = dir.join("main.jsonl");
    let (session, _) = Session::open(&main_path).unwrap();
    let blob_dir = session.blob_dir();
    let tool_context = ToolContext::new_with_blob_dir(&dir, &[], &blob_dir).unwrap();
    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let ran = Arc::new(AtomicBool::new(false));
    let mut tools = ToolRegistry::new();
    tools.register(GateTool {
        started,
        release: Arc::clone(&release),
        ran,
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
        tool_context,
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
    .expect("main tool did not start");

    let id = 11;
    handle.btw_start(id, "side q");
    assert_eq!(
        wait_btw_run(&mut events, id).await.run_end,
        RunEnd::Completed
    );
    handle.btw_promote(id);
    handle.btw_close(id);
    release.notify_one();

    let mut promoted = false;
    loop {
        match tokio::time::timeout(Duration::from_secs(3), events.recv())
            .await
            .expect("main run timed out")
        {
            Some(AgentEvent::SessionWindow { reason, .. }) if reason == "btw-promote" => {
                promoted = true
            }
            Some(AgentEvent::RunFinished { reason }) => {
                assert_eq!(reason, RunEnd::Completed);
                break;
            }
            Some(_) => {}
            None => panic!("event channel closed before main run finished"),
        }
    }
    assert!(!promoted, "cancelled promote must not switch sessions");
    let (_, main_messages) = Session::peek(&main_path).unwrap();
    assert_eq!(main_messages[0].text(), "main prompt");
    assert!(main_messages
        .iter()
        .any(|message| message.text() == "main done"));
    assert!(main_messages
        .iter()
        .all(|message| !message.text().contains("side")));
    wait_for_side_cleanup(&dir).await;

    handle.shutdown();
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn btw_starts_while_main_run_is_active_using_committed_snapshot() {
    let dir = temp_workspace("midrun");
    let main_path = dir.join("main.jsonl");
    let (session, _) = Session::open(&main_path).unwrap();
    let blob_dir = session.blob_dir();
    let tool_context = ToolContext::new_with_blob_dir(&dir, &[], &blob_dir).unwrap();
    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let ran = Arc::new(AtomicBool::new(false));
    let mut tools = ToolRegistry::new();
    tools.register(GateTool {
        started: Arc::clone(&started),
        release: Arc::clone(&release),
        ran: Arc::clone(&ran),
    });
    let provider = Arc::new(ScriptedProvider::new(vec![
        tool_script("gate_call", "gate", "{}"),
        text_script("side answer"),
        text_script("main done"),
    ]));
    let (handle, mut events) = LocalHost::spawn_with(
        provider.clone(),
        AgentConfig::default(),
        Arc::new(tools),
        Arc::new(ApprovalPolicy::AllowAll),
        tool_context,
        Some(session),
        Vec::new(),
    );

    handle.prompt("main prompt");
    let gate_started = async {
        loop {
            match events.recv().await {
                Some(AgentEvent::ToolStarted { name, .. }) if name.as_ref() == "gate" => break,
                Some(_) => {}
                None => panic!("event channel closed before gate tool started"),
            }
        }
    };
    tokio::time::timeout(Duration::from_secs(3), gate_started)
        .await
        .expect("main tool did not start");
    started.notify_one();

    let id = 3;
    handle.btw_start(id, "mid question");
    let side = wait_btw_run(&mut events, id).await;
    assert_eq!(side.run_end, RunEnd::Completed);
    assert_eq!(side.answer, "side answer");
    assert!(side.leak_into_main.is_empty(), "{:?}", side.leak_into_main);

    let requests = provider.requests();
    assert_eq!(requests.len(), 2);
    let mid_messages: Vec<String> = requests[1]
        .messages
        .iter()
        .map(tcode_core::Message::text)
        .collect();
    // The in-flight assistant tool call is not committed as a dangling pair.
    assert_eq!(mid_messages, ["main prompt", "mid question"]);
    assert!(tool_names(&requests[1]).contains(&"gate"));

    release.notify_one();
    assert_eq!(wait_run_finished(&mut events).await, RunEnd::Completed);
    assert!(ran.load(Ordering::SeqCst));
    let requests = provider.requests();
    assert_eq!(requests.len(), 3);
    assert!(requests[2].messages.iter().any(|message| message
        .tool_results()
        .any(|result| result.content.contains("released"))));

    handle.btw_close(id);
    wait_for_side_cleanup(&dir).await;
    handle.shutdown();
    let _ = std::fs::remove_dir_all(&dir);
}
