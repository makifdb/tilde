use crate::goal::Goal;
use crate::message::{Message, MessageKind, Role, Usage};
use crate::prompt::PromptSections;
use crate::tool::TodoItem;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::fs::{File, OpenOptions};
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

/// Serializes one session record as a newline-terminated buffer so an append
/// can be issued as a single write.
fn encode_record<T: Serialize>(record: &T) -> std::io::Result<Vec<u8>> {
    let mut bytes = serde_json::to_vec(record)?;
    bytes.push(b'\n');
    Ok(bytes)
}

fn write_record<W: std::io::Write>(file: &mut W, record: &impl Serialize) -> std::io::Result<()> {
    let bytes = encode_record(record)?;
    file.write_all(&bytes)?;
    file.flush()
}

fn is_false(value: &bool) -> bool {
    !*value
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum SessionRecord {
    Meta {
        version: u32,
        created_at: u64,
    },
    Message {
        id: u64,
        parent: Option<u64>,
        message: Message,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        ts_ms: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        duration_ms: Option<u64>,
    },
    Leaf {
        id: u64,
    },
    Title {
        title: String,
    },
    ToolSet {
        added: Vec<String>,
        removed: Vec<String>,
    },
    Model {
        model: String,
    },
    Variant {
        variant: Option<String>,
    },
    /// Pinned system-prompt sections reused as the provider cache prefix.
    /// `None` clears the pin (after compaction).
    PromptBaseline {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        sections: Option<PromptSections>,
    },
    /// Latest prompt sections already delivered to the model; resume compares
    /// current sections against this to avoid duplicating prompt updates.
    PromptSent {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        sections: Option<PromptSections>,
    },
    SubagentUsage {
        usage: Usage,
    },
    /// Cumulative usage increment appended alongside the entry that incurred
    /// it (assistant turn, tool result, reviewer call, compaction summary).
    Usage {
        usage: Usage,
    },
    FirstUser {
        text: String,
    },
    Compaction {
        reason: String,
        tokens_before: usize,
        tokens_after: usize,
        kept: usize,
        ts_ms: u64,
        #[serde(default, skip_serializing_if = "is_false")]
        fallback: bool,
    },
    Checkpoint {
        summary_id: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        kept_from: Option<u64>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        retained_ids: Vec<u64>,
        compacted_len: usize,
    },
    /// Goal snapshot anchored to the active message leaf. `goal: None` clears
    /// the goal. Records survive branching and are resolved against the active
    /// leaf's ancestor chain.
    Goal {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        anchor: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        goal: Option<Goal>,
    },
    Todo {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        anchor: Option<u64>,
        #[serde(default)]
        todos: Vec<TodoItem>,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct GoalMeta {
    #[serde(default)]
    anchor: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    goal: Option<Goal>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct TodoMeta {
    #[serde(default)]
    anchor: Option<u64>,
    #[serde(default)]
    todos: Vec<TodoItem>,
}

#[derive(Debug, Clone)]
struct EntryMeta {
    parent: Option<u64>,
    offset: u64,
    line_len: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct CheckpointMeta {
    summary_id: u64,
    #[serde(default)]
    kept_from: Option<u64>,
    #[serde(default)]
    retained_ids: Vec<u64>,
    compacted_len: usize,
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
#[allow(dead_code)]
enum IndexRecord {
    Meta {
        #[serde(default)]
        version: Option<u32>,
    },
    Message {
        id: u64,
        parent: Option<u64>,
    },
    Leaf {
        id: u64,
    },
    Title {
        title: String,
    },
    ToolSet {
        added: Vec<String>,
        removed: Vec<String>,
    },
    Model {
        model: String,
    },
    Variant {
        variant: Option<String>,
    },
    PromptBaseline {
        #[serde(default)]
        sections: Option<PromptSections>,
    },
    PromptSent {
        #[serde(default)]
        sections: Option<PromptSections>,
    },
    SubagentUsage {
        usage: Usage,
    },
    Usage {
        usage: Usage,
    },
    FirstUser {
        text: String,
    },
    Compaction {
        #[allow(dead_code)]
        reason: String,
        #[allow(dead_code)]
        tokens_before: usize,
        #[allow(dead_code)]
        tokens_after: usize,
        #[allow(dead_code)]
        kept: usize,
        #[allow(dead_code)]
        ts_ms: u64,
        #[serde(default)]
        #[allow(dead_code)]
        fallback: bool,
    },
    Checkpoint {
        summary_id: u64,
        #[serde(default)]
        kept_from: Option<u64>,
        #[serde(default)]
        #[allow(dead_code)]
        retained_ids: Vec<u64>,
        compacted_len: usize,
    },
    Goal {
        #[serde(default)]
        anchor: Option<u64>,
        #[serde(default)]
        goal: Option<Goal>,
    },
    Todo {
        #[serde(default)]
        anchor: Option<u64>,
        #[serde(default)]
        todos: Vec<TodoItem>,
    },
}

#[derive(Default)]
struct SessionScan {
    index: SessionIndex,
    leaf: Option<u64>,
    max_id: u64,
    title: Option<String>,
    tools: HashSet<String>,
    model: Option<String>,
    variant: Option<String>,
    prompt_baseline: Option<PromptSections>,
    prompt_sent: Option<PromptSections>,
    subagent_usage: Usage,
    /// Cumulative usage over the whole log, surviving compaction and resume.
    total_usage: Usage,
    /// True once the log carries explicit `Usage` records (new-format session).
    usage_recorded: bool,
    first_user: Option<String>,
    checkpoints: Vec<CheckpointMeta>,
    goals: Vec<GoalMeta>,
    todos: Vec<TodoMeta>,
    /// Set when the log ends in a malformed or unterminated record.
    torn_tail: Option<TornTail>,
    /// True when the sidecar already covered the exact current file state.
    sidecar_current: bool,
}

#[derive(Debug, Clone, Copy)]
struct TornTail {
    offset: u64,
    bytes: u64,
}

const SIDECAR_VERSION: u32 = 9;
const SIDECAR_FINGERPRINT_BYTES: usize = 256;

#[derive(Debug, Serialize, Deserialize)]
struct SidecarIndex {
    version: u32,
    file_len: u64,
    head_len: u64,
    head_hash: String,
    tail_len: u64,
    tail_hash: String,
    leaf: Option<u64>,
    max_id: u64,
    title: Option<String>,
    #[serde(default)]
    first_user: Option<String>,
    #[serde(default)]
    message_count: usize,
    #[serde(default)]
    updated_at: u64,
    tools: Vec<String>,
    model: Option<String>,
    variant: Option<String>,
    #[serde(default)]
    prompt_baseline: Option<PromptSections>,
    #[serde(default)]
    prompt_sent: Option<PromptSections>,
    subagent_usage: Usage,
    #[serde(default)]
    total_usage: Usage,
    #[serde(default)]
    usage_recorded: bool,
    #[serde(default)]
    checkpoints: Vec<CheckpointMeta>,
    #[serde(default)]
    goals: Vec<GoalMeta>,
    #[serde(default)]
    todos: Vec<TodoMeta>,
    entries: Vec<SidecarEntry>,
}

#[derive(Debug, Serialize, Deserialize)]
struct SidecarEntry {
    id: u64,
    parent: Option<u64>,
    offset: u64,
    line_len: u64,
}

/// Path of the rebuildable sidecar index for a session log.
pub fn sidecar_path(path: &Path) -> PathBuf {
    path.with_extension("idx")
}

const SESSION_CATALOG_FILE: &str = ".tcode-session-catalog";

#[derive(Debug, Serialize, Deserialize)]
struct CatalogRecord {
    name: String,
    file_len: u64,
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    first_user: Option<String>,
    #[serde(default)]
    message_count: usize,
    #[serde(default)]
    updated_at: u64,
}

/// Latest catalog metadata for one session file name in a directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionCatalogEntry {
    pub file_len: u64,
    pub metadata: SessionMetadata,
}

/// Reads the append-only per-directory metadata catalog written alongside
/// session logs. Later records replace earlier ones; missing or malformed logs
/// simply produce an empty/partial map so callers can fall back to sidecars.
pub fn read_session_catalog(dir: &Path) -> HashMap<String, SessionCatalogEntry> {
    let mut entries = HashMap::new();
    read_catalog_file(&dir.join(SESSION_CATALOG_FILE), &mut entries);
    entries
}

fn read_catalog_file(path: &Path, entries: &mut HashMap<String, SessionCatalogEntry>) {
    let Ok(file) = File::open(path) else {
        return;
    };
    let mut reader = BufReader::new(file);
    let mut line = String::new();
    loop {
        line.clear();
        match reader.read_line(&mut line) {
            Ok(0) | Err(_) => break,
            Ok(_) => {}
        }
        if line.trim().is_empty() {
            continue;
        }
        let Ok(record) = serde_json::from_str::<CatalogRecord>(&line) else {
            continue;
        };
        entries.insert(
            record.name,
            SessionCatalogEntry {
                file_len: record.file_len,
                metadata: SessionMetadata {
                    title: record.title,
                    first_user: record.first_user,
                    message_count: record.message_count,
                    updated_at: record.updated_at,
                },
            },
        );
    }
}

fn append_catalog_record(
    path: &Path,
    file_len: u64,
    title: Option<&str>,
    first_user: Option<&str>,
    message_count: usize,
    updated_at: u64,
) -> std::io::Result<()> {
    let (Some(dir), Some(name)) = (
        path.parent(),
        path.file_name().and_then(|name| name.to_str()),
    ) else {
        return Ok(());
    };
    let record = CatalogRecord {
        name: name.to_string(),
        file_len,
        title: title.map(str::to_string),
        first_user: first_user.map(str::to_string),
        message_count,
        updated_at,
    };
    let mut encoded = serde_json::to_vec(&record)?;
    encoded.push(b'\n');
    let mut file = crate::storage::open_private_append(&dir.join(SESSION_CATALOG_FILE))?;
    file.write_all(&encoded)?;
    file.flush()
}

fn append_catalog_removal(path: &Path) {
    let _ = append_catalog_record(path, u64::MAX, None, None, 0, 0);
}

/// Removes a session log and its rebuildable sidecar index.
///
/// Missing files are ignored; the first removal error, if any, is returned.
pub fn remove_session_files(path: &Path) -> std::io::Result<()> {
    let mut first_error = None;
    for file in [path.to_path_buf(), sidecar_path(path)] {
        match std::fs::remove_file(&file) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                first_error.get_or_insert(error);
            }
        }
    }
    match first_error {
        Some(error) => Err(error),
        None => Ok(()),
    }
}

/// Deletes a session log plus its derived sidecar, blob store, and undo snapshots.
///
/// Refuses to remove a session currently held open by another process.
pub fn remove_session(path: impl AsRef<Path>) -> std::io::Result<()> {
    let path = path.as_ref();
    if !path.exists() {
        return Ok(());
    }
    let file = OpenOptions::new().append(true).open(path)?;
    if let Err(error) = file.try_lock() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::WouldBlock,
            format!(
                "session is already open in another process: {} ({error})",
                path.display()
            ),
        ));
    }
    drop(file);
    remove_session_files(path)?;
    append_catalog_removal(path);
    let _ = std::fs::remove_dir_all(path.with_extension("blobs"));
    if let (Some(parent), Some(stem)) = (
        path.parent(),
        path.file_stem().and_then(|stem| stem.to_str()),
    ) {
        let prefix = format!("{stem}.undo-");
        if let Ok(entries) = std::fs::read_dir(parent) {
            for entry in entries.flatten() {
                if entry
                    .file_name()
                    .to_string_lossy()
                    .starts_with(prefix.as_str())
                {
                    let _ = std::fs::remove_dir_all(entry.path());
                }
            }
        }
    }
    Ok(())
}

/// Options for pruning saved session logs and unreferenced blobs.
#[derive(Debug, Clone, Copy)]
pub struct SessionCleanupOptions {
    /// Delete candidates; false is a dry run that only counts them.
    pub apply: bool,
    /// Delete any session whose log has not changed for this many days.
    pub max_age_days: u64,
    /// Delete message-less session logs older than this many hours.
    pub empty_age_hours: u64,
    /// Shorter retention for project buckets named `tmp-*` (test/smoke runs).
    pub tmp_age_hours: u64,
}

impl Default for SessionCleanupOptions {
    fn default() -> Self {
        Self {
            apply: false,
            max_age_days: 30,
            empty_age_hours: 24,
            tmp_age_hours: 24,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SessionCleanupReport {
    pub scanned_sessions: usize,
    pub sessions_removed: usize,
    pub empty_sessions_removed: usize,
    pub expired_sessions_removed: usize,
    pub skipped_active: usize,
    pub blobs_removed: usize,
    pub derived_removed: usize,
    pub project_dirs_removed: usize,
    pub bytes_reclaimed: u64,
}

/// Prunes old and message-less sessions across every project bucket under the
/// user's sessions root. Kept sessions get unreferenced blobs swept when
/// `apply` is true. Active locked sessions are always left alone.
pub fn cleanup_sessions(options: SessionCleanupOptions) -> std::io::Result<SessionCleanupReport> {
    cleanup_sessions_at(&sessions_root(), options)
}

/// Same as [`cleanup_sessions`] against an explicit sessions root.
pub fn cleanup_sessions_at(
    root: &Path,
    options: SessionCleanupOptions,
) -> std::io::Result<SessionCleanupReport> {
    let mut report = SessionCleanupReport::default();
    if !root.exists() {
        return Ok(report);
    }
    let now = SystemTime::now();
    let mut buckets: Vec<PathBuf> = std::fs::read_dir(root)?
        .filter_map(Result::ok)
        .filter(|entry| entry.file_type().map(|kind| kind.is_dir()).unwrap_or(false))
        .map(|entry| entry.path())
        .filter(|path| path.file_name().and_then(|name| name.to_str()) != Some(SESSIONLESS_DIR))
        .collect();
    buckets.sort();
    for bucket in buckets {
        let bucket_name = bucket
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("")
            .to_string();
        let tmp_bucket = bucket_name.starts_with("tmp-");
        let entries: Vec<PathBuf> = std::fs::read_dir(&bucket)?
            .filter_map(Result::ok)
            .map(|entry| entry.path())
            .collect();
        let mut session_paths: Vec<PathBuf> = entries
            .iter()
            .filter(|path| path.extension().and_then(|ext| ext.to_str()) == Some("jsonl"))
            .cloned()
            .collect();
        session_paths.sort();
        for path in session_paths {
            report.scanned_sessions += 1;
            let meta = match std::fs::metadata(&path) {
                Ok(meta) => meta,
                Err(_) => continue,
            };
            let modified = meta.modified().unwrap_or(now);
            let age = now.duration_since(modified).unwrap_or_default().as_secs();
            let empty = meta.len() <= EMPTY_SESSION_MAX_BYTES && !log_has_message_record(&path)?;
            let stale_empty = empty && age >= options.empty_age_hours.saturating_mul(3_600);
            let expired = age >= options.max_age_days.saturating_mul(86_400)
                || (tmp_bucket && age >= options.tmp_age_hours.saturating_mul(3_600));
            if !stale_empty && !expired {
                if options.apply {
                    let _ = sweep_kept_session_blobs(&path, &mut report);
                }
                continue;
            }
            if !session_lock_available(&path)? {
                report.skipped_active += 1;
                continue;
            }
            let bytes = session_storage_bytes(&path);
            if stale_empty {
                report.empty_sessions_removed += 1;
            } else {
                report.expired_sessions_removed += 1;
            }
            report.sessions_removed += 1;
            report.bytes_reclaimed += bytes;
            if !options.apply {
                continue;
            }
            match remove_session(&path) {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    report.sessions_removed -= 1;
                    if stale_empty {
                        report.empty_sessions_removed -= 1;
                    } else {
                        report.expired_sessions_removed -= 1;
                    }
                    report.bytes_reclaimed -= bytes;
                    report.skipped_active += 1;
                }
                Err(error) => return Err(error),
            }
        }
        // Remove derived files whose session log is gone.
        if let Ok(entries) = std::fs::read_dir(&bucket) {
            for entry in entries.flatten() {
                let path = entry.path();
                let file_name = path
                    .file_name()
                    .and_then(|name| name.to_str())
                    .unwrap_or("")
                    .to_string();
                let orphan = if file_name.ends_with(".idx") || file_name.ends_with(".blobs") {
                    let log = path.with_extension("jsonl");
                    !log.exists()
                } else if let Some(position) = file_name.find(".undo-") {
                    let log = bucket.join(format!("{}.jsonl", &file_name[..position]));
                    !log.exists()
                } else {
                    false
                };
                if !orphan {
                    continue;
                }
                let bytes = path_bytes(&path);
                if options.apply {
                    let removed = if path.is_dir() {
                        std::fs::remove_dir_all(&path).is_ok()
                    } else {
                        std::fs::remove_file(&path).is_ok()
                    };
                    if removed {
                        report.derived_removed += 1;
                        report.bytes_reclaimed += bytes;
                    }
                }
            }
        }
        if options.apply && prune_empty_bucket(&bucket)? {
            report.project_dirs_removed += 1;
        }
    }
    cleanup_sessionless_at(&root.join(SESSIONLESS_DIR), options, &mut report)?;
    Ok(report)
}

/// Sessionless runs keep blobs/undo under `<sessions>/sessionless/<run>/` and
/// remove that directory on exit. Directories left behind by a killed process
/// age out through the same preview/apply cleanup path.
fn cleanup_sessionless_at(
    dir: &Path,
    options: SessionCleanupOptions,
    report: &mut SessionCleanupReport,
) -> std::io::Result<()> {
    if !dir.is_dir() {
        return Ok(());
    }
    let now = SystemTime::now();
    for entry in std::fs::read_dir(dir)?.flatten() {
        let path = entry.path();
        if !entry.file_type().map(|kind| kind.is_dir()).unwrap_or(false) {
            continue;
        }
        let modified = entry
            .metadata()
            .ok()
            .and_then(|meta| meta.modified().ok())
            .unwrap_or(now);
        let age = now.duration_since(modified).unwrap_or_default().as_secs();
        let stale = age >= options.empty_age_hours.saturating_mul(3_600)
            || age >= options.max_age_days.saturating_mul(86_400);
        if !stale {
            continue;
        }
        let bytes = path_bytes(&path);
        report.derived_removed += 1;
        report.bytes_reclaimed += bytes;
        if options.apply && std::fs::remove_dir_all(&path).is_err() {
            report.derived_removed -= 1;
            report.bytes_reclaimed -= bytes;
        }
    }
    if options.apply && dir.is_dir() && std::fs::read_dir(dir)?.next().is_none() {
        let _ = std::fs::remove_dir(dir);
    }
    Ok(())
}

fn log_has_message_record(path: &Path) -> std::io::Result<bool> {
    let file = File::open(path)?;
    let reader = BufReader::new(file);
    for line in reader.lines() {
        let line = line?;
        if line.trim().is_empty() {
            continue;
        }
        if matches!(
            serde_json::from_str::<IndexRecord>(&line),
            Ok(IndexRecord::Message { .. })
        ) {
            return Ok(true);
        }
    }
    Ok(false)
}

fn session_lock_available(path: &Path) -> std::io::Result<bool> {
    let file = OpenOptions::new().append(true).open(path)?;
    Ok(file.try_lock().is_ok())
}

fn sweep_kept_session_blobs(path: &Path, report: &mut SessionCleanupReport) -> std::io::Result<()> {
    let (session, _) = Session::open(path)?;
    report.blobs_removed += session.gc_blobs_all()?;
    Ok(())
}

fn path_bytes(path: &Path) -> u64 {
    let Ok(meta) = std::fs::symlink_metadata(path) else {
        return 0;
    };
    if meta.is_file() {
        return meta.len();
    }
    if !meta.is_dir() {
        return 0;
    }
    std::fs::read_dir(path)
        .map(|entries| {
            entries
                .flatten()
                .map(|entry| path_bytes(&entry.path()))
                .sum()
        })
        .unwrap_or(0)
}

fn session_storage_bytes(path: &Path) -> u64 {
    let mut total = path_bytes(path)
        + path_bytes(&sidecar_path(path))
        + path_bytes(&path.with_extension("blobs"));
    if let (Some(parent), Some(stem)) = (
        path.parent(),
        path.file_stem().and_then(|stem| stem.to_str()),
    ) {
        let prefix = format!("{stem}.undo-");
        if let Ok(entries) = std::fs::read_dir(parent) {
            for entry in entries.flatten() {
                if entry.file_name().to_string_lossy().starts_with(&prefix) {
                    total += path_bytes(&entry.path());
                }
            }
        }
    }
    total
}

fn prune_empty_bucket(bucket: &Path) -> std::io::Result<bool> {
    let catalog = bucket.join(SESSION_CATALOG_FILE);
    let mut leftover = 0usize;
    for entry in std::fs::read_dir(bucket)? {
        let entry = entry?;
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name == SESSION_CATALOG_FILE {
            continue;
        }
        leftover += 1;
    }
    if leftover > 0 {
        return Ok(false);
    }
    if catalog.exists() {
        std::fs::remove_file(catalog)?;
    }
    std::fs::remove_dir(bucket)?;
    Ok(true)
}

fn fingerprint_range(file: &mut File, offset: u64, len: usize) -> std::io::Result<String> {
    if len == 0 {
        return Ok(blake3::hash(&[]).to_hex().to_string());
    }
    file.seek(SeekFrom::Start(offset))?;
    let mut buffer = vec![0u8; len];
    file.read_exact(&mut buffer)?;
    Ok(blake3::hash(&buffer).to_hex().to_string())
}

fn head_range(file_len: u64) -> (u64, usize) {
    let len = file_len.min(SIDECAR_FINGERPRINT_BYTES as u64) as usize;
    (0, len)
}

fn tail_range(file_len: u64) -> (u64, usize) {
    let len = file_len.min(SIDECAR_FINGERPRINT_BYTES as u64) as usize;
    (file_len.saturating_sub(len as u64), len)
}

fn apply_index_record(
    scan: &mut SessionScan,
    ids: &mut HashSet<u64>,
    record: IndexRecord,
    offset: u64,
    line_len: u64,
) -> std::io::Result<()> {
    match record {
        IndexRecord::Meta { .. } => {}
        IndexRecord::Message { id, parent } => {
            if id == 0 {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "session entry id must be greater than 0",
                ));
            }
            if !ids.insert(id) {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    format!("duplicate session entry id {id}"),
                ));
            }
            scan.max_id = scan.max_id.max(id);
            scan.index.insert(id, parent, offset, line_len);
        }
        IndexRecord::Leaf { id } => scan.leaf = Some(id),
        IndexRecord::Title { title } => scan.title = Some(title),
        IndexRecord::ToolSet { added, removed } => {
            for name in removed {
                scan.tools.remove(&name);
            }
            for name in added {
                scan.tools.insert(name);
            }
        }
        IndexRecord::Model { model } => scan.model = Some(model),
        IndexRecord::Variant { variant } => scan.variant = variant,
        IndexRecord::PromptBaseline { sections } => scan.prompt_baseline = sections,
        IndexRecord::PromptSent { sections } => scan.prompt_sent = sections,
        IndexRecord::SubagentUsage { usage } => {
            scan.subagent_usage.merge(usage);
            scan.total_usage.merge(usage);
        }
        IndexRecord::Usage { usage } => {
            scan.total_usage.merge(usage);
            scan.usage_recorded = true;
        }
        IndexRecord::FirstUser { text } => scan.first_user = Some(text),
        IndexRecord::Compaction { .. } => {}
        IndexRecord::Checkpoint {
            summary_id,
            kept_from,
            retained_ids,
            compacted_len,
        } => scan.checkpoints.push(CheckpointMeta {
            summary_id,
            kept_from,
            retained_ids,
            compacted_len,
        }),
        IndexRecord::Goal { anchor, goal } => scan.goals.push(GoalMeta { anchor, goal }),
        IndexRecord::Todo { anchor, todos } => scan.todos.push(TodoMeta { anchor, todos }),
    }
    Ok(())
}

fn scan_from_sidecar(sidecar: SidecarIndex) -> Option<SessionScan> {
    let mut ids = HashSet::with_capacity(sidecar.entries.len());
    let mut index = SessionIndex {
        by_id: HashMap::with_capacity(sidecar.entries.len()),
    };
    let mut max_id = 0u64;
    for entry in sidecar.entries {
        if entry.id == 0 || !ids.insert(entry.id) {
            return None;
        }
        max_id = max_id.max(entry.id);
        index.by_id.insert(
            entry.id,
            EntryMeta {
                parent: entry.parent,
                offset: entry.offset,
                line_len: entry.line_len,
            },
        );
    }
    if max_id != sidecar.max_id {
        return None;
    }
    if let Some(leaf) = sidecar.leaf {
        if !index.by_id.contains_key(&leaf) {
            return None;
        }
    }
    Some(SessionScan {
        index,
        leaf: sidecar.leaf,
        max_id,
        title: sidecar.title,
        tools: sidecar.tools.into_iter().collect(),
        model: sidecar.model,
        variant: sidecar.variant,
        prompt_baseline: sidecar.prompt_baseline,
        prompt_sent: sidecar.prompt_sent,
        subagent_usage: sidecar.subagent_usage,
        total_usage: sidecar.total_usage,
        usage_recorded: sidecar.usage_recorded,
        first_user: sidecar.first_user,
        checkpoints: sidecar.checkpoints,
        goals: sidecar.goals,
        todos: sidecar.todos,
        torn_tail: None,
        sidecar_current: true,
    })
}

fn try_load_sidecar(path: &Path, file_len: u64) -> std::io::Result<Option<SessionScan>> {
    let bytes = match std::fs::read(sidecar_path(path)) {
        Ok(bytes) => bytes,
        Err(_) => return Ok(None),
    };
    let sidecar: SidecarIndex = match serde_json::from_slice(&bytes) {
        Ok(sidecar) => sidecar,
        Err(_) => return Ok(None),
    };
    if sidecar.version != SIDECAR_VERSION || sidecar.file_len > file_len {
        return Ok(None);
    }
    let expected_head_len = head_range(sidecar.file_len).1 as u64;
    if sidecar.head_len != expected_head_len {
        return Ok(None);
    }
    let mut file = match File::open(path) {
        Ok(file) => file,
        Err(_) => return Ok(None),
    };
    let head_hash = match fingerprint_range(&mut file, 0, sidecar.head_len as usize) {
        Ok(hash) => hash,
        Err(_) => return Ok(None),
    };
    if head_hash != sidecar.head_hash {
        return Ok(None);
    }
    let expected_tail_len = tail_range(sidecar.file_len).1 as u64;
    if sidecar.tail_len != expected_tail_len {
        return Ok(None);
    }
    let tail_offset = sidecar.file_len.saturating_sub(sidecar.tail_len);
    let tail_hash = match fingerprint_range(&mut file, tail_offset, sidecar.tail_len as usize) {
        Ok(hash) => hash,
        Err(_) => return Ok(None),
    };
    if tail_hash != sidecar.tail_hash {
        return Ok(None);
    }
    if file_len == sidecar.file_len {
        return Ok(scan_from_sidecar(sidecar));
    }
    let base_len = sidecar.file_len;
    let mut scan = match scan_from_sidecar(sidecar) {
        Some(scan) => scan,
        None => return Ok(None),
    };
    let mut ids: HashSet<u64> = scan.index.by_id.keys().copied().collect();
    let mut reader = BufReader::new(file);
    reader.seek(SeekFrom::Start(base_len))?;
    let mut line = String::new();
    let mut line_offset = base_len;
    loop {
        line.clear();
        let bytes = match reader.read_line(&mut line) {
            Ok(0) => break,
            Ok(bytes) => bytes,
            Err(_) => return Ok(None),
        };
        if !line.ends_with('\n') {
            return Ok(None);
        }
        if line.trim().is_empty() {
            line_offset = line_offset.saturating_add(bytes as u64);
            continue;
        }
        let record: IndexRecord = match serde_json::from_str(&line) {
            Ok(record) => record,
            Err(_) => return Ok(None),
        };
        if apply_index_record(&mut scan, &mut ids, record, line_offset, bytes as u64).is_err() {
            return Ok(None);
        }
        line_offset = line_offset.saturating_add(bytes as u64);
    }
    scan.sidecar_current = false;
    Ok(Some(scan))
}

fn load_scan(path: &Path) -> std::io::Result<SessionScan> {
    let file_len = std::fs::metadata(path)?.len();
    if let Some(scan) = try_load_sidecar(path, file_len)? {
        return Ok(scan);
    }
    let mut scan = scan_session_index(path)?;
    scan.sidecar_current = false;
    Ok(scan)
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or(0)
}

fn file_mtime_secs(meta: &std::fs::Metadata) -> u64 {
    meta.modified()
        .ok()
        .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
        .map(|duration| duration.as_secs())
        .unwrap_or(0)
}

/// Fast listing path: trusts a version-current sidecar whose recorded log
/// length matches the file. Append-only logs only change by growing, so an
/// equal length means the sidecar still describes the full log.
fn cached_session_metadata(path: &Path, file_len: u64) -> Option<SessionMetadata> {
    let bytes = std::fs::read(sidecar_path(path)).ok()?;
    let sidecar: SidecarIndex = serde_json::from_slice(&bytes).ok()?;
    if sidecar.version != SIDECAR_VERSION || sidecar.file_len != file_len {
        return None;
    }
    Some(SessionMetadata {
        title: sidecar.title,
        first_user: sidecar.first_user,
        message_count: sidecar.message_count,
        updated_at: sidecar.updated_at,
    })
}

#[derive(Debug, Default, Clone)]
struct SessionIndex {
    by_id: HashMap<u64, EntryMeta>,
}

impl SessionIndex {
    fn insert(&mut self, id: u64, parent: Option<u64>, offset: u64, line_len: u64) {
        self.by_id.insert(
            id,
            EntryMeta {
                parent,
                offset,
                line_len,
            },
        );
    }

    fn get(&self, id: u64) -> Option<&EntryMeta> {
        self.by_id.get(&id)
    }

    fn is_empty(&self) -> bool {
        self.by_id.is_empty()
    }

    fn path_ids(&self, leaf: u64) -> Option<Vec<u64>> {
        let mut ids = Vec::new();
        let mut current = Some(leaf);
        let limit = self.by_id.len().saturating_add(1);
        while let Some(id) = current {
            if ids.len() > limit {
                return None;
            }
            let meta = self.get(id)?;
            ids.push(id);
            current = meta.parent;
        }
        ids.reverse();
        Some(ids)
    }
}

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
    next_id: u64,
    leaf: Option<u64>,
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
        if let Err(error) = file.try_lock() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::WouldBlock,
                format!(
                    "session is already open in another process: {} ({error})",
                    path.display()
                ),
            ));
        }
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
            next_id: scan.max_id + 1,
            leaf: scan.leaf,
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
        Ok(())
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
        self.persist_sidecar()?;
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
        self.persist_sidecar()?;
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
        self.persist_sidecar()?;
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
        self.persist_sidecar()?;
        Ok(())
    }

    /// Adds child-agent usage delivered by background reports to the session
    /// accounting log so `/usage` and budget caps survive restart.
    pub fn record_subagent_usage(&mut self, usage: Usage) -> std::io::Result<()> {
        let record = SessionRecord::SubagentUsage { usage };
        self.append_record(&record)?;
        self.subagent_usage.merge(usage);
        self.total_usage.merge(usage);
        self.persist_sidecar()?;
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
        self.persist_sidecar()?;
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
        self.persist_sidecar()?;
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
        self.persist_sidecar()?;
        Ok(())
    }

    pub fn record_model(&mut self, model: &str) -> std::io::Result<()> {
        let record = SessionRecord::Model {
            model: model.to_string(),
        };
        self.append_record(&record)?;
        self.model = Some(model.to_string());
        self.persist_sidecar()?;
        Ok(())
    }

    /// Flushes the append log to disk. Called at turn boundaries so a crash
    /// loses at most the turn in flight; the sidecar index is refreshed too.
    pub fn sync(&mut self) -> std::io::Result<()> {
        self.file.flush()?;
        self.file.sync_data()?;
        self.persist_sidecar()?;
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
        for &id in &branch[start..end] {
            let meta = self.index.get(id).ok_or_else(|| {
                std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "session index is missing an entry",
                )
            })?;
            messages.push(read_entry_message(&mut file, meta)?);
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
            message: message.clone(),
            ts_ms: Some(now_ms()),
            duration_ms,
        };
        let offset = self.file.metadata()?.len();
        let encoded = encode_record(&record)?;
        self.file.write_all(&encoded)?;
        let line_len = encoded.len() as u64;
        self.index.insert(id, parent, offset, line_len);
        self.next_id += 1;
        Ok(id)
    }

    fn append_entry(
        &mut self,
        parent: Option<u64>,
        message: &Message,
        duration_ms: Option<u64>,
    ) -> std::io::Result<u64> {
        let id = self.append_message_node(parent, message, duration_ms)?;
        self.append_record(&SessionRecord::Leaf { id })?;
        self.leaf = Some(id);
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
            self.append_record(&SessionRecord::Leaf { id: summary_id })?;
            self.leaf = Some(summary_id);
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
        self.persist_sidecar()?;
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
        if let Err(error) = file.try_lock() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::WouldBlock,
                format!(
                    "session is already open in another process: {} ({error})",
                    path.display()
                ),
            ));
        }
        let (scan, recovery_notice) = load_or_repair_scan(&path, &mut file)?;
        let (ids, compaction_boundary) = resolve_branch(leaf, &scan.index, &scan.checkpoints)
            .ok_or_else(|| {
                std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    format!("entry {leaf} not found or has a broken parent chain"),
                )
            })?;
        let messages = read_branch_messages(&path, &scan.index, &ids)?;
        let bytes = encode_record(&SessionRecord::Leaf { id: leaf })?;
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
            next_id: scan.max_id + 1,
            leaf: Some(leaf),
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
                truncate(preview, 80)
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
        self.append_record(&SessionRecord::Leaf { id: leaf })?;
        self.leaf = Some(leaf);
        self.compaction_boundary = compaction_boundary;
        self.first_user = first_user_text(&messages).or_else(|| self.first_user.clone());
        self.message_count = messages.len();
        self.goal = goal_at_leaf(&self.goals, Some(leaf), &self.index);
        self.todos = todos_at_leaf(&self.todo_records, Some(leaf), &self.index);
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

fn truncate(text: &str, max: usize) -> String {
    if text.len() <= max {
        return text.to_string();
    }
    let mut end = max;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}...", &text[..end])
}

fn torn_backup_path(path: &Path) -> PathBuf {
    let candidate = path.with_extension("jsonl.bak");
    if !candidate.exists() {
        return candidate;
    }
    path.with_extension(format!(
        "jsonl.bak.{}-{}",
        now_ms(),
        crate::storage::random_token()
    ))
}

fn repair_torn_tail(path: &Path, file: &mut File, torn: TornTail) -> std::io::Result<PathBuf> {
    let mut source = File::open(path)?;
    source.seek(SeekFrom::Start(torn.offset))?;
    let mut tail = Vec::new();
    source.read_to_end(&mut tail)?;
    let backup = torn_backup_path(path);
    crate::storage::write_private_file(&backup, &tail)?;
    file.set_len(torn.offset)?;
    file.flush()?;
    Ok(backup)
}

/// Scans a session log, repairing a torn tail by saving it to a `.bak` file
/// and truncating the log at the last complete record.
fn load_or_repair_scan(
    path: &Path,
    file: &mut File,
) -> std::io::Result<(SessionScan, Option<String>)> {
    let mut scan = load_scan(path)?;
    let Some(torn) = scan.torn_tail.take() else {
        return Ok((scan, None));
    };
    let backup = repair_torn_tail(path, file, torn)?;
    scan.sidecar_current = false;
    let notice = format!(
        "recovered session {}: truncated {} bytes of torn tail, backup saved to {}",
        path.display(),
        torn.bytes,
        backup.display()
    );
    Ok((scan, Some(notice)))
}

fn scan_session_index(path: &Path) -> std::io::Result<SessionScan> {
    let file = File::open(path)?;
    let file_len = file.metadata()?.len();
    let mut reader = BufReader::new(file);
    let mut scan = SessionScan::default();
    let mut ids = HashSet::new();
    let mut line = Vec::new();
    let mut offset = 0u64;
    loop {
        line.clear();
        let bytes = match reader.read_until(b'\n', &mut line) {
            Ok(0) => break,
            Ok(bytes) => bytes,
            Err(error) => return Err(error),
        };
        let line_offset = offset;
        offset = offset.saturating_add(bytes as u64);
        let complete = line.last() == Some(&b'\n');
        let text = match std::str::from_utf8(&line) {
            Ok(text) if complete => text,
            _ => {
                scan.torn_tail = Some(TornTail {
                    offset: line_offset,
                    bytes: file_len.saturating_sub(line_offset),
                });
                break;
            }
        };
        if text.trim().is_empty() {
            continue;
        }
        let record: IndexRecord = match serde_json::from_str(text) {
            Ok(record) => record,
            Err(_) => {
                scan.torn_tail = Some(TornTail {
                    offset: line_offset,
                    bytes: file_len.saturating_sub(line_offset),
                });
                break;
            }
        };
        apply_index_record(&mut scan, &mut ids, record, line_offset, bytes as u64)?;
    }
    Ok(scan)
}

fn read_branch_messages(
    path: &Path,
    index: &SessionIndex,
    ids: &[u64],
) -> std::io::Result<Vec<Message>> {
    let mut file = File::open(path)?;
    let mut messages = Vec::with_capacity(ids.len());
    for &id in ids {
        let meta = index.get(id).ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "session index is missing an entry",
            )
        })?;
        messages.push(read_entry_message(&mut file, meta)?);
    }
    Ok(messages)
}

fn apply_checkpoints(
    physical: &[u64],
    checkpoints: &[CheckpointMeta],
) -> (Vec<u64>, Option<usize>) {
    for checkpoint in checkpoints.iter().rev() {
        if let Some(kept_from) = checkpoint.kept_from {
            if let Some(position) = physical.iter().position(|id| *id == kept_from) {
                let mut ids = Vec::with_capacity(
                    physical.len() - position + 1 + checkpoint.retained_ids.len(),
                );
                ids.push(checkpoint.summary_id);
                ids.extend(checkpoint.retained_ids.iter().copied());
                ids.extend_from_slice(&physical[position..]);
                return (ids, Some(checkpoint.compacted_len));
            }
        }
    }
    for checkpoint in checkpoints.iter().rev() {
        if checkpoint.kept_from.is_none() && physical.first() == Some(&checkpoint.summary_id) {
            let mut ids = Vec::with_capacity(physical.len() + checkpoint.retained_ids.len());
            ids.push(checkpoint.summary_id);
            ids.extend(checkpoint.retained_ids.iter().copied());
            ids.extend_from_slice(&physical[1..]);
            return (ids, Some(checkpoint.compacted_len));
        }
    }
    (physical.to_vec(), None)
}

fn resolve_branch(
    leaf: u64,
    index: &SessionIndex,
    checkpoints: &[CheckpointMeta],
) -> Option<(Vec<u64>, Option<usize>)> {
    let physical = index.path_ids(leaf)?;
    Some(apply_checkpoints(&physical, checkpoints))
}

/// Resolves the latest goal record that applies to the active branch. Records
/// anchored before any message apply everywhere; later records must sit on the
/// leaf's ancestor chain.
fn goal_at_leaf(goals: &[GoalMeta], leaf: Option<u64>, index: &SessionIndex) -> Option<Goal> {
    let ancestors: HashSet<u64> = match leaf {
        Some(leaf) => index
            .path_ids(leaf)
            .map(|ids| ids.into_iter().collect())
            .unwrap_or_default(),
        None => HashSet::new(),
    };
    goals
        .iter()
        .rev()
        .find(|record| match record.anchor {
            None => true,
            Some(id) => ancestors.contains(&id),
        })
        .and_then(|record| record.goal.clone())
}

fn todos_at_leaf(todos: &[TodoMeta], leaf: Option<u64>, index: &SessionIndex) -> Vec<TodoItem> {
    let ancestors: HashSet<u64> = match leaf {
        Some(leaf) => index
            .path_ids(leaf)
            .map(|ids| ids.into_iter().collect())
            .unwrap_or_default(),
        None => HashSet::new(),
    };
    todos
        .iter()
        .rev()
        .find(|record| match record.anchor {
            None => true,
            Some(id) => ancestors.contains(&id),
        })
        .map(|record| record.todos.clone())
        .unwrap_or_default()
}

fn active_path_state(scan: &SessionScan) -> std::io::Result<(Vec<u64>, Option<usize>)> {
    match scan.leaf {
        None if scan.index.is_empty() => Ok((Vec::new(), None)),
        None => Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "session has messages but no active leaf",
        )),
        Some(leaf) => resolve_branch(leaf, &scan.index, &scan.checkpoints).ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("active leaf {leaf} has a broken parent chain"),
            )
        }),
    }
}

fn active_path_ids(scan: &SessionScan) -> std::io::Result<Vec<u64>> {
    Ok(active_path_state(scan)?.0)
}

fn scan_active_state(
    path: &Path,
    scan: &SessionScan,
) -> std::io::Result<(Vec<Message>, Option<usize>)> {
    let (ids, boundary) = active_path_state(scan)?;
    if ids.is_empty() {
        return Ok((Vec::new(), boundary));
    }
    let messages = read_branch_messages(path, &scan.index, &ids)?;
    Ok((messages, boundary))
}

fn scan_active_messages(path: &Path, scan: &SessionScan) -> std::io::Result<Vec<Message>> {
    let ids = active_path_ids(scan)?;
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    read_branch_messages(path, &scan.index, &ids)
}

/// First genuine user prompt on a branch, skipping the compaction summary.
fn first_user_text(messages: &[Message]) -> Option<String> {
    messages
        .iter()
        .filter(|message| message.role == Role::User && !message.is_synthetic())
        .map(Message::text)
        .next()
}

/// Usage contributed by one committed message: the assistant turn plus any
/// child-agent usage embedded in tool results.
fn message_usage(message: &Message) -> Usage {
    let mut usage = Usage::default();
    if message.role == Role::Assistant {
        usage.merge(message.usage);
    }
    for result in message.tool_results() {
        if let Some(tool_usage) = result.usage {
            usage.merge(tool_usage);
        }
    }
    usage
}

/// Recovers the original user prompt from the log when a compacted branch has
/// no copy of it (sessions created before `FirstUser` records existed).
fn first_user_from_log(path: &Path, scan: &SessionScan) -> Option<String> {
    let mut ids: Vec<u64> = scan.index.by_id.keys().copied().collect();
    ids.sort_unstable();
    let mut file = File::open(path).ok()?;
    let mut fallback = None;
    for id in ids {
        let Some(meta) = scan.index.get(id) else {
            continue;
        };
        let Ok(message) = read_entry_message(&mut file, meta) else {
            continue;
        };
        if message.role != Role::User {
            continue;
        }
        let text = message.text();
        if message.is_synthetic() {
            fallback.get_or_insert(text);
        } else {
            return Some(text);
        }
    }
    fallback
}

fn read_entry_message(file: &mut File, meta: &EntryMeta) -> std::io::Result<Message> {
    file.seek(SeekFrom::Start(meta.offset))?;
    let mut buffer = vec![0u8; meta.line_len as usize];
    file.read_exact(&mut buffer)?;
    let record: SessionRecord = serde_json::from_slice(&buffer)?;
    match record {
        SessionRecord::Message { message, .. } => Ok(message),
        _ => Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "session index entry does not point to a message record",
        )),
    }
}

/// Copies content-addressed blob files referenced by `messages` from one
/// session blob directory to another. Missing source blobs are skipped so
/// older sessions with dangling handles can still be forked.
pub fn copy_referenced_blobs(
    messages: &[Message],
    source_blob_dir: &Path,
    target_blob_dir: &Path,
) -> std::io::Result<usize> {
    if source_blob_dir == target_blob_dir {
        return Ok(0);
    }
    let mut referenced = HashSet::new();
    collect_message_refs(messages, &mut referenced);
    let mut copied = 0;
    for hash in referenced {
        let source = source_blob_dir.join(&hash);
        if !source.is_file() {
            continue;
        }
        if !target_blob_dir.exists() {
            crate::storage::private_dir(target_blob_dir)?;
        }
        let target = target_blob_dir.join(&hash);
        if target.is_file() {
            crate::storage::tighten_file(&target)?;
            continue;
        }
        match crate::storage::copy_private_new_file(&source, &target) {
            Ok(()) => copied += 1,
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error),
        }
    }
    Ok(copied)
}

fn collect_message_refs(messages: &[Message], out: &mut HashSet<String>) {
    for message in messages {
        collect_blob_refs(&message.text(), out);
        for call in message.tool_calls() {
            collect_blob_refs(&call.arguments, out);
        }
        for result in message.tool_results() {
            collect_blob_refs(&result.content, out);
        }
    }
}

fn collect_blob_refs(text: &str, out: &mut HashSet<String>) {
    let mut rest = text;
    while let Some(position) = rest.find("blob://") {
        let tail = &rest[position + "blob://".len()..];
        let hash: String = tail.chars().take(64).collect();
        let hash_len = hash.len();
        if is_blob_hash(&hash) {
            out.insert(hash);
        }
        rest = &tail[hash_len..];
    }
}

fn is_blob_hash(value: &str) -> bool {
    value.len() == 64 && value.chars().all(|ch| ch.is_ascii_hexdigit())
}

/// Environment variable that overrides the sessions root.
pub const SESSION_DIR_ENV: &str = "TCODE_SESSION_DIR";
/// Subdirectory that holds blob and undo storage for `--no-session` runs.
pub const SESSIONLESS_DIR: &str = "sessionless";

/// Root for sessionless blob/undo directories.
pub fn sessionless_root() -> PathBuf {
    sessions_root().join(SESSIONLESS_DIR)
}

/// Creates a fresh 0700 sessionless run directory under [`sessionless_root`].
pub fn new_sessionless_dir() -> std::io::Result<PathBuf> {
    crate::storage::new_private_dir(&sessionless_root(), "run")
}

/// Resolves the directory that holds one bucket per project.
///
/// `$TCODE_SESSION_DIR` wins; otherwise XDG data (`$XDG_DATA_HOME/tcode/sessions`,
/// then `~/.local/share/tcode/sessions`). `LOCALAPPDATA` and `USERPROFILE`
/// cover Windows when the XDG variables are absent.
pub fn sessions_root() -> PathBuf {
    let override_dir = env_path(SESSION_DIR_ENV);
    let data_home = env_path("XDG_DATA_HOME").or_else(|| env_path("LOCALAPPDATA"));
    let home = env_path("HOME").or_else(|| env_path("USERPROFILE"));
    sessions_root_from(override_dir, data_home, home)
        .unwrap_or_else(|| std::env::temp_dir().join("tcode").join("sessions"))
}

fn env_path(name: &str) -> Option<PathBuf> {
    std::env::var_os(name)
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
}

fn sessions_root_from(
    override_dir: Option<PathBuf>,
    data_home: Option<PathBuf>,
    home: Option<PathBuf>,
) -> Option<PathBuf> {
    if let Some(dir) = override_dir {
        return Some(dir);
    }
    let base = data_home.or_else(|| home.map(|home| home.join(".local").join("share")))?;
    Some(base.join("tcode").join("sessions"))
}

/// The project bucket for `cwd`: `<slug>-<8 hex of canonical cwd>`.
///
/// The hash keeps same-named projects apart; canonicalization makes symlinked
/// paths share one bucket.
pub fn project_session_dir(cwd: &Path) -> PathBuf {
    sessions_root().join(project_dir_name(cwd))
}

fn project_dir_name(cwd: &Path) -> String {
    let canonical = std::fs::canonicalize(cwd).unwrap_or_else(|_| cwd.to_path_buf());
    let name = canonical
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("project");
    let mut slug = String::with_capacity(name.len());
    for ch in name.chars() {
        if ch.is_ascii_alphanumeric() || ch == '-' || ch == '_' {
            slug.push(ch.to_ascii_lowercase());
        } else if !slug.ends_with('-') {
            slug.push('-');
        }
        if slug.len() >= 40 {
            break;
        }
    }
    let slug = slug.trim_matches('-');
    let slug = if slug.is_empty() { "project" } else { slug };
    let hash = blake3::hash(canonical.as_os_str().as_encoded_bytes());
    format!("{slug}-{}", &hash.to_hex().as_str()[..8])
}

/// The most recently modified session in the project bucket for `cwd`.
///
/// Used by `--continue`; in-progress sessions of other processes are included
/// on purpose, `Session::open` refuses to attach to a locked one.
pub fn latest_session(cwd: &Path) -> Option<PathBuf> {
    let dir = project_session_dir(cwd);
    let mut newest: Option<(SystemTime, PathBuf)> = None;
    for entry in std::fs::read_dir(&dir).ok()?.flatten() {
        let path = entry.path();
        if path.extension().and_then(|ext| ext.to_str()) != Some("jsonl") {
            continue;
        }
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        if !meta.is_file() || meta.len() <= EMPTY_SESSION_MAX_BYTES {
            continue;
        }
        let Ok(modified) = meta.modified() else {
            continue;
        };
        if newest
            .as_ref()
            .map(|(stamp, _)| modified > *stamp)
            .unwrap_or(true)
        {
            newest = Some((modified, path));
        }
    }
    newest.map(|(_, path)| path)
}

/// A fresh auto-save path inside the project bucket.
pub fn new_session_path(cwd: &Path) -> PathBuf {
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis();
    project_session_dir(cwd).join(format!("session-{stamp}.jsonl"))
}

/// Upper bound for the compact JSONL size of a session file with no messages
/// (meta plus optional short model/variant/title records). Session pickers use
/// this to skip empty auto-created logs without scanning the directory.
pub const EMPTY_SESSION_MAX_BYTES: u64 = 128;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::message::{StopReason, ToolResult, COMPACTED_SUMMARY_PREFIX};

    #[test]
    fn usage_records_survive_compaction_and_reopen() {
        let path =
            std::env::temp_dir().join(format!("tcode-session-usage-{}.jsonl", std::process::id()));
        let _ = std::fs::remove_file(&path);
        {
            let (mut session, _) = Session::open(&path).unwrap();
            session.append(&Message::user("task")).unwrap();
            session
                .append(&Message::assistant(
                    "answer",
                    Usage {
                        input: 100,
                        output: 10,
                        cache_read: 4,
                        cache_write: 2,
                        cost_usd: Some(0.25),
                    },
                    StopReason::Stop,
                ))
                .unwrap();
            session
                .append(&Message::tool(ToolResult {
                    call_id: std::sync::Arc::from("c1"),
                    content: "ok".to_string(),
                    is_error: false,
                    usage: Some(Usage {
                        input: 7,
                        output: 3,
                        ..Default::default()
                    }),
                    attachments: Vec::new(),
                }))
                .unwrap();
            session
                .record_usage(Usage {
                    input: 5,
                    output: 2,
                    cost_usd: Some(0.75),
                    ..Default::default()
                })
                .unwrap();
            session
                .record_subagent_usage(Usage {
                    input: 11,
                    output: 1,
                    ..Default::default()
                })
                .unwrap();
            session
                .checkpoint(&format!("{COMPACTED_SUMMARY_PREFIX}## Goal\nsum"), 0)
                .unwrap();
            assert!(session.has_usage_records());
        }
        let (session, messages) = Session::open(&path).unwrap();
        assert_eq!(messages.len(), 1);
        let usage = session.total_usage();
        assert_eq!(usage.input, 100 + 7 + 5 + 11);
        assert_eq!(usage.output, 10 + 3 + 2 + 1);
        assert_eq!(usage.cache_read, 4);
        assert_eq!(usage.cache_write, 2);
        assert_eq!(usage.cost_usd, Some(1.0));
        let _ = crate::session::remove_session_files(&path);
    }

    #[test]
    fn synthetic_messages_do_not_become_the_first_user_prompt() {
        let path = std::env::temp_dir().join(format!(
            "tcode-session-synthetic-{}.jsonl",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&path);
        {
            let (mut session, _) = Session::open(&path).unwrap();
            session
                .append(&Message::synthetic_user(
                    MessageKind::WorkspaceNotice,
                    "[workspace notice]\nchanged",
                ))
                .unwrap();
            session.append(&Message::user("real task")).unwrap();
            session
                .append(&Message::synthetic_user(
                    MessageKind::CompactionSummary,
                    "[compacted conversation summary]\n## Goal\nsum",
                ))
                .unwrap();
        }
        let (_title, first_user) = Session::peek_summary(&path).unwrap();
        assert_eq!(first_user.as_deref(), Some("real task"));
        let _ = crate::session::remove_session_files(&path);
    }

    #[test]
    fn session_title_round_trips() {
        let path =
            std::env::temp_dir().join(format!("tcode-session-title-{}.jsonl", std::process::id()));
        let _ = std::fs::remove_file(&path);
        {
            let (mut session, messages) = Session::open(&path).unwrap();
            assert!(messages.is_empty());
            assert_eq!(session.title(), None);
            session.set_title("Release checklist").unwrap();
            assert_eq!(session.title(), Some("Release checklist"));
        }
        let (session, _) = Session::open(&path).unwrap();
        assert_eq!(session.title(), Some("Release checklist"));
        assert_eq!(
            Session::read_title(&path).unwrap().as_deref(),
            Some("Release checklist")
        );
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn session_records_tool_and_model_changes() {
        let path =
            std::env::temp_dir().join(format!("tcode-session-state-{}.jsonl", std::process::id()));
        let _ = std::fs::remove_file(&path);
        {
            let (mut session, _) = Session::open(&path).unwrap();
            session
                .record_tool_change(&["search".to_string()], &[])
                .unwrap();
            session
                .record_tool_change(&[], &["search".to_string()])
                .unwrap();
            session
                .record_tool_change(&["task".to_string()], &[])
                .unwrap();
            session.record_model("deepseek-chat").unwrap();
            session.record_variant(Some("max")).unwrap();
            assert!(session.recorded_tools().contains("task"));
            assert!(!session.recorded_tools().contains("search"));
            assert_eq!(session.recorded_model(), Some("deepseek-chat"));
            assert_eq!(session.recorded_variant(), Some("max"));
        }
        let (mut session, _) = Session::open(&path).unwrap();
        assert!(session.recorded_tools().contains("task"));
        assert!(!session.recorded_tools().contains("search"));
        assert_eq!(session.recorded_model(), Some("deepseek-chat"));
        assert_eq!(session.recorded_variant(), Some("max"));
        session.record_variant(None).unwrap();
        assert_eq!(session.recorded_variant(), None);
        drop(session);
        let (session, _) = Session::open(&path).unwrap();
        assert_eq!(session.recorded_variant(), None);
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn sidecar_reuses_cache_and_catches_up_appended_tail() {
        let path = std::env::temp_dir().join(format!(
            "tcode-sidecar-catchup-{}.jsonl",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_file(sidecar_path(&path));
        {
            let (mut session, _) = Session::open(&path).unwrap();
            session.append(&Message::user("one")).unwrap();
            session
                .append(&Message::assistant(
                    "reply",
                    Default::default(),
                    Default::default(),
                ))
                .unwrap();
            session.set_title("Sidecar").unwrap();
            session
                .record_tool_change(&["search".to_string()], &[])
                .unwrap();
            session.record_model("deepseek-chat").unwrap();
            session.record_variant(Some("max")).unwrap();
            session.sync().unwrap();
        }
        assert!(sidecar_path(&path).exists());
        let scan = load_scan(&path).unwrap();
        assert!(scan.sidecar_current);
        assert_eq!(scan.title.as_deref(), Some("Sidecar"));
        assert_eq!(scan.max_id, 2);
        assert_eq!(scan.leaf, Some(2));
        assert_eq!(scan.index.by_id.len(), 2);
        assert_eq!(scan.model.as_deref(), Some("deepseek-chat"));
        assert_eq!(scan.variant.as_deref(), Some("max"));
        assert!(scan.tools.contains("search"));

        {
            let (mut session, _) = Session::open(&path).unwrap();
            session.set_title("Updated").unwrap();
            session.append(&Message::user("three")).unwrap();
            // No sync: the log grows after the sidecar was persisted.
        }
        let scan = load_scan(&path).unwrap();
        assert!(!scan.sidecar_current);
        assert_eq!(scan.title.as_deref(), Some("Updated"));
        assert_eq!(scan.max_id, 3);
        assert_eq!(scan.leaf, Some(3));
        assert_eq!(scan.index.by_id.len(), 3);
        let messages = scan_active_messages(&path, &scan).unwrap();
        assert_eq!(
            messages.iter().map(Message::text).collect::<Vec<_>>(),
            vec!["one", "reply", "three"]
        );

        let (session, messages) = Session::open(&path).unwrap();
        assert_eq!(messages.len(), 3);
        drop(session);
        let scan = load_scan(&path).unwrap();
        assert!(scan.sidecar_current);
        assert_eq!(scan.max_id, 3);
        let _ = std::fs::remove_file(sidecar_path(&path));
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn sidecar_recovers_from_corruption_missing_and_mismatch() {
        let path = std::env::temp_dir().join(format!(
            "tcode-sidecar-recover-{}.jsonl",
            std::process::id()
        ));
        let other =
            std::env::temp_dir().join(format!("tcode-sidecar-other-{}.jsonl", std::process::id()));
        for file in [&path, &other, &sidecar_path(&path), &sidecar_path(&other)] {
            let _ = std::fs::remove_file(file);
        }
        {
            let (mut session, _) = Session::open(&path).unwrap();
            session.append(&Message::user("original")).unwrap();
            session.sync().unwrap();
        }

        // Corrupt sidecar JSON: fallback scans the log.
        std::fs::write(sidecar_path(&path), b"{not json").unwrap();
        let scan = load_scan(&path).unwrap();
        assert!(!scan.sidecar_current);
        assert_eq!(scan.max_id, 1);
        assert_eq!(scan.index.by_id.len(), 1);

        // Opening rebuilds a fresh sidecar.
        drop(Session::open(&path).unwrap());
        let scan = load_scan(&path).unwrap();
        assert!(scan.sidecar_current);

        // Missing sidecar: still works and is recreated on open.
        std::fs::remove_file(sidecar_path(&path)).unwrap();
        assert_eq!(Session::read_title(&path).unwrap(), None);
        assert!(!sidecar_path(&path).exists());
        drop(Session::open(&path).unwrap());
        assert!(sidecar_path(&path).exists());

        // Replaced log with a different session: fingerprint mismatch rebuilds.
        {
            let (mut session, _) = Session::open(&other).unwrap();
            session.append(&Message::user("replacement")).unwrap();
            session.set_title("Other").unwrap();
            session.sync().unwrap();
        }
        std::fs::rename(&other, &path).unwrap();
        let scan = load_scan(&path).unwrap();
        assert!(!scan.sidecar_current);
        assert_eq!(scan.title.as_deref(), Some("Other"));
        assert_eq!(scan.max_id, 1);
        let messages = scan_active_messages(&path, &scan).unwrap();
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].text(), "replacement");
        let _ = std::fs::remove_file(sidecar_path(&path));
        let _ = std::fs::remove_file(&other);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn peek_metadata_reads_sidecar_and_tracks_branch_and_tail() {
        let path = std::env::temp_dir().join(format!(
            "tcode-session-metadata-{}.jsonl",
            std::process::id()
        ));
        let _ = remove_session_files(&path);
        {
            let (mut session, _) = Session::open(&path).unwrap();
            session.append(&Message::user("first question")).unwrap();
            session
                .append(&Message::assistant(
                    "reply",
                    Usage::default(),
                    StopReason::Stop,
                ))
                .unwrap();
            session.set_title("cached title").unwrap();
            let metadata = Session::peek_metadata(&path).unwrap();
            assert_eq!(metadata.title.as_deref(), Some("cached title"));
            assert_eq!(metadata.first_user.as_deref(), Some("first question"));
            assert_eq!(metadata.message_count, 2);
            assert!(metadata.updated_at > 0);
            assert_eq!(
                Session::peek_summary(&path).unwrap(),
                (
                    Some("cached title".to_string()),
                    Some("first question".to_string())
                )
            );

            // Appending grows the log past the sidecar; metadata falls back
            // to scanning the tail and reports the new count.
            session.append(&Message::user("second question")).unwrap();
            let metadata = Session::peek_metadata(&path).unwrap();
            assert_eq!(metadata.message_count, 3);
            assert_eq!(metadata.first_user.as_deref(), Some("first question"));
            session.sync().unwrap();
        }
        let (branch, _) = Session::open_at(&path, 1).unwrap();
        drop(branch);
        let metadata = Session::peek_metadata(&path).unwrap();
        assert_eq!(metadata.message_count, 1);
        assert_eq!(metadata.first_user.as_deref(), Some("first question"));
        let _ = remove_session_files(&path);
    }

    #[test]
    fn session_catalog_tracks_metadata_and_removal() {
        let dir = std::env::temp_dir().join(format!(
            "tcode-session-catalog-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("topic.jsonl");
        {
            let (mut session, _) = Session::open(&path).unwrap();
            session.append(&Message::user("first")).unwrap();
            session.set_title("Catalog Topic").unwrap();
            session.sync().unwrap();
        }
        let log_len = std::fs::metadata(&path).unwrap().len();
        let catalog = read_session_catalog(&dir);
        let entry = catalog
            .get("topic.jsonl")
            .expect("catalog entry for synced session");
        assert_eq!(entry.file_len, log_len);
        assert_eq!(entry.metadata.title.as_deref(), Some("Catalog Topic"));
        assert_eq!(entry.metadata.first_user.as_deref(), Some("first"));
        assert_eq!(entry.metadata.message_count, 1);
        assert!(entry.metadata.updated_at > 0);

        remove_session(&path).unwrap();
        let catalog = read_session_catalog(&dir);
        assert_eq!(
            catalog.get("topic.jsonl").map(|entry| entry.file_len),
            Some(u64::MAX)
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn remove_session_cleans_derived_files_and_refuses_locked_logs() {
        let dir = std::env::temp_dir().join(format!(
            "tcode-session-delete-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("topic.jsonl");
        let (mut session, _) = Session::open(&path).unwrap();
        session.append(&Message::user("keep")).unwrap();
        session.sync().unwrap();
        let blobs = path.with_extension("blobs");
        std::fs::create_dir_all(&blobs).unwrap();
        std::fs::write(blobs.join("blob"), b"x").unwrap();
        let undo = dir.join("topic.undo-deadbeef");
        std::fs::create_dir_all(&undo).unwrap();
        std::fs::write(undo.join("turn"), b"x").unwrap();

        let error = remove_session(&path).unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::WouldBlock);
        drop(session);
        remove_session(&path).unwrap();
        assert!(!path.exists());
        assert!(!sidecar_path(&path).exists());
        assert!(!blobs.exists());
        assert!(!undo.exists());
        remove_session(&path).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn remove_session_files_removes_log_and_sidecar() {
        let path =
            std::env::temp_dir().join(format!("tcode-sidecar-remove-{}.jsonl", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_file(sidecar_path(&path));
        {
            let (mut session, _) = Session::open(&path).unwrap();
            session.append(&Message::user("bye")).unwrap();
            session.sync().unwrap();
        }
        assert!(path.exists());
        assert!(sidecar_path(&path).exists());
        remove_session_files(&path).unwrap();
        assert!(!path.exists());
        assert!(!sidecar_path(&path).exists());
        // Removing an already missing session is not an error.
        remove_session_files(&path).unwrap();
    }

    #[test]
    fn appends_and_resumes_messages() {
        let path = std::env::temp_dir().join(format!("tcode-session-{}.jsonl", std::process::id()));
        let _ = std::fs::remove_file(&path);
        {
            let (mut session, messages) = Session::open(&path).unwrap();
            assert!(messages.is_empty());
            session.append(&Message::user("hello")).unwrap();
        }
        let (_session, messages) = Session::open(&path).unwrap();
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].text(), "hello");
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn attachments_survive_append_reopen_and_compaction_checkpoint() {
        use crate::message::{AttachmentBlock, ContentBlock};
        let path = std::env::temp_dir().join(format!(
            "tcode-session-attachment-{}.jsonl",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&path);
        let attachment = AttachmentBlock {
            mime: std::sync::Arc::from("image/png"),
            data: std::sync::Arc::from("QUJD"),
            name: Some(std::sync::Arc::from("shot.png")),
            width: Some(4),
            height: Some(3),
            bytes: 3,
        };
        let message = Message::user_with_attachments("describe", vec![attachment.clone()]);
        {
            let (mut session, _) = Session::open(&path).unwrap();
            session.append(&message).unwrap();
            session.checkpoint("summary", 1).unwrap();
        }
        let (_session, messages) = Session::open(&path).unwrap();
        assert_eq!(messages.len(), 2);
        let loaded = messages.last().unwrap();
        assert_eq!(loaded.text(), "describe");
        assert_eq!(
            loaded.attachments().cloned().collect::<Vec<_>>(),
            vec![attachment]
        );
        assert!(matches!(loaded.blocks.first(), Some(ContentBlock::Text(_))));
        assert!(matches!(
            loaded.blocks.last(),
            Some(ContentBlock::Attachment(_))
        ));
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn tool_result_attachments_survive_reopen() {
        use crate::message::{AttachmentBlock, ToolResult};
        let path = std::env::temp_dir().join(format!(
            "tcode-session-tool-attachment-{}.jsonl",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&path);
        let attachment = AttachmentBlock {
            mime: std::sync::Arc::from("image/png"),
            data: std::sync::Arc::from("QUJD"),
            name: Some(std::sync::Arc::from("shot.png")),
            width: Some(4),
            height: Some(3),
            bytes: 3,
        };
        {
            let (mut session, _) = Session::open(&path).unwrap();
            session
                .append(&Message::tool(ToolResult {
                    call_id: std::sync::Arc::from("call_1"),
                    content: "Read image file [image/png]".to_string(),
                    is_error: false,
                    usage: None,
                    attachments: vec![attachment.clone()],
                }))
                .unwrap();
        }
        let (_session, messages) = Session::open(&path).unwrap();
        let result = messages[0].tool_results().next().unwrap();
        assert_eq!(result.attachments, vec![attachment]);
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn blob_gc_keeps_referenced_and_removes_orphans() {
        let path =
            std::env::temp_dir().join(format!("tcode-session-gc-{}.jsonl", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let (mut session, _) = Session::open(&path).unwrap();
        let blob_dir = session.blob_dir();
        std::fs::create_dir_all(&blob_dir).unwrap();
        let referenced = "a".repeat(64);
        let orphan = "b".repeat(64);
        std::fs::write(blob_dir.join(&referenced), "keep").unwrap();
        std::fs::write(blob_dir.join(&orphan), "remove").unwrap();
        let messages = vec![Message::tool(crate::message::ToolResult {
            call_id: std::sync::Arc::from("call"),
            content: format!("[full output: blob://{referenced}]"),
            is_error: false,
            usage: None,
            attachments: Vec::new(),
        })];
        session.append(&messages[0]).unwrap();
        assert_eq!(session.gc_blobs(&messages).unwrap(), 1);
        assert!(blob_dir.join(&referenced).exists());
        assert!(!blob_dir.join(&orphan).exists());
        let _ = std::fs::remove_dir_all(blob_dir);
        drop(session);
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn fork_copies_a_prefix_and_keeps_source_unchanged() {
        let source =
            std::env::temp_dir().join(format!("tcode-session-source-{}.jsonl", std::process::id()));
        let target =
            std::env::temp_dir().join(format!("tcode-session-fork-{}.jsonl", std::process::id()));
        let _ = std::fs::remove_file(&source);
        let _ = std::fs::remove_file(&target);
        {
            let (mut session, _) = Session::open(&source).unwrap();
            session.append(&Message::user("one")).unwrap();
            session
                .append(&Message::assistant(
                    "answer",
                    Default::default(),
                    Default::default(),
                ))
                .unwrap();
            session.append(&Message::user("two")).unwrap();
        }
        let (mut fork, messages) = Session::fork(&source, &target, Some(2)).unwrap();
        assert_eq!(messages.len(), 2);
        assert_eq!(messages[0].text(), "one");
        fork.append(&Message::user("branch")).unwrap();
        drop(fork);
        let (_source, source_messages) = Session::open(&source).unwrap();
        assert_eq!(source_messages.len(), 3);
        drop(_source);
        let (_fork, fork_messages) = Session::open(&target).unwrap();
        assert_eq!(fork_messages.len(), 3);
        assert_eq!(fork_messages[2].text(), "branch");
        let _ = std::fs::remove_file(source);
        let _ = std::fs::remove_file(target);
    }

    #[test]
    fn all_tree_gc_keeps_sibling_branch_blobs() {
        let path = std::env::temp_dir().join(format!(
            "tcode-session-gc-tree-{}.jsonl",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&path);
        let (mut session, _) = Session::open(&path).unwrap();
        let blob_dir = session.blob_dir();
        std::fs::create_dir_all(&blob_dir).unwrap();
        let hashes = ["a".repeat(64), "b".repeat(64), "c".repeat(64)];
        for hash in &hashes {
            std::fs::write(blob_dir.join(hash), "x").unwrap();
        }
        let tool = |hash: &str| {
            Message::tool(crate::message::ToolResult {
                call_id: std::sync::Arc::from("call"),
                content: format!("[full output: blob://{hash}]"),
                is_error: false,
                usage: None,
                attachments: Vec::new(),
            })
        };
        session.append(&tool(&hashes[0])).unwrap(); // id 1
        session.append(&tool(&hashes[1])).unwrap(); // id 2, sibling A
        drop(session);
        let (mut branch, _) = Session::open_at(&path, 1).unwrap();
        branch.append(&tool(&hashes[2])).unwrap(); // id 3, branch B
        drop(branch);
        let (session, _) = Session::open(&path).unwrap();
        assert_eq!(session.gc_blobs_all().unwrap(), 0);
        for hash in &hashes {
            assert!(blob_dir.join(hash).exists());
        }
        let _ = std::fs::remove_dir_all(blob_dir);
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn checkpoint_references_kept_tail_without_duplicating_entries() {
        let path = std::env::temp_dir().join(format!(
            "tcode-session-checkpoint-{}.jsonl",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&path);
        let (mut session, _) = Session::open(&path).unwrap();
        session.append(&Message::user("one")).unwrap();
        session
            .append(&Message::assistant(
                "answer",
                Default::default(),
                Default::default(),
            ))
            .unwrap();
        session.append(&Message::user("kept")).unwrap();
        let root = session.checkpoint("[compacted summary]", 1).unwrap();
        assert_eq!(root, 4);
        drop(session);

        let (reopened, messages) = Session::open(&path).unwrap();
        assert_eq!(messages.len(), 2);
        drop(reopened);
        assert!(messages[0].text().contains("compacted summary"));
        assert_eq!(messages[1].text(), "kept");

        let raw = std::fs::read_to_string(&path).unwrap();
        let message_records = raw
            .lines()
            .filter(|line| {
                serde_json::from_str::<serde_json::Value>(line)
                    .is_ok_and(|record| record["type"] == "message")
            })
            .count();
        assert_eq!(message_records, 4, "kept tail must not be copied");

        let tree = Session::tree(&path).unwrap();
        assert!(tree.contains("active: Some(3)"), "{tree}");
        assert!(tree.contains("checkpoint: summary=4 kept_from=3"), "{tree}");
        assert!(tree.contains("leaves:"), "{tree}");
        let (_, old_branch) = Session::open_at(&path, 2).unwrap();
        assert_eq!(old_branch.len(), 2);
        assert_eq!(old_branch[0].text(), "one");
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn checkpoint_with_retained_messages_survives_reopen_and_resume() {
        let path = std::env::temp_dir().join(format!(
            "tcode-session-checkpoint-retained-{}.jsonl",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_file(sidecar_path(&path));
        let (mut session, _) = Session::open(&path).unwrap();
        session.append(&Message::user("first request")).unwrap();
        session
            .append(&Message::assistant(
                "a1",
                Default::default(),
                Default::default(),
            ))
            .unwrap();
        session.append(&Message::user("second request")).unwrap();
        session
            .append(&Message::assistant(
                "a2",
                Default::default(),
                Default::default(),
            ))
            .unwrap();
        session.append(&Message::user("recent")).unwrap();
        // Active branch is 0..5; keep the last message (index 4) and retain
        // the two real user requests from the summarized prefix (0 and 2).
        session
            .checkpoint_with_retained("summary", 1, &[0, 2])
            .unwrap();
        session.append(&Message::user("after")).unwrap();
        drop(session);

        let (reopened, messages) = Session::open(&path).unwrap();
        let texts: Vec<String> = messages.iter().map(|message| message.text()).collect();
        assert_eq!(
            texts,
            [
                "summary",
                "first request",
                "second request",
                "recent",
                "after"
            ]
        );
        assert_eq!(reopened.compaction_boundary(), Some(4));
        drop(reopened);
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn messages_carry_timestamps_and_compaction_records_round_trip() {
        let path =
            std::env::temp_dir().join(format!("tcode-session-timing-{}.jsonl", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_file(sidecar_path(&path));
        let (mut session, _) = Session::open(&path).unwrap();
        session.append(&Message::user("one")).unwrap();
        session
            .append_timed(&Message::user("timed"), Some(1234))
            .unwrap();
        session.checkpoint("[compacted summary]", 0).unwrap();
        session
            .append_compaction("threshold", 150_000, 40_000, 19, false)
            .unwrap();
        session.append(&Message::user("after")).unwrap();
        drop(session);

        let raw = std::fs::read_to_string(&path).unwrap();
        let records: Vec<serde_json::Value> = raw
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        let messages: Vec<&serde_json::Value> = records
            .iter()
            .filter(|record| record["type"] == "message")
            .collect();
        assert!(
            messages
                .iter()
                .all(|record| record["ts_ms"].as_u64().is_some()),
            "{raw}"
        );
        let timed = messages
            .iter()
            .find(|record| record["duration_ms"] == 1234)
            .expect("duration_ms recorded");
        assert!(timed["message"].is_object());
        let compaction = records
            .iter()
            .find(|record| record["type"] == "compaction")
            .expect("compaction record");
        assert_eq!(compaction["reason"], "threshold");
        assert_eq!(compaction["tokens_before"], 150_000);
        assert_eq!(compaction["tokens_after"], 40_000);
        assert_eq!(compaction["kept"], 19);
        assert!(compaction.get("fallback").is_none());

        let (reopened, branch) = Session::open(&path).unwrap();
        assert_eq!(branch.len(), 2);
        assert_eq!(branch[1].text(), "after");
        assert_eq!(reopened.message_count, 2);
        drop(reopened);
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn fallback_compaction_record_serializes_flag() {
        let path = std::env::temp_dir().join(format!(
            "tcode-session-compaction-fallback-{}.jsonl",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_file(sidecar_path(&path));
        let (mut session, _) = Session::open(&path).unwrap();
        session
            .append_compaction("critical", 10_000, 2_000, 1, true)
            .unwrap();
        drop(session);

        let raw = std::fs::read_to_string(&path).unwrap();
        let records: Vec<serde_json::Value> = raw
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        let compaction = records
            .iter()
            .find(|record| record["type"] == "compaction")
            .expect("compaction record");
        assert_eq!(compaction["reason"], "critical");
        assert_eq!(compaction["fallback"], true);
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn checkpoint_preserves_first_user_across_sidecar_and_rescan() {
        let path = std::env::temp_dir().join(format!(
            "tcode-session-checkpoint-first-user-{}.jsonl",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_file(sidecar_path(&path));
        let (mut session, _) = Session::open(&path).unwrap();
        session.append(&Message::user("actual task")).unwrap();
        session
            .append(&Message::assistant(
                "answer",
                Default::default(),
                Default::default(),
            ))
            .unwrap();
        let summary = format!("{COMPACTED_SUMMARY_PREFIX}## Goal\nold");
        session.checkpoint(&summary, 1).unwrap();
        assert_eq!(session.first_user.as_deref(), Some("actual task"));
        let metadata = Session::peek_metadata(&path).unwrap();
        assert_eq!(metadata.first_user.as_deref(), Some("actual task"));
        drop(session);

        let _ = std::fs::remove_file(sidecar_path(&path));
        let metadata = Session::peek_metadata(&path).unwrap();
        assert_eq!(metadata.first_user.as_deref(), Some("actual task"));
        let (reopened, messages) = Session::open(&path).unwrap();
        assert_eq!(reopened.first_user.as_deref(), Some("actual task"));
        assert!(messages[0].text().starts_with(COMPACTED_SUMMARY_PREFIX));
        drop(reopened);
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_file(sidecar_path(&path));
    }

    #[test]
    fn legacy_compacted_log_recovers_original_first_user() {
        let path = std::env::temp_dir().join(format!(
            "tcode-session-legacy-compaction-{}.jsonl",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_file(sidecar_path(&path));
        // Old-format log without a FirstUser record, with the summary as active root.
        let summary = format!("{COMPACTED_SUMMARY_PREFIX}## Goal\nold");
        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
            .unwrap();
        let records = [
            SessionRecord::Meta {
                version: 1,
                created_at: 0,
            },
            SessionRecord::Message {
                id: 1,
                parent: None,
                message: Message::user("original prompt"),
                ts_ms: None,
                duration_ms: None,
            },
            SessionRecord::Leaf { id: 1 },
            SessionRecord::Message {
                id: 2,
                parent: Some(1),
                message: Message::assistant("answer", Default::default(), Default::default()),
                ts_ms: None,
                duration_ms: None,
            },
            SessionRecord::Leaf { id: 2 },
            SessionRecord::Message {
                id: 3,
                parent: None,
                message: Message::user(summary),
                ts_ms: None,
                duration_ms: None,
            },
            SessionRecord::Leaf { id: 3 },
        ];
        for record in &records {
            serde_json::to_writer(&mut file, record).unwrap();
            file.write_all(b"\n").unwrap();
        }
        drop(file);
        let _ = std::fs::remove_file(sidecar_path(&path));
        let metadata = Session::peek_metadata(&path).unwrap();
        assert_eq!(metadata.first_user.as_deref(), Some("original prompt"));
        let (session, _) = Session::open(&path).unwrap();
        assert_eq!(session.first_user.as_deref(), Some("original prompt"));
        drop(session);
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_file(sidecar_path(&path));
    }

    #[test]
    fn leaf_switch_creates_a_new_branch() {
        let path =
            std::env::temp_dir().join(format!("tcode-session-leaf-{}.jsonl", std::process::id()));
        let _ = std::fs::remove_file(&path);
        {
            let (mut session, _) = Session::open(&path).unwrap();
            session.append(&Message::user("one")).unwrap();
            session
                .append(&Message::assistant(
                    "answer",
                    Default::default(),
                    Default::default(),
                ))
                .unwrap();
            session.append(&Message::user("two")).unwrap();
        }
        let (mut branch, messages) = Session::open_at(&path, 1).unwrap();
        assert_eq!(messages.len(), 1);
        branch.append(&Message::user("branch")).unwrap();
        drop(branch);
        let (_, reopened) = Session::open(&path).unwrap();
        assert_eq!(reopened.len(), 2);
        assert_eq!(reopened[0].text(), "one");
        assert_eq!(reopened[1].text(), "branch");
        let tree = Session::tree(&path).unwrap();
        assert!(
            tree.contains("leaves: [3, 4]") || tree.contains("leaves: [4, 3]"),
            "{tree}"
        );
        assert!(tree.contains("active: Some(4)"), "{tree}");
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn entry_fork_copies_the_parent_path() {
        let source = std::env::temp_dir().join(format!(
            "tcode-session-entry-source-{}.jsonl",
            std::process::id()
        ));
        let target = std::env::temp_dir().join(format!(
            "tcode-session-entry-target-{}.jsonl",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&source);
        let _ = std::fs::remove_file(&target);
        {
            let (mut session, _) = Session::open(&source).unwrap();
            session.append(&Message::user("one")).unwrap();
            session
                .append(&Message::assistant(
                    "answer",
                    Default::default(),
                    Default::default(),
                ))
                .unwrap();
            session.append(&Message::user("two")).unwrap();
        }
        let (mut fork, messages) = Session::fork_entry(&source, &target, 2).unwrap();
        assert_eq!(messages.len(), 2);
        assert_eq!(messages[1].text(), "answer");
        fork.append(&Message::user("branch")).unwrap();
        drop(fork);
        let (_source, source_messages) = Session::open(&source).unwrap();
        assert_eq!(source_messages.len(), 3);
        let (_fork, fork_messages) = Session::open(&target).unwrap();
        assert_eq!(fork_messages.len(), 3);
        assert_eq!(fork_messages[2].text(), "branch");
        let _ = std::fs::remove_file(source);
        let _ = std::fs::remove_file(target);
    }

    #[test]
    fn subagent_usage_is_persisted_and_restored() {
        let path =
            std::env::temp_dir().join(format!("tcode-subagent-usage-{}.jsonl", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let usage = Usage {
            input: 5,
            output: 3,
            cache_read: 1,
            cache_write: 0,
            cost_usd: Some(0.01),
        };
        {
            let (mut session, _) = Session::open(&path).unwrap();
            session.record_subagent_usage(usage).unwrap();
            assert_eq!(session.subagent_usage(), usage);
        }
        let (session, _) = Session::open(&path).unwrap();
        assert_eq!(session.subagent_usage(), usage);
        drop(session);
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn prompt_state_is_persisted_and_restored() {
        let dir = std::env::temp_dir().join(format!(
            "tcode-prompt-state-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("session.jsonl");
        let sections = PromptSections {
            base: "base".to_string(),
            mode: Some("plan".to_string()),
            ..Default::default()
        };
        {
            let (mut session, _) = Session::open(&path).unwrap();
            session
                .record_prompt_baseline(Some(sections.clone()))
                .unwrap();
            session.record_prompt_sent(Some(sections.clone())).unwrap();
            assert_eq!(session.prompt_baseline(), Some(&sections));
            assert_eq!(session.prompt_sent(), Some(&sections));
        }
        {
            let (session, _) = Session::open(&path).unwrap();
            assert_eq!(session.prompt_baseline(), Some(&sections));
            assert_eq!(session.prompt_sent(), Some(&sections));
        }
        // Force a full log scan instead of the sidecar cache.
        std::fs::remove_file(sidecar_path(&path)).unwrap();
        {
            let (mut session, _) = Session::open(&path).unwrap();
            assert_eq!(session.prompt_baseline(), Some(&sections));
            assert_eq!(session.prompt_sent(), Some(&sections));
            session.record_prompt_baseline(None).unwrap();
            session.record_prompt_sent(None).unwrap();
        }
        let (session, _) = Session::open(&path).unwrap();
        assert!(session.prompt_baseline().is_none());
        assert!(session.prompt_sent().is_none());
        drop(session);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn sessions_root_prefers_override_then_xdg_then_home() {
        assert_eq!(
            sessions_root_from(
                Some(PathBuf::from("/override")),
                Some(PathBuf::from("/xdg")),
                Some(PathBuf::from("/home")),
            ),
            Some(PathBuf::from("/override"))
        );
        assert_eq!(
            sessions_root_from(
                None,
                Some(PathBuf::from("/xdg")),
                Some(PathBuf::from("/home"))
            ),
            Some(PathBuf::from("/xdg/tcode/sessions"))
        );
        assert_eq!(
            sessions_root_from(None, None, Some(PathBuf::from("/home"))),
            Some(PathBuf::from("/home/.local/share/tcode/sessions"))
        );
        assert_eq!(sessions_root_from(None, None, None), None);
    }

    #[test]
    fn project_session_dir_is_stable_and_distinct() {
        let base = std::env::temp_dir().join(format!(
            "tcode-project-dir-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let first = base.join("My Project");
        let second = base.join("My-Project");
        std::fs::create_dir_all(&first).unwrap();
        std::fs::create_dir_all(&second).unwrap();

        let name = project_dir_name(&first);
        assert!(name.starts_with("my-project-"));
        assert_eq!(name.len(), "my-project-".len() + 8);
        assert_eq!(project_session_dir(&first), project_session_dir(&first));
        assert_ne!(project_session_dir(&first), project_session_dir(&second));
        assert_eq!(project_session_dir(&first), sessions_root().join(&name));

        let path = new_session_path(&first);
        assert_eq!(path.parent(), Some(project_session_dir(&first).as_path()));
        assert!(path
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.starts_with("session-") && name.ends_with(".jsonl")));

        let _ = std::fs::remove_dir_all(base);
    }

    #[test]
    fn second_writer_is_refused() {
        let path =
            std::env::temp_dir().join(format!("tcode-session-lock-{}.jsonl", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let (first, _) = Session::open(&path).unwrap();
        let error = match Session::open(&path) {
            Ok(_) => panic!("second open must refuse"),
            Err(error) => error,
        };
        assert_eq!(error.kind(), std::io::ErrorKind::WouldBlock);
        drop(first);
        let (second, _) = Session::open(&path).unwrap();
        drop(second);
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn truncated_tail_is_ignored() {
        let path = std::env::temp_dir().join(format!(
            "tcode-session-truncated-{}.jsonl",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&path);
        {
            let (mut session, _) = Session::open(&path).unwrap();
            session.append(&Message::user("one")).unwrap();
            session.append(&Message::user("two")).unwrap();
            session.sync().unwrap();
        }
        // A crash mid-append leaves a partial JSON line behind.
        let mut file = OpenOptions::new().append(true).open(&path).unwrap();
        file.write_all(b"{\"type\":\"message\",\"id\":9,\"mess")
            .unwrap();
        file.flush().unwrap();
        drop(file);

        let (session, messages) = Session::open(&path).unwrap();
        assert_eq!(messages.len(), 2);
        assert_eq!(messages[1].text(), "two");
        drop(session);
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn peek_reads_without_locking() {
        let path =
            std::env::temp_dir().join(format!("tcode-session-peek-{}.jsonl", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let (mut session, _) = Session::open(&path).unwrap();
        session.append(&Message::user("hello")).unwrap();
        session.set_title("greeting").unwrap();
        let (title, messages) = Session::peek(&path).unwrap();
        assert_eq!(title.as_deref(), Some("greeting"));
        assert_eq!(messages.len(), 1);
        drop(session);
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn peek_summary_reads_title_and_first_user_message() {
        let path = std::env::temp_dir().join(format!(
            "tcode-session-summary-{}.jsonl",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&path);
        let (mut session, _) = Session::open(&path).unwrap();
        session
            .append(&Message::assistant(
                "preface",
                Usage::default(),
                StopReason::Stop,
            ))
            .unwrap();
        session.append(&Message::user("first question")).unwrap();
        session.append(&Message::user("second question")).unwrap();
        session.set_title("greeting").unwrap();
        let (title, first_user) = Session::peek_summary(&path).unwrap();
        assert_eq!(title.as_deref(), Some("greeting"));
        assert_eq!(first_user.as_deref(), Some("first question"));
        drop(session);
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn history_page_reads_backward_from_disk_at_user_boundaries() {
        let path = std::env::temp_dir().join(format!(
            "tcode-session-history-{}.jsonl",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&path);
        {
            let (mut session, _) = Session::open(&path).unwrap();
            for turn in 0..6 {
                session
                    .append(&Message::user(format!("question {turn}")))
                    .unwrap();
                session
                    .append(&Message::assistant(
                        format!("answer {turn}"),
                        Usage::default(),
                        StopReason::Stop,
                    ))
                    .unwrap();
            }
            session.sync().unwrap();
        }

        let (mut session, messages) = Session::open(&path).unwrap();
        assert_eq!(messages.len(), 12);

        let page = session.history_page(12, 5).unwrap();
        assert_eq!(page.total, 12);
        assert_eq!(page.end_index, 12);
        assert_eq!(page.start_index, 6, "page must start at a user boundary");
        assert!(page.has_more);
        let texts: Vec<String> = page.messages.iter().map(Message::text).collect();
        assert_eq!(
            texts,
            vec![
                "question 3",
                "answer 3",
                "question 4",
                "answer 4",
                "question 5",
                "answer 5"
            ]
        );

        let older = session.history_page(page.start_index, 5).unwrap();
        assert_eq!(older.start_index, 0);
        assert_eq!(older.end_index, 6);
        assert!(!older.has_more);
        assert_eq!(older.messages.len(), 6);
        assert_eq!(older.messages[0].text(), "question 0");

        let beyond = session.history_page(99, 5).unwrap();
        assert!(beyond.messages.is_empty());
        assert!(!beyond.has_more);
        assert_eq!(beyond.end_index, 99);

        session.append(&Message::user("question 6")).unwrap();
        session
            .append(&Message::assistant(
                "answer 6",
                Usage::default(),
                StopReason::Stop,
            ))
            .unwrap();
        let latest = session.history_page(14, 4).unwrap();
        assert_eq!(
            (latest.start_index, latest.end_index, latest.total),
            (10, 14, 14)
        );
        assert!(latest.has_more);
        assert_eq!(
            latest
                .messages
                .iter()
                .map(Message::text)
                .collect::<Vec<_>>(),
            vec!["question 5", "answer 5", "question 6", "answer 6"]
        );

        drop(session);
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn history_pages_align_both_edges_to_turn_boundaries() {
        use crate::message::{ContentBlock, ToolCall, ToolResult};
        let path = std::env::temp_dir().join(format!(
            "tcode-session-page-bounds-{}.jsonl",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&path);
        let call = Message::assistant_blocks(
            vec![ContentBlock::ToolCall(ToolCall {
                id: std::sync::Arc::from("call_1"),
                name: std::sync::Arc::from("read"),
                arguments: std::sync::Arc::from("{}"),
            })],
            Usage::default(),
            StopReason::Stop,
        );
        let result = Message::tool(ToolResult {
            call_id: std::sync::Arc::from("call_1"),
            content: "tool result".to_string(),
            is_error: false,
            usage: None,
            attachments: Vec::new(),
        });
        let messages = vec![
            Message::user("q0"),
            Message::assistant("a0", Usage::default(), StopReason::Stop),
            Message::user("q1"),
            call,
            result,
            Message::assistant("a1", Usage::default(), StopReason::Stop),
            Message::user("q2"),
            Message::assistant("a2", Usage::default(), StopReason::Stop),
        ];
        {
            let (mut session, _) = Session::open(&path).unwrap();
            for message in &messages {
                session.append(message).unwrap();
            }
            session.sync().unwrap();
        }
        let (session, _) = Session::open(&path).unwrap();

        // A forward reload requested mid-turn must extend to the next user
        // boundary and keep the whole tool-call turn in one page.
        let page = session.history_page(4, 2).unwrap();
        assert_eq!((page.start_index, page.end_index, page.total), (2, 6, 8));
        assert!(page.has_more);
        assert_eq!(page.messages.len(), 4);
        assert_eq!(page.messages[0].text(), "q1");
        assert!(page.messages[1].tool_calls().next().is_some());
        assert_eq!(
            page.messages[2].tool_results().next().unwrap().content,
            "tool result"
        );
        assert_eq!(page.messages[3].text(), "a1");
        let memory = history_page_from_messages(&messages, 4, 2);
        assert_eq!(
            (memory.start_index, memory.end_index, memory.total),
            (2, 6, 8)
        );
        assert_eq!(memory.messages.len(), page.messages.len());

        // A backward request ending on an existing boundary is unchanged.
        let older = session.history_page(2, 2).unwrap();
        assert_eq!((older.start_index, older.end_index), (0, 2));
        assert_eq!(older.messages.len(), 2);
        let memory_older = history_page_from_messages(&messages, 2, 2);
        assert_eq!((memory_older.start_index, memory_older.end_index), (0, 2));

        // The next forward reload starts at the previous aligned end.
        let newer = session.history_page(8, 2).unwrap();
        assert_eq!((newer.start_index, newer.end_index), (6, 8));
        assert_eq!(newer.messages.len(), 2);
        assert_eq!(newer.messages[0].text(), "q2");

        drop(session);
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn fork_copies_metadata_and_referenced_blobs() {
        use crate::message::{ContentBlock, ToolCall, ToolResult};
        let source = std::env::temp_dir().join(format!(
            "tcode-session-fork-meta-source-{}.jsonl",
            std::process::id()
        ));
        let target = std::env::temp_dir().join(format!(
            "tcode-session-fork-meta-target-{}.jsonl",
            std::process::id()
        ));
        let entry_target = std::env::temp_dir().join(format!(
            "tcode-session-fork-meta-entry-{}.jsonl",
            std::process::id()
        ));
        let files = [
            source.clone(),
            target.clone(),
            entry_target.clone(),
            sidecar_path(&source),
            sidecar_path(&target),
            sidecar_path(&entry_target),
        ];
        for file in &files {
            let _ = std::fs::remove_file(file);
        }
        for path in [&source, &target, &entry_target] {
            let _ = std::fs::remove_dir_all(path.with_extension("blobs"));
        }
        let hash = "a".repeat(64);
        let source_blob_dir = source.with_extension("blobs");
        std::fs::create_dir_all(&source_blob_dir).unwrap();
        std::fs::write(source_blob_dir.join(&hash), "full tool output").unwrap();
        let usage = Usage {
            input: 7,
            output: 3,
            ..Usage::default()
        };
        {
            let (mut session, _) = Session::open(&source).unwrap();
            session.set_title("source title").unwrap();
            session.record_model("model-a").unwrap();
            session.record_variant(Some("high")).unwrap();
            session
                .record_tool_change(&["search".to_string()], &[])
                .unwrap();
            session.record_subagent_usage(usage).unwrap();
            session.append(&Message::user("question")).unwrap();
            session
                .append(&Message::assistant_blocks(
                    vec![ContentBlock::ToolCall(ToolCall {
                        id: std::sync::Arc::from("call_1"),
                        name: std::sync::Arc::from("read"),
                        arguments: std::sync::Arc::from(format!(r#"{{"path":"blob://{hash}"}}"#)),
                    })],
                    Usage::default(),
                    StopReason::Stop,
                ))
                .unwrap();
            session
                .append(&Message::tool(ToolResult {
                    call_id: std::sync::Arc::from("call_1"),
                    content: format!("head [full output: blob://{hash}]"),
                    is_error: false,
                    usage: None,
                    attachments: Vec::new(),
                }))
                .unwrap();
            session
                .append(&Message::assistant(
                    "answer",
                    Usage::default(),
                    StopReason::Stop,
                ))
                .unwrap();
        }

        let (fork, messages) = Session::fork(&source, &target, None).unwrap();
        assert_eq!(messages.len(), 4);
        assert_eq!(fork.title(), Some("source title"));
        assert_eq!(fork.recorded_model(), Some("model-a"));
        assert_eq!(fork.recorded_variant(), Some("high"));
        assert!(fork.recorded_tools().contains("search"));
        assert_eq!(fork.subagent_usage(), usage);
        assert_eq!(
            std::fs::read_to_string(target.with_extension("blobs").join(&hash)).unwrap(),
            "full tool output"
        );
        drop(fork);

        let (reopened, loaded) = Session::open(&target).unwrap();
        assert_eq!(loaded.len(), 4);
        assert_eq!(reopened.title(), Some("source title"));
        assert_eq!(reopened.recorded_model(), Some("model-a"));
        assert_eq!(reopened.recorded_variant(), Some("high"));
        assert!(reopened.recorded_tools().contains("search"));
        assert_eq!(reopened.subagent_usage(), usage);
        drop(reopened);

        let (entry_fork, entry_messages) = Session::fork_entry(&source, &entry_target, 3).unwrap();
        assert_eq!(entry_messages.len(), 3);
        assert_eq!(entry_fork.recorded_variant(), Some("high"));
        assert_eq!(
            std::fs::read_to_string(entry_target.with_extension("blobs").join(&hash)).unwrap(),
            "full tool output"
        );
        drop(entry_fork);

        for file in &files {
            let _ = std::fs::remove_file(file);
        }
        for path in [&source, &target, &entry_target] {
            let _ = std::fs::remove_dir_all(path.with_extension("blobs"));
        }
    }

    #[test]
    fn history_page_follows_active_branch_after_compaction() {
        let path = std::env::temp_dir().join(format!(
            "tcode-session-history-compact-{}.jsonl",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&path);
        let (mut session, _) = Session::open(&path).unwrap();
        session.append(&Message::user("old question")).unwrap();
        session
            .append(&Message::assistant(
                "old answer",
                Usage::default(),
                StopReason::Stop,
            ))
            .unwrap();
        session.append(&Message::user("kept question")).unwrap();
        session
            .append(&Message::assistant(
                "kept answer",
                Usage::default(),
                StopReason::Stop,
            ))
            .unwrap();
        session.checkpoint("summary so far", 2).unwrap();

        let page = session.history_page(3, 10).unwrap();
        assert_eq!(page.total, 3);
        assert_eq!(page.start_index, 0);
        assert!(!page.has_more);
        let texts: Vec<String> = page.messages.iter().map(Message::text).collect();
        assert_eq!(
            texts,
            vec!["summary so far", "kept question", "kept answer"]
        );

        drop(session);
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn fresh_session_log_is_within_empty_threshold_until_first_message() {
        let path = std::env::temp_dir().join(format!(
            "tcode-empty-threshold-{}-{}.jsonl",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let (mut session, _) = Session::open(&path).unwrap();
        let empty_len = std::fs::metadata(&path).unwrap().len();
        assert!(
            empty_len <= EMPTY_SESSION_MAX_BYTES,
            "empty meta-only log was {empty_len} bytes"
        );
        session.append(&Message::user("hi")).unwrap();
        let nonempty_len = std::fs::metadata(&path).unwrap().len();
        assert!(
            nonempty_len > EMPTY_SESSION_MAX_BYTES,
            "message log was only {nonempty_len} bytes"
        );
        drop(session);
        let _ = remove_session_files(&path);
    }

    fn set_log_age(path: &Path, seconds_ago: u64) {
        let when = SystemTime::now() - std::time::Duration::from_secs(seconds_ago);
        let file = OpenOptions::new().write(true).open(path).unwrap();
        file.set_modified(when).unwrap();
    }

    fn cleanup_test_root(label: &str) -> PathBuf {
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!(
            "tcode-cleanup-{label}-{}-{stamp}",
            std::process::id()
        ));
        std::fs::create_dir_all(&root).unwrap();
        root
    }

    #[test]
    fn cleanup_sessions_prunes_stale_logs_and_derived_files() {
        let root = cleanup_test_root("prune");
        let bucket = root.join("tmp-smoke-deadbeef");
        std::fs::create_dir_all(&bucket).unwrap();

        let empty = bucket.join("session-empty.jsonl");
        {
            let (_session, _) = Session::open(&empty).unwrap();
        }
        set_log_age(&empty, 48 * 3_600);

        let old = bucket.join("session-old.jsonl");
        {
            let (mut session, _) = Session::open(&old).unwrap();
            session.append(&Message::user("old test task")).unwrap();
        }
        set_log_age(&old, 48 * 3_600);

        let fresh = bucket.join("session-fresh.jsonl");
        {
            let (mut session, _) = Session::open(&fresh).unwrap();
            session.append(&Message::user("fresh task")).unwrap();
        }
        let blobs = fresh.with_extension("blobs");
        std::fs::create_dir_all(&blobs).unwrap();
        let orphan_blob = blobs.join("a".repeat(64));
        std::fs::write(&orphan_blob, b"orphan").unwrap();

        let active = bucket.join("session-active.jsonl");
        let open_active = {
            let (mut session, _) = Session::open(&active).unwrap();
            session.append(&Message::user("active task")).unwrap();
            session
        };
        set_log_age(&active, 40 * 86_400);

        let orphan_idx = bucket.join("ghost.idx");
        let orphan_blobs = bucket.join("ghost.blobs");
        let orphan_undo = bucket.join("ghost.undo-deadbeef");
        std::fs::write(&orphan_idx, b"{}").unwrap();
        std::fs::create_dir_all(&orphan_blobs).unwrap();
        std::fs::create_dir_all(&orphan_undo).unwrap();

        let report = cleanup_sessions_at(
            &root,
            SessionCleanupOptions {
                apply: true,
                max_age_days: 30,
                empty_age_hours: 24,
                tmp_age_hours: 24,
            },
        )
        .unwrap();
        drop(open_active);

        assert_eq!(report.scanned_sessions, 4);
        assert_eq!(report.sessions_removed, 2);
        assert_eq!(report.empty_sessions_removed, 1);
        assert_eq!(report.expired_sessions_removed, 1);
        assert_eq!(report.skipped_active, 1);
        assert_eq!(report.blobs_removed, 1);
        assert_eq!(report.derived_removed, 3);
        assert!(!empty.exists());
        assert!(!old.exists());
        assert!(fresh.exists());
        assert!(active.exists());
        assert!(!orphan_blob.exists());
        assert!(!orphan_idx.exists());
        assert!(!orphan_blobs.exists());
        assert!(!orphan_undo.exists());
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn cleanup_sessions_dry_run_keeps_files_and_empty_bucket_is_removed_on_apply() {
        let root = cleanup_test_root("dry");
        let bucket = root.join("project-deadbeef");
        std::fs::create_dir_all(&bucket).unwrap();
        let expired = bucket.join("session-expired.jsonl");
        {
            let (mut session, _) = Session::open(&expired).unwrap();
            session.append(&Message::user("old work")).unwrap();
        }
        set_log_age(&expired, 31 * 86_400);

        let options = SessionCleanupOptions {
            apply: false,
            max_age_days: 30,
            empty_age_hours: 24,
            tmp_age_hours: 24,
        };
        let dry = cleanup_sessions_at(&root, options).unwrap();
        assert_eq!(dry.sessions_removed, 1);
        assert!(expired.exists());
        assert!(bucket.exists());

        let applied = cleanup_sessions_at(
            &root,
            SessionCleanupOptions {
                apply: true,
                ..options
            },
        )
        .unwrap();
        assert_eq!(applied.sessions_removed, 1);
        assert_eq!(applied.project_dirs_removed, 1);
        assert!(!expired.exists());
        assert!(!bucket.exists());
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn latest_session_picks_the_newest_file() {
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root =
            std::env::temp_dir().join(format!("tcode-latest-{}-{stamp}", std::process::id()));
        let cwd = root.join("project");
        std::fs::create_dir_all(&cwd).unwrap();
        // Point the session root at a scratch directory for this test.
        let previous = std::env::var_os(SESSION_DIR_ENV);
        std::env::set_var(SESSION_DIR_ENV, root.join("sessions"));
        let bucket = project_session_dir(&cwd);
        std::fs::create_dir_all(&bucket).unwrap();
        let older = bucket.join("session-1.jsonl");
        let newer = bucket.join("session-2.jsonl");
        {
            let (mut session, _) = Session::open(&older).unwrap();
            session.append(&Message::user("older")).unwrap();
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
        {
            let (mut session, _) = Session::open(&newer).unwrap();
            session.append(&Message::user("newer")).unwrap();
        }
        assert_eq!(latest_session(&cwd), Some(newer.clone()));
        let empty = bucket.join("session-3.jsonl");
        {
            let (_session, _) = Session::open(&empty).unwrap();
        }
        assert_eq!(latest_session(&cwd), Some(newer));
        match previous {
            Some(value) => std::env::set_var(SESSION_DIR_ENV, value),
            None => std::env::remove_var(SESSION_DIR_ENV),
        }
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn torn_tail_is_backed_up_truncated_and_next_append_survives_reopen() {
        let path = std::env::temp_dir().join(format!(
            "tcode-session-torn-{}-{}.jsonl",
            std::process::id(),
            crate::storage::random_token()
        ));
        let backup = path.with_extension("jsonl.bak");
        let files = [path.clone(), sidecar_path(&path), backup.clone()];
        for file in &files {
            let _ = std::fs::remove_file(file);
        }
        {
            let (mut session, _) = Session::open(&path).unwrap();
            session.append(&Message::user("first")).unwrap();
        }
        // Simulate a crash mid-record: append an unterminated JSON line.
        {
            use std::io::Write as _;
            let mut file = std::fs::OpenOptions::new()
                .append(true)
                .open(&path)
                .unwrap();
            file.write_all(br#"{"type":"message","id":9,"parent":1,"message":{"role":"user""#)
                .unwrap();
        }
        let (mut session, messages) = Session::open(&path).unwrap();
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].text(), "first");
        let notice = session.take_recovery_notice().expect("recovery notice");
        assert!(notice.contains("torn tail"), "{notice}");
        let saved = std::fs::read_to_string(&backup).unwrap();
        assert!(saved.contains("\"type\":\"message\""), "{saved}");
        assert!(saved.ends_with("\"role\":\"user\""), "{saved}");
        session.append(&Message::user("second")).unwrap();
        drop(session);

        let (mut reopened, messages) = Session::open(&path).unwrap();
        assert!(reopened.take_recovery_notice().is_none());
        let texts: Vec<String> = messages
            .iter()
            .map(|message| message.text().to_string())
            .collect();
        assert_eq!(texts, ["first", "second"]);
        for file in &files {
            let _ = std::fs::remove_file(file);
        }
    }

    #[test]
    fn invalid_utf8_tail_is_repaired_instead_of_hiding_records() {
        let path = std::env::temp_dir().join(format!(
            "tcode-session-utf8-{}-{}.jsonl",
            std::process::id(),
            crate::storage::random_token()
        ));
        let backup = path.with_extension("jsonl.bak");
        let files = [path.clone(), sidecar_path(&path), backup.clone()];
        for file in &files {
            let _ = std::fs::remove_file(file);
        }
        {
            let (mut session, _) = Session::open(&path).unwrap();
            session.append(&Message::user("kept")).unwrap();
        }
        {
            use std::io::Write as _;
            let mut file = std::fs::OpenOptions::new()
                .append(true)
                .open(&path)
                .unwrap();
            file.write_all(b"\xff\xfe\n").unwrap();
        }
        let (mut session, messages) = Session::open(&path).unwrap();
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].text(), "kept");
        assert!(session.take_recovery_notice().is_some());
        assert_eq!(std::fs::read(&backup).unwrap(), b"\xff\xfe\n");
        for file in &files {
            let _ = std::fs::remove_file(file);
        }
    }

    #[test]
    fn session_dir_log_sidecar_and_copied_blobs_are_owner_only() {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let base = std::env::temp_dir().join(format!(
                "tcode-session-perms-{}-{}",
                std::process::id(),
                crate::storage::random_token()
            ));
            let bucket = base.join("sessions").join("project-12345678");
            let path = bucket.join("session-1.jsonl");
            let (mut session, _) = Session::open(&path).unwrap();
            session.append(&Message::user("hello")).unwrap();
            drop(session);

            let hash = "a".repeat(64);
            let source_blob_dir = base.join("source.blobs");
            std::fs::create_dir_all(&source_blob_dir).unwrap();
            std::fs::write(source_blob_dir.join(&hash), "full tool output").unwrap();
            let target_blob_dir = base.join("target.blobs");
            let messages = vec![Message::user(format!("[full output: blob://{hash}]"))];
            copy_referenced_blobs(&messages, &source_blob_dir, &target_blob_dir).unwrap();

            let mode = |path: &Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode(&bucket), 0o700);
            assert_eq!(mode(&path), 0o600);
            assert_eq!(mode(&sidecar_path(&path)), 0o600);
            assert_eq!(mode(&bucket.join(SESSION_CATALOG_FILE)), 0o600);
            assert_eq!(mode(&target_blob_dir), 0o700);
            assert_eq!(mode(&target_blob_dir.join(&hash)), 0o600);
            let _ = std::fs::remove_dir_all(&base);
        }
    }

    #[test]
    fn goal_records_roundtrip_clear_and_branch() {
        let path = std::env::temp_dir().join(format!(
            "tcode-session-goal-{}-{}.jsonl",
            std::process::id(),
            crate::storage::random_token()
        ));
        let goal_a = Goal::new("branch a", Some(100)).unwrap();
        let goal_b = Goal::new("branch b", None).unwrap();
        {
            let (mut session, _) = Session::open(&path).unwrap();
            session.append(&Message::user("first")).unwrap();
            session.record_goal(Some(&goal_a)).unwrap();
            session.append(&Message::user("second")).unwrap();
            session.record_goal(Some(&goal_b)).unwrap();
        }
        {
            let (mut session, _) = Session::open(&path).unwrap();
            assert_eq!(session.goal(), Some(&goal_b));
            // Switching to the first message's leaf restores the earlier goal.
            let leaf = session
                .index
                .by_id
                .iter()
                .min_by_key(|(id, _)| **id)
                .map(|(id, _)| *id)
                .unwrap();
            session.switch_leaf(leaf).unwrap();
            assert_eq!(session.goal(), Some(&goal_a));
            session.record_goal(None).unwrap();
        }
        {
            let (session, _) = Session::open(&path).unwrap();
            assert!(session.goal().is_none());
        }
        let _ = crate::session::remove_session_files(&path);
    }

    #[test]
    fn todo_records_roundtrip_and_branch() {
        let path = std::env::temp_dir().join(format!(
            "tcode-session-todo-{}-{}.jsonl",
            std::process::id(),
            crate::storage::random_token()
        ));
        let first = vec![crate::tool::TodoItem {
            id: 1,
            text: "step one".to_string(),
            status: crate::tool::TodoStatus::InProgress,
            evidence: None,
            waiting_on: None,
        }];
        let second = vec![
            crate::tool::TodoItem {
                id: 1,
                text: "step one".to_string(),
                status: crate::tool::TodoStatus::Done,
                evidence: Some("tests passed".to_string()),
                waiting_on: None,
            },
            crate::tool::TodoItem {
                id: 2,
                text: "step two".to_string(),
                status: crate::tool::TodoStatus::Pending,
                evidence: None,
                waiting_on: Some(vec!["job:7".to_string()]),
            },
        ];
        {
            let (mut session, _) = Session::open(&path).unwrap();
            session.append(&Message::user("first")).unwrap();
            session.record_todos(&first).unwrap();
            session.append(&Message::user("second")).unwrap();
            session.record_todos(&second).unwrap();
        }
        {
            let (mut session, _) = Session::open(&path).unwrap();
            assert_eq!(session.todos(), second.as_slice());
            let first_leaf = session
                .index
                .by_id
                .iter()
                .min_by_key(|(id, _)| **id)
                .map(|(id, _)| *id)
                .unwrap();
            session.switch_leaf(first_leaf).unwrap();
            assert_eq!(session.todos(), first.as_slice());
        }
        let _ = crate::session::remove_session_files(&path);
    }

    #[test]
    fn goal_survives_session_fork() {
        let source = std::env::temp_dir().join(format!(
            "tcode-session-goal-fork-{}-{}.jsonl",
            std::process::id(),
            crate::storage::random_token()
        ));
        let target = std::env::temp_dir().join(format!(
            "tcode-session-goal-fork-target-{}-{}.jsonl",
            std::process::id(),
            crate::storage::random_token()
        ));
        let goal = Goal::new("fork me", Some(50)).unwrap();
        {
            let (mut session, _) = Session::open(&source).unwrap();
            session.append(&Message::user("work")).unwrap();
            session.record_goal(Some(&goal)).unwrap();
        }
        let (forked, _) = Session::fork(&source, &target, None).unwrap();
        assert_eq!(forked.goal(), Some(&goal));
        let _ = crate::session::remove_session_files(&source);
        let _ = crate::session::remove_session_files(&target);
    }

    #[test]
    fn append_record_serializes_and_writes_in_one_call() {
        struct CountingWriter {
            bytes: Vec<u8>,
            writes: usize,
        }
        impl std::io::Write for CountingWriter {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                self.writes += 1;
                self.bytes.extend_from_slice(buf);
                Ok(buf.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let mut writer = CountingWriter {
            bytes: Vec::new(),
            writes: 0,
        };
        write_record(&mut writer, &SessionRecord::Leaf { id: 7 }).unwrap();
        assert_eq!(writer.writes, 1);
        assert!(writer.bytes.ends_with(b"\n"));
        let value: serde_json::Value = serde_json::from_slice(&writer.bytes).unwrap();
        assert_eq!(value["type"], "leaf");
        assert_eq!(value["id"], 7);
    }
}
