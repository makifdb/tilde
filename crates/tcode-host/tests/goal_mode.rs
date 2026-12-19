use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use futures_util::stream::BoxStream;
use tcode_core::message::MessageKind;
use tcode_core::{
    AgentConfig, AgentEvent, ApprovalPolicy, Goal, GoalCommand, GoalStatus, Provider,
    ProviderError, ProviderEvent, RunEnd, Session, StopReason, ToolContext, ToolRegistry, Usage,
};
use tcode_host::LocalHost;
use tcode_providers::ScriptedProvider;
use tcode_tools::goal::GoalTool;

fn temp_dir(label: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "tcode-{label}-{}-{}",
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
        ProviderEvent::Text(text.into()),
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

fn goal_tools() -> Arc<ToolRegistry> {
    let mut tools = ToolRegistry::new();
    tools.register(GoalTool::default());
    Arc::new(tools)
}

struct PendingProvider;

#[async_trait]
impl Provider for PendingProvider {
    fn name(&self) -> &str {
        "pending"
    }

    async fn stream(
        &self,
        _request: tcode_core::CompletionRequest,
        _cancel: tokio_util::sync::CancellationToken,
    ) -> Result<BoxStream<'static, Result<ProviderEvent, ProviderError>>, ProviderError> {
        Ok(Box::pin(futures_util::stream::pending()))
    }
}

async fn wait_goal(
    events: &mut tokio::sync::mpsc::UnboundedReceiver<AgentEvent>,
    status: GoalStatus,
) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    loop {
        let event = tokio::time::timeout_at(deadline, events.recv())
            .await
            .expect("timed out waiting for goal event")
            .expect("event channel closed");
        if let AgentEvent::GoalUpdated { goal: Some(goal) } = event {
            if goal.status == status {
                return;
            }
        }
    }
}

async fn wait_run_finished(
    events: &mut tokio::sync::mpsc::UnboundedReceiver<AgentEvent>,
) -> RunEnd {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    loop {
        let event = tokio::time::timeout_at(deadline, events.recv())
            .await
            .expect("timed out waiting for run finished")
            .expect("event channel closed");
        if let AgentEvent::RunFinished { reason } = event {
            return reason;
        }
    }
}

#[tokio::test]
async fn goal_auto_continues_until_the_model_completes_it() {
    let dir = temp_dir("goal-complete");
    let provider = Arc::new(ScriptedProvider::new(vec![
        text_script("starting"),
        tool_script(
            "goal-1",
            "goal",
            r#"{"op":"complete","evidence":"tests passed"}"#,
        ),
        text_script("verified and complete"),
    ]));
    let (handle, mut events) = LocalHost::spawn_with(
        provider.clone(),
        AgentConfig::default(),
        goal_tools(),
        Arc::new(ApprovalPolicy::AllowAll),
        ToolContext::new(&dir, &[]).unwrap(),
        None,
        Vec::new(),
    );
    handle.goal(GoalCommand::Set {
        objective: "ship the feature".to_string(),
        token_budget: Some(1_000),
    });

    let mut runs = 0u32;
    let mut completed = false;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while (!completed || runs < 2) && tokio::time::Instant::now() < deadline {
        let event = tokio::time::timeout_at(deadline, events.recv())
            .await
            .expect("timed out waiting for goal completion")
            .expect("event channel closed");
        match event {
            AgentEvent::RunStarted => runs += 1,
            AgentEvent::RunFinished { reason } => {
                assert_eq!(reason, RunEnd::Completed);
            }
            AgentEvent::GoalUpdated { goal: Some(goal) } => {
                completed = goal.status == GoalStatus::Complete;
            }
            _ => {}
        }
    }
    assert!(completed, "goal never reached complete");
    assert_eq!(runs, 2, "goal context turn plus one automatic turn");

    let requests = provider.requests();
    assert_eq!(requests.len(), 3);
    assert!(requests[0]
        .messages
        .iter()
        .any(|message| message.kind == Some(MessageKind::GoalContext)));
    assert!(requests[1]
        .messages
        .iter()
        .any(|message| message.kind == Some(MessageKind::GoalContinuation)));
    assert!(requests[1]
        .messages
        .iter()
        .any(|message| message.text().contains("ship the feature")));
    let third_results: Vec<String> = requests[2]
        .messages
        .iter()
        .flat_map(|message| message.tool_results().map(|result| result.content.clone()))
        .collect();
    assert!(third_results
        .iter()
        .any(|result| result.contains("Goal complete")));

    handle.shutdown_and_wait(Duration::from_secs(1)).await;
    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test]
async fn repeated_empty_automatic_turns_block_the_goal() {
    let dir = temp_dir("goal-no-progress");
    let provider = Arc::new(ScriptedProvider::new(vec![
        text_script("starting"),
        text_script("still working one"),
        text_script("still working two"),
        text_script("still working three"),
    ]));
    let (handle, mut events) = LocalHost::spawn_with(
        provider.clone(),
        AgentConfig::default(),
        goal_tools(),
        Arc::new(ApprovalPolicy::AllowAll),
        ToolContext::new(&dir, &[]).unwrap(),
        None,
        Vec::new(),
    );
    handle.goal(GoalCommand::Set {
        objective: "finish the audit".to_string(),
        token_budget: None,
    });
    wait_goal(&mut events, GoalStatus::Blocked).await;

    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(provider.requests().len(), 4);
    handle.shutdown_and_wait(Duration::from_secs(1)).await;
    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test]
async fn exhausted_budget_marks_budget_limited_and_wraps_up_once() {
    let dir = temp_dir("goal-budget");
    let provider = Arc::new(ScriptedProvider::new(vec![
        vec![
            ProviderEvent::Usage(Usage {
                input: 50,
                output: 1,
                ..Usage::default()
            }),
            ProviderEvent::Text("working".into()),
            ProviderEvent::Done {
                stop: StopReason::Stop,
            },
        ],
        text_script("wrapped up"),
    ]));
    let (handle, mut events) = LocalHost::spawn_with(
        provider.clone(),
        AgentConfig::default(),
        goal_tools(),
        Arc::new(ApprovalPolicy::AllowAll),
        ToolContext::new(&dir, &[]).unwrap(),
        None,
        Vec::new(),
    );
    handle.goal(GoalCommand::Set {
        objective: "stay within budget".to_string(),
        token_budget: Some(20),
    });
    wait_goal(&mut events, GoalStatus::BudgetLimited).await;
    assert_eq!(wait_run_finished(&mut events).await, RunEnd::Completed);

    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(provider.requests().len(), 2);
    let requests = provider.requests();
    assert!(requests[1]
        .messages
        .iter()
        .any(|message| { message.kind == Some(MessageKind::GoalBudgetLimit) }));
    handle.shutdown_and_wait(Duration::from_secs(1)).await;
    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test]
async fn aborting_an_active_goal_pauses_it() {
    let dir = temp_dir("goal-abort");
    let (handle, mut events) = LocalHost::spawn_with(
        Arc::new(PendingProvider),
        AgentConfig::default(),
        goal_tools(),
        Arc::new(ApprovalPolicy::AllowAll),
        ToolContext::new(&dir, &[]).unwrap(),
        None,
        Vec::new(),
    );
    handle.goal(GoalCommand::Set {
        objective: "cancel me".to_string(),
        token_budget: None,
    });
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    loop {
        let event = tokio::time::timeout_at(deadline, events.recv())
            .await
            .expect("timed out waiting for run started")
            .expect("event channel closed");
        if matches!(event, AgentEvent::RunStarted) {
            break;
        }
    }
    handle.abort();
    wait_goal(&mut events, GoalStatus::Paused).await;
    assert_eq!(wait_run_finished(&mut events).await, RunEnd::Aborted);
    handle.shutdown_and_wait(Duration::from_secs(1)).await;
    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test]
async fn session_goal_is_restored_as_paused_on_startup() {
    let dir = temp_dir("goal-restore");
    let session_path = dir.join("session.jsonl");
    {
        let (mut session, _) = Session::open(&session_path).unwrap();
        let goal = Goal::new("persist across restart", Some(500)).unwrap();
        session.record_goal(Some(&goal)).unwrap();
        session
            .append(&tcode_core::Message::user("old prompt"))
            .unwrap();
    }
    let session = {
        let (session, _) = Session::open(&session_path).unwrap();
        session
    };
    let (handle, mut events) = LocalHost::spawn_with(
        Arc::new(tcode_providers::MockProvider::new("ok")),
        AgentConfig::default(),
        goal_tools(),
        Arc::new(ApprovalPolicy::AllowAll),
        ToolContext::new_with_blob_dir(&dir, &[], session_path.with_extension("blobs")).unwrap(),
        Some(session),
        Vec::new(),
    );
    wait_goal(&mut events, GoalStatus::Paused).await;
    handle.shutdown_and_wait(Duration::from_secs(1)).await;
    let (reopened, _) = Session::open(&session_path).unwrap();
    assert_eq!(
        reopened.goal().map(|goal| goal.status),
        Some(GoalStatus::Paused)
    );
    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test]
async fn raising_budget_reactivates_a_budget_limited_goal() {
    let dir = temp_dir("goal-budget-raise");
    let provider = Arc::new(ScriptedProvider::new(vec![
        vec![
            ProviderEvent::Usage(Usage {
                input: 50,
                output: 1,
                ..Usage::default()
            }),
            ProviderEvent::Text("over budget".into()),
            ProviderEvent::Done {
                stop: StopReason::Stop,
            },
        ],
        text_script("wrapped up"),
        text_script("continued after raise"),
        tool_script(
            "goal-complete",
            "goal",
            r#"{"op":"complete","evidence":"tests passed"}"#,
        ),
        text_script("done"),
    ]));
    let (handle, mut events) = LocalHost::spawn_with(
        provider.clone(),
        AgentConfig::default(),
        goal_tools(),
        Arc::new(ApprovalPolicy::AllowAll),
        ToolContext::new(&dir, &[]).unwrap(),
        None,
        Vec::new(),
    );
    handle.goal(GoalCommand::Set {
        objective: "budgeted".to_string(),
        token_budget: Some(20),
    });
    wait_goal(&mut events, GoalStatus::BudgetLimited).await;
    handle.goal(GoalCommand::SetBudget(Some(100)));
    wait_goal(&mut events, GoalStatus::Active).await;
    wait_goal(&mut events, GoalStatus::Complete).await;
    handle.shutdown_and_wait(Duration::from_secs(1)).await;
    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test]
async fn resuming_a_paused_goal_starts_a_goal_context_turn() {
    let dir = temp_dir("goal-resume-turn");
    let session_path = dir.join("session.jsonl");
    {
        let (mut session, _) = Session::open(&session_path).unwrap();
        let mut goal = Goal::new("resume work", None).unwrap();
        goal.set_status(GoalStatus::Paused, Some("paused by user".to_string()));
        session.record_goal(Some(&goal)).unwrap();
        session
            .append(&tcode_core::Message::user("old prompt"))
            .unwrap();
    }
    let provider = Arc::new(ScriptedProvider::new(vec![
        tool_script(
            "goal-done",
            "goal",
            r#"{"op":"complete","evidence":"tests passed"}"#,
        ),
        text_script("resumed and completed"),
    ]));
    let session = Session::open(&session_path).unwrap().0;
    let (handle, mut events) = LocalHost::spawn_with(
        provider.clone(),
        AgentConfig::default(),
        goal_tools(),
        Arc::new(ApprovalPolicy::AllowAll),
        ToolContext::new_with_blob_dir(&dir, &[], session_path.with_extension("blobs")).unwrap(),
        Some(session),
        Vec::new(),
    );
    wait_goal(&mut events, GoalStatus::Paused).await;
    handle.goal(GoalCommand::Resume);
    wait_goal(&mut events, GoalStatus::Complete).await;
    let requests = provider.requests();
    assert_eq!(requests.len(), 2);
    assert!(requests[0]
        .messages
        .iter()
        .any(|message| message.kind == Some(MessageKind::GoalContext)));
    assert!(requests[0]
        .messages
        .iter()
        .any(|message| message.text().contains("resume work")));
    handle.shutdown_and_wait(Duration::from_secs(1)).await;
    let _ = std::fs::remove_dir_all(dir);
}
