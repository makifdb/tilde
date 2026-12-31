//! User-started subagents (`/review`) through the host.

use std::sync::Arc;
use std::time::Duration;

use tilde_core::session::SESSION_DIR_ENV;
use tilde_core::{
    reviewer_agent, AgentConfig, AgentEvent, ApprovalPolicy, MessageKind, Session, ToolContext,
    ToolRegistry,
};
use tilde_host::{LocalHost, SubagentLaunch};
use tilde_providers::MockProvider;
use tilde_tools::subagent::TaskTool;
use tilde_tools::subagents::{SubagentManager, SubagentStatus};

fn launch(tool: &str) -> SubagentLaunch {
    SubagentLaunch {
        tool: tool.to_string(),
        prompt: "review it".to_string(),
        description: "uncommitted changes".to_string(),
        context: "present the findings".to_string(),
    }
}

/// A review started in an empty session must survive the first prompt, which
/// would otherwise attach a session and cancel every running child.
#[tokio::test]
async fn subagent_started_in_an_empty_session_survives_the_first_prompt() {
    let root = std::env::temp_dir().join(format!("tilde-start-subagent-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let cwd = root.join("workspace");
    std::fs::create_dir_all(&cwd).unwrap();
    // Save and restore the process-wide override so a sibling test in this
    // binary cannot inherit a stale session root.
    let previous = std::env::var_os(SESSION_DIR_ENV);
    std::env::set_var(SESSION_DIR_ENV, root.join("sessions"));

    let manager = Arc::new(SubagentManager::new());
    // No free slot: the child stays queued until the test releases it.
    let permits = Arc::new(tokio::sync::Semaphore::new(0));
    let mut tools = ToolRegistry::new();
    tools.register(
        TaskTool::custom(
            reviewer_agent(),
            Arc::new(MockProvider::new("no issues found")),
            AgentConfig::default(),
            false,
        )
        .with_permits(permits.clone())
        .with_manager(manager.clone()),
    );
    let context = ToolContext::new_with_blob_dir(&cwd, &[], root.join("blobs")).unwrap();
    let (handle, mut events) = LocalHost::spawn_with_lazy_session(
        Arc::new(MockProvider::new("ok")),
        AgentConfig::default(),
        Arc::new(tools),
        Arc::new(ApprovalPolicy::DenyAll),
        context,
        None,
        Vec::new(),
    );
    let hook_manager = manager.clone();
    handle.set_session_switch_hook(Arc::new(move |_, context| {
        hook_manager.switch_session(context);
    }));

    handle.start_subagent(launch("agent_missing"));
    handle.start_subagent(launch("agent_reviewer"));
    handle.prompt("hello");
    let (path, notices) = tokio::time::timeout(Duration::from_secs(10), async {
        let mut path = None;
        let mut notices = Vec::new();
        loop {
            match events.recv().await.expect("event channel") {
                AgentEvent::SessionAttached { path: next, .. } => {
                    assert!(path.replace(next).is_none(), "session attached twice");
                }
                AgentEvent::Notice { message } => notices.push(message),
                AgentEvent::RunFinished { .. } => return (path.unwrap(), notices),
                _ => {}
            }
        }
    })
    .await
    .expect("run timed out");
    assert!(
        notices
            .iter()
            .any(|n| n.contains("agent_missing is not available")),
        "{notices:?}"
    );
    let entries = manager.list();
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].status, SubagentStatus::Queued);

    permits.add_permits(1);
    tokio::time::timeout(Duration::from_secs(10), async {
        while manager.running_count() > 0 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("review timed out");
    let entry = manager.get(entries[0].id).unwrap();
    assert_eq!(entry.status, SubagentStatus::Completed);
    assert!(entry.result.unwrap().content.contains("no issues found"));

    handle.shutdown();
    while events.recv().await.is_some() {}
    let (_, messages) = Session::peek(std::path::Path::new(&path)).unwrap();
    let launches = messages
        .iter()
        .filter(|message| message.kind == Some(MessageKind::SubagentLaunch))
        .count();
    assert_eq!(launches, 1, "only the started subagent is announced");
    match previous {
        Some(value) => std::env::set_var(SESSION_DIR_ENV, value),
        None => std::env::remove_var(SESSION_DIR_ENV),
    }
    let _ = std::fs::remove_dir_all(&root);
}
