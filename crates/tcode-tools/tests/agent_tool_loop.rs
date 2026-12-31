use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use futures_util::stream::BoxStream;
use serde_json::{json, Value};
use tcode_core::{
    Agent, AgentConfig, AgentEvent, ApprovalPolicy, CompletionRequest, FileOp, Message, Provider,
    ProviderError, ProviderEvent, Role, RunEnd, Session, StopReason, Tool, ToolContext, ToolError,
    ToolOutput, ToolRegistry, ToolTier,
};
use tcode_providers::ScriptedProvider;
use tcode_tools::default_registry;
use tcode_tools::read::ReadTool;
use tcode_tools::subagent::TaskTool;
use tokio::sync::{mpsc, Barrier, Semaphore};
use tokio_util::sync::CancellationToken;

struct SlowReadTool {
    active: Arc<AtomicUsize>,
    max_active: Arc<AtomicUsize>,
}

struct BulkyTool {
    content: String,
    trailer: String,
}

#[async_trait]
impl Tool for BulkyTool {
    fn name(&self) -> &str {
        "bulky"
    }

    fn description(&self) -> &str {
        "test-only large output"
    }

    fn schema(&self) -> Value {
        json!({"type": "object"})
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
        Ok(
            ToolOutput::new(self.content.clone(), "bulky output")
                .with_trailer(self.trailer.clone()),
        )
    }
}

fn blob_hash(content: &str) -> String {
    content
        .split("blob://")
        .nth(1)
        .expect("blob handle")
        .chars()
        .take(64)
        .collect()
}

#[async_trait]
impl Tool for SlowReadTool {
    fn name(&self) -> &str {
        "slow_read"
    }

    fn description(&self) -> &str {
        "test-only parallel read"
    }

    fn schema(&self) -> Value {
        json!({"type": "object"})
    }

    fn tier(&self) -> ToolTier {
        ToolTier::Read
    }

    fn parallel_safe(&self) -> bool {
        true
    }

    async fn execute(
        &self,
        _ctx: &ToolContext,
        _args: Value,
        _cancel: CancellationToken,
    ) -> Result<ToolOutput, ToolError> {
        let now = self.active.fetch_add(1, Ordering::SeqCst) + 1;
        self.max_active.fetch_max(now, Ordering::SeqCst);
        tokio::time::sleep(Duration::from_millis(50)).await;
        self.active.fetch_sub(1, Ordering::SeqCst);
        Ok(ToolOutput::new("ok", "slow read ok"))
    }
}

fn tool_turn(name: &str, args: &str) -> Vec<tcode_core::ProviderEvent> {
    vec![
        tcode_core::ProviderEvent::ToolCallDelta {
            index: 0,
            id: Some(Arc::from("call_1")),
            name: Some(Arc::from(name)),
            arguments: Arc::from(args),
        },
        tcode_core::ProviderEvent::Done {
            stop: StopReason::Stop,
        },
    ]
}

fn text_turn(text: &str) -> Vec<tcode_core::ProviderEvent> {
    vec![
        tcode_core::ProviderEvent::Text(Arc::from(text)),
        tcode_core::ProviderEvent::Done {
            stop: StopReason::Stop,
        },
    ]
}

#[tokio::test]
async fn agent_executes_a_tool_and_continues() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("a.txt"), "hello from disk").unwrap();
    let ctx = ToolContext::new(dir.path(), &[]).unwrap();
    let provider = Arc::new(ScriptedProvider::new(vec![
        tool_turn("read", "{\"path\":\"a.txt\"}"),
        text_turn("done"),
    ]));
    let (tx, mut rx) = mpsc::unbounded_channel();
    let mut agent = Agent::new(
        provider,
        AgentConfig::default(),
        Arc::new(default_registry()),
        Arc::new(ApprovalPolicy::AllowAll),
        ctx,
        tx,
    );

    let end = agent
        .run("read the file".to_string(), CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(end, RunEnd::Completed);
    assert_eq!(agent.messages().len(), 4);
    assert!(agent.messages()[2]
        .tool_results()
        .next()
        .unwrap()
        .content
        .contains("hello from disk"));

    let mut saw_tool = false;
    let mut saw_final = false;
    while let Ok(event) = rx.try_recv() {
        match event {
            AgentEvent::ToolStarted { .. } => saw_tool = true,
            AgentEvent::ToolFinished { ok, .. } => assert!(ok),
            AgentEvent::MessageDelta { delta } if delta.as_ref() == "done" => {
                saw_final = true;
            }
            _ => {}
        }
    }
    assert!(saw_tool);
    assert!(saw_final);
}

#[tokio::test]
async fn parallel_read_tools_overlap_and_preserve_source_order() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = ToolContext::new(dir.path(), &[]).unwrap();
    let active = Arc::new(AtomicUsize::new(0));
    let max_active = Arc::new(AtomicUsize::new(0));
    let mut registry = ToolRegistry::new();
    registry.register(SlowReadTool {
        active: active.clone(),
        max_active: max_active.clone(),
    });

    let calls: Vec<tcode_core::ProviderEvent> = (0..3)
        .map(|index| tcode_core::ProviderEvent::ToolCallDelta {
            index,
            id: Some(Arc::from(format!("call_{index}"))),
            name: Some(Arc::from("slow_read")),
            arguments: Arc::from("{}"),
        })
        .collect();
    let mut first_turn = calls;
    first_turn.push(tcode_core::ProviderEvent::Done {
        stop: StopReason::Stop,
    });
    let provider = Arc::new(ScriptedProvider::new(vec![first_turn, text_turn("done")]));
    let (tx, _rx) = mpsc::unbounded_channel();
    let mut agent = Agent::new(
        provider,
        AgentConfig::default(),
        Arc::new(registry),
        Arc::new(ApprovalPolicy::AllowAll),
        ctx,
        tx,
    );

    let end = agent
        .run("run parallel".to_string(), CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(end, RunEnd::Completed);
    assert!(
        max_active.load(Ordering::SeqCst) >= 2,
        "read tools did not overlap"
    );
    let results: Vec<String> = agent
        .messages()
        .iter()
        .flat_map(|message| message.tool_results())
        .map(|result| result.call_id.to_string())
        .collect();
    assert_eq!(results, ["call_0", "call_1", "call_2"]);
}

#[tokio::test]
async fn write_then_read_in_one_message_executes_in_source_order() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = ToolContext::new(dir.path(), &[]).unwrap();
    let first_turn = vec![
        tcode_core::ProviderEvent::ToolCallDelta {
            index: 0,
            id: Some(Arc::from("call_write")),
            name: Some(Arc::from("write")),
            arguments: Arc::from(r#"{"path":"a.txt","content":"updated content"}"#),
        },
        tcode_core::ProviderEvent::ToolCallDelta {
            index: 1,
            id: Some(Arc::from("call_read")),
            name: Some(Arc::from("read")),
            arguments: Arc::from(r#"{"path":"a.txt"}"#),
        },
        tcode_core::ProviderEvent::Done {
            stop: StopReason::Stop,
        },
    ];
    let provider = Arc::new(ScriptedProvider::new(vec![first_turn, text_turn("done")]));
    let (tx, _rx) = mpsc::unbounded_channel();
    let mut agent = Agent::new(
        provider,
        AgentConfig::default(),
        Arc::new(default_registry()),
        Arc::new(ApprovalPolicy::AllowAll),
        ctx,
        tx,
    );

    let end = agent
        .run("write then read".to_string(), CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(end, RunEnd::Completed);
    let results: Vec<_> = agent
        .messages()
        .iter()
        .flat_map(|message| message.tool_results())
        .collect();
    assert_eq!(results.len(), 2);
    assert_eq!(results[0].call_id.to_string(), "call_write");
    assert!(!results[0].is_error, "{}", results[0].content);
    assert_eq!(results[1].call_id.to_string(), "call_read");
    assert!(
        results[1].content.contains("updated content"),
        "read returned stale content: {}",
        results[1].content
    );
}

#[tokio::test]
async fn large_bash_output_is_spilled_to_a_blob() {
    let dir = tempfile::tempdir().unwrap();
    let blob_dir = dir.path().join("blobs");
    let ctx = ToolContext::new_with_blob_dir(dir.path(), &[], &blob_dir).unwrap();
    let provider = Arc::new(ScriptedProvider::new(vec![
        tool_turn(
            "bash",
            "{\"command\":\"head -c 60000 /dev/zero | tr '\\\\0' 'x'\"}",
        ),
        text_turn("done"),
    ]));
    let (tx, _rx) = mpsc::unbounded_channel();
    let mut agent = Agent::new(
        provider,
        AgentConfig::default(),
        Arc::new(default_registry()),
        Arc::new(ApprovalPolicy::AllowAll),
        ctx,
        tx,
    );
    agent
        .run("run".to_string(), CancellationToken::new())
        .await
        .unwrap();
    let result = agent.messages()[2].tool_results().next().unwrap();
    assert!(
        result.content.contains("[tool output truncated:"),
        "{}",
        result.content
    );
    assert!(
        result.content.contains("bytes omitted"),
        "{}",
        result.content
    );
    assert!(result.content.contains("blob://"), "{}", result.content);
    let hash = blob_hash(&result.content);
    let blob = std::fs::read_to_string(blob_dir.join(hash)).unwrap();
    assert!(blob.contains("exit_code: 0"), "blob missing header");
    assert!(
        blob.contains(&"x".repeat(60_000)),
        "blob is not the full output"
    );
}

#[tokio::test]
async fn truncated_output_keeps_trailer_and_spills_the_full_body() {
    let dir = tempfile::tempdir().unwrap();
    let blob_dir = dir.path().join("blobs");
    let ctx = ToolContext::new_with_blob_dir(dir.path(), &[], &blob_dir)
        .unwrap()
        .with_tool_output_tokens(256);
    let content = format!(
        "HEAD-START\n{}TAIL-END\n",
        (0..200)
            .map(|index| format!("middle-line-{index:03} {}\n", "x".repeat(40)))
            .collect::<String>()
    );
    let mut registry = ToolRegistry::new();
    registry.register(BulkyTool {
        content: content.clone(),
        trailer: "[custom trailer must survive]".to_string(),
    });
    let provider = Arc::new(ScriptedProvider::new(vec![
        tool_turn("bulky", "{}"),
        text_turn("done"),
    ]));
    let (tx, _rx) = mpsc::unbounded_channel();
    let mut agent = Agent::new(
        provider,
        AgentConfig::default(),
        Arc::new(registry),
        Arc::new(ApprovalPolicy::AllowAll),
        ctx,
        tx,
    );
    agent
        .run("run".to_string(), CancellationToken::new())
        .await
        .unwrap();
    let result = agent.messages()[2].tool_results().next().unwrap();
    let text = &result.content;
    assert!(text.contains("HEAD-START"), "{text}");
    assert!(text.contains("TAIL-END"), "{text}");
    assert!(text.contains("[tool output truncated:"), "{text}");
    assert!(text.contains("bytes /"), "{text}");
    assert!(text.contains("lines omitted"), "{text}");
    assert!(text.contains("[custom trailer must survive]"), "{text}");
    let marker = text.find("[tool output truncated:").unwrap();
    let trailer = text.find("[custom trailer must survive]").unwrap();
    let handle = text.find("[full output: blob://").unwrap();
    assert!(marker < trailer && trailer < handle, "{text}");
    let hash = blob_hash(text);
    let blob = std::fs::read_to_string(blob_dir.join(hash)).unwrap();
    assert_eq!(blob, content);
}

#[tokio::test]
async fn line_backstop_bounds_many_short_lines_and_spills() {
    let dir = tempfile::tempdir().unwrap();
    let blob_dir = dir.path().join("blobs");
    let ctx = ToolContext::new_with_blob_dir(dir.path(), &[], &blob_dir).unwrap();
    let content: String = (0..2500).map(|index| format!("line-{index}\n")).collect();
    let mut registry = ToolRegistry::new();
    registry.register(BulkyTool {
        content: content.clone(),
        trailer: String::new(),
    });
    let provider = Arc::new(ScriptedProvider::new(vec![
        tool_turn("bulky", "{}"),
        text_turn("done"),
    ]));
    let (tx, _rx) = mpsc::unbounded_channel();
    let mut agent = Agent::new(
        provider,
        AgentConfig::default(),
        Arc::new(registry),
        Arc::new(ApprovalPolicy::AllowAll),
        ctx,
        tx,
    );
    agent
        .run("run".to_string(), CancellationToken::new())
        .await
        .unwrap();
    let result = agent.messages()[2].tool_results().next().unwrap();
    assert!(
        result.content.contains("lines omitted"),
        "{}",
        result.content
    );
    assert!(result.content.contains("line-0"), "{}", result.content);
    assert!(result.content.contains("line-2499"), "{}", result.content);
    assert!(result.content.contains("[full output: blob://"));
    assert!(result.content.lines().count() < 2500);
    let blob = std::fs::read_to_string(blob_dir.join(blob_hash(&result.content))).unwrap();
    assert_eq!(blob, content);
}

#[tokio::test]
async fn read_truncation_keeps_paging_hint_before_blob_handle() {
    let dir = tempfile::tempdir().unwrap();
    let blob_dir = dir.path().join("blobs");
    let file = (0..400)
        .map(|index| format!("line-{index:04} {}", "x".repeat(80)))
        .collect::<Vec<_>>()
        .join("\n");
    std::fs::write(dir.path().join("big.txt"), &file).unwrap();
    let ctx = ToolContext::new_with_blob_dir(dir.path(), &[], &blob_dir)
        .unwrap()
        .with_tool_output_tokens(256);
    let provider = Arc::new(ScriptedProvider::new(vec![
        tool_turn("read", "{\"path\":\"big.txt\"}"),
        text_turn("done"),
    ]));
    let (tx, _rx) = mpsc::unbounded_channel();
    let mut agent = Agent::new(
        provider,
        AgentConfig::default(),
        Arc::new(default_registry()),
        Arc::new(ApprovalPolicy::AllowAll),
        ctx,
        tx,
    );
    agent
        .run("read".to_string(), CancellationToken::new())
        .await
        .unwrap();
    let result = agent.messages()[2].tool_results().next().unwrap();
    let text = &result.content;
    assert!(text.contains("[showing lines 1-"), "{text}");
    assert!(text.contains("continue with offset "), "{text}");
    let hint = text.find("[showing lines 1-").unwrap();
    let handle = text.find("[full output: blob://").unwrap();
    assert!(hint < handle, "{text}");
    assert!(!text.contains("line-0399"), "{text}");
    assert!(text.len() <= 1400, "content too long: {}", text.len());

    let hash = blob_hash(text);
    let blob = std::fs::read_to_string(blob_dir.join(&hash)).unwrap();
    assert_eq!(blob, file);

    // The spilled window stays pageable through read blob:// with offset.
    let ctx = ToolContext::new_with_blob_dir(dir.path(), &[], &blob_dir)
        .unwrap()
        .with_tool_output_tokens(256);
    let page = ReadTool
        .execute(
            &ctx,
            json!({"path": format!("blob://{hash}"), "offset": 12, "limit": 5}),
            CancellationToken::new(),
        )
        .await
        .unwrap();
    assert!(page.content.contains("line-0011"), "{}", page.content);
    assert!(page.content.contains("line-0015"), "{}", page.content);
}

fn child_request(request: &CompletionRequest, role_marker: &str) -> bool {
    request
        .system
        .as_deref()
        .is_some_and(|system| system.contains(role_marker))
}

fn immediate_stream(
    events: Vec<ProviderEvent>,
) -> BoxStream<'static, Result<ProviderEvent, ProviderError>> {
    Box::pin(futures_util::stream::iter(events.into_iter().map(Ok)))
}

fn text_events(text: &str) -> Vec<ProviderEvent> {
    vec![
        ProviderEvent::Text(Arc::from(text)),
        ProviderEvent::Done {
            stop: StopReason::Stop,
        },
    ]
}

fn two_task_turns() -> Vec<ProviderEvent> {
    let first =
        json!({"prompt": "FIRST task", "description": "first", "background": false}).to_string();
    let second =
        json!({"prompt": "SECOND task", "description": "second", "background": false}).to_string();
    vec![
        ProviderEvent::ToolCallDelta {
            index: 0,
            id: Some(Arc::from("c1")),
            name: Some(Arc::from("task")),
            arguments: Arc::from(first),
        },
        ProviderEvent::ToolCallDelta {
            index: 1,
            id: Some(Arc::from("c2")),
            name: Some(Arc::from("task")),
            arguments: Arc::from(second),
        },
        ProviderEvent::Done {
            stop: StopReason::Stop,
        },
    ]
}

struct BarrierTaskProvider {
    parent_calls: AtomicUsize,
    child_active: AtomicUsize,
    child_max: AtomicUsize,
    barrier: Arc<Barrier>,
}

#[async_trait]
impl Provider for BarrierTaskProvider {
    fn name(&self) -> &str {
        "barrier-task"
    }

    async fn stream(
        &self,
        request: CompletionRequest,
        _cancel: CancellationToken,
    ) -> Result<BoxStream<'static, Result<ProviderEvent, ProviderError>>, ProviderError> {
        if child_request(&request, "read-only explorer subagent") {
            let active = self.child_active.fetch_add(1, Ordering::SeqCst) + 1;
            self.child_max.fetch_max(active, Ordering::SeqCst);
            // If the two task calls were serialized this barrier would never
            // release and the test timeout would fail.
            self.barrier.wait().await;
            self.child_active.fetch_sub(1, Ordering::SeqCst);
            let prompt = request
                .messages
                .iter()
                .find(|message| message.role == Role::User)
                .map(Message::text)
                .unwrap_or_default();
            let reply = if prompt.contains("FIRST") {
                "child first"
            } else {
                "child second"
            };
            return Ok(immediate_stream(text_events(reply)));
        }
        let call = self.parent_calls.fetch_add(1, Ordering::SeqCst);
        let events = if call == 0 {
            two_task_turns()
        } else {
            text_events("parent done")
        };
        Ok(immediate_stream(events))
    }
}

#[tokio::test]
async fn parallel_task_calls_overlap_and_preserve_source_order() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = ToolContext::new(dir.path(), &[]).unwrap();
    let provider = Arc::new(BarrierTaskProvider {
        parent_calls: AtomicUsize::new(0),
        child_active: AtomicUsize::new(0),
        child_max: AtomicUsize::new(0),
        barrier: Arc::new(Barrier::new(2)),
    });
    let mut registry = ToolRegistry::new();
    let task_provider: Arc<dyn Provider> = provider.clone();
    registry.register(TaskTool::new(task_provider, AgentConfig::default(), false));
    let (tx, _rx) = mpsc::unbounded_channel();
    let mut agent = Agent::new(
        provider.clone(),
        AgentConfig::default(),
        Arc::new(registry),
        Arc::new(ApprovalPolicy::AllowAll),
        ctx,
        tx,
    );
    let end = tokio::time::timeout(
        Duration::from_secs(5),
        agent.run("delegate".to_string(), CancellationToken::new()),
    )
    .await
    .expect("parallel task calls were serialized")
    .unwrap();
    assert_eq!(end, RunEnd::Completed);
    assert_eq!(provider.child_max.load(Ordering::SeqCst), 2);
    let results: Vec<_> = agent
        .messages()
        .iter()
        .flat_map(Message::tool_results)
        .collect();
    assert_eq!(results.len(), 2);
    assert_eq!(results[0].call_id.as_ref(), "c1");
    assert!(
        results[0].content.contains("child first"),
        "{}",
        results[0].content
    );
    assert_eq!(results[1].call_id.as_ref(), "c2");
    assert!(
        results[1].content.contains("child second"),
        "{}",
        results[1].content
    );
}

struct SlowChildProvider {
    parent_calls: AtomicUsize,
    child_active: AtomicUsize,
    child_max: AtomicUsize,
}

#[async_trait]
impl Provider for SlowChildProvider {
    fn name(&self) -> &str {
        "slow-child"
    }

    async fn stream(
        &self,
        request: CompletionRequest,
        _cancel: CancellationToken,
    ) -> Result<BoxStream<'static, Result<ProviderEvent, ProviderError>>, ProviderError> {
        if child_request(&request, "read-only explorer subagent") {
            let active = self.child_active.fetch_add(1, Ordering::SeqCst) + 1;
            self.child_max.fetch_max(active, Ordering::SeqCst);
            tokio::time::sleep(Duration::from_millis(25)).await;
            self.child_active.fetch_sub(1, Ordering::SeqCst);
            return Ok(immediate_stream(text_events("child ok")));
        }
        let call = self.parent_calls.fetch_add(1, Ordering::SeqCst);
        let events = if call == 0 {
            two_task_turns()
        } else {
            text_events("parent done")
        };
        Ok(immediate_stream(events))
    }
}

struct ParallelWorkerProvider {
    parent_calls: AtomicUsize,
    child_active: AtomicUsize,
    child_max: AtomicUsize,
    barrier: Arc<Barrier>,
}

#[async_trait]
impl Provider for ParallelWorkerProvider {
    fn name(&self) -> &str {
        "parallel-worker"
    }

    async fn stream(
        &self,
        request: CompletionRequest,
        _cancel: CancellationToken,
    ) -> Result<BoxStream<'static, Result<ProviderEvent, ProviderError>>, ProviderError> {
        if child_request(&request, "write-capable worker subagent") {
            let prompt = request
                .messages
                .iter()
                .find(|message| message.role == Role::User)
                .map(Message::text)
                .unwrap_or_default();
            let (file, content, done) = if prompt.contains("FIRST") {
                ("first.txt", "one\n", "first done")
            } else {
                ("second.txt", "two\n", "second done")
            };
            let tool_calls = request
                .messages
                .iter()
                .filter(|message| message.tool_calls().next().is_some())
                .count();
            if tool_calls == 0 {
                let active = self.child_active.fetch_add(1, Ordering::SeqCst) + 1;
                self.child_max.fetch_max(active, Ordering::SeqCst);
                self.barrier.wait().await;
                self.child_active.fetch_sub(1, Ordering::SeqCst);
                let args = json!({"path": file}).to_string();
                return Ok(immediate_stream(vec![
                    ProviderEvent::ToolCallDelta {
                        index: 0,
                        id: Some(Arc::from("r1")),
                        name: Some(Arc::from("read")),
                        arguments: Arc::from(args),
                    },
                    ProviderEvent::Done {
                        stop: StopReason::Stop,
                    },
                ]));
            }
            if tool_calls == 1 {
                let args = json!({"path": file, "content": content}).to_string();
                return Ok(immediate_stream(vec![
                    ProviderEvent::ToolCallDelta {
                        index: 0,
                        id: Some(Arc::from("w1")),
                        name: Some(Arc::from("write")),
                        arguments: Arc::from(args),
                    },
                    ProviderEvent::Done {
                        stop: StopReason::Stop,
                    },
                ]));
            }
            return Ok(immediate_stream(text_events(done)));
        }
        let call = self.parent_calls.fetch_add(1, Ordering::SeqCst);
        let events = if call == 0 {
            let first =
                json!({"prompt": "FIRST worker", "description": "first", "background": false})
                    .to_string();
            let second =
                json!({"prompt": "SECOND worker", "description": "second", "background": false})
                    .to_string();
            vec![
                ProviderEvent::ToolCallDelta {
                    index: 0,
                    id: Some(Arc::from("c1")),
                    name: Some(Arc::from("worker")),
                    arguments: Arc::from(first),
                },
                ProviderEvent::ToolCallDelta {
                    index: 1,
                    id: Some(Arc::from("c2")),
                    name: Some(Arc::from("worker")),
                    arguments: Arc::from(second),
                },
                ProviderEvent::Done {
                    stop: StopReason::Stop,
                },
            ]
        } else {
            text_events("parent done")
        };
        Ok(immediate_stream(events))
    }
}

#[tokio::test]
async fn parallel_workers_edit_shared_repo_and_parent_undo_restores_both() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("first.txt"), "old first\n").unwrap();
    std::fs::write(dir.path().join("second.txt"), "old second\n").unwrap();
    let ctx = ToolContext::new(dir.path(), &[]).unwrap();
    let provider = Arc::new(ParallelWorkerProvider {
        parent_calls: AtomicUsize::new(0),
        child_active: AtomicUsize::new(0),
        child_max: AtomicUsize::new(0),
        barrier: Arc::new(Barrier::new(2)),
    });
    let mut registry = ToolRegistry::new();
    let worker_provider: Arc<dyn Provider> = provider.clone();
    registry.register(TaskTool::worker(
        worker_provider,
        AgentConfig::default(),
        false,
    ));
    let (tx, _rx) = mpsc::unbounded_channel();
    let mut agent = Agent::new(
        provider.clone(),
        AgentConfig::default(),
        Arc::new(registry),
        Arc::new(ApprovalPolicy::AllowAll),
        ctx,
        tx,
    );
    let end = tokio::time::timeout(
        Duration::from_secs(5),
        agent.run("delegate edits".to_string(), CancellationToken::new()),
    )
    .await
    .expect("parallel workers were serialized")
    .unwrap();
    assert_eq!(end, RunEnd::Completed);
    assert_eq!(provider.child_max.load(Ordering::SeqCst), 2);
    assert_eq!(
        std::fs::read_to_string(dir.path().join("first.txt")).unwrap(),
        "one\n"
    );
    assert_eq!(
        std::fs::read_to_string(dir.path().join("second.txt")).unwrap(),
        "two\n"
    );
    let results: Vec<_> = agent
        .messages()
        .iter()
        .flat_map(Message::tool_results)
        .collect();
    assert_eq!(results.len(), 2);
    assert!(
        results[0].content.contains("first done"),
        "{}",
        results[0].content
    );
    assert!(
        results[0].content.contains("files changed: first.txt"),
        "{}",
        results[0].content
    );
    assert!(
        results[1].content.contains("files changed: second.txt"),
        "{}",
        results[1].content
    );
    assert!(agent.undo_last_turn());
    assert_eq!(agent.last_undo_restored(), 2);
    assert_eq!(
        std::fs::read_to_string(dir.path().join("first.txt")).unwrap(),
        "old first\n"
    );
    assert_eq!(
        std::fs::read_to_string(dir.path().join("second.txt")).unwrap(),
        "old second\n"
    );
}

#[tokio::test]
async fn undo_restores_bash_workspace_side_effects() {
    let dir = tempfile::tempdir().unwrap();
    let blobs = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("keep.txt"), "original\n").unwrap();
    std::fs::write(dir.path().join("remove.txt"), "keep\n").unwrap();
    let ctx = ToolContext::new_with_blob_dir(dir.path(), &[], blobs.path()).unwrap();
    let provider = Arc::new(ScriptedProvider::new(vec![
        tool_turn(
            "bash",
            r#"{"command":"echo changed > keep.txt && rm remove.txt && mkdir -p generated && echo new > generated/new.txt"}"#,
        ),
        text_turn("done"),
    ]));
    let (tx, _rx) = mpsc::unbounded_channel();
    let mut agent = Agent::new(
        provider,
        AgentConfig::default(),
        Arc::new(default_registry()),
        Arc::new(ApprovalPolicy::AllowAll),
        ctx,
        tx,
    );

    let end = agent
        .run(
            "change files with bash".to_string(),
            CancellationToken::new(),
        )
        .await
        .unwrap();
    assert_eq!(end, RunEnd::Completed);
    assert_eq!(
        std::fs::read_to_string(dir.path().join("keep.txt")).unwrap(),
        "changed\n"
    );
    assert!(!dir.path().join("remove.txt").exists());
    assert_eq!(
        std::fs::read_to_string(dir.path().join("generated/new.txt")).unwrap(),
        "new\n"
    );

    assert!(agent.undo_last_turn());
    assert_eq!(agent.last_undo_restored(), 3);
    assert_eq!(
        std::fs::read_to_string(dir.path().join("keep.txt")).unwrap(),
        "original\n"
    );
    assert_eq!(
        std::fs::read_to_string(dir.path().join("remove.txt")).unwrap(),
        "keep\n"
    );
    assert!(!dir.path().join("generated").exists());
}

#[tokio::test]
async fn subagent_semaphore_caps_parallel_runs() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = ToolContext::new(dir.path(), &[]).unwrap();
    let provider = Arc::new(SlowChildProvider {
        parent_calls: AtomicUsize::new(0),
        child_active: AtomicUsize::new(0),
        child_max: AtomicUsize::new(0),
    });
    let mut registry = ToolRegistry::new();
    let task_provider: Arc<dyn Provider> = provider.clone();
    registry.register(
        TaskTool::new(task_provider, AgentConfig::default(), false)
            .with_permits(Arc::new(Semaphore::new(1))),
    );
    let (tx, _rx) = mpsc::unbounded_channel();
    let mut agent = Agent::new(
        provider.clone(),
        AgentConfig::default(),
        Arc::new(registry),
        Arc::new(ApprovalPolicy::AllowAll),
        ctx,
        tx,
    );
    let end = tokio::time::timeout(
        Duration::from_secs(5),
        agent.run("delegate".to_string(), CancellationToken::new()),
    )
    .await
    .expect("capped tasks timed out")
    .unwrap();
    assert_eq!(end, RunEnd::Completed);
    assert_eq!(provider.child_max.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn workspace_notices_reach_the_parent_before_its_next_turn() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("a.txt"), "hello\n").unwrap();
    let ctx = ToolContext::new(dir.path(), &[]).unwrap();
    let path = ctx.resolve("a.txt", false).unwrap();
    ctx.record_workspace_read(&path, None);
    ctx.child_context("worker-1")
        .record_workspace_write(&path, FileOp::Write, None);

    let provider = Arc::new(ScriptedProvider::new(vec![text_turn("ok")]));
    let (tx, mut rx) = mpsc::unbounded_channel();
    let mut agent = Agent::new(
        provider.clone(),
        AgentConfig::default(),
        Arc::new(default_registry()),
        Arc::new(ApprovalPolicy::AllowAll),
        ctx,
        tx,
    );
    let end = agent
        .run("continue".to_string(), CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(end, RunEnd::Completed);
    let requests = provider.requests();
    let text = requests[0]
        .messages
        .iter()
        .map(Message::text)
        .collect::<Vec<_>>()
        .join("\n");
    assert!(text.contains("[workspace notice]"), "{text}");
    assert!(text.contains("agent worker-1 wrote a.txt"), "{text}");
    let mut saw_notice = false;
    while let Ok(event) = rx.try_recv() {
        if let AgentEvent::Notice { message } = event {
            if message.contains("workspace update") && message.contains("worker-1 wrote a.txt") {
                saw_notice = true;
            }
        }
    }
    assert!(saw_notice, "expected a workspace update event");
}

#[tokio::test]
async fn agent_model_changes_reach_registered_subagent_tools() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = ToolContext::new(dir.path(), &[]).unwrap();
    let scripted = Arc::new(ScriptedProvider::new(vec![
        tool_turn("task", r#"{"prompt":"check","background":false}"#),
        text_turn("child ok"),
        text_turn("parent done"),
    ]));
    let mut registry = ToolRegistry::new();
    let task_provider: Arc<dyn Provider> = scripted.clone();
    registry.register(TaskTool::new(
        task_provider,
        AgentConfig {
            model: "old-model".to_string(),
            reasoning_effort: Some("low".to_string()),
            ..Default::default()
        },
        false,
    ));
    let provider: Arc<dyn Provider> = scripted.clone();
    let (tx, _rx) = mpsc::unbounded_channel();
    let mut agent = Agent::new(
        provider,
        AgentConfig::default(),
        Arc::new(registry),
        Arc::new(ApprovalPolicy::AllowAll),
        ctx,
        tx,
    );
    agent.set_model("new-model");
    agent.set_reasoning_effort(Some("high".to_string()));
    let end = agent
        .run("delegate".to_string(), CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(end, RunEnd::Completed);
    let requests = scripted.requests();
    assert_eq!(requests.len(), 3);
    assert_eq!(requests[1].model, "new-model");
    assert_eq!(requests[1].reasoning_effort.as_deref(), Some("high"));
}

#[tokio::test]
async fn compacts_old_messages_and_emits_events() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = ToolContext::new(dir.path(), &[]).unwrap();
    let provider = Arc::new(ScriptedProvider::new(vec![
        text_turn("summary text"),
        text_turn("done"),
    ]));
    let (tx, mut rx) = mpsc::unbounded_channel();
    let config = AgentConfig {
        context_window_tokens: 10,
        compact_threshold: 0.5,
        keep_recent: 1,
        keep_recent_tokens: 0,
        ..Default::default()
    };
    let mut agent = Agent::new(
        provider,
        config,
        Arc::new(default_registry()),
        Arc::new(ApprovalPolicy::AllowAll),
        ctx,
        tx,
    )
    .with_messages(vec![
        Message::user("old request ".repeat(500)),
        Message::assistant("old answer", Default::default(), StopReason::Stop),
        Message::user("more"),
    ]);

    let end = agent
        .run("new".to_string(), CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(end, RunEnd::Completed);
    assert_eq!(agent.messages().len(), 3);
    assert!(agent.messages()[0].text().contains("summary text"));

    let mut started = false;
    let mut finished = false;
    while let Ok(event) = rx.try_recv() {
        match event {
            AgentEvent::CompactionStarted { .. } => started = true,
            AgentEvent::CompactionFinished { before, after } => {
                assert!(before > after, "{before} → {after}");
                finished = true;
            }
            _ => {}
        }
    }
    assert!(started);
    assert!(finished);
}

#[tokio::test]
async fn compaction_focus_reaches_the_summarizer() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = ToolContext::new(dir.path(), &[]).unwrap();
    let provider = Arc::new(ScriptedProvider::new(vec![text_turn("focused summary")]));
    let (tx, _rx) = mpsc::unbounded_channel();
    let config = AgentConfig {
        context_window_tokens: 10,
        compact_threshold: 0.5,
        keep_recent: 1,
        keep_recent_tokens: 0,
        ..Default::default()
    };
    let mut agent = Agent::new(
        provider.clone(),
        config,
        Arc::new(default_registry()),
        Arc::new(ApprovalPolicy::AllowAll),
        ctx,
        tx,
    )
    .with_messages(vec![
        Message::user("old request ".repeat(500)),
        Message::assistant("old answer", Default::default(), StopReason::Stop),
        Message::user("more"),
    ]);

    assert!(
        agent
            .compact_with_focus(Some("the migration plan"), &CancellationToken::new())
            .await
    );
    assert!(agent.messages()[0].text().contains("focused summary"));
    let prompt = provider.requests()[0].messages[0].text().to_string();
    assert!(prompt.contains("the migration plan"), "{prompt}");
}

#[tokio::test]
async fn compaction_with_session_writes_a_tree_checkpoint() {
    let dir = tempfile::tempdir().unwrap();
    let session_path = dir.path().join("session.jsonl");
    let (mut session, _) = Session::open(&session_path).unwrap();
    let initial = vec![
        Message::user("old request"),
        Message::assistant("old answer", Default::default(), StopReason::Stop),
        Message::user("more"),
    ];
    for message in &initial {
        session.append(message).unwrap();
    }
    let ctx = ToolContext::new(dir.path(), &[]).unwrap();
    let provider = Arc::new(ScriptedProvider::new(vec![
        text_turn("checkpoint summary"),
        text_turn("done"),
    ]));
    let (tx, _rx) = mpsc::unbounded_channel();
    let config = AgentConfig {
        context_window_tokens: 10,
        compact_threshold: 0.5,
        keep_recent: 1,
        keep_recent_tokens: 0,
        ..Default::default()
    };
    let mut agent = Agent::new(
        provider,
        config,
        Arc::new(default_registry()),
        Arc::new(ApprovalPolicy::AllowAll),
        ctx,
        tx,
    )
    .with_messages(initial)
    .with_session(session);
    agent
        .run("new".to_string(), CancellationToken::new())
        .await
        .unwrap();
    drop(agent);

    let (session, messages) = Session::open(&session_path).unwrap();
    assert!(messages[0].text().contains("checkpoint summary"));
    drop(session);
    let tree = Session::tree(&session_path).unwrap();
    assert!(tree.contains("active:"), "{tree}");
    let (branch, old_branch) = Session::open_at(&session_path, 2).unwrap();
    assert_eq!(old_branch[0].text(), "old request");
    assert_eq!(old_branch[1].text(), "old answer");
    drop(branch);
}

#[tokio::test]
async fn approval_denial_is_reported_to_the_model() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("a.txt"), "hello").unwrap();
    let ctx = ToolContext::new(dir.path(), &[]).unwrap();
    let provider = Arc::new(ScriptedProvider::new(vec![
        tool_turn("write", "{\"path\":\"b.txt\",\"content\":\"no\"}"),
        text_turn("stopped"),
    ]));
    let (tx, _rx) = mpsc::unbounded_channel();
    let _registry: ToolRegistry = default_registry();
    let mut agent = Agent::new(
        provider,
        AgentConfig::default(),
        Arc::new(_registry),
        Arc::new(ApprovalPolicy::ReadOnly),
        ctx,
        tx,
    );
    agent
        .run("write it".to_string(), CancellationToken::new())
        .await
        .unwrap();
    let result = agent.messages()[2].tool_results().next().unwrap();
    assert!(result.is_error);
    assert!(result.content.contains("denied"));
    assert!(!dir.path().join("b.txt").exists());
}

struct LazyEcho;

#[async_trait]
impl Tool for LazyEcho {
    fn name(&self) -> &str {
        "lazy_echo"
    }

    fn description(&self) -> &str {
        "lazy echo test tool"
    }

    fn schema(&self) -> Value {
        json!({"type": "object"})
    }

    fn tier(&self) -> ToolTier {
        ToolTier::Read
    }

    fn lazy(&self) -> bool {
        true
    }

    async fn execute(
        &self,
        _ctx: &ToolContext,
        _args: Value,
        _cancel: CancellationToken,
    ) -> Result<ToolOutput, ToolError> {
        Ok(ToolOutput::new("lazy ok", "lazy ok"))
    }
}

#[tokio::test]
async fn tool_search_activates_a_sibling_call_in_the_same_batch() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = ToolContext::new(dir.path(), &[]).unwrap();
    let mut registry = ToolRegistry::new();
    registry.register(LazyEcho);
    tcode_tools::tool_search::register_tool_search(&mut registry);
    let batch = vec![
        ProviderEvent::ToolCallDelta {
            index: 0,
            id: Some(Arc::from("call_search")),
            name: Some(Arc::from("tool_search")),
            arguments: Arc::from(json!({"query": "lazy echo"}).to_string()),
        },
        ProviderEvent::ToolCallDelta {
            index: 1,
            id: Some(Arc::from("call_lazy")),
            name: Some(Arc::from("lazy_echo")),
            arguments: Arc::from("{}"),
        },
        ProviderEvent::Done {
            stop: StopReason::Stop,
        },
    ];
    let provider = Arc::new(ScriptedProvider::new(vec![batch, text_turn("done")]));
    let (tx, _rx) = mpsc::unbounded_channel();
    let mut agent = Agent::new(
        provider,
        AgentConfig::default(),
        Arc::new(registry),
        Arc::new(ApprovalPolicy::AllowAll),
        ctx,
        tx,
    );
    agent
        .run("use lazy echo".to_string(), CancellationToken::new())
        .await
        .unwrap();
    let results: Vec<_> = agent
        .messages()
        .iter()
        .flat_map(|message| message.tool_results())
        .collect();
    assert_eq!(results.len(), 2, "{results:?}");
    assert_eq!(results[1].content, "lazy ok", "{results:?}");
}
