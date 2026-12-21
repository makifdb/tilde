//! Side-question ("btw") session runtime and handlers.

use super::*;

pub(crate) enum BtwCtrl {
    Ask(UserPrompt),
    Cancel,
    Stop { keep: bool },
}

pub(crate) struct BtwRuntime {
    pub(crate) id: u64,
    pub(crate) tx: mpsc::UnboundedSender<BtwCtrl>,
    pub(crate) join: tokio::task::JoinHandle<Vec<Message>>,
    pub(crate) session_path: PathBuf,
    pub(crate) blob_dir: PathBuf,
    pub(crate) undo_root: PathBuf,
}

pub(crate) struct BtwHistorySnapshot {
    pub(crate) id: u64,
    pub(crate) messages: Arc<Vec<Message>>,
}

#[derive(Default)]
pub(crate) struct BtwHost {
    pub(crate) active: Option<BtwRuntime>,
    pub(crate) history: Option<BtwHistorySnapshot>,
}

impl BtwHost {
    pub(crate) async fn stop_all(&mut self) {
        if let Some(mut runtime) = self.active.take() {
            let _ = runtime.tx.send(BtwCtrl::Stop { keep: false });
            if tokio::time::timeout(Duration::from_millis(150), &mut runtime.join)
                .await
                .is_err()
            {
                runtime.join.abort();
            }
        }
        self.history = None;
    }

    pub(crate) fn set_history(&mut self, id: u64, messages: Arc<Vec<Message>>) {
        self.history = Some(BtwHistorySnapshot { id, messages });
    }

    pub(crate) fn history_for(&self, id: u64) -> Option<&[Message]> {
        self.history
            .as_ref()
            .filter(|snapshot| snapshot.id == id)
            .map(|snapshot| snapshot.messages.as_slice())
    }

    pub(crate) fn clear_history(&mut self, id: u64) {
        if self
            .history
            .as_ref()
            .is_some_and(|snapshot| snapshot.id == id)
        {
            self.history = None;
        }
    }
}

pub(crate) fn send_btw_event(
    events: &mpsc::UnboundedSender<AgentEvent>,
    id: u64,
    event: AgentEvent,
) {
    let _ = events.send(AgentEvent::Btw {
        id,
        event: Box::new(event),
    });
}

pub(crate) fn send_btw_error(
    events: &mpsc::UnboundedSender<AgentEvent>,
    id: u64,
    message: impl Into<String>,
) {
    send_btw_event(
        events,
        id,
        AgentEvent::Error {
            message: message.into(),
            retryable: false,
        },
    );
}

pub(crate) fn drain_queued_btw_close(
    commands: &mut mpsc::UnboundedReceiver<AgentCommand>,
    inbox: &mut VecDeque<AgentCommand>,
    id: u64,
) -> bool {
    let mut cancelled = false;
    let mut deferred = VecDeque::new();
    while let Ok(queued) = commands.try_recv() {
        match queued {
            AgentCommand::BtwClose { id: close_id } if close_id == id => cancelled = true,
            other => deferred.push_back(other),
        }
    }
    for queued in deferred.into_iter().rev() {
        inbox.push_front(queued);
    }
    cancelled
}

pub(crate) fn cleanup_btw_files(session_path: &Path, blob_dir: &Path, undo_root: &Path) {
    let _ = tcode_core::session::remove_session_files(session_path);
    let _ = std::fs::remove_dir_all(blob_dir);
    let _ = std::fs::remove_dir_all(undo_root);
}

pub(crate) fn btw_session_path(parent: Option<&Path>, cwd: &Path) -> PathBuf {
    let base = match parent {
        Some(path) => sibling_session_path(path, "btw"),
        None => {
            let stamp = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_millis();
            tcode_core::session::project_session_dir(cwd).join(format!("session-btw-{stamp}.jsonl"))
        }
    };
    if !base.exists() {
        return base;
    }
    let parent_dir = base.parent().unwrap_or_else(|| Path::new("."));
    let stem = base
        .file_stem()
        .and_then(|stem| stem.to_str())
        .unwrap_or("session-btw");
    let mut suffix = 1u64;
    loop {
        let candidate = parent_dir.join(format!("{stem}-{suffix}.jsonl"));
        if !candidate.exists() {
            return candidate;
        }
        suffix += 1;
    }
}

pub(crate) fn send_btw_history_page(
    events: &mpsc::UnboundedSender<AgentEvent>,
    id: u64,
    request_id: u64,
    page: HistoryPage,
) {
    send_btw_event(
        events,
        id,
        AgentEvent::HistoryPage {
            request_id,
            start_index: page.start_index,
            end_index: page.end_index,
            total: page.total,
            has_more: page.has_more,
            messages: page.messages,
        },
    );
}

pub(crate) fn empty_history_page(end_index: usize) -> HistoryPage {
    HistoryPage {
        messages: Vec::new(),
        start_index: end_index,
        end_index,
        total: 0,
        has_more: false,
    }
}

pub(crate) fn handle_btw_snapshot(
    source: &ForkSource,
    id: u64,
    events: &mpsc::UnboundedSender<AgentEvent>,
    btw: &mut BtwHost,
) {
    let snapshot = Arc::new(source.snapshot_messages());
    let page = history_page_from_messages(
        snapshot.as_slice(),
        snapshot.len(),
        INITIAL_HISTORY_MESSAGES,
    );
    btw.set_history(id, snapshot);
    send_btw_history_page(events, id, HISTORY_SNAPSHOT_REQUEST_ID, page);
}

pub(crate) fn handle_btw_history_page(
    btw: &BtwHost,
    id: u64,
    request_id: u64,
    end_index: usize,
    limit: usize,
    events: &mpsc::UnboundedSender<AgentEvent>,
) {
    let page = match btw.history_for(id) {
        Some(messages) => history_page_from_messages(messages, end_index, limit),
        None => empty_history_page(end_index),
    };
    send_btw_history_page(events, id, request_id, page);
}

pub(crate) fn handle_btw_start(
    source: &ForkSource,
    id: u64,
    prompt: UserPrompt,
    events: &mpsc::UnboundedSender<AgentEvent>,
    btw: &mut BtwHost,
) {
    if let Some(previous) = btw.active.take() {
        let _ = previous.tx.send(BtwCtrl::Stop { keep: false });
    }
    if prompt.text.trim().is_empty() {
        send_btw_error(events, id, "empty side question");
        return;
    }
    let session_path = btw_session_path(source.session_path.as_deref(), source.tool_context.cwd());
    let snapshot = source.snapshot_messages();
    let history_messages = Arc::new(snapshot.clone());
    let history_page = history_page_from_messages(
        history_messages.as_slice(),
        history_messages.len(),
        INITIAL_HISTORY_MESSAGES,
    );
    let mut session = match Session::open(&session_path) {
        Ok((session, _)) => session,
        Err(error) => {
            send_btw_error(
                events,
                id,
                format!("cannot open side fork session: {error}"),
            );
            return;
        }
    };
    if let Some(title) = &source.title {
        let _ = session.set_title(&format!("{title} (btw)"));
    }
    let _ = session.record_model(&source.config.model);
    let _ = session.record_variant(source.config.reasoning_effort.as_deref());
    let _ = session.record_prompt_baseline(source.prompt_baseline.clone());
    let _ = session.record_prompt_sent(source.prompt_sent.clone());
    let session_blob_dir = session.blob_dir();
    if let Err(error) = copy_referenced_blobs(
        history_messages.as_slice(),
        source.tool_context.blob_dir(),
        &session_blob_dir,
    ) {
        drop(session);
        let _ = tcode_core::session::remove_session_files(&session_path);
        let _ = std::fs::remove_dir_all(&session_blob_dir);
        send_btw_error(events, id, format!("cannot copy side fork blobs: {error}"));
        return;
    }
    let side_context = match source.tool_context.fork_context(&session_blob_dir, "btw") {
        Ok(context) => context,
        Err(error) => {
            drop(session);
            let _ = tcode_core::session::remove_session_files(&session_path);
            let _ = std::fs::remove_dir_all(&session_blob_dir);
            send_btw_error(
                events,
                id,
                format!("cannot create side fork storage: {error}"),
            );
            return;
        }
    };
    let blob_dir = side_context.blob_dir().to_path_buf();
    let undo_root = side_context.snapshots().root().to_path_buf();
    let config = source.config.clone();
    let provider = Arc::clone(&source.provider);
    let tools = Arc::new(source.tools.without(&["task", "worker", "task_result"]));
    let approver = source
        .approver
        .for_side_fork("btw")
        .unwrap_or_else(|| Arc::clone(&source.approver));
    let (side_tx, mut side_rx) = mpsc::unbounded_channel::<AgentEvent>();
    let collector_events = events.clone();
    let collector = tokio::spawn(async move {
        while let Some(event) = side_rx.recv().await {
            let _ = collector_events.send(AgentEvent::Btw {
                id,
                event: Box::new(event),
            });
        }
    });
    let mut side_agent = Agent::new(provider, config, tools, approver, side_context, side_tx)
        .with_messages(snapshot)
        .with_session(session);
    btw.set_history(id, Arc::clone(&history_messages));
    send_btw_history_page(events, id, HISTORY_SNAPSHOT_REQUEST_ID, history_page);
    let (tx, mut rx) = mpsc::unbounded_channel::<BtwCtrl>();
    let cleanup_session = session_path.clone();
    let cleanup_blob = blob_dir.clone();
    let cleanup_undo = undo_root.clone();
    let inherited_messages = Arc::clone(&history_messages);
    let join = tokio::spawn(async move {
        let mut pending: VecDeque<UserPrompt> = VecDeque::new();
        pending.push_back(prompt);
        let mut keep = false;
        'outer: loop {
            if let Some(next) = pending.pop_front() {
                let cancel = CancellationToken::new();
                let run = side_agent.run_user(next, cancel.clone());
                tokio::pin!(run);
                loop {
                    tokio::select! {
                        _ = &mut run => break,
                        command = rx.recv() => match command {
                            Some(BtwCtrl::Ask(prompt)) => pending.push_back(prompt),
                            Some(BtwCtrl::Cancel) => cancel.cancel(),
                            Some(BtwCtrl::Stop { keep: keep_session }) => {
                                keep = keep_session;
                                cancel.cancel();
                                let _ = tokio::time::timeout(
                                    Duration::from_millis(150),
                                    &mut run,
                                )
                                .await;
                                break 'outer;
                            }
                            None => {
                                cancel.cancel();
                                let _ = tokio::time::timeout(
                                    Duration::from_millis(150),
                                    &mut run,
                                )
                                .await;
                                break 'outer;
                            }
                        }
                    }
                }
                continue;
            }
            match rx.recv().await {
                Some(BtwCtrl::Ask(prompt)) => pending.push_back(prompt),
                Some(BtwCtrl::Cancel) => {}
                Some(BtwCtrl::Stop { keep: keep_session }) => {
                    keep = keep_session;
                    break;
                }
                None => break,
            }
        }
        // Without a compaction the side session log holds the raw appended
        // side turns. Combine it with the immutable inherited snapshot so
        // in-memory pruning never materializes into the promoted transcript.
        let final_messages = if keep {
            if side_agent.compaction_count() > 0 {
                side_agent.messages().to_vec()
            } else {
                let mut full = inherited_messages.as_ref().clone();
                match Session::peek(&cleanup_session) {
                    Ok((_, side_turns)) => full.extend(side_turns),
                    Err(_) => {
                        let messages = side_agent.messages();
                        let start = inherited_messages.len().min(messages.len());
                        full.extend_from_slice(&messages[start..]);
                    }
                }
                full
            }
        } else {
            Vec::new()
        };
        drop(side_agent);
        let _ = collector.await;
        if !keep {
            cleanup_btw_files(&cleanup_session, &cleanup_blob, &cleanup_undo);
        }
        final_messages
    });
    btw.active = Some(BtwRuntime {
        id,
        tx,
        join,
        session_path,
        blob_dir,
        undo_root,
    });
}

pub(crate) fn handle_btw_ask(
    id: u64,
    prompt: UserPrompt,
    events: &mpsc::UnboundedSender<AgentEvent>,
    btw: &mut BtwHost,
) {
    match btw.active.as_ref() {
        Some(runtime) if runtime.id == id => {
            if runtime.tx.send(BtwCtrl::Ask(prompt)).is_err() {
                send_btw_error(events, id, "side fork has ended");
            }
        }
        _ => send_btw_error(events, id, "no active side fork"),
    }
}

pub(crate) fn handle_btw_cancel(id: u64, btw: &mut BtwHost) {
    if let Some(runtime) = btw.active.as_ref() {
        if runtime.id == id {
            let _ = runtime.tx.send(BtwCtrl::Cancel);
        }
    }
}

pub(crate) fn handle_btw_close(id: u64, btw: &mut BtwHost) {
    if btw.active.as_ref().is_some_and(|runtime| runtime.id == id) {
        if let Some(runtime) = btw.active.take() {
            let _ = runtime.tx.send(BtwCtrl::Stop { keep: false });
        }
    }
    btw.clear_history(id);
}

pub(crate) struct MaterializedBtwFork {
    pub(crate) session: Session,
    pub(crate) full_messages: Vec<Message>,
    pub(crate) title: Option<String>,
    pub(crate) variant: Option<String>,
}

pub(crate) async fn materialize_btw_fork(
    agent: &Agent,
    id: u64,
    events: &mpsc::UnboundedSender<AgentEvent>,
    btw: &mut BtwHost,
    action: &str,
) -> Option<MaterializedBtwFork> {
    if btw.active.as_ref().is_none_or(|runtime| runtime.id != id) {
        send_btw_error(events, id, format!("no active side fork to {action}"));
        return None;
    }
    let runtime = btw.active.take().expect("checked above");
    btw.clear_history(id);
    let _ = runtime.tx.send(BtwCtrl::Stop { keep: true });
    let full_messages = match runtime.join.await {
        Ok(messages) => messages,
        Err(error) => {
            cleanup_btw_files(&runtime.session_path, &runtime.blob_dir, &runtime.undo_root);
            send_btw_error(events, id, format!("cannot finish side fork task: {error}"));
            return None;
        }
    };
    let metadata = match Session::open(&runtime.session_path) {
        Ok((session, _)) => session,
        Err(error) => {
            cleanup_btw_files(&runtime.session_path, &runtime.blob_dir, &runtime.undo_root);
            send_btw_error(events, id, format!("cannot {action} side fork: {error}"));
            return None;
        }
    };
    let title = metadata.title().map(str::to_string);
    let model = metadata.recorded_model().map(str::to_string);
    let variant = metadata.recorded_variant().map(str::to_string);
    let prompt_baseline = metadata.prompt_baseline().cloned();
    let prompt_sent = metadata.prompt_sent().cloned();
    drop(metadata);
    if let Err(error) = tcode_core::session::remove_session_files(&runtime.session_path) {
        cleanup_btw_files(&runtime.session_path, &runtime.blob_dir, &runtime.undo_root);
        send_btw_error(
            events,
            id,
            format!("cannot prepare {action} session: {error}"),
        );
        return None;
    }
    let mut session = match Session::open(&runtime.session_path) {
        Ok((session, _)) => session,
        Err(error) => {
            cleanup_btw_files(&runtime.session_path, &runtime.blob_dir, &runtime.undo_root);
            send_btw_error(events, id, format!("cannot {action} side fork: {error}"));
            return None;
        }
    };
    for message in &full_messages {
        if let Err(error) = session.append(message) {
            drop(session);
            cleanup_btw_files(&runtime.session_path, &runtime.blob_dir, &runtime.undo_root);
            send_btw_error(events, id, format!("cannot persist {action} fork: {error}"));
            return None;
        }
    }
    if let Some(title) = title.as_deref() {
        let _ = session.set_title(title);
    }
    if let Some(model) = model {
        let _ = session.record_model(&model);
    }
    let _ = session.record_variant(variant.as_deref());
    let _ = session.record_prompt_baseline(prompt_baseline);
    let _ = session.record_prompt_sent(prompt_sent);
    let carried_usage = agent.subagent_usage();
    if carried_usage != Usage::default() {
        if let Err(error) = session.record_subagent_usage(carried_usage) {
            drop(session);
            cleanup_btw_files(&runtime.session_path, &runtime.blob_dir, &runtime.undo_root);
            send_btw_error(
                events,
                id,
                format!("cannot persist {action} fork usage: {error}"),
            );
            return None;
        }
    }
    let main_undo_root = agent.tool_context().snapshots().root().to_path_buf();
    if let Err(error) = copy_undo_turns(
        &[main_undo_root.as_path(), runtime.undo_root.as_path()],
        &runtime.undo_root,
    ) {
        drop(session);
        cleanup_btw_files(&runtime.session_path, &runtime.blob_dir, &runtime.undo_root);
        send_btw_error(
            events,
            id,
            format!("cannot persist {action} undo history: {error}"),
        );
        return None;
    }
    Some(MaterializedBtwFork {
        session,
        full_messages,
        title,
        variant,
    })
}

pub(crate) async fn handle_btw_promote(
    agent: &mut Agent,
    id: u64,
    events: &mpsc::UnboundedSender<AgentEvent>,
    btw: &mut BtwHost,
    hook: Option<&SessionSwitchHook>,
) {
    let Some(materialized) = materialize_btw_fork(agent, id, events, btw, "promote").await else {
        return;
    };
    let MaterializedBtwFork {
        session,
        full_messages,
        variant,
        ..
    } = materialized;
    agent.replace_session(Some(session), full_messages);
    if let Some(variant) = variant {
        if agent.reasoning_effort() != Some(variant.as_str()) {
            agent.set_reasoning_effort(Some(variant));
        }
    }
    record_session_metadata(agent, events);
    notify_session_switch(agent, hook);
    emit_session_changed(agent, events, "btw-promote");
}

pub(crate) async fn handle_btw_save(
    agent: &Agent,
    id: u64,
    events: &mpsc::UnboundedSender<AgentEvent>,
    btw: &mut BtwHost,
) {
    let Some(materialized) = materialize_btw_fork(agent, id, events, btw, "save").await else {
        return;
    };
    let MaterializedBtwFork {
        mut session, title, ..
    } = materialized;
    let path = session.path().display().to_string();
    let _ = session.sync();
    drop(session);
    send_btw_event(events, id, AgentEvent::BtwSaved { path, title });
}
