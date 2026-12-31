use crate::goal::Goal;
use crate::message::{Message, MessageKind, Role, Usage};
use crate::prompt::PromptSections;
use crate::tool::TodoItem;
use crate::util::{now_ms, truncate_bytes_with};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

/// Recent messages rendered immediately when a session opens.
pub const INITIAL_HISTORY_MESSAGES: usize = 120;
/// Approximate message count requested per backward history page.
pub const HISTORY_PAGE_MESSAGES: usize = 80;
/// Request id used for the initial history snapshot sent to a `/btw` modal.
pub const HISTORY_SNAPSHOT_REQUEST_ID: u64 = 0;

/// Cached listing metadata for one session log.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SessionMetadata {
    pub title: Option<String>,
    pub first_user: Option<String>,
    pub message_count: usize,
    /// Unix timestamp (seconds) of the last persisted session update.
    pub updated_at: u64,
}

/// One page of older conversation history from the active session branch.
#[derive(Debug, Clone)]
pub struct HistoryPage {
    pub messages: Vec<Message>,
    pub start_index: usize,
    pub end_index: usize,
    pub total: usize,
    pub has_more: bool,
}

/// Returns the first message index for a backward page of at most `limit`
/// messages ending at `end_index`, extended backward to a user-message
/// boundary so tool calls/results and turns are not split across pages.
pub fn history_page_start(messages: &[Message], end_index: usize, limit: usize) -> usize {
    let end = end_index.min(messages.len());
    let mut start = end.saturating_sub(limit);
    while start > 0 && messages[start].role != Role::User {
        start -= 1;
    }
    start
}

/// Advances a page end to the next user boundary so forward reloads never
/// split an assistant tool-call turn from its tool results. Boundaries that
/// already sit on a user message (or the end of the branch) stay unchanged.
fn page_end_boundary(messages: &[Message], end_index: usize) -> usize {
    let total = messages.len();
    let mut end = end_index.min(total);
    while end < total && messages[end].role != Role::User {
        end += 1;
    }
    end
}

/// In-memory fallback used when the active session has no backing file.
pub fn history_page_from_messages(
    messages: &[Message],
    end_index: usize,
    limit: usize,
) -> HistoryPage {
    let total = messages.len();
    if end_index > total {
        return HistoryPage {
            messages: Vec::new(),
            start_index: end_index,
            end_index,
            total,
            has_more: false,
        };
    }
    let requested_end = end_index;
    if requested_end == 0 || limit == 0 {
        return HistoryPage {
            messages: Vec::new(),
            start_index: requested_end,
            end_index: requested_end,
            total,
            has_more: requested_end > 0,
        };
    }
    let end = page_end_boundary(messages, requested_end);
    let start = history_page_start(messages, requested_end, limit);
    HistoryPage {
        messages: messages[start..end].to_vec(),
        start_index: start,
        end_index: end,
        total,
        has_more: start > 0,
    }
}

pub struct Session {
    path: PathBuf,
    file: File,
    /// Keeps the session locked for as long as it is open. On Windows the lock
    /// lives in a sidecar file because byte-range locks are mandatory and
    /// would block reads of the log itself.
    _lock: SessionLock,
    next_id: u64,
    leaf: Option<u64>,
    /// True once a `Leaf` record set or cleared the active leaf.
    leaf_set: bool,
    title: Option<String>,
    first_user: Option<String>,
    message_count: usize,
    tools: HashSet<String>,
    model: Option<String>,
    variant: Option<String>,
    prompt_baseline: Option<PromptSections>,
    prompt_sent: Option<PromptSections>,
    subagent_usage: Usage,
    total_usage: Usage,
    usage_recorded: bool,
    goal: Option<Goal>,
    goals: Vec<GoalMeta>,
    todos: Vec<TodoItem>,
    todo_records: Vec<TodoMeta>,
    index: SessionIndex,
    checkpoints: Vec<CheckpointMeta>,
    compaction_boundary: Option<usize>,
    recovery_notice: Option<String>,
    /// True when in-memory metadata changed since the sidecar was last written.
    /// Metadata mutations mark this instead of rewriting the whole sidecar on
    /// every todo/usage update; `sync()` and structural switches flush it.
    sidecar_dirty: bool,
}

/// Takes the exclusive advisory lock on a session file.
///
/// The lock lives on the open file description, and a child process forked by
/// a concurrent tool call inherits that description until it execs (CLOEXEC
/// fires at exec, not at fork). Reopening a session in the same process right
/// after closing it can therefore see a transient `WouldBlock` held by its own
/// child; retry briefly before reporting the session as busy.
fn try_lock_session(file: &File) -> Result<(), std::fs::TryLockError> {
    const ATTEMPTS: u32 = 20;
    const DELAY: std::time::Duration = std::time::Duration::from_millis(5);
    let mut attempt = 0;
    loop {
        match file.try_lock() {
            Ok(()) => return Ok(()),
            Err(std::fs::TryLockError::WouldBlock) if attempt + 1 < ATTEMPTS => {
                attempt += 1;
                std::thread::sleep(DELAY);
            }
            Err(error) => return Err(error),
        }
    }
}

/// Held for the lifetime of an open session to keep other processes out.
pub(super) struct SessionLock {
    _file: File,
}

/// Takes the exclusive session lock, failing with `WouldBlock` when another
/// process holds it.
///
/// Unix takes an advisory `flock` on the log itself. Windows byte-range locks
/// are mandatory, so locking the log would block every other read of it; the
/// lock lives beside the log as `<name>.lock` instead.
pub(super) fn acquire_session_lock(path: &Path) -> std::io::Result<SessionLock> {
    #[cfg(windows)]
    let file = crate::storage::open_private_lock(&path.with_extension("lock"))?;
    #[cfg(not(windows))]
    let file = File::open(path)?;
    if let Err(error) = try_lock_session(&file) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::WouldBlock,
            format!(
                "session is already open in another process: {} ({error})",
                path.display()
            ),
        ));
    }
    Ok(SessionLock { _file: file })
}

impl Session {
    /// Opens an existing append-only session or creates it with a meta line.
    pub fn open(path: impl AsRef<Path>) -> std::io::Result<(Self, Vec<Message>)> {
        let path = path.as_ref().to_path_buf();
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                let root = sessions_root();
                if !parent.exists() {
                    crate::storage::private_dir(parent)?;
                } else if parent.starts_with(&root) {
                    crate::storage::private_dir(&root)?;
                    crate::storage::private_dir(parent)?;
                }
            }
        }

        let mut file = crate::storage::open_private_append(&path)?;
        let lock = acquire_session_lock(&path)?;
        let file_len = std::fs::metadata(&path)?.len();
        let (scan, recovery_notice) = if file_len == 0 {
            (SessionScan::default(), None)
        } else {
            load_or_repair_scan(&path, &mut file)?
        };
        let mut needs_sidecar = !scan.sidecar_current;
        if std::fs::metadata(&path)?.len() == 0 {
            let meta = SessionRecord::Meta {
                version: 1,
                created_at: SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_secs(),
            };
            write_record(&mut file, &meta)?;
            needs_sidecar = true;
        }
        let (messages, compaction_boundary) = scan_active_state(&path, &scan)?;
        let first_user = scan
            .first_user
            .clone()
            .or_else(|| first_user_text(&messages))
            .or_else(|| first_user_from_log(&path, &scan));
        let message_count = messages.len();
        let goal = goal_at_leaf(&scan.goals, scan.leaf, &scan.index);
        let todos = todos_at_leaf(&scan.todos, scan.leaf, &scan.index);

        let mut session = Self {
            path,
            file,
            _lock: lock,
            next_id: scan.max_id + 1,
            leaf: scan.leaf,
            leaf_set: scan.leaf_set,
            title: scan.title.clone(),
            first_user,
            message_count,
            tools: scan.tools.clone(),
            model: scan.model.clone(),
            variant: scan.variant.clone(),
            prompt_baseline: scan.prompt_baseline,
            prompt_sent: scan.prompt_sent,
            subagent_usage: scan.subagent_usage,
            total_usage: scan.total_usage,
            usage_recorded: scan.usage_recorded,
            goal,
            goals: scan.goals,
            todos,
            todo_records: scan.todos,
            index: scan.index,
            checkpoints: scan.checkpoints,
            compaction_boundary,
            recovery_notice,
            sidecar_dirty: false,
        };
        if needs_sidecar {
            session.persist_sidecar()?;
        }
        Ok((session, messages))
    }

    /// Returns and clears any recovery notice produced while opening the
    /// session (for example after truncating a torn tail).
    pub fn take_recovery_notice(&mut self) -> Option<String> {
        self.recovery_notice.take()
    }

    /// Writes the rebuildable sidecar index next to the session log.
    ///
    /// The sidecar is only a cache: failures are ignored by callers and the
    /// next open falls back to scanning the append log.
    fn persist_sidecar(&mut self) -> std::io::Result<()> {
        self.file.flush()?;
        let file_len = self.file.metadata()?.len();
        let mut reader = File::open(&self.path)?;
        let (head_offset, head_len) = head_range(file_len);
        let head_hash = fingerprint_range(&mut reader, head_offset, head_len)?;
        let (tail_offset, tail_len) = tail_range(file_len);
        let tail_hash = fingerprint_range(&mut reader, tail_offset, tail_len)?;
        let mut entries: Vec<SidecarEntry> = self
            .index
            .by_id
            .iter()
            .map(|(&id, meta)| SidecarEntry {
                id,
                parent: meta.parent,
                offset: meta.offset,
                line_len: meta.line_len,
            })
            .collect();
        entries.sort_unstable_by_key(|entry| entry.id);
        let mut tools: Vec<String> = self.tools.iter().cloned().collect();
        tools.sort();
        let updated_at = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        let sidecar = SidecarIndex {
            version: SIDECAR_VERSION,
            file_len,
            head_len: head_len as u64,
            head_hash,
            tail_len: tail_len as u64,
            tail_hash,
            leaf: self.leaf,
            leaf_set: self.leaf_set,
            max_id: self.next_id.saturating_sub(1),
            title: self.title.clone(),
            first_user: self.first_user.clone(),
            message_count: self.message_count,
            updated_at,
            tools,
            model: self.model.clone(),
            variant: self.variant.clone(),
            prompt_baseline: self.prompt_baseline.clone(),
            prompt_sent: self.prompt_sent.clone(),
            subagent_usage: self.subagent_usage,
            total_usage: self.total_usage,
            usage_recorded: self.usage_recorded,
            checkpoints: self.checkpoints.clone(),
            goals: self.goals.clone(),
            todos: self.todo_records.clone(),
            entries,
        };
        let encoded = serde_json::to_vec(&sidecar)?;
        let target = sidecar_path(&self.path);
        let temp = target.with_extension(format!(
            "idx.tmp-{}-{}",
            std::process::id(),
            crate::storage::random_token()
        ));
        crate::storage::write_private_new_file(&temp, &encoded)?;
        if let Err(error) = std::fs::rename(&temp, &target) {
            let _ = std::fs::remove_file(&temp);
            crate::storage::write_private_file(&target, &encoded).map_err(|_| error)?;
        }
        append_catalog_record(
            &self.path,
            file_len,
            self.title.as_deref(),
            self.first_user.as_deref(),
            self.message_count,
            updated_at,
        )?;
        self.sidecar_dirty = false;
        Ok(())
    }

    /// Marks the sidecar stale without rewriting it. The next `sync()` or
    /// structural switch persists the accumulated metadata in one write.
    fn mark_sidecar_dirty(&mut self) {
        self.sidecar_dirty = true;
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Appends one record as a single newline-terminated write. Writes are
    /// ordered and flushed, but not fsynced: they protect against software
    /// crashes, not power loss.
    fn append_record<T: Serialize>(&mut self, record: &T) -> std::io::Result<()> {
        write_record(&mut self.file, record)
    }

    pub fn title(&self) -> Option<&str> {
        self.title.as_deref()
    }

    pub fn set_title(&mut self, title: &str) -> std::io::Result<()> {
        self.append_record(&SessionRecord::Title {
            title: title.to_string(),
        })?;
        self.title = Some(title.to_string());
        self.persist_sidecar()?;
        Ok(())
    }

    pub fn recorded_tools(&self) -> &HashSet<String> {
        &self.tools
    }

    pub fn goal(&self) -> Option<&Goal> {
        self.goal.as_ref()
    }

    pub fn todos(&self) -> &[TodoItem] {
        &self.todos
    }

    /// Persists a todo snapshot anchored to the active message leaf.
    pub fn record_todos(&mut self, todos: &[TodoItem]) -> std::io::Result<()> {
        if self.todos == todos {
            return Ok(());
        }
        let snapshot = todos.to_vec();
        self.append_record(&SessionRecord::Todo {
            anchor: self.leaf,
            todos: snapshot.clone(),
        })?;
        self.todo_records.push(TodoMeta {
            anchor: self.leaf,
            todos: snapshot.clone(),
        });
        self.todos = snapshot;
        self.mark_sidecar_dirty();
        Ok(())
    }

    /// Persists a goal snapshot anchored to the active message leaf, or clears
    /// it when `goal` is `None`.
    pub fn record_goal(&mut self, goal: Option<&Goal>) -> std::io::Result<()> {
        if self.goal.as_ref() == goal {
            return Ok(());
        }
        let snapshot = goal.cloned();
        self.append_record(&SessionRecord::Goal {
            anchor: self.leaf,
            goal: snapshot.clone(),
        })?;
        self.goals.push(GoalMeta {
            anchor: self.leaf,
            goal: snapshot.clone(),
        });
        self.goal = snapshot;
        self.mark_sidecar_dirty();
        Ok(())
    }

    pub fn recorded_model(&self) -> Option<&str> {
        self.model.as_deref()
    }

    pub fn recorded_variant(&self) -> Option<&str> {
        self.variant.as_deref()
    }

    /// Stable provider prompt-cache routing key for this session file.
    pub fn prompt_cache_key(&self) -> String {
        let hash = blake3::hash(self.path.to_string_lossy().as_bytes())
            .to_hex()
            .to_string();
        format!("tcode-{}", &hash[..32])
    }

    pub fn prompt_baseline(&self) -> Option<&PromptSections> {
        self.prompt_baseline.as_ref()
    }

    pub fn prompt_sent(&self) -> Option<&PromptSections> {
        self.prompt_sent.as_ref()
    }

    /// Persists the pinned system-prompt baseline (or clears it after
    /// compaction) so resumed sessions keep the same provider cache prefix.
    pub fn record_prompt_baseline(
        &mut self,
        sections: Option<PromptSections>,
    ) -> std::io::Result<()> {
        if self.prompt_baseline == sections {
            return Ok(());
        }
        let record = SessionRecord::PromptBaseline {
            sections: sections.clone(),
        };
        self.append_record(&record)?;
        self.prompt_baseline = sections;
        self.mark_sidecar_dirty();
        Ok(())
    }

    /// Persists the latest prompt sections already delivered to the model so
    /// resume does not re-send update messages that are already in history.
    pub fn record_prompt_sent(&mut self, sections: Option<PromptSections>) -> std::io::Result<()> {
        if self.prompt_sent == sections {
            return Ok(());
        }
        let record = SessionRecord::PromptSent {
            sections: sections.clone(),
        };
        self.append_record(&record)?;
        self.prompt_sent = sections;
        self.mark_sidecar_dirty();
        Ok(())
    }

    /// Adds child-agent usage delivered by background reports to the session
    /// accounting log so `/usage` and budget caps survive restart.
    pub fn record_subagent_usage(&mut self, usage: Usage) -> std::io::Result<()> {
        let record = SessionRecord::SubagentUsage { usage };
        self.append_record(&record)?;
        self.subagent_usage.merge(usage);
        self.total_usage.merge(usage);
        self.mark_sidecar_dirty();
        Ok(())
    }

    /// Appends a standalone usage increment (reviewer calls, compaction
    /// summaries) so totals survive compaction and restart.
    pub fn record_usage(&mut self, usage: Usage) -> std::io::Result<()> {
        if usage == Usage::default() {
            return Ok(());
        }
        let record = SessionRecord::Usage { usage };
        self.append_record(&record)?;
        self.total_usage.merge(usage);
        self.usage_recorded = true;
        self.mark_sidecar_dirty();
        Ok(())
    }

    pub fn total_usage(&self) -> Usage {
        self.total_usage
    }

    /// False for logs written before explicit `Usage` records existed; callers
    /// then fall back to summing the active branch's messages.
    pub fn has_usage_records(&self) -> bool {
        self.usage_recorded
    }

    pub fn subagent_usage(&self) -> Usage {
        self.subagent_usage
    }

    pub fn record_variant(&mut self, variant: Option<&str>) -> std::io::Result<()> {
        let record = SessionRecord::Variant {
            variant: variant.map(str::to_string),
        };
        self.append_record(&record)?;
        self.variant = variant.map(str::to_string);
        self.mark_sidecar_dirty();
        Ok(())
    }

    pub fn record_tool_change(
        &mut self,
        added: &[String],
        removed: &[String],
    ) -> std::io::Result<()> {
        if added.is_empty() && removed.is_empty() {
            return Ok(());
        }
        let record = SessionRecord::ToolSet {
            added: added.to_vec(),
            removed: removed.to_vec(),
        };
        self.append_record(&record)?;
        for name in removed {
            self.tools.remove(name);
        }
        for name in added {
            self.tools.insert(name.clone());
        }
        self.mark_sidecar_dirty();
        Ok(())
    }

    pub fn record_model(&mut self, model: &str) -> std::io::Result<()> {
        let record = SessionRecord::Model {
            model: model.to_string(),
        };
        self.append_record(&record)?;
        self.model = Some(model.to_string());
        self.mark_sidecar_dirty();
        Ok(())
    }

    /// Flushes the append log to disk. Called at turn boundaries so a crash
    /// loses at most the turn in flight; the sidecar index is refreshed too.
    pub fn sync(&mut self) -> std::io::Result<()> {
        self.file.flush()?;
        self.file.sync_data()?;
        if self.sidecar_dirty {
            self.persist_sidecar()?;
        }
        Ok(())
    }

    /// Reads a session without locking or writing to it. Used by pickers so
    /// listing sessions cannot collide with a session open elsewhere.
    pub fn peek(path: impl AsRef<Path>) -> std::io::Result<(Option<String>, Vec<Message>)> {
        let path = path.as_ref();
        let scan = load_scan(path)?;
        let messages = scan_active_messages(path, &scan)?;
        Ok((scan.title, messages))
    }

    /// Reads a session's title and first user message without loading the rest
    /// of the active branch. Used by session pickers that list many sessions.
    pub fn peek_summary(
        path: impl AsRef<Path>,
    ) -> std::io::Result<(Option<String>, Option<String>)> {
        let metadata = Self::peek_metadata(path)?;
        Ok((metadata.title, metadata.first_user))
    }

    /// Reads listing metadata without opening the session log when its
    /// sidecar is current. Falls back to scanning the log when the cache is
    /// missing or stale.
    pub fn peek_metadata(path: impl AsRef<Path>) -> std::io::Result<SessionMetadata> {
        let path = path.as_ref();
        let file_meta = std::fs::metadata(path)?;
        if let Some(metadata) = cached_session_metadata(path, file_meta.len()) {
            return Ok(metadata);
        }
        let scan = load_scan(path)?;
        let ids = active_path_ids(&scan)?;
        let mut first_user = scan.first_user.clone();
        if first_user.is_none() && !ids.is_empty() {
            let mut file = File::open(path)?;
            let mut fallback = None;
            for id in &ids {
                let meta = scan.index.get(*id).ok_or_else(|| {
                    std::io::Error::new(
                        std::io::ErrorKind::InvalidData,
                        "session index is missing an entry",
                    )
                })?;
                let message = read_entry_message(&mut file, meta)?;
                if message.role == Role::User {
                    let text = message.text();
                    if message.is_synthetic() {
                        fallback.get_or_insert(text);
                    } else {
                        first_user = Some(text);
                        break;
                    }
                }
            }
            if first_user.is_none() {
                first_user = first_user_from_log(path, &scan).or(fallback);
            }
        }
        Ok(SessionMetadata {
            title: scan.title,
            first_user,
            message_count: ids.len(),
            updated_at: file_mtime_secs(&file_meta),
        })
    }

    pub fn read_title(path: impl AsRef<Path>) -> std::io::Result<Option<String>> {
        let path = path.as_ref();
        if !path.exists() {
            return Ok(None);
        }
        let scan = load_scan(path)?;
        Ok(scan.title)
    }

    /// Reads a backward page of up to `limit` messages immediately before
    /// `end_index` on the active branch, using the append-log byte offsets so
    /// older history does not require re-parsing the whole session file.
    pub fn history_page(&self, end_index: usize, limit: usize) -> std::io::Result<HistoryPage> {
        let branch = match self.leaf {
            Some(leaf) => resolve_branch(leaf, &self.index, &self.checkpoints)
                .map(|(ids, _)| ids)
                .ok_or_else(|| {
                    std::io::Error::new(
                        std::io::ErrorKind::InvalidData,
                        format!("active leaf {leaf} has a broken parent chain"),
                    )
                })?,
            None => Vec::new(),
        };
        let total = branch.len();
        if end_index > total {
            return Ok(HistoryPage {
                messages: Vec::new(),
                start_index: end_index,
                end_index,
                total,
                has_more: false,
            });
        }
        let requested_end = end_index;
        if requested_end == 0 || limit == 0 {
            return Ok(HistoryPage {
                messages: Vec::new(),
                start_index: requested_end,
                end_index: requested_end,
                total,
                has_more: requested_end > 0,
            });
        }
        let mut file = File::open(&self.path)?;
        let mut end = requested_end;
        while end < total {
            let meta = self.index.get(branch[end]).ok_or_else(|| {
                std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "session index is missing an entry",
                )
            })?;
            let message = read_entry_message(&mut file, meta)?;
            if message.role == Role::User {
                break;
            }
            end += 1;
        }
        let mut start = requested_end.saturating_sub(limit);
        while start > 0 {
            let meta = self.index.get(branch[start]).ok_or_else(|| {
                std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "session index is missing an entry",
                )
            })?;
            let message = read_entry_message(&mut file, meta)?;
            if message.role == Role::User {
                break;
            }
            start -= 1;
        }
        let mut messages = Vec::with_capacity(end - start);
        let blob_dir = self.blob_dir();
        for &id in &branch[start..end] {
            let meta = self.index.get(id).ok_or_else(|| {
                std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "session index is missing an entry",
                )
            })?;
            messages.push(read_entry_message_hydrated(&mut file, meta, &blob_dir)?);
        }
        Ok(HistoryPage {
            messages,
            start_index: start,
            end_index: end,
            total,
            has_more: start > 0,
        })
    }

    pub fn blob_dir(&self) -> PathBuf {
        self.path.with_extension("blobs")
    }

    pub fn append(&mut self, message: &Message) -> std::io::Result<()> {
        self.append_timed(message, None)?;
        Ok(())
    }

    pub fn append_timed(
        &mut self,
        message: &Message,
        duration_ms: Option<u64>,
    ) -> std::io::Result<()> {
        self.append_entry(self.leaf, message, duration_ms)?;
        Ok(())
    }

    fn append_message_node(
        &mut self,
        parent: Option<u64>,
        message: &Message,
        duration_ms: Option<u64>,
    ) -> std::io::Result<u64> {
        let id = self.next_id;
        let record = SessionRecord::Message {
            id,
            parent,
            message: externalize_message_attachments(message, &self.blob_dir()),
            ts_ms: Some(now_ms()),
            duration_ms,
        };
        let offset = self.file.metadata()?.len();
        let encoded = encode_record(&record)?;
        self.file.write_all(&encoded)?;
        let line_len = encoded.len() as u64;
        self.index.insert(id, parent, offset, line_len);
        self.next_id += 1;
        self.mark_sidecar_dirty();
        Ok(id)
    }

    fn append_entry(
        &mut self,
        parent: Option<u64>,
        message: &Message,
        duration_ms: Option<u64>,
    ) -> std::io::Result<u64> {
        let id = self.append_message_node(parent, message, duration_ms)?;
        self.append_record(&SessionRecord::Leaf { id: Some(id) })?;
        self.leaf = Some(id);
        self.leaf_set = true;
        self.message_count += 1;
        if self.first_user.is_none() && message.role == Role::User && !message.is_synthetic() {
            let text = message.text();
            self.append_record(&SessionRecord::FirstUser { text: text.clone() })?;
            self.first_user = Some(text);
        }
        let usage = message_usage(message);
        if usage != Usage::default() {
            self.append_record(&SessionRecord::Usage { usage })?;
            self.total_usage.merge(usage);
            self.usage_recorded = true;
        }
        Ok(id)
    }

    /// Writes a compaction checkpoint without duplicating messages. The summary
    /// is a standalone message entry; a `Checkpoint` record says the active
    /// view starts at the summary and keeps the tail beginning at `kept_from`.
    /// The kept entries and the old branch stay untouched in the log.
    pub fn checkpoint(&mut self, summary: &str, kept_len: usize) -> std::io::Result<u64> {
        self.checkpoint_with_retained(summary, kept_len, &[])
    }

    /// Like [`Session::checkpoint`], additionally keeping selected messages from
    /// the summarized prefix verbatim between the summary and the kept tail.
    /// `retained_indices` are positions in the active branch before compaction.
    pub fn checkpoint_with_retained(
        &mut self,
        summary: &str,
        kept_len: usize,
        retained_indices: &[usize],
    ) -> std::io::Result<u64> {
        let active_ids = match self.leaf {
            Some(leaf) => resolve_branch(leaf, &self.index, &self.checkpoints)
                .map(|(ids, _)| ids)
                .ok_or_else(|| {
                    std::io::Error::new(
                        std::io::ErrorKind::InvalidData,
                        format!("active leaf {leaf} has a broken parent chain"),
                    )
                })?,
            None => Vec::new(),
        };
        if kept_len > active_ids.len() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!(
                    "cannot keep {kept_len} messages: active branch has {}",
                    active_ids.len()
                ),
            ));
        }
        let kept_start = active_ids.len() - kept_len;
        let mut retained_ids = Vec::new();
        for &index in retained_indices {
            if index >= kept_start {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    format!(
                        "retained message index {index} is not before the kept tail (start {kept_start})"
                    ),
                ));
            }
            let id = active_ids[index];
            if self
                .checkpoints
                .iter()
                .any(|checkpoint| checkpoint.summary_id == id)
            {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "cannot retain a summary message",
                ));
            }
            if !retained_ids.contains(&id) {
                retained_ids.push(id);
            }
        }
        let kept_from = if kept_len > 0 {
            let id = active_ids[kept_start];
            if self
                .checkpoints
                .iter()
                .any(|checkpoint| checkpoint.summary_id == id)
            {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "cannot anchor a checkpoint on a summary message",
                ));
            }
            Some(id)
        } else {
            None
        };
        let summary_id = self.append_message_node(
            None,
            &Message::synthetic_user(MessageKind::CompactionSummary, summary),
            None,
        )?;
        let compacted_len = kept_len + retained_ids.len() + 1;
        self.append_record(&SessionRecord::Checkpoint {
            summary_id,
            kept_from,
            retained_ids: retained_ids.clone(),
            compacted_len,
        })?;
        if kept_from.is_none() {
            self.append_record(&SessionRecord::Leaf {
                id: Some(summary_id),
            })?;
            self.leaf = Some(summary_id);
            self.leaf_set = true;
        }
        self.checkpoints.push(CheckpointMeta {
            summary_id,
            kept_from,
            retained_ids,
            compacted_len,
        });
        self.compaction_boundary = Some(compacted_len);
        self.message_count = compacted_len;
        self.persist_sidecar()?;
        Ok(summary_id)
    }

    /// Logical compacted view length, restored from checkpoint records so the
    /// anti-thrashing guard knows how many messages arrived since compaction.
    pub fn compaction_boundary(&self) -> Option<usize> {
        self.compaction_boundary
    }

    /// Records a compaction event in the log for offline analysis and resume
    /// diagnostics. It has no tree entry and does not affect the active branch.
    pub fn append_compaction(
        &mut self,
        reason: &str,
        tokens_before: usize,
        tokens_after: usize,
        kept: usize,
        fallback: bool,
    ) -> std::io::Result<()> {
        let record = SessionRecord::Compaction {
            reason: reason.to_string(),
            tokens_before,
            tokens_after,
            kept,
            ts_ms: now_ms(),
            fallback,
        };
        self.append_record(&record)?;
        self.mark_sidecar_dirty();
        Ok(())
    }

    /// Re-opens a session on a specific entry, writing a new active-leaf record.
    /// Appending afterwards creates a new branch from that entry.
    pub fn open_at(path: impl AsRef<Path>, leaf: u64) -> std::io::Result<(Self, Vec<Message>)> {
        let path = path.as_ref().to_path_buf();
        if !path.exists() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                format!("session does not exist: {}", path.display()),
            ));
        }
        let mut file = crate::storage::open_private_append(&path)?;
        let lock = acquire_session_lock(&path)?;
        let (scan, recovery_notice) = load_or_repair_scan(&path, &mut file)?;
        let (ids, compaction_boundary) = resolve_branch(leaf, &scan.index, &scan.checkpoints)
            .ok_or_else(|| {
                std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    format!("entry {leaf} not found or has a broken parent chain"),
                )
            })?;
        let messages = read_branch_messages(&path, &scan.index, &ids)?;
        let bytes = encode_record(&SessionRecord::Leaf { id: Some(leaf) })?;
        file.write_all(&bytes)?;
        file.flush()?;
        let first_user = scan
            .first_user
            .clone()
            .or_else(|| first_user_text(&messages))
            .or_else(|| first_user_from_log(&path, &scan));
        let message_count = messages.len();
        let goal = goal_at_leaf(&scan.goals, Some(leaf), &scan.index);
        let todos = todos_at_leaf(&scan.todos, Some(leaf), &scan.index);
        let mut session = Self {
            path,
            file,
            _lock: lock,
            next_id: scan.max_id + 1,
            leaf: Some(leaf),
            leaf_set: true,
            title: scan.title.clone(),
            first_user,
            message_count,
            tools: scan.tools.clone(),
            model: scan.model.clone(),
            variant: scan.variant.clone(),
            prompt_baseline: scan.prompt_baseline,
            prompt_sent: scan.prompt_sent,
            subagent_usage: scan.subagent_usage,
            total_usage: scan.total_usage,
            usage_recorded: scan.usage_recorded,
            goal,
            goals: scan.goals,
            todos,
            todo_records: scan.todos,
            index: scan.index,
            checkpoints: scan.checkpoints,
            compaction_boundary,
            recovery_notice,
            sidecar_dirty: false,
        };
        session.persist_sidecar()?;
        Ok((session, messages))
    }

    /// Renders a compact id/parent/role tree and marks the active leaf.
    pub fn tree(path: impl AsRef<Path>) -> std::io::Result<String> {
        let path = path.as_ref();
        let scan = load_scan(path)?;
        let mut entries: Vec<(u64, Option<u64>)> = scan
            .index
            .by_id
            .iter()
            .map(|(&id, meta)| (id, meta.parent))
            .collect();
        entries.sort_unstable_by_key(|(id, _)| *id);
        let mut children: HashMap<u64, usize> = HashMap::new();
        for (_, parent) in &entries {
            if let Some(parent) = parent {
                *children.entry(*parent).or_default() += 1;
            }
        }
        let mut file = File::open(path)?;
        let mut output = String::from("id\tparent\trole\tpreview\n");
        for (id, parent) in &entries {
            let meta = scan.index.get(*id).ok_or_else(|| {
                std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "session index is missing an entry",
                )
            })?;
            let message = read_entry_message(&mut file, meta)?;
            let role = format!("{:?}", message.role).to_lowercase();
            let text = message.text();
            let preview = text.lines().next().unwrap_or("");
            output.push_str(&format!(
                "{}\t{}\t{}\t{}\n",
                id,
                parent
                    .map(|parent| parent.to_string())
                    .unwrap_or_else(|| "-".to_string()),
                role,
                truncate_bytes_with(preview, 80, "...")
            ));
        }
        let leaves: Vec<u64> = entries
            .iter()
            .filter(|(id, _)| !children.contains_key(id))
            .map(|(id, _)| *id)
            .collect();
        output.push_str(&format!("leaves: {:?}; active: {:?}\n", leaves, scan.leaf));
        for checkpoint in &scan.checkpoints {
            output.push_str(&format!(
                "checkpoint: summary={} kept_from={} compacted_len={}\n",
                checkpoint.summary_id,
                checkpoint
                    .kept_from
                    .map(|id| id.to_string())
                    .unwrap_or_else(|| "-".to_string()),
                checkpoint.compacted_len
            ));
        }
        Ok(output)
    }

    /// Forks the exact root-to-entry path of an entry-ID session.
    pub fn fork_entry(
        source: impl AsRef<Path>,
        target: impl AsRef<Path>,
        entry: u64,
    ) -> std::io::Result<(Self, Vec<Message>)> {
        let source = source.as_ref();
        let target = target.as_ref();
        if source == target {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "source and target sessions must differ",
            ));
        }
        if !source.exists() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                format!("source session does not exist: {}", source.display()),
            ));
        }
        let scan = load_scan(source)?;
        let ids = resolve_branch(entry, &scan.index, &scan.checkpoints)
            .map(|(ids, _)| ids)
            .ok_or_else(|| {
                std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    format!("entry {entry} not found or has a broken parent chain"),
                )
            })?;
        let copied = read_branch_messages(source, &scan.index, &ids)?;
        let (mut session, existing) = Self::open(target)?;
        if !existing.is_empty() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::AlreadyExists,
                format!("target session is not empty: {}", target.display()),
            ));
        }
        for message in &copied {
            session.append(message)?;
        }
        session.copy_metadata_from(&scan)?;
        copy_referenced_blobs(
            &copied,
            &source.with_extension("blobs"),
            &session.blob_dir(),
        )?;
        Ok((session, copied))
    }

    /// Switches the active leaf on an already-open session and returns the
    /// messages on that branch. Used by the live host/TUI so `/leaf` does not
    /// try to acquire the session's own file lock.
    pub fn switch_leaf(&mut self, leaf: u64) -> std::io::Result<Vec<Message>> {
        let (ids, compaction_boundary) = resolve_branch(leaf, &self.index, &self.checkpoints)
            .ok_or_else(|| {
                std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    format!("entry {leaf} not found or has a broken parent chain"),
                )
            })?;
        let messages = read_branch_messages(&self.path, &self.index, &ids)?;
        self.append_record(&SessionRecord::Leaf { id: Some(leaf) })?;
        self.leaf = Some(leaf);
        self.leaf_set = true;
        self.compaction_boundary = compaction_boundary;
        self.first_user = first_user_text(&messages).or_else(|| self.first_user.clone());
        self.message_count = messages.len();
        self.goal = goal_at_leaf(&self.goals, Some(leaf), &self.index);
        self.todos = todos_at_leaf(&self.todo_records, Some(leaf), &self.index);
        self.persist_sidecar()?;
        Ok(messages)
    }

    /// Rewinds the active leaf so only the first `keep_len` visible messages
    /// remain, without creating a new session file or copying history. The
    /// previous branch stays in the append-only log and can be revisited with
    /// [`Session::switch_leaf`].
    pub fn rewind_leaf(&mut self, keep_len: usize) -> std::io::Result<Vec<Message>> {
        let active_ids = match self.leaf {
            Some(leaf) => resolve_branch(leaf, &self.index, &self.checkpoints)
                .map(|(ids, _)| ids)
                .ok_or_else(|| {
                    std::io::Error::new(
                        std::io::ErrorKind::InvalidData,
                        format!("active leaf {leaf} has a broken parent chain"),
                    )
                })?,
            None => Vec::new(),
        };
        if keep_len > active_ids.len() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!(
                    "cannot rewind to {keep_len} messages: active branch has {}",
                    active_ids.len()
                ),
            ));
        }
        let target_leaf = keep_len.checked_sub(1).map(|index| active_ids[index]);
        let (messages, boundary) = match target_leaf {
            Some(leaf) => {
                let (resolved, boundary) = resolve_branch(leaf, &self.index, &self.checkpoints)
                    .ok_or_else(|| {
                        std::io::Error::new(
                            std::io::ErrorKind::InvalidData,
                            format!("target leaf {leaf} has a broken parent chain"),
                        )
                    })?;
                if resolved != active_ids[..keep_len] {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::Unsupported,
                        "cannot rewind inside a compacted message prefix",
                    ));
                }
                let messages = read_branch_messages(&self.path, &self.index, &resolved)?;
                (messages, boundary)
            }
            None => (Vec::new(), None),
        };
        self.append_record(&SessionRecord::Leaf { id: target_leaf })?;
        self.leaf = target_leaf;
        self.leaf_set = true;
        self.compaction_boundary = boundary;
        self.message_count = messages.len();
        self.first_user = first_user_text(&messages);
        self.goal = goal_at_leaf(&self.goals, self.leaf, &self.index);
        self.todos = todos_at_leaf(&self.todo_records, self.leaf, &self.index);
        self.persist_sidecar()?;
        Ok(messages)
    }

    /// Creates a new session containing the first `at` messages of `source`
    /// (or all messages). The target must be new or contain only its meta line.
    pub fn fork(
        source: impl AsRef<Path>,
        target: impl AsRef<Path>,
        at: Option<usize>,
    ) -> std::io::Result<(Self, Vec<Message>)> {
        let source = source.as_ref();
        let target = target.as_ref();
        if source == target {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "source and target sessions must differ",
            ));
        }
        if !source.exists() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                format!("source session does not exist: {}", source.display()),
            ));
        }
        let scan = load_scan(source)?;
        let messages = scan_active_messages(source, &scan)?;
        let take = at.unwrap_or(messages.len());
        if take > messages.len() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!(
                    "cannot fork at {take}: source has {} messages",
                    messages.len()
                ),
            ));
        }
        let (mut session, existing) = Self::open(target)?;
        if !existing.is_empty() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::AlreadyExists,
                format!("target session is not empty: {}", target.display()),
            ));
        }
        let copied: Vec<Message> = messages.into_iter().take(take).collect();
        for message in &copied {
            session.append(message)?;
        }
        session.copy_metadata_from(&scan)?;
        copy_referenced_blobs(
            &copied,
            &source.with_extension("blobs"),
            &session.blob_dir(),
        )?;
        Ok((session, copied))
    }

    /// Removes content-addressed blobs not referenced by the supplied message view.
    pub fn gc_blobs(&self, messages: &[Message]) -> std::io::Result<usize> {
        let mut referenced = HashSet::new();
        collect_message_refs(messages, &mut referenced);
        self.remove_unreferenced(&referenced)
    }

    /// Removes blobs not referenced by any entry in the session file. This is
    /// the safe mode for tree sessions with sibling branches.
    pub fn gc_blobs_all(&self) -> std::io::Result<usize> {
        let mut referenced = HashSet::new();
        let mut file = File::open(&self.path)?;
        for meta in self.index.by_id.values() {
            let message = read_entry_message(&mut file, meta)?;
            collect_message_refs(std::slice::from_ref(&message), &mut referenced);
        }
        self.remove_unreferenced(&referenced)
    }

    fn copy_metadata_from(&mut self, scan: &SessionScan) -> std::io::Result<()> {
        if let Some(title) = scan.title.as_deref() {
            self.set_title(title)?;
        }
        if let Some(model) = scan.model.as_deref() {
            self.record_model(model)?;
        }
        if scan.variant.is_some() {
            self.record_variant(scan.variant.as_deref())?;
        }
        if !scan.tools.is_empty() {
            let mut added: Vec<String> = scan.tools.iter().cloned().collect();
            added.sort();
            self.record_tool_change(&added, &[])?;
        }
        if scan.subagent_usage != Usage::default() {
            self.record_subagent_usage(scan.subagent_usage)?;
        }
        if scan.prompt_baseline.is_some() {
            self.record_prompt_baseline(scan.prompt_baseline.clone())?;
        }
        if scan.prompt_sent.is_some() {
            self.record_prompt_sent(scan.prompt_sent.clone())?;
        }
        if let Some(goal) = goal_at_leaf(&scan.goals, scan.leaf, &scan.index) {
            self.record_goal(Some(&goal))?;
        }
        let todos = todos_at_leaf(&scan.todos, scan.leaf, &scan.index);
        if !todos.is_empty() {
            self.record_todos(&todos)?;
        }
        Ok(())
    }

    fn remove_unreferenced(&self, referenced: &HashSet<String>) -> std::io::Result<usize> {
        let dir = self.blob_dir();
        if !dir.exists() {
            return Ok(0);
        }
        let mut removed = 0;
        for entry in std::fs::read_dir(&dir)? {
            let entry = entry?;
            if !entry.file_type()?.is_file() {
                continue;
            }
            let name = entry.file_name();
            let Some(name) = name.to_str() else {
                continue;
            };
            if is_blob_hash(name) && !referenced.contains(name) {
                std::fs::remove_file(entry.path())?;
                removed += 1;
            }
        }
        Ok(removed)
    }
}

mod blobs;
mod branch;
mod catalog;
mod cleanup;
mod index;
mod paths;
mod records;
pub use blobs::copy_referenced_blobs;
use blobs::*;
use branch::*;
use catalog::*;
pub use catalog::{read_session_catalog, SessionCatalogEntry};
pub use cleanup::{
    cleanup_sessions, cleanup_sessions_at, remove_session, remove_session_files,
    SessionCleanupOptions, SessionCleanupReport, EMPTY_SESSION_MAX_BYTES,
};
pub use index::sidecar_path;
use index::*;
pub use paths::{
    latest_session, new_session_path, new_session_path_in, new_sessionless_dir,
    project_session_dir, sessionless_root, sessions_root, SESSIONLESS_DIR, SESSION_DIR_ENV,
};
#[cfg(test)]
use paths::{project_dir_name, sessions_root_from};
use records::*;

#[cfg(test)]
mod tests;
