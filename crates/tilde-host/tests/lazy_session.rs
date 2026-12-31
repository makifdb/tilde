use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use tilde_core::session::{project_session_dir, Session, SESSION_DIR_ENV};
use tilde_core::{AgentConfig, AgentEvent, ApprovalPolicy, ToolContext, ToolRegistry};
use tilde_host::LocalHost;
use tilde_providers::MockProvider;

fn session_files(dir: &Path) -> Vec<std::path::PathBuf> {
    std::fs::read_dir(dir)
        .map(|entries| {
            entries
                .flatten()
                .map(|entry| entry.path())
                .filter(|path| path.extension().and_then(|ext| ext.to_str()) == Some("jsonl"))
                .collect()
        })
        .unwrap_or_default()
}

fn tmp_root(tag: &str) -> std::path::PathBuf {
    std::env::temp_dir().join(format!(
        "tilde-lazy-{tag}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ))
}

#[tokio::test]
async fn lazy_session_is_created_only_on_first_prompt() {
    let root = tmp_root("session");
    let cwd = root.join("workspace");
    std::fs::create_dir_all(&cwd).unwrap();
    let previous = std::env::var_os(SESSION_DIR_ENV);
    std::env::set_var(SESSION_DIR_ENV, root.join("sessions"));

    // An untouched lazy host leaves no session log behind.
    let context = ToolContext::new_with_blob_dir(&cwd, &[], root.join("blobs-empty")).unwrap();
    let (handle, mut events) = LocalHost::spawn_with_lazy_session(
        Arc::new(MockProvider::new("ok")),
        AgentConfig::default(),
        Arc::new(ToolRegistry::new()),
        Arc::new(ApprovalPolicy::DenyAll),
        context,
        None,
        Vec::new(),
    );
    handle.shutdown();
    while events.recv().await.is_some() {}
    let bucket = project_session_dir(&cwd);
    assert!(
        session_files(&bucket).is_empty(),
        "untouched TUI created a log"
    );

    // The first prompt attaches a fresh session file and persists the turn.
    let context = ToolContext::new_with_blob_dir(&cwd, &[], root.join("blobs-prompt")).unwrap();
    let (handle, mut events) = LocalHost::spawn_with_lazy_session(
        Arc::new(MockProvider::new("hello")),
        AgentConfig::default(),
        Arc::new(ToolRegistry::new()),
        Arc::new(ApprovalPolicy::DenyAll),
        context,
        None,
        Vec::new(),
    );
    handle.prompt("first message");
    let attached = tokio::time::timeout(Duration::from_secs(2), async {
        let mut path = None;
        loop {
            match events.recv().await.expect("event channel") {
                AgentEvent::SessionAttached { path: attached, .. } => path = Some(attached),
                AgentEvent::RunFinished { .. } => return path.expect("SessionAttached before run"),
                _ => {}
            }
        }
    })
    .await
    .expect("lazy session timed out");
    assert!(
        Path::new(&attached).starts_with(&bucket),
        "unexpected session path: {attached}"
    );
    handle.shutdown();
    while events.recv().await.is_some() {}
    let files = session_files(&bucket);
    assert_eq!(files.len(), 1, "{files:?}");
    assert!(!files[0].to_string_lossy().contains("-new-"));
    let (_, messages) = Session::peek(&files[0]).unwrap();
    assert_eq!(messages[0].text(), "first message");
    assert_eq!(messages.last().unwrap().text(), "hello");

    match previous {
        Some(value) => std::env::set_var(SESSION_DIR_ENV, value),
        None => std::env::remove_var(SESSION_DIR_ENV),
    }
    let _ = std::fs::remove_dir_all(&root);
}

async fn wait_for_session_window(
    events: &mut tokio::sync::mpsc::UnboundedReceiver<AgentEvent>,
    reason: &str,
) -> (Option<String>, Vec<String>) {
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            match events.recv().await.expect("event channel") {
                AgentEvent::SessionWindow {
                    reason: event_reason,
                    path,
                    messages,
                    ..
                } if event_reason == reason => {
                    return (
                        path,
                        messages.into_iter().map(|message| message.text()).collect(),
                    );
                }
                _ => {}
            }
        }
    })
    .await
    .expect("session window timed out")
}

#[tokio::test]
async fn lazy_new_session_clears_and_creates_sibling_on_next_prompt() {
    let root = tmp_root("new");
    let sessions = root.join("custom");
    std::fs::create_dir_all(&sessions).unwrap();
    let original_path = sessions.join("main.jsonl");
    let (session, messages) = {
        let (mut session, _) = Session::open(&original_path).unwrap();
        session.append(&tilde_core::Message::user("old")).unwrap();
        drop(session);
        Session::open(&original_path).unwrap()
    };
    assert_eq!(messages.len(), 1);

    let cwd = root.join("workspace");
    std::fs::create_dir_all(&cwd).unwrap();
    let context = ToolContext::new_with_blob_dir(&cwd, &[], root.join("blobs")).unwrap();
    let (handle, mut events) = LocalHost::spawn_with_lazy_session(
        Arc::new(MockProvider::new("fresh reply")),
        AgentConfig::default(),
        Arc::new(ToolRegistry::new()),
        Arc::new(ApprovalPolicy::DenyAll),
        context,
        Some(session),
        messages,
    );

    handle.new_session();
    let (path, texts) = wait_for_session_window(&mut events, "new").await;
    assert_eq!(path, None);
    assert!(texts.is_empty(), "{texts:?}");
    assert_eq!(session_files(&sessions), vec![original_path.clone()]);

    handle.prompt("fresh prompt");
    let attached = tokio::time::timeout(Duration::from_secs(2), async {
        let mut path = None;
        loop {
            match events.recv().await.expect("event channel") {
                AgentEvent::SessionAttached { path: attached, .. } => path = Some(attached),
                AgentEvent::RunFinished { .. } => return path.expect("SessionAttached before run"),
                _ => {}
            }
        }
    })
    .await
    .expect("lazy session after /new timed out");
    let attached_path = Path::new(&attached);
    assert_eq!(attached_path.parent(), Some(sessions.as_path()));
    let attached_name = attached_path
        .file_name()
        .and_then(|name| name.to_str())
        .expect("attached file name");
    assert!(
        attached_name.starts_with("session-") && !attached_name.contains("-new-"),
        "expected fresh session path, got {attached}"
    );
    assert_ne!(attached_path, original_path.as_path());
    handle.shutdown();
    while events.recv().await.is_some() {}

    let (_, old_messages) = Session::peek(&original_path).unwrap();
    assert_eq!(old_messages.len(), 1);
    assert_eq!(old_messages[0].text(), "old");
    let (_, new_messages) = Session::peek(attached_path).unwrap();
    assert_eq!(new_messages[0].text(), "fresh prompt");
    assert_eq!(new_messages.last().unwrap().text(), "fresh reply");

    let _ = std::fs::remove_dir_all(&root);
}
