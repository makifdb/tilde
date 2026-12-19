use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use tcode_core::message::MessageKind;
use tcode_core::{
    AgentConfig, AgentEvent, ApprovalPolicy, ProviderEvent, RunEnd, Session, StopReason,
    ToolContext, ToolRegistry,
};
use tcode_host::LocalHost;
use tcode_providers::ScriptedProvider;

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

async fn wait_idle(events: &mut tokio::sync::mpsc::UnboundedReceiver<AgentEvent>) {
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            if let AgentEvent::Idle = events.recv().await.expect("event channel") {
                return;
            }
        }
    })
    .await
    .expect("timed out waiting for idle");
}

async fn wait_run_finished(events: &mut tokio::sync::mpsc::UnboundedReceiver<AgentEvent>) {
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            match events.recv().await.expect("event channel") {
                AgentEvent::RunFinished {
                    reason: RunEnd::Completed,
                } => return,
                AgentEvent::RunFinished { .. } => panic!("run did not complete"),
                _ => {}
            }
        }
    })
    .await
    .expect("timed out waiting for run finished");
}

#[tokio::test]
async fn injected_shell_result_does_not_start_a_turn_and_reaches_the_next_prompt() {
    let dir = temp_dir("inject-idle");
    let provider = Arc::new(ScriptedProvider::new(vec![text_script("ack")]));
    let (handle, mut events) = LocalHost::spawn_with(
        provider.clone(),
        AgentConfig::default(),
        Arc::new(ToolRegistry::new()),
        Arc::new(ApprovalPolicy::AllowAll),
        ToolContext::new(&dir, &[]).unwrap(),
        None,
        Vec::new(),
    );
    handle.inject_context(
        MessageKind::UserShellResult,
        "[user shell command]\ncommand: brew upgrade\nstatus: exit_code: 0",
    );
    handle.request_idle();
    wait_idle(&mut events).await;
    assert!(
        provider.requests().is_empty(),
        "context injection must not start a model turn"
    );

    handle.prompt("what happened?");
    wait_run_finished(&mut events).await;
    let requests = provider.requests();
    assert_eq!(requests.len(), 1);
    let injected = requests[0]
        .messages
        .iter()
        .find(|message| message.kind == Some(MessageKind::UserShellResult))
        .expect("injected shell result is missing from the next prompt");
    assert!(injected.text().contains("brew upgrade"));
    assert!(requests[0]
        .messages
        .iter()
        .any(|message| message.text() == "what happened?"));

    handle.shutdown_and_wait(Duration::from_secs(1)).await;
    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test]
async fn injected_shell_result_reaches_the_queued_prompt_after_an_active_turn() {
    let dir = temp_dir("inject-active");
    let provider = Arc::new(ScriptedProvider::new(vec![
        text_script("first"),
        text_script("second"),
    ]));
    let (handle, mut events) = LocalHost::spawn_with(
        provider.clone(),
        AgentConfig::default(),
        Arc::new(ToolRegistry::new()),
        Arc::new(ApprovalPolicy::AllowAll),
        ToolContext::new(&dir, &[]).unwrap(),
        None,
        Vec::new(),
    );
    handle.prompt("start");
    handle.inject_context(
        MessageKind::UserShellResult,
        "[user shell command]\ncommand: cargo test\nstatus: exit_code: 1",
    );
    handle.prompt("continue");
    wait_run_finished(&mut events).await;
    wait_run_finished(&mut events).await;

    let requests = provider.requests();
    assert_eq!(requests.len(), 2, "injection must not create a third turn");
    let second = &requests[1];
    let injected = second
        .messages
        .iter()
        .find(|message| message.kind == Some(MessageKind::UserShellResult))
        .expect("queued prompt did not see the injected shell result");
    assert!(injected.text().contains("cargo test"));

    handle.shutdown_and_wait(Duration::from_secs(1)).await;
    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test]
async fn injected_shell_result_is_persisted_in_the_session() {
    let dir = temp_dir("inject-session");
    let path = dir.join("session.jsonl");
    let (session, _) = Session::open(&path).unwrap();
    let provider = Arc::new(ScriptedProvider::new(vec![text_script("ack")]));
    let (handle, mut events) = LocalHost::spawn_with(
        provider,
        AgentConfig::default(),
        Arc::new(ToolRegistry::new()),
        Arc::new(ApprovalPolicy::AllowAll),
        ToolContext::new(&dir, &[]).unwrap(),
        Some(session),
        Vec::new(),
    );
    handle.inject_context(
        MessageKind::UserShellResult,
        "[user shell command]\ncommand: git status",
    );
    handle.request_idle();
    wait_idle(&mut events).await;
    handle.shutdown_and_wait(Duration::from_secs(1)).await;

    let (_, messages) = Session::peek(&path).unwrap();
    let injected = messages
        .iter()
        .find(|message| message.kind == Some(MessageKind::UserShellResult))
        .expect("injected shell result was not persisted");
    assert!(injected.text().contains("git status"));
    let _ = std::fs::remove_dir_all(dir);
}
