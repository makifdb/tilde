use async_trait::async_trait;
use futures_util::stream::{self, BoxStream};
use serde_json::{json, Value};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tcode_core::{
    AgentConfig, AgentEvent, ApprovalPolicy, CompletionRequest, Provider, ProviderError,
    ProviderEvent, RunEnd, StopReason, Tool, ToolContext, ToolError, ToolOutput, ToolRegistry,
    ToolTier, UserPrompt, UserPromptKind,
};
use tcode_host::LocalHost;
use tcode_providers::ScriptedProvider;
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

struct GateTool {
    started: Arc<Notify>,
}

#[async_trait]
impl Tool for GateTool {
    fn name(&self) -> &str {
        "gate"
    }

    fn description(&self) -> &str {
        "blocks until cancelled"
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
        cancel: CancellationToken,
    ) -> Result<ToolOutput, ToolError> {
        self.started.notify_one();
        cancel.cancelled().await;
        Err(ToolError::Cancelled)
    }
}

struct GateProvider {
    calls: AtomicUsize,
    requests: Arc<Mutex<Vec<Vec<String>>>>,
}

#[async_trait]
impl Provider for GateProvider {
    fn name(&self) -> &str {
        "steering-test"
    }

    async fn stream(
        &self,
        request: CompletionRequest,
        _cancel: CancellationToken,
    ) -> Result<BoxStream<'static, Result<ProviderEvent, ProviderError>>, ProviderError> {
        let texts: Vec<String> = request
            .messages
            .iter()
            .map(tcode_core::Message::text)
            .collect();
        self.requests.lock().unwrap().push(texts);
        let call = self.calls.fetch_add(1, Ordering::SeqCst);
        let events = if call == 0 {
            vec![
                Ok(ProviderEvent::ToolCallDelta {
                    index: 0,
                    id: Some(Arc::from("gate_call")),
                    name: Some(Arc::from("gate")),
                    arguments: Arc::from("{}"),
                }),
                Ok(ProviderEvent::Done {
                    stop: StopReason::Stop,
                }),
            ]
        } else {
            vec![
                Ok(ProviderEvent::Text(Arc::from("steered answer"))),
                Ok(ProviderEvent::Done {
                    stop: StopReason::Stop,
                }),
            ]
        };
        Ok(Box::pin(stream::iter(events)))
    }
}

async fn wait_for_events(
    events: &mut tokio::sync::mpsc::UnboundedReceiver<AgentEvent>,
    mut predicate: impl FnMut(&[AgentEvent]) -> bool,
) -> Vec<AgentEvent> {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    let mut seen = Vec::new();
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        let Some(event) = tokio::time::timeout(remaining, events.recv())
            .await
            .expect("steering test event timeout")
        else {
            panic!("event channel closed");
        };
        seen.push(event);
        if predicate(&seen) {
            return seen;
        }
    }
}

#[tokio::test]
async fn abort_requeues_steering_into_the_next_run() {
    let dir = std::env::temp_dir().join(format!(
        "tcode-host-steering-abort-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let started = Arc::new(Notify::new());
    let mut registry = ToolRegistry::new();
    registry.register(GateTool {
        started: Arc::clone(&started),
    });
    let requests = Arc::new(Mutex::new(Vec::new()));
    let provider = Arc::new(GateProvider {
        calls: AtomicUsize::new(0),
        requests: Arc::clone(&requests),
    });
    let (handle, mut events) = LocalHost::spawn_with(
        provider,
        AgentConfig::default(),
        Arc::new(registry),
        Arc::new(ApprovalPolicy::AllowAll),
        ToolContext::new(&dir, &[]).unwrap(),
        None,
        Vec::new(),
    );

    let mut first = UserPrompt::text("start");
    first.submission_id = Some(1);
    handle.prompt(first);
    started.notified().await;

    let mut steer = UserPrompt::text("redirect now");
    steer.submission_id = Some(2);
    handle.steer(steer);
    handle.abort();

    let seen = wait_for_events(&mut events, |seen| {
        seen.iter()
            .filter(|event| matches!(event, AgentEvent::RunFinished { .. }))
            .count()
            >= 2
    })
    .await;
    let finished: Vec<RunEnd> = seen
        .iter()
        .filter_map(|event| match event {
            AgentEvent::RunFinished { reason } => Some(*reason),
            _ => None,
        })
        .collect();
    assert_eq!(finished, [RunEnd::Aborted, RunEnd::Completed]);
    let delivered: Vec<(Option<u64>, UserPromptKind, String)> = seen
        .iter()
        .filter_map(|event| match event {
            AgentEvent::UserPromptDelivered {
                submission_id,
                kind,
                text,
                ..
            } => Some((*submission_id, *kind, text.clone())),
            _ => None,
        })
        .collect();
    assert_eq!(
        delivered,
        vec![
            (Some(1), UserPromptKind::Prompt, "start".to_string()),
            (Some(2), UserPromptKind::Prompt, "redirect now".to_string()),
        ],
        "aborted steering must run as the next prompt"
    );
    let recorded = requests.lock().unwrap();
    assert_eq!(recorded.len(), 2);
    assert_eq!(recorded[1].last().map(String::as_str), Some("redirect now"));
    drop(recorded);

    handle.shutdown();
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn dequeue_withdraws_queued_prompts_and_steers() {
    let dir = std::env::temp_dir().join(format!(
        "tcode-host-steering-dequeue-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let started = Arc::new(Notify::new());
    let mut registry = ToolRegistry::new();
    registry.register(GateTool {
        started: Arc::clone(&started),
    });
    let requests = Arc::new(Mutex::new(Vec::new()));
    let provider = Arc::new(GateProvider {
        calls: AtomicUsize::new(0),
        requests: Arc::clone(&requests),
    });
    let (handle, mut events) = LocalHost::spawn_with(
        provider,
        AgentConfig::default(),
        Arc::new(registry),
        Arc::new(ApprovalPolicy::AllowAll),
        ToolContext::new(&dir, &[]).unwrap(),
        None,
        Vec::new(),
    );

    let mut first = UserPrompt::text("start");
    first.submission_id = Some(1);
    handle.prompt(first);
    started.notified().await;

    let mut follow_up = UserPrompt::text("queued follow-up");
    follow_up.submission_id = Some(2);
    handle.prompt(follow_up);
    let mut steer = UserPrompt::text("queued steer");
    steer.submission_id = Some(3);
    handle.steer(steer);
    handle.dequeue(2);
    handle.dequeue(3);

    let seen = wait_for_events(&mut events, |seen| {
        seen.iter()
            .filter(|event| matches!(event, AgentEvent::PromptDequeued { .. }))
            .count()
            >= 2
    })
    .await;
    let dequeued: Vec<(Option<u64>, UserPromptKind, String)> = seen
        .iter()
        .filter_map(|event| match event {
            AgentEvent::PromptDequeued {
                submission_id,
                kind,
                text,
                ..
            } => Some((*submission_id, *kind, text.clone())),
            _ => None,
        })
        .collect();
    assert_eq!(
        dequeued,
        vec![
            (
                Some(2),
                UserPromptKind::Prompt,
                "queued follow-up".to_string()
            ),
            (Some(3), UserPromptKind::Steer, "queued steer".to_string()),
        ]
    );

    handle.abort();
    let seen = wait_for_events(&mut events, |seen| {
        seen.iter()
            .any(|event| matches!(event, AgentEvent::RunFinished { .. }))
    })
    .await;
    assert!(seen.iter().any(|event| matches!(
        event,
        AgentEvent::RunFinished {
            reason: RunEnd::Aborted
        }
    )));
    assert_eq!(
        requests.lock().unwrap().len(),
        1,
        "dequeued submissions must not be delivered"
    );
    tokio::time::sleep(Duration::from_millis(50)).await;
    let mut trailing = Vec::new();
    while let Ok(event) = events.try_recv() {
        trailing.push(event);
    }
    assert!(!trailing
        .iter()
        .any(|event| matches!(event, AgentEvent::RunStarted)));

    handle.shutdown();
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn clear_queue_drops_follow_ups_and_steers() {
    let dir = std::env::temp_dir().join(format!(
        "tcode-host-steering-clear-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let started = Arc::new(Notify::new());
    let mut registry = ToolRegistry::new();
    registry.register(GateTool {
        started: Arc::clone(&started),
    });
    let requests = Arc::new(Mutex::new(Vec::new()));
    let provider = Arc::new(GateProvider {
        calls: AtomicUsize::new(0),
        requests: Arc::clone(&requests),
    });
    let (handle, mut events) = LocalHost::spawn_with(
        provider,
        AgentConfig::default(),
        Arc::new(registry),
        Arc::new(ApprovalPolicy::AllowAll),
        ToolContext::new(&dir, &[]).unwrap(),
        None,
        Vec::new(),
    );

    let mut first = UserPrompt::text("start");
    first.submission_id = Some(1);
    handle.prompt(first);
    started.notified().await;
    let mut follow_up = UserPrompt::text("follow-up");
    follow_up.submission_id = Some(2);
    handle.prompt(follow_up);
    let mut steer = UserPrompt::text("steer");
    steer.submission_id = Some(3);
    handle.steer(steer);
    handle.clear_queue();

    let seen = wait_for_events(&mut events, |seen| {
        seen.iter()
            .any(|event| matches!(event, AgentEvent::QueueCleared { .. }))
    })
    .await;
    let cleared = seen.iter().find_map(|event| match event {
        AgentEvent::QueueCleared { submission_ids } => Some(submission_ids.clone()),
        _ => None,
    });
    assert_eq!(cleared, Some(vec![2, 3]), "queue ids then steer ids");
    handle.abort();
    let seen = wait_for_events(&mut events, |seen| {
        seen.iter()
            .any(|event| matches!(event, AgentEvent::RunFinished { .. }))
    })
    .await;
    assert!(seen.iter().any(|event| matches!(
        event,
        AgentEvent::RunFinished {
            reason: RunEnd::Aborted
        }
    )));
    assert_eq!(requests.lock().unwrap().len(), 1);
    handle.shutdown();
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn dequeue_after_delivery_emits_nothing() {
    let dir = std::env::temp_dir().join(format!(
        "tcode-host-steering-late-dequeue-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let provider = Arc::new(ScriptedProvider::new(vec![vec![
        ProviderEvent::Text(Arc::from("done")),
        ProviderEvent::Done {
            stop: StopReason::Stop,
        },
    ]]));
    let (handle, mut events) = LocalHost::spawn_with(
        provider,
        AgentConfig::default(),
        Arc::new(ToolRegistry::new()),
        Arc::new(ApprovalPolicy::AllowAll),
        ToolContext::new(&dir, &[]).unwrap(),
        None,
        Vec::new(),
    );
    let mut prompt = UserPrompt::text("hello");
    prompt.submission_id = Some(5);
    handle.prompt(prompt);
    let seen = wait_for_events(&mut events, |seen| {
        seen.iter().any(|event| {
            matches!(
                event,
                AgentEvent::RunFinished {
                    reason: RunEnd::Completed
                }
            )
        })
    })
    .await;
    assert!(seen.iter().any(|event| matches!(
        event,
        AgentEvent::UserPromptDelivered {
            submission_id: Some(5),
            ..
        }
    )));
    handle.dequeue(5);
    tokio::time::sleep(Duration::from_millis(60)).await;
    let mut trailing = Vec::new();
    while let Ok(event) = events.try_recv() {
        trailing.push(event);
    }
    assert!(!trailing
        .iter()
        .any(|event| matches!(event, AgentEvent::PromptDequeued { .. })));
    handle.shutdown();
    let _ = std::fs::remove_dir_all(&dir);
}
