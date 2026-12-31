use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use serde_json::{json, Value};
use tilde_core::{
    AgentConfig, AgentEvent, ApprovalPolicy, Message, ProviderEvent, RunEnd, Session, StopReason,
    Tool, ToolContext, ToolError, ToolOutput, ToolRegistry, ToolTier, Usage,
};
use tilde_host::LocalHost;
use tilde_providers::{MockProvider, ScriptedProvider};
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

struct GateTool {
    started: Arc<Notify>,
    release: Arc<Notify>,
    _ran: Arc<AtomicBool>,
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
        self._ran.store(true, Ordering::SeqCst);
        Ok(ToolOutput::new("released", "released"))
    }
}

fn temp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "tilde-history-{tag}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn seed_session(path: &std::path::Path) -> Vec<Message> {
    let (mut session, _) = Session::open(path).unwrap();
    let mut messages = Vec::new();
    for turn in 0..6 {
        let user = Message::user(format!("question {turn}"));
        let assistant =
            Message::assistant(format!("answer {turn}"), Usage::default(), StopReason::Stop);
        session.append(&user).unwrap();
        session.append(&assistant).unwrap();
        messages.push(user);
        messages.push(assistant);
    }
    session.sync().unwrap();
    messages
}

async fn wait_history_page(
    events: &mut tokio::sync::mpsc::UnboundedReceiver<AgentEvent>,
    request_id: u64,
) -> (usize, usize, usize, bool, Vec<String>) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        let Some(event) = tokio::time::timeout(remaining, events.recv())
            .await
            .expect("history page timed out")
        else {
            panic!("event channel closed before history page");
        };
        if let AgentEvent::HistoryPage {
            request_id: id,
            start_index,
            end_index,
            total,
            has_more,
            messages,
        } = event
        {
            if id == request_id {
                return (
                    start_index,
                    end_index,
                    total,
                    has_more,
                    messages.iter().map(Message::text).collect(),
                );
            }
        }
    }
}

async fn wait_btw_history_page(
    events: &mut tokio::sync::mpsc::UnboundedReceiver<AgentEvent>,
    fork_id: u64,
    request_id: u64,
) -> (usize, usize, usize, bool, Vec<String>) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        let Some(event) = tokio::time::timeout(remaining, events.recv())
            .await
            .expect("btw history page timed out")
        else {
            panic!("event channel closed before btw history page");
        };
        if let AgentEvent::Btw { id, event } = event {
            if id == fork_id {
                if let AgentEvent::HistoryPage {
                    request_id: observed,
                    start_index,
                    end_index,
                    total,
                    has_more,
                    messages,
                } = *event
                {
                    if observed == request_id {
                        return (
                            start_index,
                            end_index,
                            total,
                            has_more,
                            messages.iter().map(Message::text).collect(),
                        );
                    }
                }
            }
        }
    }
}

#[tokio::test]
async fn initial_session_window_is_windowed_with_metadata() {
    let dir = temp_dir("initial-window");
    let path = dir.join("session.jsonl");
    {
        let (mut session, _) = Session::open(&path).unwrap();
        for turn in 0..80 {
            session
                .append(&Message::user(format!("question {turn}")))
                .unwrap();
            session
                .append(&Message::assistant(
                    format!("answer {turn}"),
                    Usage::default(),
                    StopReason::Stop,
                ))
                .unwrap();
        }
        session.sync().unwrap();
    }
    let (session, messages) = Session::open(&path).unwrap();
    let context = ToolContext::new_with_blob_dir(&dir, &[], dir.join("blobs")).unwrap();
    let (handle, mut events) = LocalHost::spawn_with(
        Arc::new(MockProvider::new("ok")),
        AgentConfig::default(),
        Arc::new(ToolRegistry::new()),
        Arc::new(ApprovalPolicy::DenyAll),
        context,
        Some(session),
        messages,
    );
    let event = tokio::time::timeout(Duration::from_secs(2), events.recv())
        .await
        .expect("initial session window timed out")
        .expect("event channel closed");
    match event {
        AgentEvent::SessionWindow {
            messages,
            history_start_index,
            total_messages,
            path: _,
            title,
            ..
        } => {
            assert!(title.is_none());
            assert_eq!(history_start_index, 40);
            assert_eq!(total_messages, 160);
            assert_eq!(messages.len(), 120);
            assert_eq!(messages[0].text(), "question 20");
            assert_eq!(messages[119].text(), "answer 79");
        }
        other => panic!("expected initial SessionWindow, got {other:?}"),
    }
    handle.shutdown();
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn btw_history_pages_snapshot_window_and_older_pages() {
    let dir = temp_dir("btw-pages");
    let path = dir.join("session.jsonl");
    {
        let (mut session, _) = Session::open(&path).unwrap();
        for turn in 0..80 {
            session
                .append(&Message::user(format!("question {turn}")))
                .unwrap();
            session
                .append(&Message::assistant(
                    format!("answer {turn}"),
                    Usage::default(),
                    StopReason::Stop,
                ))
                .unwrap();
        }
        session.sync().unwrap();
    }
    let (session, messages) = Session::open(&path).unwrap();
    let context = ToolContext::new_with_blob_dir(&dir, &[], dir.join("blobs")).unwrap();
    let (handle, mut events) = LocalHost::spawn_with(
        Arc::new(MockProvider::new("ok")),
        AgentConfig::default(),
        Arc::new(ToolRegistry::new()),
        Arc::new(ApprovalPolicy::DenyAll),
        context,
        Some(session),
        messages,
    );

    let fork_id = 77;
    handle.btw_snapshot(fork_id);
    let (start, end, total, has_more, texts) = wait_btw_history_page(&mut events, fork_id, 0).await;
    assert_eq!((start, end, total, has_more), (40, 160, 160, true));
    assert_eq!(texts.len(), 120);
    assert_eq!(texts[0], "question 20");
    assert_eq!(texts[119], "answer 79");

    handle.btw_history_page(fork_id, 5, start, 80);
    let (start, end, total, has_more, texts) = wait_btw_history_page(&mut events, fork_id, 5).await;
    assert_eq!((start, end, total, has_more), (0, 40, 160, false));
    assert_eq!(texts.len(), 40);
    assert_eq!(texts[0], "question 0");
    assert_eq!(texts[39], "answer 19");

    handle.shutdown();
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn history_page_reads_disk_session_offsets_when_idle() {
    let dir = temp_dir("idle");
    let path = dir.join("session.jsonl");
    seed_session(&path);
    let (session, messages) = Session::open(&path).unwrap();
    let context = ToolContext::new_with_blob_dir(&dir, &[], dir.join("blobs")).unwrap();
    let (handle, mut events) = LocalHost::spawn_with(
        Arc::new(MockProvider::new("ok")),
        AgentConfig::default(),
        Arc::new(ToolRegistry::new()),
        Arc::new(ApprovalPolicy::DenyAll),
        context,
        Some(session),
        messages,
    );

    handle.history_page(1, 12, 5);
    let (start, end, total, has_more, texts) = wait_history_page(&mut events, 1).await;
    assert_eq!((start, end, total, has_more), (6, 12, 12, true));
    assert_eq!(
        texts,
        vec![
            "question 3",
            "answer 3",
            "question 4",
            "answer 4",
            "question 5",
            "answer 5"
        ]
    );

    handle.history_page(2, start, 5);
    let (start, end, total, has_more, texts) = wait_history_page(&mut events, 2).await;
    assert_eq!((start, end, total, has_more), (0, 6, 12, false));
    assert_eq!(texts.len(), 6);
    assert_eq!(texts[0], "question 0");

    handle.shutdown();
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn history_page_works_while_main_run_is_active() {
    let dir = temp_dir("active");
    let workspace = dir.join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let path = dir.join("session.jsonl");
    seed_session(&path);
    let (session, messages) = Session::open(&path).unwrap();
    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let ran = Arc::new(AtomicBool::new(false));
    let mut tools = ToolRegistry::new();
    tools.register(GateTool {
        started: Arc::clone(&started),
        release: Arc::clone(&release),
        _ran: ran,
    });
    let provider = Arc::new(ScriptedProvider::new(vec![
        vec![
            ProviderEvent::ToolCallDelta {
                index: 0,
                id: Some(Arc::from("gate_call")),
                name: Some(Arc::from("gate")),
                arguments: Arc::from("{}"),
            },
            ProviderEvent::Done {
                stop: StopReason::Stop,
            },
        ],
        vec![
            ProviderEvent::Text(Arc::from("main done")),
            ProviderEvent::Done {
                stop: StopReason::Stop,
            },
        ],
    ]));
    let context = ToolContext::new_with_blob_dir(&workspace, &[], dir.join("blobs")).unwrap();
    let (handle, mut events) = LocalHost::spawn_with(
        provider,
        AgentConfig::default(),
        Arc::new(tools),
        Arc::new(ApprovalPolicy::AllowAll),
        context,
        Some(session),
        messages,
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

    handle.history_page(9, 12, 5);
    let (start, end, total, has_more, texts) = wait_history_page(&mut events, 9).await;
    assert_eq!((start, end, has_more), (6, 12, true));
    assert!(
        total >= 13,
        "live messages should extend the branch: {total}"
    );
    assert_eq!(texts.len(), 6);
    assert_eq!(texts[0], "question 3");
    assert_eq!(texts[5], "answer 5");

    release.notify_one();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    let mut run_end = None;
    while run_end.is_none() {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        match tokio::time::timeout(remaining, events.recv())
            .await
            .expect("main run timed out")
        {
            Some(AgentEvent::RunFinished { reason }) => run_end = Some(reason),
            Some(_) => {}
            None => panic!("event channel closed before main run finished"),
        }
    }
    assert_eq!(run_end, Some(RunEnd::Completed));

    handle.shutdown();
    let _ = std::fs::remove_dir_all(&dir);
}
