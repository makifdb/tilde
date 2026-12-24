//! Agent event handling, session history windows, session commands and usage reporting.

use super::*;

pub(crate) fn session_dir(current: Option<&str>) -> PathBuf {
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    session_dir_at(current, &cwd)
}

pub(crate) fn session_dir_at(current: Option<&str>, cwd: &Path) -> PathBuf {
    match current {
        Some(path) => Path::new(path)
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .map(Path::to_path_buf)
            .unwrap_or_else(|| PathBuf::from(".")),
        None => tcode_core::session::project_session_dir(cwd),
    }
}

pub(crate) fn session_age(path: &Path) -> String {
    let Ok(modified) = std::fs::metadata(path).and_then(|meta| meta.modified()) else {
        return String::new();
    };
    let seconds = SystemTime::now()
        .duration_since(modified)
        .unwrap_or_default()
        .as_secs();
    format_age(seconds)
}

pub(crate) fn format_age(seconds: u64) -> String {
    match seconds {
        0..=59 => "just now".to_string(),
        60..=3599 => format!("{}m ago", seconds / 60),
        3600..=86_399 => format!("{}h ago", seconds / 3600),
        _ => format!("{}d ago", seconds / 86_400),
    }
}

pub(crate) fn session_age_from_epoch(updated_at: u64) -> String {
    if updated_at == 0 {
        return String::new();
    }
    let now = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    format_age(now.saturating_sub(updated_at))
}

pub(crate) fn session_palette_items(current: Option<&str>) -> Vec<PaletteItem> {
    let dir = session_dir(current);
    let catalog = tcode_core::session::read_session_catalog(&dir);
    session_palette_paths(current)
        .into_iter()
        .map(|(path, file_len)| {
            let mut item = PaletteItem {
                label: String::new(),
                detail: String::new(),
                value: path.display().to_string(),
                header: false,
            };
            if let Some(entry) = path
                .file_name()
                .and_then(|name| name.to_str())
                .and_then(|name| catalog.get(name))
            {
                if entry.file_len == file_len {
                    fill_session_palette_item(&mut item, &entry.metadata);
                }
            }
            item
        })
        .collect()
}

pub(crate) fn session_palette_paths(current: Option<&str>) -> Vec<(PathBuf, u64)> {
    let dir = session_dir(current);
    let current_name = match (
        current.and_then(|path| std::fs::canonicalize(path).ok()),
        std::fs::canonicalize(&dir).ok(),
    ) {
        (Some(path), Some(dir)) if path.parent() == Some(dir.as_path()) => {
            path.file_name().map(|name| name.to_os_string())
        }
        _ => None,
    };
    let mut files = Vec::new();
    if let Ok(entries) = std::fs::read_dir(&dir) {
        for entry in entries.flatten() {
            let name = entry.file_name();
            if Path::new(&name).extension().and_then(|ext| ext.to_str()) != Some("jsonl") {
                continue;
            }
            if current_name
                .as_ref()
                .is_some_and(|current| current == &name)
            {
                continue;
            }
            let Ok(meta) = entry.metadata() else {
                continue;
            };
            if !meta.is_file() {
                continue;
            }
            if meta.len() <= tcode_core::session::EMPTY_SESSION_MAX_BYTES {
                continue;
            }
            let modified = meta.modified().unwrap_or(SystemTime::UNIX_EPOCH);
            files.push((modified, entry.path(), meta.len()));
        }
    }
    files.sort_unstable_by_key(|entry| std::cmp::Reverse(entry.0));
    files
        .into_iter()
        .map(|(_, path, file_len)| (path, file_len))
        .collect()
}

pub(crate) fn fill_session_palette_item(
    item: &mut PaletteItem,
    metadata: &tcode_core::SessionMetadata,
) {
    item.label = metadata
        .title
        .clone()
        .or_else(|| metadata.first_user.clone())
        .map(|title| title.split_whitespace().collect::<Vec<_>>().join(" "))
        .map(|title| truncate_text(title.trim(), 60))
        .filter(|title| !title.is_empty())
        .unwrap_or_else(|| "untitled session".to_string());
    let age = session_age_from_epoch(metadata.updated_at);
    let count = match metadata.message_count {
        0 => String::new(),
        1 => "1 msg".to_string(),
        count => format!("{count} msgs"),
    };
    item.detail = match (count.is_empty(), age.is_empty()) {
        (true, true) => String::new(),
        (true, false) => age,
        (false, true) => count,
        (false, false) => format!("{count} · {age}"),
    };
}

pub(crate) fn load_session_palette_item(item: &mut PaletteItem) {
    let path = Path::new(&item.value);
    match tcode_core::Session::peek_metadata(path) {
        Ok(metadata) => fill_session_palette_item(item, &metadata),
        Err(_) => {
            item.label = "untitled session".to_string();
            item.detail = session_age(path);
        }
    }
}

pub(crate) fn add_usage(left: Usage, right: Usage) -> Usage {
    let cost_usd = match (left.cost_usd, right.cost_usd) {
        (None, None) => None,
        (left, right) => Some(left.unwrap_or(0.0) + right.unwrap_or(0.0)),
    };
    Usage {
        input: left.input.saturating_add(right.input),
        output: left.output.saturating_add(right.output),
        cache_read: left.cache_read.saturating_add(right.cache_read),
        cache_write: left.cache_write.saturating_add(right.cache_write),
        cost_usd,
    }
}

pub(crate) fn tool_usage_text(stats: &BTreeMap<String, ToolUsageStat>) -> Option<String> {
    if stats.is_empty() {
        return None;
    }
    let mut rows: Vec<(&str, &ToolUsageStat)> = stats
        .iter()
        .map(|(name, stat)| (name.as_str(), stat))
        .collect();
    rows.sort_by(|left, right| {
        right
            .1
            .tokens()
            .cmp(&left.1.tokens())
            .then_with(|| left.0.cmp(right.0))
    });
    let total: u64 = rows.iter().map(|(_, stat)| stat.tokens()).sum();
    let mut out = format!(
        "tools (estimated, current transcript · total {}):",
        tcode_core::token_label(total)
    );
    for (name, stat) in rows {
        let mut line = format!(
            "\n  {name} {} call{} · {} tok",
            stat.calls,
            if stat.calls == 1 { "" } else { "s" },
            tcode_core::token_label(stat.tokens())
        );
        if stat.truncated > 0 {
            line.push_str(&format!(" · {} truncated", stat.truncated));
        }
        if stat.spilled > 0 {
            line.push_str(&format!(" · {} spilled", stat.spilled));
        }
        out.push_str(&line);
    }
    Some(out)
}

pub(crate) fn doctor_auth_line(status: &ProviderStatus) -> String {
    match (
        status.env_set,
        status.helper_set,
        status.stored_masked.as_deref(),
    ) {
        (true, _, Some(masked)) => format!("env {} (shadows stored {masked})", status.env_var),
        (true, _, None) => format!("env {} (value hidden)", status.env_var),
        (false, true, Some(masked)) => {
            format!("api_key_helper (shadows stored {masked})")
        }
        (false, true, None) => "api_key_helper command".to_string(),
        (false, false, Some(masked)) => format!("stored {masked} in auth store"),
        (false, false, None) => format!("missing ({} not set, no stored key)", status.env_var),
    }
}

pub(crate) fn usage_from_messages(messages: &[Message]) -> (Usage, Usage) {
    let mut total = Usage::default();
    let mut last = Usage::default();
    for message in messages {
        if message.role == Role::Assistant {
            total = add_usage(total, message.usage);
            last = message.usage;
        }
        for result in message.tool_results() {
            if let Some(usage) = result.usage {
                total = add_usage(total, usage);
            }
        }
    }
    (total, last)
}

impl App {
    pub(crate) fn on_event(&mut self, event: AgentEvent) {
        // Appended output must never move a viewport the reader scrolled away
        // from; only content replacement (session switches) drops selection and
        // scroll state. Streaming events keep both.
        if matches!(
            &event,
            AgentEvent::SessionChanged { .. } | AgentEvent::SessionWindow { .. }
        ) {
            self.selection = None;
            self.transcript_scroll.finish_selection();
        }
        if matches!(
            &event,
            AgentEvent::MessageDelta { .. } | AgentEvent::ReasoningDelta { .. }
        ) {
            self.live_revision = self.live_revision.wrapping_add(1);
            if self.transcript_scroll.is_scrolled_away() {
                self.scroll_unseen = true;
            }
        }
        match event {
            AgentEvent::UserPromptDelivered {
                submission_id,
                kind: _,
                text,
                attachments,
            } => {
                self.on_user_prompt_delivered(submission_id, text, attachments);
            }
            AgentEvent::PromptDequeued {
                submission_id,
                kind,
                text,
                attachments,
            } => {
                self.on_prompt_dequeued(submission_id, kind, text, attachments);
            }
            AgentEvent::PromptRestored { text, attachments } => {
                self.on_prompt_restored(text, attachments);
            }
            AgentEvent::QueueCleared { submission_ids } => {
                self.on_queue_cleared(&submission_ids);
            }
            AgentEvent::RunStarted => {
                self.active = true;
                self.state = "running";
                if self.started_at.is_none() {
                    self.started_at = Some(Instant::now());
                }
                self.dirty = true;
            }
            AgentEvent::TurnStarted { turn } => {
                self.turn = turn;
                self.dirty = true;
            }
            AgentEvent::RequestPrefix {
                fingerprint,
                model,
                system_bytes,
                tools_bytes,
                tools,
                messages,
            } => {
                let info = PrefixInfo {
                    fingerprint,
                    model,
                    system_bytes,
                    tools_bytes,
                    tools,
                    messages,
                };
                if self.prefix_current.is_some() {
                    self.prefix_previous = self.prefix_current.take();
                }
                self.prefix_current = Some(info);
            }
            AgentEvent::MessageDelta { delta } => {
                self.flush_tool_entries(true);
                self.live.push_str(&delta);
                self.dirty = true;
            }
            AgentEvent::ReasoningDelta { delta } => {
                self.flush_tool_entries(true);
                self.live_reasoning.push_str(&delta);
                self.dirty = true;
            }
            AgentEvent::MessageCompleted { stop } => {
                self.flush_tool_entries(true);
                self.finalize_live(stop);
                self.message_count = self.message_count.saturating_add(1);
                self.dirty = true;
            }
            AgentEvent::ToolStarted {
                call_id,
                name,
                preview,
            } => {
                self.tool_entries
                    .push(tool_entry_from_started(call_id, name, preview));
                self.dirty = true;
            }
            AgentEvent::ToolOutput { call_id, content } => {
                let id = call_id.to_string();
                let tool_name =
                    if let Some(tool) = self.tool_entries.iter_mut().find(|tool| tool.id == id) {
                        let cleaned = display_tool_content(&content);
                        let preview: String = cleaned.chars().take(32 * 1024).collect();
                        if matches!(tool.name.as_str(), "write" | "edit") {
                            tool.detail = Some(preview.clone());
                        }
                        tool.output = Some(preview);
                        tool.name.clone()
                    } else {
                        "unknown".to_string()
                    };
                self.tool_usage
                    .entry(tool_name)
                    .or_default()
                    .record(&content);
            }
            AgentEvent::ToolFinished {
                call_id,
                ok,
                summary,
                duration_ms,
                usage,
                ui,
                attachment_modalities,
            } => self.on_event_tool_finished(
                call_id,
                ok,
                summary,
                duration_ms,
                usage,
                ui,
                attachment_modalities,
            ),
            AgentEvent::CompactionStarted { reason } => {
                self.flush_tool_entries(true);
                self.ensure_blank();
                self.pending.push(TranscriptCell::Notice {
                    text: format!("compacting context ({reason})…"),
                    style: theme::accent(),
                    wrap: false,
                });
                self.state = "compacting";
                self.dirty = true;
            }
            AgentEvent::CompactionFinished { before, after } => {
                self.last_compaction = Some((before, after));
                self.prefix_compacted = true;
                self.pending.push(TranscriptCell::Notice {
                    text: format!("context compacted: {before} → {after} tokens"),
                    style: theme::accent(),
                    wrap: false,
                });
                self.history_exhausted = true;
                self.history_request = None;
                self.history_end_index = self.history_total;
                self.sync_history_placeholder();
                self.state = "running";
                self.dirty = true;
            }
            AgentEvent::CompactionFailed { reason, message } => {
                self.flush_tool_entries(true);
                self.ensure_blank();
                self.pending.push(TranscriptCell::Notice {
                    text: format!("compaction failed ({reason}): {message}"),
                    style: theme::error(),
                    wrap: false,
                });
                self.state = "ready";
                self.dirty = true;
            }
            AgentEvent::Usage(usage) => {
                self.usage = usage;
                self.session_usage = add_usage(self.session_usage, usage);
                self.record_cache_usage(usage);
                self.dirty = true;
            }
            AgentEvent::SubagentUsage(usage) => {
                self.session_usage = add_usage(self.session_usage, usage);
                self.dirty = true;
            }
            AgentEvent::Error { message, .. } => {
                self.flush_tool_entries(true);
                self.drop_approvals(|pending| pending.prompt.source.is_some());
                self.pending.push(TranscriptCell::Notice {
                    text: format!("error: {message}"),
                    style: theme::error(),
                    wrap: false,
                });
                self.state = "error";
                self.active = false;
                self.dirty = true;
            }
            AgentEvent::RunFinished { reason } => self.on_event_run_finished(reason),
            AgentEvent::Notice { message } => self.push_notice(&message),
            AgentEvent::TodoUpdated { todos } => {
                self.todos = todos;
                self.dirty = true;
            }
            AgentEvent::LoopUpdated { label } => {
                self.loop_label = label;
                self.dirty = true;
            }
            AgentEvent::GoalUpdated { goal } => self.on_event_goal_updated(goal),
            AgentEvent::BudgetExceeded { message } => {
                self.push_notice(&message);
                self.state = "stopped";
                self.dirty = true;
            }
            AgentEvent::SessionChanged {
                reason: _,
                path,
                title,
                variant,
                messages,
                subagent_usage,
            } => self.apply_session_change(path, title, variant, messages, subagent_usage),
            AgentEvent::SessionWindow {
                reason: _,
                path,
                title,
                variant,
                messages,
                history_start_index,
                total_messages,
                session_usage,
                last_usage,
                tool_usage,
                last_assistant_text,
                subagent_usage: _,
            } => self.apply_session_window(
                path,
                title,
                variant,
                messages,
                history_start_index,
                total_messages,
                session_usage,
                last_usage,
                tool_usage,
                last_assistant_text,
            ),
            AgentEvent::HistoryPage {
                request_id,
                start_index,
                end_index,
                total,
                has_more,
                messages,
            } => self.apply_history_page(
                request_id,
                start_index,
                end_index,
                total,
                has_more,
                messages,
            ),
            AgentEvent::SessionTitle { title, auto } => {
                self.session_title = Some(title.clone());
                if !auto {
                    self.push_notice(&format!("session renamed to {title}"));
                }
            }
            AgentEvent::SessionAttached { path, title } => {
                self.session_path = Some(path);
                if title.is_some() {
                    self.session_title = title;
                }
                self.dirty = true;
            }
            AgentEvent::Idle => {}
            AgentEvent::Btw { id, event } => self.on_btw_event(id, *event),
            AgentEvent::BtwSaved { .. } => {}
        }
    }

    pub(crate) fn begin_session_change(
        &mut self,
        path: Option<String>,
        title: Option<String>,
        variant: Option<String>,
    ) {
        self.variant = variant;
        if let Some(variant) = &self.variant {
            if variant != tcode_core::VARIANT_OFF {
                self.last_thinking_variant = Some(variant.clone());
            }
        }
        self.live_reasoning.clear();
        self.cells.clear();
        self.live_cells.clear();
        self.placeholder_cells.clear();
        self.transcript_cache.reset();
        self.live_cache.reset();
        self.placeholder_cache.reset();
        self.history_chunks.clear();
        self.history_start_index = 0;
        self.history_end_index = 0;
        self.history_total = 0;
        self.history_exhausted = true;
        self.history_request = None;
        self.pending.clear();
        self.last_committed_blank = None;
        self.live.clear();
        self.live_revision = self.live_revision.wrapping_add(1);
        self.live_tail_cache = None;
        self.tail_hold = None;
        self.pending_live_commit = None;
        self.scroll_unseen = false;
        self.transcript_scroll.reset();
        self.composer_scroll = 0;
        self.drop_approvals(|_| false);
        self.btw_modal = None;
        self.plan_modal = None;
        self.close_shell_modal();
        self.pending_inputs.clear();
        self.active = false;
        self.started_at = None;
        self.state = "ready";
        self.session_path = path;
        self.session_title = title;
        self.files_stale = true;
        self.tool_entries.clear();
        self.draft_attachments.clear();
    }

    pub(crate) fn apply_session_change(
        &mut self,
        path: Option<String>,
        title: Option<String>,
        variant: Option<String>,
        messages: Vec<Message>,
        subagent_usage: Usage,
    ) {
        self.begin_session_change(path, title, variant);
        let (session_usage, last_usage) = usage_from_messages(&messages);
        self.session_usage = add_usage(session_usage, subagent_usage);
        self.usage = last_usage;
        self.tool_usage = tcode_core::tool_output_usage(&messages);
        self.message_count = messages.len();
        self.last_assistant_text = messages
            .iter()
            .rev()
            .find(|message| message.role == Role::Assistant)
            .map(Message::text)
            .filter(|text| !text.trim().is_empty())
            .unwrap_or_default();
        let start =
            tcode_core::history_page_start(&messages, messages.len(), INITIAL_HISTORY_MESSAGES);
        let visible_cells =
            history_cells_from_messages(&messages[start..], &self.provider, &self.model);
        self.install_history_window(visible_cells, start, messages.len());
        self.dirty = true;
    }

    pub(crate) fn install_history_window(
        &mut self,
        visible_cells: Vec<TranscriptCell>,
        start_index: usize,
        total_messages: usize,
    ) {
        let cell_count = visible_cells.len();
        self.last_committed_blank = visible_cells.last().map(cell_ends_blank);
        self.cells = visible_cells;
        self.live_cells.clear();
        self.placeholder_cells.clear();
        self.transcript_cache.reset();
        self.live_cache.reset();
        self.placeholder_cache.reset();
        self.history_chunks.clear();
        if start_index < total_messages || cell_count > 0 {
            self.history_chunks.push_back(HistoryChunk {
                start_index,
                end_index: total_messages,
                cell_count,
                last_used: self.frame_tick,
            });
        }
        self.history_start_index = start_index;
        self.history_end_index = total_messages;
        self.history_total = total_messages;
        self.history_exhausted = start_index == 0;
        self.history_request = None;
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn apply_session_window(
        &mut self,
        path: Option<String>,
        title: Option<String>,
        variant: Option<String>,
        messages: Vec<Message>,
        history_start_index: usize,
        total_messages: usize,
        session_usage: Usage,
        last_usage: Usage,
        tool_usage: BTreeMap<String, ToolUsageStat>,
        last_assistant_text: String,
    ) {
        self.begin_session_change(path, title, variant);
        // The host sends the cumulative lifetime total (reviewer, compaction
        // and child-agent usage included), so it is authoritative here.
        self.session_usage = session_usage;
        self.usage = last_usage;
        self.tool_usage = tool_usage;
        self.message_count = total_messages;
        self.last_assistant_text = last_assistant_text;
        let visible_cells = history_cells_from_messages(&messages, &self.provider, &self.model);
        self.install_history_window(visible_cells, history_start_index, total_messages);
        self.dirty = true;
    }

    pub(crate) fn apply_history_page(
        &mut self,
        request_id: u64,
        start_index: usize,
        end_index: usize,
        total: usize,
        has_more: bool,
        messages: Vec<Message>,
    ) {
        if self.history_request != Some(request_id) {
            return;
        }
        self.history_request = None;
        if end_index == self.history_start_index {
            if start_index >= self.history_start_index {
                self.history_exhausted = true;
                return;
            }
            let mut page_cells =
                history_cells_from_messages(&messages, &self.provider, &self.model);
            let added = page_cells.len();
            if added > 0 {
                page_cells.append(&mut self.cells);
                self.cells = page_cells;
                if !self.transcript_cache.prepend(added) {
                    self.transcript_cache.reset();
                }
            }
            self.history_chunks.push_front(HistoryChunk {
                start_index,
                end_index,
                cell_count: added,
                last_used: self.frame_tick,
            });
            self.history_start_index = start_index;
            self.history_exhausted = !has_more || start_index == 0;
            self.dirty = true;
            return;
        }
        if end_index > self.history_end_index
            && end_index <= self.history_total
            && self.history_end_index < self.history_total
        {
            let skip = self
                .history_end_index
                .saturating_sub(start_index)
                .min(messages.len());
            let page_cells =
                history_cells_from_messages(&messages[skip..], &self.provider, &self.model);
            let added = page_cells.len();
            if added > 0 {
                self.cells.extend(page_cells);
            }
            let old_end = self.history_end_index;
            self.history_chunks.push_back(HistoryChunk {
                start_index: old_end,
                end_index,
                cell_count: added,
                last_used: self.frame_tick,
            });
            self.history_end_index = end_index;
            self.sync_history_placeholder();
            self.dirty = true;
            return;
        }
        // The host clamped or the session changed under an old request.
        self.history_exhausted = !has_more || total == 0;
        self.dirty = true;
    }

    pub(crate) fn maybe_request_history(&mut self, near_top: bool) {
        if !near_top
            || self.history_exhausted
            || self.history_request.is_some()
            || self.history_start_index == 0
        {
            return;
        }
        if self.auth_modal.is_some()
            || !self.pending_approvals.is_empty()
            || self.tasks_modal.is_some()
            || self.usage_modal.is_some()
            || self.btw_modal.is_some()
            || self.shell_modal.is_some()
            || self.palette.is_some()
        {
            return;
        }
        self.history_request_seq = self.history_request_seq.wrapping_add(1);
        let request_id = if self.history_request_seq == 0 {
            self.history_request_seq = 1;
            1
        } else {
            self.history_request_seq
        };
        self.history_request = Some(request_id);
        self.handle
            .history_page(request_id, self.history_start_index, HISTORY_PAGE_MESSAGES);
    }

    pub(crate) fn maybe_request_newer_history(&mut self, placeholder_visible: bool) {
        if !placeholder_visible
            || self.history_request.is_some()
            || self.history_end_index >= self.history_total
        {
            return;
        }
        if self.auth_modal.is_some()
            || !self.pending_approvals.is_empty()
            || self.tasks_modal.is_some()
            || self.usage_modal.is_some()
            || self.btw_modal.is_some()
            || self.shell_modal.is_some()
            || self.palette.is_some()
        {
            return;
        }
        let end_index = self
            .history_end_index
            .saturating_add(HISTORY_PAGE_MESSAGES)
            .min(self.history_total);
        if end_index <= self.history_end_index {
            return;
        }
        self.history_request_seq = self.history_request_seq.wrapping_add(1);
        let request_id = if self.history_request_seq == 0 {
            self.history_request_seq = 1;
            1
        } else {
            self.history_request_seq
        };
        self.history_request = Some(request_id);
        self.handle
            .history_page(request_id, end_index, HISTORY_PAGE_MESSAGES);
    }

    pub(crate) fn sync_history_placeholder(&mut self) {
        let gap = self.history_end_index < self.history_total;
        if gap {
            if self.placeholder_cells.is_empty() {
                self.placeholder_cells.push(TranscriptCell::Notice {
                    text: "… loading newer history …".to_string(),
                    style: theme::muted(),
                    wrap: false,
                });
                self.placeholder_cache.reset();
            }
        } else if !self.placeholder_cells.is_empty() {
            self.placeholder_cells.clear();
            self.placeholder_cache.reset();
        }
    }

    pub(crate) fn touch_visible_history(&mut self, visible: &[(usize, u64, u64)]) {
        let Some((visible_min, visible_max)) = visible
            .iter()
            .find(|(stream, _, _)| *stream == 0)
            .map(|(_, min, max)| (*min, *max))
        else {
            return;
        };
        let base = self.transcript_cache.base_id();
        let mut position = 0usize;
        for chunk in &mut self.history_chunks {
            let count = chunk.cell_count as u64;
            if count > 0 {
                let start = base + position as u64;
                let end = start + count - 1;
                if start <= visible_max && end >= visible_min {
                    chunk.last_used = self.frame_tick;
                }
            }
            position += chunk.cell_count;
        }
    }

    pub(crate) fn enforce_history_budget(&mut self, visible: &[(usize, u64, u64)]) -> bool {
        self.touch_visible_history(visible);
        let visible_history = visible
            .iter()
            .find(|(stream, _, _)| *stream == 0)
            .map(|(_, min, max)| (*min, *max));
        let mut changed = false;
        loop {
            if self.history_chunks.len() <= 1 {
                break;
            }
            let over_chunks = self.history_chunks.len() > MAX_LOADED_HISTORY_CHUNKS;
            let over_cells = self.cells.len() > MAX_LOADED_HISTORY_CELLS;
            if !over_chunks && !over_cells {
                break;
            }
            let base = self.transcript_cache.base_id();
            let front = *self.history_chunks.front().expect("checked non-empty");
            let back = *self.history_chunks.back().expect("checked non-empty");
            let front_visible =
                Self::chunk_intersects_visible(base, front.cell_count, visible_history);
            let back_start = base + (self.cells.len().saturating_sub(back.cell_count)) as u64;
            let back_visible =
                Self::chunk_intersects_visible(back_start, back.cell_count, visible_history);
            let can_front = !front_visible;
            let can_back = !back_visible;
            if !can_front && !can_back {
                break;
            }
            let evict_back = match (visible_history, can_front, can_back) {
                (None, _, _) => false,
                (_, true, true) => back.last_used <= front.last_used,
                (_, false, true) => true,
                (_, true, false) => false,
                _ => break,
            };
            if evict_back {
                let chunk = self.history_chunks.pop_back().expect("checked non-empty");
                let new_len = self.cells.len().saturating_sub(chunk.cell_count);
                self.cells.truncate(new_len);
                self.transcript_cache.truncate_back(new_len);
                self.history_end_index = chunk.start_index;
                self.sync_history_placeholder();
            } else {
                let chunk = self.history_chunks.pop_front().expect("checked non-empty");
                self.cells.drain(..chunk.cell_count);
                self.transcript_cache.drain_front(chunk.cell_count);
                self.history_start_index = chunk.end_index;
                if self.history_start_index > 0 {
                    self.history_exhausted = false;
                }
            }
            changed = true;
        }
        changed
    }

    pub(crate) fn chunk_intersects_visible(
        start: u64,
        count: usize,
        visible: Option<(u64, u64)>,
    ) -> bool {
        if count == 0 {
            return false;
        }
        let Some((visible_min, visible_max)) = visible else {
            return false;
        };
        let end = start.saturating_add(count as u64 - 1);
        start <= visible_max && end >= visible_min
    }

    pub(crate) fn maybe_request_btw_history(&mut self, id: u64, near_top: bool) {
        let Some(modal) = self.btw_modal.as_ref() else {
            return;
        };
        if modal.id != id
            || !near_top
            || modal.history_exhausted
            || modal.history_request.is_some()
            || modal.history_start_index == 0
        {
            return;
        }
        let (request_id, end_index) = {
            let modal = self.btw_modal.as_mut().expect("checked above");
            modal.history_request_seq = modal.history_request_seq.wrapping_add(1);
            let request_id = if modal.history_request_seq == 0 {
                modal.history_request_seq = 1;
                1
            } else {
                modal.history_request_seq
            };
            modal.history_request = Some(request_id);
            (request_id, modal.history_start_index)
        };
        self.handle
            .btw_history_page(id, request_id, end_index, HISTORY_PAGE_MESSAGES);
    }

    pub(crate) fn maybe_request_btw_newer_history(&mut self, id: u64, placeholder_visible: bool) {
        let Some(modal) = self.btw_modal.as_ref() else {
            return;
        };
        if modal.id != id
            || !placeholder_visible
            || modal.history_request.is_some()
            || modal.history_end_index >= modal.history_total
        {
            return;
        }
        let end_index = modal
            .history_end_index
            .saturating_add(HISTORY_PAGE_MESSAGES)
            .min(modal.history_total);
        if end_index <= modal.history_end_index {
            return;
        }
        let request_id = {
            let modal = self.btw_modal.as_mut().expect("checked above");
            modal.history_request_seq = modal.history_request_seq.wrapping_add(1);
            let request_id = if modal.history_request_seq == 0 {
                modal.history_request_seq = 1;
                1
            } else {
                modal.history_request_seq
            };
            modal.history_request = Some(request_id);
            request_id
        };
        self.handle
            .btw_history_page(id, request_id, end_index, HISTORY_PAGE_MESSAGES);
    }

    pub(crate) fn search_transcript(&self, query: &str) -> String {
        let query = query.trim();
        if query.is_empty() {
            return "usage: /search <query>".to_string();
        }
        let needle = query.to_lowercase();
        let mut total = 0usize;
        let mut out = Vec::new();
        let mut scan = |cells: &[TranscriptCell], label: &str| {
            for (index, cell) in cells.iter().enumerate() {
                let text = cell_plain_text(cell);
                for (line_no, line) in text.lines().enumerate() {
                    if line.to_lowercase().contains(&needle) {
                        total += 1;
                        if out.len() < 40 {
                            out.push(format!(
                                "  [{label}:{index}] line {}: {}",
                                line_no + 1,
                                truncate_text(line.trim(), 160)
                            ));
                        }
                    }
                }
            }
        };
        scan(&self.cells, "history");
        scan(&self.live_cells, "live");
        scan(&self.pending, "pending");
        let mut result = format!(
            "search \"{}\": {} match(es)",
            truncate_text(query, 60),
            total
        );
        if !out.is_empty() {
            result.push('\n');
            result.push_str(&out.join("\n"));
        }
        if total > out.len() {
            result.push_str(&format!("\n  … +{} more", total - out.len()));
        }
        result
    }

    /// Shows a `/diff` result. The review takes over the keyboard, so it does
    /// not open over something the user turned to while git was running.
    pub(crate) fn on_diff_outcome(&mut self, outcome: DiffOutcome) {
        let hunks = match outcome {
            DiffOutcome::Raw(text) => return self.push_notice(&text),
            DiffOutcome::Review(hunks) => hunks,
        };
        let busy = !self.input.is_empty()
            || self.palette.is_some()
            || self.history_search.is_some()
            || !self.pending_approvals.is_empty()
            || self.auth_modal.is_some()
            || self.plan_modal.is_some()
            || self.tasks_modal.is_some()
            || self.usage_modal.is_some()
            || self.btw_modal.is_some()
            || self.shell_modal.is_some();
        if busy && hunks.as_ref().is_ok_and(|hunks| !hunks.is_empty()) {
            self.show_toast("diff not opened · run /diff again when free".to_string());
            return;
        }
        match hunks {
            Ok(hunks) if hunks.is_empty() => self.push_notice("working tree has no unstaged diff"),
            Ok(hunks) => {
                let items: Vec<PaletteItem> = hunks
                    .iter()
                    .enumerate()
                    .map(|(index, hunk)| PaletteItem {
                        label: format!("{} {}", hunk.path, hunk.header),
                        detail: String::new(),
                        value: index.to_string(),
                        header: false,
                    })
                    .collect();
                let previews: Vec<String> = hunks
                    .iter()
                    .map(|hunk| hunk.patch.trim_end().to_string())
                    .collect();
                self.diff_hunks = hunks;
                self.palette = Some(
                    Palette::new(PaletteKind::Diff, "Diff review", items, 0)
                        .with_preview_texts(previews),
                );
                self.dirty = true;
            }
            Err(error) => self.push_notice(&format!("diff: {error}")),
        }
    }

    pub(crate) fn accept_selected_hunk(&mut self) {
        let Some(selected) = self.palette.as_ref().map(|palette| palette.selected) else {
            return;
        };
        self.remove_diff_hunk(selected);
        self.show_toast("hunk accepted".to_string());
    }

    pub(crate) fn reject_selected_hunk(&mut self) {
        let Some(selected) = self.palette.as_ref().map(|palette| palette.selected) else {
            return;
        };
        let Some(hunk) = self.diff_hunks.get(selected).cloned() else {
            return;
        };
        match git_apply_reverse(&hunk.patch) {
            Ok(()) => {
                self.remove_diff_hunk(selected);
                self.show_toast("hunk reverted".to_string());
            }
            Err(error) => self.push_local(&format!("cannot revert hunk in {}: {error}", hunk.path)),
        }
    }

    pub(crate) fn remove_diff_hunk(&mut self, index: usize) {
        if index < self.diff_hunks.len() {
            self.diff_hunks.remove(index);
        }
        let empty = {
            let Some(palette) = self.palette.as_mut() else {
                return;
            };
            if index < palette.items.len() {
                palette.items.remove(index);
            }
            if index < palette.preview_texts.len() {
                palette.preview_texts.remove(index);
            }
            palette.selected = palette.selected.min(palette.items.len().saturating_sub(1));
            palette.items.is_empty()
        };
        if empty {
            self.palette = None;
            self.push_local("diff review complete");
        }
        self.dirty = true;
    }

    pub(crate) fn rename_session(&mut self, title: &str) {
        if self.active {
            self.push_local("abort the active run first (Esc)");
            return;
        }
        if title.is_empty() {
            self.push_local("usage: /rename <title>");
            return;
        }
        self.clear_input();
        self.handle.rename(title.to_string());
    }

    pub(crate) fn compact_session(&mut self, focus: Option<String>) {
        if self.active {
            self.push_local("abort the active run first (Esc)");
            return;
        }
        self.clear_input();
        self.handle.compact(focus);
    }

    pub(crate) fn export_transcript(&mut self, path: Option<String>) {
        if self.active {
            self.push_local("abort the active run first (Esc)");
            return;
        }
        self.clear_input();
        self.handle
            .export(path.filter(|path| !path.is_empty()).map(PathBuf::from));
    }

    pub(crate) fn session_tree_text(&self) -> String {
        let Some(path) = self.session_path.as_deref() else {
            return "tree: no active session file".to_string();
        };
        match tcode_core::Session::tree(path) {
            Ok(tree) => tree.replace('\t', "  "),
            Err(error) => format!("tree: {error}"),
        }
    }

    pub(crate) fn start_background(&mut self, command: &str) {
        let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
        match self.jobs.start(&cwd, command) {
            Ok(id) => self.show_toast(format!("job {id} started")),
            Err(error) => self.show_toast(format!("cannot start job: {error}")),
        }
    }

    pub(crate) fn list_jobs(&mut self, all: bool) -> String {
        jobs_text(&self.jobs.list(), all)
    }

    pub(crate) fn job_output(&mut self, id: u64) -> String {
        self.jobs
            .output(id)
            .unwrap_or_else(|| format!("job {id}: not found"))
    }

    pub(crate) fn kill_job(&mut self, id: u64) {
        match self.jobs.kill(id) {
            Ok(()) => self.show_toast(format!("job {id} killed")),
            Err(error) => self.show_toast(format!("cannot kill job {id}: {error}")),
        }
    }

    pub(crate) fn copy_last_assistant(&mut self) {
        let text = self.last_assistant_text.trim().to_string();
        if text.is_empty() {
            self.show_toast("nothing to copy".to_string());
            return;
        }
        self.pending_copy = Some(text);
    }

    pub(crate) fn start_new_session(&mut self) {
        if self.active {
            self.push_local("abort the active run first (Esc)");
            return;
        }
        self.clear_input();
        self.handle.new_session();
    }

    pub(crate) fn undo_turn(&mut self) {
        if self.active {
            self.push_local("abort the active run first (Esc)");
            return;
        }
        self.clear_input();
        self.handle.undo();
    }

    pub(crate) fn usage_text(&self) -> String {
        let usage = self.session_usage;
        let hit_rate = if usage.input > 0 {
            usage.cache_read as f64 / usage.input as f64 * 100.0
        } else {
            0.0
        };
        let snapshot = &self.catalog_snapshot;
        let now = tcode_core::now_secs();
        let catalog_age = tcode_core::catalog_age_label(snapshot.meta.fetched_at, now);
        let cost = usage
            .cost_usd
            .map(|cost| (cost, "recorded per request".to_string()))
            .or_else(|| {
                self.catalog_model(&self.provider, &self.model)
                    .map(|model| {
                        let tier = tcode_core::pricing_tier(now);
                        (
                            tcode_core::estimate_cost_at(&model, usage, now),
                            format!(
                                "{tier} estimate · catalog {} · fetched {catalog_age}",
                                snapshot.meta.source
                            ),
                        )
                    })
            });
        let title = self
            .session_title
            .as_deref()
            .map(|title| format!("\ntitle: {title}"))
            .unwrap_or_default();
        let tool_section = tool_usage_text(&self.tool_usage)
            .map(|section| format!("\n{section}"))
            .unwrap_or_default();
        format!(
            "usage · session\n\
             session: {}{}\n\
             model: {}\n\
             input: {}\n\
             cache: {} read / {} write ({:.0}% hit)\n\
             output: {}\n\
             total: {}\n\
             cost: {}\n\
             budget: {}\n\
             messages: {}{}",
            self.session_path.as_deref().unwrap_or("in-memory"),
            title,
            self.status_model_chip().trim(),
            tcode_core::token_label(usage.input),
            tcode_core::token_label(usage.cache_read),
            tcode_core::token_label(usage.cache_write),
            hit_rate,
            tcode_core::token_label(usage.output),
            tcode_core::token_label(usage.input.saturating_add(usage.output)),
            cost.map(|(value, source)| format!("${value:.4} ({source})"))
                .unwrap_or_else(|| "n/a".to_string()),
            self.max_cost_usd
                .map(|limit| format!("${:.4} session cap", limit))
                .unwrap_or_else(|| "none".to_string()),
            self.message_count,
            tool_section
        )
    }

    pub(crate) fn usage_report_text(&self) -> String {
        let mut sections = vec![self.usage_text()];
        sections.extend(self.plan_usage_text());
        sections.push(self.cache_text());
        sections.join("\n\n")
    }

    pub(crate) fn usage_modal_lines(&self, width: usize) -> Vec<Line<'static>> {
        let width = width.max(1);
        let mut lines = Vec::new();
        for raw in self.usage_report_text().lines() {
            let raw = raw.trim_end();
            if raw.is_empty() || raw == "usage · session" {
                continue;
            }
            if let Some((label, value)) = raw.split_once(": ") {
                let style = match label {
                    "cost" => theme::ok(),
                    "budget" => theme::warn(),
                    _ => Style::default(),
                };
                lines.extend(modal_kv_lines(label, value, style, width));
            } else if let Some(entry) = raw.strip_prefix("  ") {
                let inner = width.saturating_sub(2).max(1);
                for (index, wrapped) in wrap_text(entry, inner).into_iter().enumerate() {
                    let lead = if index == 0 { "  " } else { "    " };
                    lines.push(Line::from(vec![
                        Span::styled(lead.to_string(), theme::muted()),
                        Span::styled(wrapped, Style::default()),
                    ]));
                }
            } else {
                if !lines.is_empty() {
                    lines.push(Line::from(""));
                }
                for wrapped in wrap_text(raw, width) {
                    lines.push(Line::from(Span::styled(wrapped, theme::warn())));
                }
            }
        }
        lines
    }

    pub(crate) fn record_cache_usage(&mut self, usage: Usage) {
        if usage.input == 0 {
            return;
        }
        let Some(prefix) = self.prefix_current.clone() else {
            return;
        };
        let compaction = self.state == "compacting";
        let mut drift = self.prefix_previous.as_ref().and_then(|previous| {
            let mut parts = Vec::new();
            if previous.model != prefix.model {
                parts.push(format!("model {} → {}", previous.model, prefix.model));
            }
            if previous.system_bytes != prefix.system_bytes {
                parts.push(format!(
                    "system bytes {} → {}",
                    previous.system_bytes, prefix.system_bytes
                ));
            }
            if previous.tools != prefix.tools || previous.tools_bytes != prefix.tools_bytes {
                parts.push(format!("tools {} → {}", previous.tools, prefix.tools));
            }
            if previous.messages > prefix.messages {
                parts.push(format!(
                    "messages {} → {}",
                    previous.messages, prefix.messages
                ));
            }
            if parts.is_empty()
                && (previous.fingerprint != prefix.fingerprint || previous.model != prefix.model)
            {
                parts.push("system/tools content changed".to_string());
            }
            (!parts.is_empty()).then(|| parts.join(", "))
        });
        if self.prefix_compacted {
            drift = Some(match drift {
                Some(existing) => format!("compaction rewrote history; {existing}"),
                None => "compaction rewrote history".to_string(),
            });
            self.prefix_compacted = false;
        }
        let hit_pct = usage.cache_read as f64 / usage.input as f64 * 100.0;
        let mut status = match (&drift, usage.cache_read) {
            (Some(reason), 0) => format!("miss · prefix changed ({reason})"),
            (Some(reason), _) => format!("partial hit after prefix change ({reason})"),
            (None, 0) => {
                "miss · no cached prefix (first turn, re-pin, or provider eviction)".to_string()
            }
            (None, _) if hit_pct < 20.0 => format!("low hit ({hit_pct:.0}%)"),
            (None, _) => "hit".to_string(),
        };
        if compaction {
            status = format!("compaction · {status}");
        }
        let saved_usd = self
            .catalog_model(&self.provider, &self.model)
            .map(|model| {
                let pricing = tcode_core::pricing_at(&model, tcode_core::now_secs());
                let cached = usage.cache_read.min(usage.input) as f64;
                cached * (pricing.input - pricing.cached_input).max(0.0) / 1_000_000.0
            });
        let fp_short: String = prefix.fingerprint.chars().take(12).collect();
        let event = CacheEvent {
            turn: self.turn,
            fingerprint: fp_short,
            status,
            input: usage.input,
            cache_read: usage.cache_read,
            hit_pct,
            compaction,
            saved_usd,
        };
        if let Some(last) = self.cache_events.last_mut() {
            if last.turn == event.turn
                && last.fingerprint == event.fingerprint
                && last.compaction == event.compaction
            {
                *last = event;
                return;
            }
        }
        self.cache_events.push(event);
        if self.cache_events.len() > 50 {
            self.cache_events.remove(0);
        }
    }

    pub(crate) fn cache_text(&self) -> String {
        let usage = self.session_usage;
        let hit_rate = if usage.input > 0 {
            usage.cache_read as f64 / usage.input as f64 * 100.0
        } else {
            0.0
        };
        let cached = usage.cache_read.min(usage.input);
        let uncached = usage.input.saturating_sub(cached);
        let last = if self.usage.input > 0 {
            let last_hit = self.usage.cache_read as f64 / self.usage.input as f64 * 100.0;
            format!(
                "{} cached of {} input ({last_hit:.0}% hit)",
                tcode_core::token_label(self.usage.cache_read),
                tcode_core::token_label(self.usage.input)
            )
        } else {
            "none yet".to_string()
        };
        let now = tcode_core::now_secs();
        let tier = tcode_core::pricing_tier(now);
        let rates = self
            .catalog_model(&self.provider, &self.model)
            .map(|model| {
                let pricing = tcode_core::pricing_at(&model, now);
                format!(
                    "cached ${:.4}/1M · uncached ${:.4}/1M input",
                    pricing.cached_input, pricing.input
                )
            })
            .unwrap_or_else(|| "unknown model".to_string());
        let saved = self
            .catalog_model(&self.provider, &self.model)
            .map(|model| {
                let pricing = tcode_core::pricing_at(&model, now);
                let saved =
                    cached as f64 * (pricing.input - pricing.cached_input).max(0.0) / 1_000_000.0;
                format!("${saved:.4} vs uncached (current rates)")
            })
            .unwrap_or_else(|| "unknown model".to_string());
        let mut out = format!(
            "cache · session\n\
             model: {}\n\
             cache read: {} / write: {} ({hit_rate:.0}% hit)\n\
             uncached input: {}\n\
             saved: {saved}\n\
             last turn: {last}\n\
             rates ({tier}): {rates}\n\
             note: provider-managed prefix cache; counts come from provider usage",
            self.status_model_chip().trim(),
            tcode_core::token_label(usage.cache_read),
            tcode_core::token_label(usage.cache_write),
            tcode_core::token_label(uncached),
        );
        if let Some(prefix) = &self.prefix_current {
            out.push_str(&format!(
                "\ncurrent prefix: {} · model {} · system {} B · tools {} ({}) · msgs {}\n",
                prefix.fingerprint.chars().take(12).collect::<String>(),
                prefix.model,
                prefix.system_bytes,
                prefix.tools,
                prefix.tools_bytes,
                prefix.messages,
            ));
            if self.prefix_compacted {
                out.push_str(
                    "prefix drift: compaction rewrote history (next request starts a new prefix)\n",
                );
            } else if let Some(previous) = &self.prefix_previous {
                if previous.fingerprint != prefix.fingerprint
                    || previous.model != prefix.model
                    || previous.messages > prefix.messages
                {
                    out.push_str("prefix drift: changed since the previous request\n");
                } else {
                    out.push_str("prefix drift: stable\n");
                }
            }
        }
        if self.cache_events.is_empty() {
            out.push_str("\ndiagnostics: no requests recorded yet\n");
        } else {
            out.push_str("\ndiagnostics (latest):\n");
            for event in self.cache_events.iter().rev().take(8) {
                let saved = event
                    .saved_usd
                    .filter(|value| *value > 0.0)
                    .map(|value| format!(" · saved ${value:.4}"))
                    .unwrap_or_default();
                out.push_str(&format!(
                    "  turn {} · {} · {} / {} cached ({:.0}%) · {}{saved}\n",
                    event.turn,
                    event.fingerprint,
                    tcode_core::token_label(event.cache_read),
                    tcode_core::token_label(event.input),
                    event.hit_pct,
                    event.status
                ));
            }
        }
        out
    }

    pub(crate) fn doctor_text(&self) -> String {
        let model = self.catalog_model(&self.provider, &self.model);
        let context = match model {
            Some(info) => format!(
                "{} window · compact at {:.0}%",
                info.context_label(),
                self.compact_threshold * 100.0
            ),
            None => format!(
                "{} window · compact at {:.0}%",
                tcode_core::token_label(self.context_window as u64),
                self.compact_threshold * 100.0
            ),
        };
        let mut out = String::new();
        out.push_str(&format!("doctor · tcode {}\n", env!("CARGO_PKG_VERSION")));
        out.push_str(&format!("provider: {}\n", self.provider));
        out.push_str(&format!("model: {}\n", self.status_model_chip().trim()));
        out.push_str(&format!(
            "mode: {} · sandbox: {} · auto-review: {}\n",
            self.mode,
            self.sandbox,
            if self.auto_review { "on" } else { "off" }
        ));
        let log = tcode_core::logging::status();
        out.push_str(&format!(
            "logging: {}{}\n",
            if log.enabled {
                log.level.map(|level| level.label()).unwrap_or("on")
            } else {
                "off (use --verbose or --log-level info)"
            },
            log.path
                .as_ref()
                .map(|path| format!(" → {}", path.display()))
                .unwrap_or_default()
        ));
        out.push_str(&format!(
            "subagents: {}\n",
            if self.subagents {
                "enabled (task, worker, task_result)"
            } else {
                "disabled"
            }
        ));
        out.push_str(&format!("context: {context}\n"));
        out.push_str(&format!(
            "tool output budget: {} tokens (≈{} bytes)\n",
            self.tool_output_tokens,
            self.tool_output_tokens
                .saturating_mul(tcode_core::TOOL_OUTPUT_BYTES_PER_TOKEN)
        ));
        if let Some(auth) = self.auth.as_ref() {
            out.push_str(&format!("base url: {}\n", auth.base_url));
            match provider_statuses_configured(
                Some(&auth.provider),
                Some(&auth.env_var),
                auth.store_mode,
                auth.helper.as_deref(),
            ) {
                Ok(statuses) => {
                    if let Some(status) = statuses.iter().find(|s| s.spec.id == auth.provider) {
                        out.push_str(&format!("auth: {}\n", doctor_auth_line(status)));
                    } else {
                        out.push_str(&format!("auth: unknown provider {}\n", auth.provider));
                    }
                }
                Err(error) => out.push_str(&format!("auth: error: {error}\n")),
            }
        } else {
            out.push_str("base url: static provider for this session\n");
        }
        if let Some(path) = tcode_core::auth::auth_file_path() {
            let state = if path.exists() { "present" } else { "missing" };
            out.push_str(&format!("auth file: {} ({state})\n", path.display()));
        }
        if let Some(dir) = tcode_core::auth::config_dir() {
            out.push_str(&format!("config dir: {}\n", dir.display()));
        }
        let snapshot = &self.catalog_snapshot;
        out.push_str(&format!(
            "catalog: {}\n",
            tcode_core::catalog_status_line(snapshot)
        ));
        if let Some(path) = snapshot.meta.cache_path.as_deref() {
            out.push_str(&format!("catalog cache: {path}\n"));
        }
        if snapshot.meta.overridden_models > 0 {
            out.push_str(&format!(
                "catalog overrides: {} model(s) from {}\n",
                snapshot.meta.overridden_models,
                snapshot.meta.override_files.join(", ")
            ));
        }
        if !snapshot.meta.errors.is_empty() {
            out.push_str(&format!(
                "catalog warnings: {}\n",
                snapshot.meta.errors.join("; ")
            ));
        }
        out.push_str(&format!(
            "session: {}\n",
            self.session_path.as_deref().unwrap_or("in-memory")
        ));
        out.trim_end().to_string()
    }

    pub(crate) fn context_text(&self) -> String {
        let model_window = self
            .catalog_model(&self.provider, &self.model)
            .map(|model| model.context_window as usize)
            .filter(|window| *window > 0);
        let window = if self.context_window_pinned {
            self.context_window
        } else {
            tcode_core::context_window_tokens(&self.provider, &self.model, None)
        };
        let threshold = tcode_core::compact_threshold_tokens(window, self.compact_threshold);
        let used = if window == 0 {
            0.0
        } else {
            self.usage.input as f64 / window as f64 * 100.0
        };
        let window_label = if window == 0 {
            "unknown".to_string()
        } else {
            match model_window {
                Some(model_window) if self.context_window_pinned && model_window != window => {
                    format!(
                        "{} configured · model {}",
                        tcode_core::token_label(window as u64),
                        tcode_core::token_label(model_window as u64)
                    )
                }
                _ => tcode_core::token_label(window as u64),
            }
        };
        format!(
            "context\n\
             window: {}\n\
             last request: {} in / {} out\n\
             used: {:.1}%\n\
             compact at: {} ({}%)\n\
             wall budget: {}\n\
             last compaction: {}\n\
             messages: {}\n\
             context files: /context files",
            window_label,
            tcode_core::token_label(self.usage.input),
            tcode_core::token_label(self.usage.output),
            used,
            if window == 0 {
                "n/a".to_string()
            } else {
                tcode_core::token_label(threshold as u64)
            },
            if window == 0 {
                0
            } else {
                (threshold as f64 / window as f64 * 100.0).round() as u32
            },
            self.max_wall_seconds
                .map(|seconds| format!("{seconds}s per run"))
                .unwrap_or_else(|| "none".to_string()),
            self.last_compaction
                .map(|(before, after)| format!(
                    "{} → {} tokens",
                    tcode_core::token_label(before as u64),
                    tcode_core::token_label(after as u64)
                ))
                .unwrap_or_else(|| "none".to_string()),
            self.message_count
        )
    }

    pub(crate) fn open_sessions_palette(&mut self) {
        if self.active {
            self.push_local("abort the active run first (Esc)");
            return;
        }
        let items = session_palette_items(self.session_path.as_deref());
        if items.is_empty() {
            let dir = session_dir(self.session_path.as_deref());
            self.push_local(&format!("no other sessions in {}", dir.display()));
            return;
        }
        self.palette = Some(Palette::new(PaletteKind::Sessions, "Sessions", items, 0));
        self.clear_input();
        self.dirty = true;
    }

    #[allow(clippy::too_many_arguments)]
    fn on_event_tool_finished(
        &mut self,
        call_id: Arc<str>,
        ok: bool,
        summary: String,
        duration_ms: u64,
        usage: Option<Usage>,
        ui: Option<ToolUi>,
        attachment_modalities: Vec<Modality>,
    ) {
        if let Some(usage) = usage {
            self.session_usage = add_usage(self.session_usage, usage);
        }
        self.message_count = self.message_count.saturating_add(1);
        let id = call_id.to_string();
        let Some(index) = self.tool_entries.iter().position(|tool| tool.id == id) else {
            self.ensure_blank();
            self.pending.push(TranscriptCell::Notice {
                text: if ok {
                    summary
                } else {
                    format!("tool error: {summary}")
                },
                style: if ok { theme::accent() } else { theme::error() },
                wrap: true,
            });
            self.files_stale = true;
            self.dirty = true;
            return;
        };
        self.tool_entries[index].result = Some(ToolResultInfo {
            ok,
            summary,
            duration_ms,
        });
        self.tool_entries[index].ui = ui;
        self.tool_entries[index].omitted_attachment =
            attachment_modalities.iter().copied().find(|modality| {
                tcode_core::supports_modality(&self.provider, &self.model, *modality) == Some(false)
            });
        if self.tool_entries.iter().all(|tool| tool.result.is_some()) {
            self.flush_tool_entries(false);
        }
        self.files_stale = true;
        self.dirty = true;
    }

    fn on_event_run_finished(&mut self, reason: RunEnd) {
        self.flush_tool_entries(true);
        self.drop_approvals(|pending| pending.prompt.source.is_some());
        self.active = false;
        self.started_at = None;
        self.state = if reason == RunEnd::Completed {
            "ready"
        } else {
            "stopped"
        };
        if !self.live.is_empty() || !self.live_reasoning.is_empty() {
            self.finalize_live(StopReason::Stop);
        }
        self.files_stale = true;
        self.tool_entries.clear();
        if self.mode_state.get() == ApprovalMode::Plan {
            let path = plan_file_path();
            if path.is_file() {
                self.open_plan_modal();
                self.quit_armed = false;
                self.arm_typing_guard();
                self.push_notice(
                    "plan ready for review — Enter approve · a annotate · r refine · d discard",
                );
            }
        }
        if reason == RunEnd::Completed && self.notify {
            let title = self
                .session_title
                .clone()
                .or_else(|| self.git.as_ref().map(|git| git.folder.clone()))
                .unwrap_or_else(|| "tcode".to_string());
            self.pending_notification = Some((title, "Complete".to_string()));
        }
        self.dirty = true;
    }

    fn on_event_goal_updated(&mut self, goal: Option<Goal>) {
        let previous_status = self.goal.as_ref().map(|goal| goal.status);
        let previous_id = self.goal.as_ref().map(|goal| goal.id.clone());
        let next_status = goal.as_ref().map(|goal| goal.status);
        self.goal = goal;
        if let Some(goal) = self.goal.as_ref() {
            if previous_status != next_status
                && matches!(
                    goal.status,
                    GoalStatus::Paused
                        | GoalStatus::Blocked
                        | GoalStatus::Complete
                        | GoalStatus::BudgetLimited
                )
            {
                self.push_notice(&format!(
                    "goal {}: {}",
                    goal.status.as_str(),
                    goal.objective.lines().next().unwrap_or("")
                ));
            }
        } else if previous_id.is_some() {
            self.push_notice("goal cleared");
        }
        self.dirty = true;
    }
}
