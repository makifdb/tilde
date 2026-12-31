use async_trait::async_trait;
use futures_util::stream::BoxStream;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tilde_core::{
    AgentConfig, AgentEvent, ApprovalPolicy, CompletionRequest, Message, Provider, ProviderError,
    ProviderEvent, StopReason, ToolContext, ToolRegistry, Usage, UserPrompt,
};
use tilde_host::LocalHost;
use tilde_tools::subagent::TaskTool;
use tilde_tools::subagents::SubagentManager;
use tokio_util::sync::CancellationToken;

struct DeliveryProvider {
    parent_calls: AtomicUsize,
    child_delay_ms: u64,
    busy_delay_ms: u64,
}

#[async_trait]
impl Provider for DeliveryProvider {
    fn name(&self) -> &str {
        "delivery-test"
    }

    async fn stream(
        &self,
        request: CompletionRequest,
        _cancel: CancellationToken,
    ) -> Result<BoxStream<'static, Result<ProviderEvent, ProviderError>>, ProviderError> {
        if request
            .system
            .as_deref()
            .is_some_and(|system| system.contains("read-only explorer subagent"))
        {
            if self.child_delay_ms > 0 {
                tokio::time::sleep(Duration::from_millis(self.child_delay_ms)).await;
            }
            let events = vec![
                ProviderEvent::Usage(Usage {
                    input: 3,
                    output: 2,
                    cache_read: 0,
                    cache_write: 0,
                    cost_usd: None,
                }),
                ProviderEvent::Text(Arc::from("child report text")),
                ProviderEvent::Done {
                    stop: StopReason::Stop,
                },
            ];
            return Ok(Box::pin(futures_util::stream::iter(
                events.into_iter().map(Ok),
            )));
        }
        let call = self.parent_calls.fetch_add(1, Ordering::SeqCst);
        let events = match call {
            0 => vec![
                ProviderEvent::ToolCallDelta {
                    index: 0,
                    id: Some(Arc::from("bg1")),
                    name: Some(Arc::from("task")),
                    arguments: Arc::from(
                        r#"{"prompt":"audit in background","description":"bg audit"}"#,
                    ),
                },
                ProviderEvent::Done {
                    stop: StopReason::Stop,
                },
            ],
            1 => {
                if self.busy_delay_ms > 0 {
                    tokio::time::sleep(Duration::from_millis(self.busy_delay_ms)).await;
                }
                vec![
                    ProviderEvent::Text(Arc::from("parent initial done")),
                    ProviderEvent::Done {
                        stop: StopReason::Stop,
                    },
                ]
            }
            _ => {
                let last = request
                    .messages
                    .last()
                    .map(Message::text)
                    .unwrap_or_default();
                let reply = if last.contains("[background-task-result]")
                    && last.contains("child report text")
                {
                    "parent handled background"
                } else {
                    "parent got unexpected delivery"
                };
                vec![
                    ProviderEvent::Text(Arc::from(reply)),
                    ProviderEvent::Done {
                        stop: StopReason::Stop,
                    },
                ]
            }
        };
        Ok(Box::pin(futures_util::stream::iter(
            events.into_iter().map(Ok),
        )))
    }
}

async fn run_delivery_case(
    tag: &str,
    child_delay_ms: u64,
    busy_delay_ms: u64,
) -> (bool, bool, usize, usize, Usage, usize) {
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!("tilde-delivery-{tag}-{stamp}"));
    std::fs::create_dir_all(&dir).unwrap();
    let ctx = ToolContext::new(&dir, &[]).unwrap();
    let provider_impl = Arc::new(DeliveryProvider {
        parent_calls: AtomicUsize::new(0),
        child_delay_ms,
        busy_delay_ms,
    });
    let provider: Arc<dyn Provider> = provider_impl.clone();
    let manager = Arc::new(SubagentManager::new());
    let mut registry = ToolRegistry::new();
    registry.register(
        TaskTool::new(provider.clone(), AgentConfig::default(), false)
            .with_manager(Arc::clone(&manager)),
    );
    let (handle, mut events) = LocalHost::spawn_with(
        provider,
        AgentConfig::default(),
        Arc::new(registry),
        Arc::new(ApprovalPolicy::AllowAll),
        ctx,
        None,
        Vec::new(),
    );
    let delivery_handle = handle.clone();
    manager.set_delivery_listener(Arc::new(move |delivery| {
        let (prompt, notice) = delivery.prompt_parts();
        delivery_handle.synthetic(UserPrompt::text(prompt), notice, Some(delivery.usage));
    }));
    handle.prompt("start background audit");

    let deadline = tokio::time::Instant::now() + Duration::from_secs(4);
    let mut saw_notice = false;
    let mut handled = false;
    let mut run_finished = 0usize;
    let mut run_ends_at_notice = 0usize;
    let mut subagent_usage = Usage::default();
    let mut subagent_usage_events = 0usize;
    let mut text = String::new();
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        let Some(event) = tokio::time::timeout(remaining, events.recv())
            .await
            .expect("background delivery timed out")
        else {
            break;
        };
        match event {
            AgentEvent::Notice { message } if message.contains("background task #1") => {
                saw_notice = true;
                run_ends_at_notice = run_finished;
            }
            AgentEvent::MessageDelta { delta } => {
                text.push_str(&delta);
                if text.contains("parent handled background") {
                    handled = true;
                    break;
                }
            }
            AgentEvent::RunFinished { .. } => run_finished += 1,
            AgentEvent::SubagentUsage(usage) => {
                subagent_usage.merge(usage);
                subagent_usage_events += 1;
            }
            _ => {}
        }
    }
    let parent_calls = provider_impl.parent_calls.load(Ordering::SeqCst);
    handle.shutdown();
    let _ = std::fs::remove_dir_all(&dir);
    (
        saw_notice,
        handled,
        run_ends_at_notice,
        parent_calls,
        subagent_usage,
        subagent_usage_events,
    )
}

#[tokio::test]
async fn background_result_wakes_an_idle_parent() {
    let (saw_notice, handled, run_ends_at_notice, parent_calls, usage, usage_events) =
        run_delivery_case("idle", 120, 0).await;
    assert!(saw_notice, "expected background delivery notice");
    assert!(handled, "parent should handle the delivered report");
    assert_eq!(
        run_ends_at_notice, 1,
        "idle parent should finish its first run before the wake-up"
    );
    assert!(
        parent_calls >= 3,
        "expected a third wake-up turn: {parent_calls}"
    );
    assert_eq!(usage.input, 3);
    assert_eq!(usage.output, 2);
    assert_eq!(
        usage_events, 1,
        "child usage should be counted exactly once"
    );
}

#[tokio::test]
async fn background_result_queues_while_parent_is_busy() {
    let (saw_notice, handled, _run_ends_at_notice, parent_calls, usage, usage_events) =
        run_delivery_case("busy", 0, 120).await;
    assert!(saw_notice, "expected background delivery notice");
    assert!(handled, "queued delivery must run after the current turn");
    assert!(
        parent_calls >= 3,
        "expected a third wake-up turn: {parent_calls}"
    );
    assert_eq!(usage.input, 3);
    assert_eq!(usage.output, 2);
    assert_eq!(usage_events, 1);
}

struct BatchDeliveryProvider {
    parent_calls: AtomicUsize,
    child_calls: AtomicUsize,
    delivered: Arc<AtomicUsize>,
}

#[async_trait]
impl Provider for BatchDeliveryProvider {
    fn name(&self) -> &str {
        "batch-delivery-test"
    }

    async fn stream(
        &self,
        request: CompletionRequest,
        _cancel: CancellationToken,
    ) -> Result<BoxStream<'static, Result<ProviderEvent, ProviderError>>, ProviderError> {
        if request
            .system
            .as_deref()
            .is_some_and(|system| system.contains("read-only explorer subagent"))
        {
            self.child_calls.fetch_add(1, Ordering::SeqCst);
            let prompt = request
                .messages
                .iter()
                .rev()
                .find(|message| message.role == tilde_core::Role::User)
                .map(Message::text)
                .unwrap_or_default();
            let label = if prompt.contains("ALPHA") {
                "ALPHA"
            } else if prompt.contains("BETA") {
                "BETA"
            } else {
                "GAMMA"
            };
            tokio::time::sleep(Duration::from_millis(15)).await;
            let events = vec![
                ProviderEvent::Usage(Usage {
                    input: 2,
                    output: 1,
                    cache_read: 0,
                    cache_write: 0,
                    cost_usd: None,
                }),
                ProviderEvent::Text(Arc::from(format!("report {label}"))),
                ProviderEvent::Done {
                    stop: StopReason::Stop,
                },
            ];
            return Ok(Box::pin(futures_util::stream::iter(
                events.into_iter().map(Ok),
            )));
        }
        let call = self.parent_calls.fetch_add(1, Ordering::SeqCst);
        let events = match call {
            0 => {
                let mut events = Vec::new();
                for (index, label) in ["ALPHA", "BETA", "GAMMA"].into_iter().enumerate() {
                    let args = serde_json::json!({
                        "prompt": format!("{label} audit"),
                        "description": label,
                    })
                    .to_string();
                    events.push(ProviderEvent::ToolCallDelta {
                        index,
                        id: Some(Arc::from(format!("call_{index}"))),
                        name: Some(Arc::from("task")),
                        arguments: Arc::from(args),
                    });
                }
                events.push(ProviderEvent::Done {
                    stop: StopReason::Stop,
                });
                events
            }
            1 => {
                // Hold this turn until all three reports were delivered so
                // batching does not depend on runner speed.
                let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
                while self.delivered.load(Ordering::SeqCst) < 3
                    && tokio::time::Instant::now() < deadline
                {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
                vec![
                    ProviderEvent::Text(Arc::from("parent busy done")),
                    ProviderEvent::Done {
                        stop: StopReason::Stop,
                    },
                ]
            }
            _ => {
                let last = request
                    .messages
                    .last()
                    .map(Message::text)
                    .unwrap_or_default();
                let all_present = last.matches("[background-task-result]").count() == 3
                    && ["report ALPHA", "report BETA", "report GAMMA"]
                        .iter()
                        .all(|report| last.contains(report));
                let reply = if all_present {
                    "batched handled"
                } else {
                    "unbatched wake"
                };
                vec![
                    ProviderEvent::Text(Arc::from(reply)),
                    ProviderEvent::Done {
                        stop: StopReason::Stop,
                    },
                ]
            }
        };
        Ok(Box::pin(futures_util::stream::iter(
            events.into_iter().map(Ok),
        )))
    }
}

#[tokio::test]
async fn multiple_background_results_batch_into_one_wake_turn() {
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!("tilde-batch-delivery-{stamp}"));
    std::fs::create_dir_all(&dir).unwrap();
    let ctx = ToolContext::new(&dir, &[]).unwrap();
    let delivered = Arc::new(AtomicUsize::new(0));
    let provider_impl = Arc::new(BatchDeliveryProvider {
        parent_calls: AtomicUsize::new(0),
        child_calls: AtomicUsize::new(0),
        delivered: Arc::clone(&delivered),
    });
    let provider: Arc<dyn Provider> = provider_impl.clone();
    let manager = Arc::new(SubagentManager::new());
    let mut registry = ToolRegistry::new();
    registry.register(
        TaskTool::new(provider.clone(), AgentConfig::default(), false)
            .with_manager(Arc::clone(&manager)),
    );
    let (handle, mut events) = LocalHost::spawn_with(
        provider,
        AgentConfig::default(),
        Arc::new(registry),
        Arc::new(ApprovalPolicy::AllowAll),
        ctx,
        None,
        Vec::new(),
    );
    let delivery_handle = handle.clone();
    manager.set_delivery_listener(Arc::new(move |delivery| {
        delivered.fetch_add(1, Ordering::SeqCst);
        let (prompt, notice) = delivery.prompt_parts();
        delivery_handle.synthetic(UserPrompt::text(prompt), notice, Some(delivery.usage));
    }));
    handle.prompt("launch three background audits");

    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    let mut text = String::new();
    let mut handled = false;
    let mut botched = false;
    let mut usage = Usage::default();
    let mut usage_events = 0usize;
    let mut run_finished = 0usize;
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        let Some(event) = tokio::time::timeout(remaining, events.recv())
            .await
            .expect("batched delivery timed out")
        else {
            break;
        };
        match event {
            AgentEvent::MessageDelta { delta } => {
                text.push_str(&delta);
                if text.contains("unbatched wake") {
                    botched = true;
                    break;
                }
                if text.contains("batched handled") {
                    handled = true;
                }
            }
            AgentEvent::SubagentUsage(next) => {
                usage.merge(next);
                usage_events += 1;
            }
            AgentEvent::RunFinished { .. } => {
                run_finished += 1;
                if handled {
                    break;
                }
            }
            _ => {}
        }
    }
    let parent_calls = provider_impl.parent_calls.load(Ordering::SeqCst);
    let child_calls = provider_impl.child_calls.load(Ordering::SeqCst);
    handle.shutdown();
    let _ = std::fs::remove_dir_all(&dir);
    assert!(!botched, "parent saw an unbatched background report");
    assert!(handled, "expected batched wake: {text}");
    assert_eq!(parent_calls, 3, "expected initial, busy, and one wake turn");
    assert_eq!(child_calls, 3);
    assert_eq!(run_finished, 2, "expected one initial run and one wake run");
    assert_eq!(usage.input, 6);
    assert_eq!(usage.output, 3);
    assert_eq!(usage_events, 1, "batched child usage should be one event");
}
