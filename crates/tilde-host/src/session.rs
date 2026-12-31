//! Session lifecycle handlers: lazy/new/undo/leaf/fork/retry/resume/export.

use super::*;

/// A snapshot of the main agent's construction inputs for `/btw` forks.
///
/// `messages` is a live shared view, so a fork started while the main turn is
/// running sees everything committed up to that instant. The remaining fields
/// only change at turn boundaries; the host refreshes this snapshot then.
#[derive(Clone)]
pub(crate) struct ForkSource {
    pub(crate) provider: Arc<dyn Provider>,
    pub(crate) config: AgentConfig,
    pub(crate) tools: Arc<ToolRegistry>,
    pub(crate) approver: Arc<dyn Approver>,
    pub(crate) tool_context: Arc<ToolContext>,
    pub(crate) messages: Arc<Mutex<Vec<Message>>>,
    pub(crate) session_path: Option<PathBuf>,
    pub(crate) title: Option<String>,
    pub(crate) prompt_baseline: Option<tilde_core::PromptSections>,
    pub(crate) prompt_sent: Option<tilde_core::PromptSections>,
}

impl ForkSource {
    pub(crate) fn capture(agent: &Agent) -> Self {
        Self {
            provider: agent.provider(),
            config: agent.config().clone(),
            tools: agent.tools(),
            approver: agent.approver(),
            tool_context: agent.tool_context_arc(),
            messages: agent.fork_messages_view(),
            session_path: agent.session_path().map(Path::to_path_buf),
            title: agent.session_title().map(ToString::to_string),
            prompt_baseline: agent.prompt_baseline().cloned(),
            prompt_sent: agent.prompt_sent().cloned(),
        }
    }

    pub(crate) fn snapshot_messages(&self) -> Vec<Message> {
        let guard = self
            .messages
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        normalized_messages(&guard)
    }
}

pub(crate) fn send_history_page(
    events: &mpsc::UnboundedSender<AgentEvent>,
    request_id: u64,
    page: tilde_core::HistoryPage,
) {
    let _ = events.send(AgentEvent::HistoryPage {
        request_id,
        start_index: page.start_index,
        end_index: page.end_index,
        total: page.total,
        has_more: page.has_more,
        messages: page.messages,
    });
}

pub(crate) fn handle_history_page(
    agent: &Agent,
    request_id: u64,
    end_index: usize,
    limit: usize,
    events: &mpsc::UnboundedSender<AgentEvent>,
) {
    let page = match agent.history_page(end_index, limit) {
        Some(Ok(page)) => page,
        Some(Err(error)) => {
            emit_notice(events, format!("cannot read older history: {error}"));
            history_page_from_messages(agent.messages(), end_index, limit)
        }
        None => history_page_from_messages(agent.messages(), end_index, limit),
    };
    send_history_page(events, request_id, page);
}

pub(crate) fn emit_session_changed(
    agent: &Agent,
    events: &mpsc::UnboundedSender<AgentEvent>,
    reason: &str,
) {
    let messages = agent.messages();
    let start = history_page_start(messages, messages.len(), INITIAL_HISTORY_MESSAGES);
    let window = messages[start..].to_vec();
    let (_, last_usage) = conversation_usage(messages);
    let session_usage = agent.total_usage();
    let tool_usage = tool_output_usage(messages);
    let last_assistant_text = messages
        .iter()
        .rev()
        .find(|message| message.role == Role::Assistant)
        .map(Message::text)
        .filter(|text| !text.trim().is_empty())
        .unwrap_or_default();
    let _ = events.send(AgentEvent::SessionWindow {
        reason: reason.to_string(),
        path: agent.session_path().map(|path| path.display().to_string()),
        title: agent.session_title().map(ToString::to_string),
        variant: agent.reasoning_effort().map(str::to_string),
        messages: window,
        history_start_index: start,
        total_messages: messages.len(),
        session_usage,
        last_usage,
        tool_usage,
        last_assistant_text,
        subagent_usage: agent.subagent_usage(),
    });
    emit_goal_snapshot(agent, events);
}

pub(crate) fn record_session_metadata(
    agent: &mut Agent,
    events: &mpsc::UnboundedSender<AgentEvent>,
) {
    if let Err(error) = agent.record_session_metadata() {
        emit_notice(events, format!("session metadata append failed: {error}"));
    }
}

pub(crate) fn emit_notice(events: &mpsc::UnboundedSender<AgentEvent>, message: impl Into<String>) {
    let _ = events.send(AgentEvent::Notice {
        message: message.into(),
    });
}

/// Suffixes used by derived session files. Derived paths are built from the
/// base stem only, so repeated switches never chain names past NAME_MAX.
const DERIVED_SESSION_MARKERS: [&str; 5] = ["-new-", "-fork-", "-btw-", "-undo-", "-retry-"];

fn base_session_stem(stem: &str) -> &str {
    let cut = DERIVED_SESSION_MARKERS
        .iter()
        .filter_map(|marker| stem.find(marker))
        .filter(|position| *position > 0)
        .min();
    match cut {
        Some(position) => &stem[..position],
        None => stem,
    }
}

/// A fresh timestamped session path beside `path`, used by `/new`.
pub(crate) fn fresh_session_path_near(path: &Path) -> PathBuf {
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    tilde_core::session::new_session_path_in(parent)
}

pub(crate) fn sibling_session_path(path: &Path, suffix: &str) -> PathBuf {
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    let stem = path
        .file_stem()
        .and_then(|stem| stem.to_str())
        .unwrap_or("session");
    let stem = base_session_stem(stem);
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis();
    parent.join(format!("{stem}-{suffix}-{stamp}.jsonl"))
}

pub(crate) fn notify_session_switch(agent: &Agent, hook: Option<&SessionSwitchHook>) {
    if let Some(hook) = hook {
        hook(agent.session_path(), agent.tool_context());
    }
}

pub(crate) fn ensure_lazy_session(
    agent: &mut Agent,
    events: &mpsc::UnboundedSender<AgentEvent>,
    hook: Option<&SessionSwitchHook>,
    pending: &mut Option<std::path::PathBuf>,
) {
    let path = pending
        .take()
        .unwrap_or_else(|| tilde_core::session::new_session_path(agent.tool_context().cwd()));
    let (mut session, _) = match Session::open(&path) {
        Ok(opened) => opened,
        Err(error) => {
            emit_notice(events, format!("cannot create session: {error}"));
            return;
        }
    };
    if let Some(notice) = session.take_recovery_notice() {
        emit_notice(events, notice);
    }
    match agent.attach_session(session) {
        Ok(()) => {
            record_session_metadata(agent, events);
            notify_session_switch(agent, hook);
            let _ = events.send(AgentEvent::SessionAttached {
                path: path.display().to_string(),
                title: agent.session_title().map(str::to_string),
            });
        }
        Err(error) => {
            let _ = tilde_core::session::remove_session_files(&path);
            emit_notice(events, format!("cannot persist session: {error}"));
        }
    }
}

pub(crate) fn handle_lazy_new_session(
    agent: &mut Agent,
    events: &mpsc::UnboundedSender<AgentEvent>,
    hook: Option<&SessionSwitchHook>,
) -> Option<std::path::PathBuf> {
    let target = agent.session_path().map(fresh_session_path_near);
    agent.reset_session(None);
    notify_session_switch(agent, hook);
    emit_session_changed(agent, events, "new");
    target
}

pub(crate) fn handle_new_session(
    agent: &mut Agent,
    events: &mpsc::UnboundedSender<AgentEvent>,
    hook: Option<&SessionSwitchHook>,
) {
    let target = agent.session_path().map(fresh_session_path_near);
    let session = match target {
        Some(path) => match Session::open(&path) {
            Ok((session, _)) => Some(session),
            Err(error) => {
                emit_notice(events, format!("cannot create session: {error}"));
                return;
            }
        },
        None => None,
    };
    agent.reset_session(session);
    record_session_metadata(agent, events);
    notify_session_switch(agent, hook);
    emit_session_changed(agent, events, "new");
}

pub(crate) fn rotate_session(
    agent: &mut Agent,
    events: &mpsc::UnboundedSender<AgentEvent>,
    suffix: &str,
) -> bool {
    let Some(current) = agent.session_path() else {
        return true;
    };
    let title = agent.session_title().map(ToString::to_string);
    let path = sibling_session_path(current, suffix);
    let (mut session, _) = match Session::open(&path) {
        Ok(opened) => opened,
        Err(error) => {
            emit_notice(events, format!("cannot create session: {error}"));
            return false;
        }
    };
    let messages = agent.messages().to_vec();
    for message in &messages {
        if let Err(error) = session.append(message) {
            emit_notice(events, format!("cannot persist session: {error}"));
            return false;
        }
    }
    if let Some(title) = title {
        if let Err(error) = session.set_title(&title) {
            emit_notice(events, format!("cannot persist title: {error}"));
        }
    }
    if let Err(error) = agent.copy_prompt_state_to(&mut session) {
        emit_notice(events, format!("cannot persist prompt state: {error}"));
        return false;
    }
    if let Some(goal) = agent.goal_snapshot() {
        if let Err(error) = session.record_goal(Some(&goal)) {
            emit_notice(events, format!("cannot persist goal: {error}"));
            return false;
        }
    }
    let source_undo = agent.tool_context().snapshots().root().to_path_buf();
    let target_undo = agent.tool_context().snapshot_root_for(&session.blob_dir());
    if let Err(error) = copy_undo_turns(&[source_undo.as_path()], &target_undo) {
        drop(session);
        let _ = tilde_core::session::remove_session_files(&path);
        let _ = std::fs::remove_dir_all(path.with_extension("blobs"));
        let _ = std::fs::remove_dir_all(&target_undo);
        emit_notice(events, format!("cannot copy undo history: {error}"));
        return false;
    }
    agent.replace_session(Some(session), messages);
    record_session_metadata(agent, events);
    true
}

pub(crate) fn rewind_or_rotate(
    agent: &mut Agent,
    events: &mpsc::UnboundedSender<AgentEvent>,
    suffix: &str,
) -> bool {
    match agent.rewind_session() {
        Ok(()) => true,
        Err(error) => {
            emit_notice(
                events,
                format!("cannot rewind session in place ({error}); rotating session"),
            );
            rotate_session(agent, events, suffix)
        }
    }
}

pub(crate) fn handle_undo(
    agent: &mut Agent,
    events: &mpsc::UnboundedSender<AgentEvent>,
    hook: Option<&SessionSwitchHook>,
) {
    let prompt = agent.last_user_prompt();
    if !agent.undo_last_turn() {
        emit_notice(events, "nothing to undo");
        return;
    }
    if !rewind_or_rotate(agent, events, "undo") {
        return;
    }
    notify_session_switch(agent, hook);
    let restored = agent.last_undo_restored();
    if restored > 0 {
        emit_notice(events, format!("restored {restored} file(s)"));
    }
    let errors = agent.last_undo_errors();
    if !errors.is_empty() {
        emit_notice(
            events,
            format!(
                "undo failed for {} file(s): {}",
                errors.len(),
                errors.join("; ")
            ),
        );
    }
    emit_session_changed(agent, events, "undo");
    if let Some(prompt) = prompt {
        let _ = events.send(AgentEvent::PromptRestored {
            text: prompt.text,
            attachments: prompt.attachments,
        });
    }
}

pub(crate) fn handle_leaf(
    agent: &mut Agent,
    events: &mpsc::UnboundedSender<AgentEvent>,
    id: u64,
    hook: Option<&SessionSwitchHook>,
) {
    match agent.switch_leaf(id) {
        Ok(_) => {
            agent.clear_file_snapshots();
            notify_session_switch(agent, hook);
            emit_session_changed(agent, events, "leaf");
        }
        Err(error) => emit_notice(events, format!("cannot switch leaf: {error}")),
    }
}

pub(crate) fn handle_fork(
    agent: &mut Agent,
    events: &mpsc::UnboundedSender<AgentEvent>,
    hook: Option<&SessionSwitchHook>,
) {
    let Some(current) = agent.session_path() else {
        emit_notice(events, "fork needs an active session");
        return;
    };
    let path = sibling_session_path(current, "fork");
    let title = agent.session_title().map(ToString::to_string);
    let source_undo = agent.tool_context().snapshots().root().to_path_buf();
    match Session::fork(current, &path, None) {
        Ok((session, messages)) => {
            let target_undo = agent.tool_context().snapshot_root_for(&session.blob_dir());
            if let Err(error) = copy_undo_turns(&[source_undo.as_path()], &target_undo) {
                drop(session);
                let _ = tilde_core::session::remove_session_files(&path);
                let _ = std::fs::remove_dir_all(path.with_extension("blobs"));
                let _ = std::fs::remove_dir_all(&target_undo);
                emit_notice(events, format!("cannot copy undo history: {error}"));
                return;
            }
            agent.replace_session(Some(session), messages);
            record_session_metadata(agent, events);
            if let Some(title) = title {
                let fork_title = format!("{title} (fork)");
                if let Err(error) = agent.rename_session(&fork_title) {
                    emit_notice(events, format!("cannot rename fork: {error}"));
                }
            }
            notify_session_switch(agent, hook);
            emit_session_changed(agent, events, "fork");
        }
        Err(error) => emit_notice(events, format!("cannot fork session: {error}")),
    }
}

pub(crate) fn handle_retry(
    agent: &mut Agent,
    events: &mpsc::UnboundedSender<AgentEvent>,
    hook: Option<&SessionSwitchHook>,
) -> Option<UserPrompt> {
    let Some(prompt) = agent.last_user_prompt() else {
        emit_notice(events, "nothing to retry");
        return None;
    };
    if !agent.undo_last_turn() {
        emit_notice(events, "nothing to retry");
        return None;
    }
    if !rewind_or_rotate(agent, events, "retry") {
        return None;
    }
    notify_session_switch(agent, hook);
    emit_session_changed(agent, events, "retry");
    Some(prompt)
}

pub(crate) fn handle_resume(
    agent: &mut Agent,
    events: &mpsc::UnboundedSender<AgentEvent>,
    path: PathBuf,
    hook: Option<&SessionSwitchHook>,
) {
    if !path.exists() {
        emit_notice(events, format!("session not found: {}", path.display()));
        return;
    }
    match Session::open(&path) {
        Ok((mut session, messages)) => {
            if let Some(notice) = session.take_recovery_notice() {
                emit_notice(events, notice);
            }
            let variant = session.recorded_variant().map(str::to_string);
            agent.replace_session(Some(session), messages.clone());
            // Sessions without a recorded variant keep the current selection
            // instead of silently falling back to the model default.
            if let Some(variant) = variant {
                if agent.reasoning_effort() != Some(variant.as_str()) {
                    agent.set_reasoning_effort(Some(variant));
                }
            }
            record_session_metadata(agent, events);
            notify_session_switch(agent, hook);
            emit_session_changed(agent, events, "resume");
        }
        Err(error) => emit_notice(events, format!("cannot resume session: {error}")),
    }
}

pub(crate) fn handle_rename(
    agent: &mut Agent,
    events: &mpsc::UnboundedSender<AgentEvent>,
    title: String,
) {
    let title = title.trim();
    if title.is_empty() {
        emit_notice(events, "usage: /rename <title>");
        return;
    }
    match agent.rename_session(title) {
        Ok(()) => {
            let _ = events.send(AgentEvent::SessionTitle {
                title: title.to_string(),
                auto: false,
            });
        }
        Err(error) => emit_notice(events, format!("cannot rename session: {error}")),
    }
}

pub(crate) fn handle_export(
    agent: &Agent,
    events: &mpsc::UnboundedSender<AgentEvent>,
    path: Option<PathBuf>,
) {
    let path = path.unwrap_or_else(|| {
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        PathBuf::from(format!("tilde-export-{stamp}.md"))
    });
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            if let Err(error) = std::fs::create_dir_all(parent) {
                emit_notice(events, format!("cannot create export directory: {error}"));
                return;
            }
        }
    }
    let body = export_markdown(agent);
    match std::fs::write(&path, body) {
        Ok(()) => emit_notice(
            events,
            format!(
                "exported {} messages to {}",
                agent.messages().len(),
                path.display()
            ),
        ),
        Err(error) => emit_notice(events, format!("cannot export transcript: {error}")),
    }
}

pub(crate) fn export_markdown(agent: &Agent) -> String {
    let mut out = String::from("# tilde transcript\n\n");
    if let Some(title) = agent.session_title() {
        out.push_str(&format!("**Session:** {title}\n\n"));
    }
    if let Some(path) = agent.session_path() {
        out.push_str(&format!("**Path:** {}\n\n", path.display()));
    }
    for message in agent.messages() {
        match message.role {
            tilde_core::Role::User => {
                out.push_str("## User\n\n");
                let text = message.text();
                if !text.trim().is_empty() {
                    out.push_str(text.trim());
                    out.push_str("\n\n");
                }
                let attachments: Vec<_> = message.attachments().collect();
                if !attachments.is_empty() {
                    for (index, attachment) in attachments.iter().enumerate() {
                        out.push_str(&format!("{}\n", attachment.card_line(index)));
                    }
                    out.push('\n');
                }
            }
            tilde_core::Role::Assistant => {
                let text = message.text();
                if !text.trim().is_empty() {
                    out.push_str("## Assistant\n\n");
                    out.push_str(text.trim());
                    out.push_str("\n\n");
                }
                for call in message.tool_calls() {
                    out.push_str(&format!("### Tool call: {}\n\n", call.name));
                    out.push_str("```json\n");
                    out.push_str(&call.arguments);
                    out.push_str("\n```\n\n");
                }
            }
            tilde_core::Role::Tool => {
                for result in message.tool_results() {
                    out.push_str(&format!("### Tool result: {}\n\n", result.call_id));
                    out.push_str("```text\n");
                    out.push_str(&result.content);
                    out.push_str("\n```\n\n");
                    if !result.attachments.is_empty() {
                        for (index, attachment) in result.attachments.iter().enumerate() {
                            out.push_str(&format!("{}\n", attachment.card_line(index)));
                        }
                        out.push('\n');
                    }
                }
            }
            tilde_core::Role::System => {}
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sibling_paths_strip_previously_chained_stems() {
        let fork = sibling_session_path(Path::new("/tmp/session-1-new-2-new-3.jsonl"), "fork");
        let name = fork.file_name().and_then(|name| name.to_str()).unwrap();
        assert!(name.starts_with("session-1-fork-"), "{name}");
        assert!(!name.contains("-new-"), "{name}");

        let btw = sibling_session_path(Path::new("/tmp/session-1-undo-2-btw-3.jsonl"), "btw");
        let name = btw.file_name().and_then(|name| name.to_str()).unwrap();
        assert!(name.starts_with("session-1-btw-"), "{name}");
        assert!(!name.contains("-undo-"), "{name}");
    }

    #[test]
    fn fresh_session_path_never_extends_the_current_stem() {
        let fresh = fresh_session_path_near(Path::new("/tmp/session-1-new-2-new-3.jsonl"));
        let name = fresh.file_name().and_then(|name| name.to_str()).unwrap();
        assert!(name.starts_with("session-"), "{name}");
        assert!(!name.contains("-new-"), "{name}");
    }
}
