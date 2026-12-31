use crate::diagnostics::LspServerConfig;
use crate::goal::Goal;
use crate::message::{AttachmentBlock, ToolCall, Usage};
use crate::output::OutputBudget;
use crate::storage::{self, private_dir, write_private_new_file};
use crate::workspace::{FileOp, FileTouch, WorkspaceActivity, WriteScope};
use async_trait::async_trait;
use ignore::WalkBuilder;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};
use tokio_util::sync::CancellationToken;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolTier {
    Read,
    Write,
    Exec,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RiskLevel {
    #[default]
    Safe,
    Low,
    Confirm,
    Catastrophic,
}

#[derive(Debug, Clone)]
pub struct ToolReview {
    pub summary: String,
    pub risk: RiskLevel,
    pub details: Option<String>,
}

impl ToolReview {
    pub fn new(summary: impl Into<String>, risk: RiskLevel) -> Self {
        Self {
            summary: summary.into(),
            risk,
            details: None,
        }
    }

    pub fn with_details(mut self, details: impl Into<String>) -> Self {
        self.details = Some(details.into());
        self
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolSpec {
    pub name: String,
    pub description: String,
    pub parameters: Value,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ToolUi {
    Read {
        path: String,
        lines: usize,
    },
    Write {
        path: String,
        bytes: usize,
    },
    Edit {
        path: String,
        edits: usize,
    },
    Bash {
        command: String,
        exit_code: Option<i32>,
    },
    Search {
        pattern: String,
        matches: usize,
    },
    Glob {
        pattern: String,
        files: usize,
    },
    Job {
        id: Option<u64>,
        status: String,
    },
    Summary {
        text: String,
    },
}

#[derive(Debug, Clone)]
pub struct ToolOutput {
    /// Model-facing body from the tool; the agent fits it to the shared
    /// output budget once before trailers and the blob handle are appended.
    pub content: String,
    /// Short UI-facing summary.
    pub summary: String,
    /// True when the command ran but its result should be treated as an error.
    pub is_error: bool,
    /// Unabridged output that the agent spills to a blob handle when non-empty.
    pub full: Option<String>,
    /// Model-facing text appended after the budgeted body (paging hints, limit
    /// notices). The agent appends it after truncation so it is never cut.
    pub trailer: String,
    /// Provider usage incurred by a child agent, if any.
    pub usage: Option<Usage>,
    /// Tools that `tool_search` wants the agent to expose next turn.
    pub activate: Vec<String>,
    /// Typed metadata for the terminal UI.
    pub ui: Option<ToolUi>,
    /// Images returned by the tool for the model and transcript.
    pub attachments: Vec<AttachmentBlock>,
}

impl ToolOutput {
    pub fn new(content: impl Into<String>, summary: impl Into<String>) -> Self {
        Self {
            content: content.into(),
            summary: summary.into(),
            is_error: false,
            full: None,
            trailer: String::new(),
            usage: None,
            activate: Vec::new(),
            ui: None,
            attachments: Vec::new(),
        }
    }

    pub fn error(content: impl Into<String>, summary: impl Into<String>) -> Self {
        Self {
            content: content.into(),
            summary: summary.into(),
            is_error: true,
            full: None,
            trailer: String::new(),
            usage: None,
            activate: Vec::new(),
            ui: None,
            attachments: Vec::new(),
        }
    }

    pub fn with_full(mut self, full: impl Into<String>) -> Self {
        self.full = Some(full.into());
        self
    }

    pub fn with_trailer(mut self, trailer: impl Into<String>) -> Self {
        self.trailer = trailer.into();
        self
    }

    pub fn with_usage(mut self, usage: Usage) -> Self {
        self.usage = Some(usage);
        self
    }

    pub fn with_activate(mut self, activate: Vec<String>) -> Self {
        self.activate = activate;
        self
    }

    pub fn with_ui(mut self, ui: ToolUi) -> Self {
        self.ui = Some(ui);
        self
    }

    pub fn with_attachments(mut self, attachments: Vec<AttachmentBlock>) -> Self {
        self.attachments = attachments;
        self
    }
}

#[derive(Debug, thiserror::Error)]
pub enum ToolError {
    #[error("{0}")]
    Message(String),
    #[error("path denied: {0}")]
    PathDenied(String),
    #[error("cancelled")]
    Cancelled,
}

impl ToolError {
    pub fn io(error: std::io::Error) -> Self {
        Self::Message(error.to_string())
    }
}

/// Best-effort live output sink for a running tool call. Tools throttle their
/// own updates; the model never sees these chunks (only the final result).
pub type ToolProgress = Arc<dyn Fn(&str) + Send + Sync>;

#[async_trait]
pub trait Tool: Send + Sync {
    fn name(&self) -> &str;
    fn description(&self) -> &str;
    fn schema(&self) -> Value;
    fn tier(&self) -> ToolTier;
    fn parallel_safe(&self) -> bool {
        false
    }

    /// Short behavioral rules contributed to the system prompt while this tool
    /// is active. Keep mechanics in `description`; use this for concise rules
    /// the model should apply when choosing and using the tool.
    fn prompt_guidelines(&self) -> &'static [&'static str] {
        &[]
    }

    /// Lazy tools stay out of the provider schema until `tool_search`
    /// activates them.
    fn lazy(&self) -> bool {
        false
    }

    /// Notifies stateful tools that the session model or thinking effort
    /// changed, so subagent launchers do not keep spawning with stale config.
    fn on_model_change(&self, _model: &str, _reasoning_effort: Option<&str>) {}

    /// Optional pre-execution review (bash risk classification, protected writes).
    fn review(&self, args: &Value) -> Result<ToolReview, ToolError> {
        Ok(ToolReview::new(args.to_string(), RiskLevel::Confirm))
    }

    /// Deterministic gate that runs before approval. Returning an error hands
    /// the message back to the model as the tool result without prompting or
    /// reviewing the call (for example a destructive command that needs a
    /// justification retry).
    fn preflight(&self, _ctx: &ToolContext, _args: &Value) -> Result<(), ToolError> {
        Ok(())
    }

    async fn execute(
        &self,
        ctx: &ToolContext,
        args: Value,
        cancel: CancellationToken,
    ) -> Result<ToolOutput, ToolError>;

    /// Same as [`Tool::execute`], with an optional live-output callback for
    /// UIs. Tools that produce incremental output (for example `bash`)
    /// override this; the default ignores the callback.
    async fn execute_with_progress(
        &self,
        ctx: &ToolContext,
        args: Value,
        cancel: CancellationToken,
        progress: Option<ToolProgress>,
    ) -> Result<ToolOutput, ToolError> {
        let _ = progress;
        self.execute(ctx, args, cancel).await
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TodoStatus {
    Pending,
    InProgress,
    Done,
    Cancelled,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TodoItem {
    pub id: u32,
    pub text: String,
    pub status: TodoStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub evidence: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub waiting_on: Option<Vec<String>>,
}

#[derive(Debug, Default)]
pub struct ToolState {
    pub todos: Vec<TodoItem>,
    pub next_todo_id: u32,
    /// Session goal controlled by the root agent's `goal` tool.
    pub goal: Option<Goal>,
}

const SNAPSHOT_MAX_BYTES: u64 = 16 * 1024 * 1024;
const SNAPSHOT_MAX_TURNS: usize = 20;
const CHECKPOINT_MAX_FILES: usize = 8_000;
const CHECKPOINT_MAX_TOTAL_BYTES: u64 = 128 * 1024 * 1024;

#[derive(Debug, Clone, Serialize, Deserialize)]
struct SnapshotFile {
    path: PathBuf,
    /// `None` means the file did not exist before the first write.
    before: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct SnapshotManifest {
    files: Vec<SnapshotFile>,
    /// Complete workspace state captured at turn start. `None` falls back to
    /// write/edit pre-images only (for example when the workspace exceeds the
    /// checkpoint limits or cannot be scanned).
    #[serde(default)]
    workspace: Option<WorkspaceSnapshot>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct WorkspaceSnapshot {
    captured_at: SystemTime,
    dirs: Vec<PathBuf>,
    entries: Vec<WorkspaceEntry>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct WorkspaceEntry {
    path: PathBuf,
    kind: WorkspaceKind,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum WorkspaceKind {
    File { hash: String },
    Symlink { target: PathBuf },
}

fn workspace_walker(root: &Path, exclude: PathBuf) -> WalkBuilder {
    let mut builder = WalkBuilder::new(root);
    builder
        .hidden(false)
        .git_ignore(true)
        .git_global(true)
        .git_exclude(true)
        .require_git(false)
        .follow_links(false)
        .filter_entry(move |entry| {
            if entry.path() == exclude {
                return false;
            }
            !matches!(entry.file_name().to_str(), Some(".git" | ".hg" | ".svn"))
        });
    builder
}

fn workspace_objects_dir(root: &Path) -> PathBuf {
    root.join("objects")
}

fn workspace_object_path(root: &Path, hash: &str) -> PathBuf {
    workspace_objects_dir(root).join(hash)
}

/// Filesystem timestamps can be coarser than `SystemTime::now` (FAT uses two
/// seconds), so give freshly created entries a small window past capture time.
fn modified_since(modified: SystemTime, captured_at: SystemTime) -> bool {
    match captured_at.duration_since(modified) {
        Ok(age) => age <= Duration::from_secs(2),
        Err(_) => true,
    }
}

#[cfg(unix)]
fn create_workspace_symlink(target: &Path, link: &Path) -> std::io::Result<()> {
    std::os::unix::fs::symlink(target, link)
}

#[cfg(windows)]
fn create_workspace_symlink(target: &Path, link: &Path) -> std::io::Result<()> {
    std::os::windows::fs::symlink_file(target, link)
}

#[cfg(not(any(unix, windows)))]
fn create_workspace_symlink(_target: &Path, _link: &Path) -> std::io::Result<()> {
    Err(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        "symlinks are not supported on this platform",
    ))
}

#[derive(Debug)]
struct SnapshotTurn {
    id: u64,
    dir: PathBuf,
    manifest: SnapshotManifest,
}

#[derive(Debug, Default)]
struct SnapshotState {
    turns: Vec<SnapshotTurn>,
    next_id: u64,
    last_errors: Vec<String>,
}

/// Pre-images and workspace checkpoints grouped by user turn.
///
/// Snapshots live beside the session blobs so `/undo` still works after a
/// restart. Each turn captures a content-addressed copy of the workspace
/// (respecting gitignore files) so bash side effects are restored too; when a
/// workspace exceeds the checkpoint limits, write/edit pre-images remain the
/// fallback.
#[derive(Debug)]
pub struct FileSnapshots {
    root: PathBuf,
    roots: Vec<PathBuf>,
    state: Mutex<SnapshotState>,
}

impl FileSnapshots {
    pub fn new(root: PathBuf, roots: Vec<PathBuf>) -> std::io::Result<Self> {
        private_dir(&root)?;
        let mut turns = Vec::new();
        let mut max_id = 0;
        if let Ok(entries) = std::fs::read_dir(&root) {
            for entry in entries.flatten() {
                let Some(name) = entry.file_name().to_str().map(str::to_string) else {
                    continue;
                };
                let Some(id) = name
                    .strip_prefix("turn-")
                    .and_then(|value| value.parse::<u64>().ok())
                else {
                    continue;
                };
                max_id = max_id.max(id);
                if let Ok(manifest) = Self::read_manifest(&entry.path()) {
                    turns.push(SnapshotTurn {
                        id,
                        dir: entry.path(),
                        manifest,
                    });
                }
            }
        }
        turns.sort_by_key(|turn| turn.id);
        while turns.len() > SNAPSHOT_MAX_TURNS {
            let old = turns.remove(0);
            let _ = std::fs::remove_dir_all(old.dir);
        }
        Self::gc_workspace_objects(&root);
        Ok(Self {
            root,
            roots,
            state: Mutex::new(SnapshotState {
                turns,
                next_id: max_id.saturating_add(1).max(1),
                last_errors: Vec::new(),
            }),
        })
    }

    pub fn begin_turn(&self) {
        let Ok(mut state) = self.state.lock() else {
            return;
        };
        self.new_turn(&mut state);
    }

    pub fn clear(&self) {
        let Ok(mut state) = self.state.lock() else {
            return;
        };
        for turn in state.turns.drain(..) {
            let _ = std::fs::remove_dir_all(turn.dir);
        }
        let _ = std::fs::remove_dir_all(workspace_objects_dir(&self.root));
        state.next_id = 1;
        state.last_errors.clear();
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Records the file before the first write/edit in the current turn.
    pub fn snapshot_before_write(&self, path: &Path) -> Result<(), ToolError> {
        if !self.roots.iter().any(|root| path.starts_with(root)) {
            return Err(ToolError::PathDenied(format!(
                "{} is outside the workspace",
                path.display()
            )));
        }
        let mut state = self
            .state
            .lock()
            .map_err(|_| ToolError::Message("snapshot state poisoned".to_string()))?;
        if state.turns.is_empty() && !self.new_turn(&mut state) {
            return Err(ToolError::Message(
                "cannot create undo snapshot".to_string(),
            ));
        }
        let turn = state
            .turns
            .last_mut()
            .ok_or_else(|| ToolError::Message("cannot create undo snapshot".to_string()))?;
        if turn.manifest.files.iter().any(|file| file.path == path) {
            return Ok(());
        }
        let before = if path.exists() {
            let size = std::fs::metadata(path)
                .map_err(|error| ToolError::Message(format!("{}: {error}", path.display())))?
                .len();
            if size > SNAPSHOT_MAX_BYTES {
                return Err(ToolError::Message(format!(
                    "{} is too large to snapshot for undo ({} bytes)",
                    path.display(),
                    size
                )));
            }
            let bytes = std::fs::read(path)
                .map_err(|error| ToolError::Message(format!("{}: {error}", path.display())))?;
            let name = format!("blob-{}", turn.manifest.files.len());
            write_private_new_file(&turn.dir.join(&name), &bytes)
                .map_err(|error| ToolError::Message(format!("undo snapshot: {error}")))?;
            Some(name)
        } else {
            None
        };
        turn.manifest.files.push(SnapshotFile {
            path: path.to_path_buf(),
            before,
        });
        Self::write_manifest(turn)
            .map_err(|error| ToolError::Message(format!("undo snapshot: {error}")))
    }

    /// Restores the latest turn's workspace and snapshotted files. Returns the
    /// number restored/removed.
    pub fn undo_last_turn(&self) -> usize {
        let Ok(mut state) = self.state.lock() else {
            return 0;
        };
        state.last_errors.clear();
        let Some(turn) = state.turns.pop() else {
            return 0;
        };
        let mut changed = 0;
        let mut failed = false;
        let mut restored_paths = HashSet::new();
        if let Some(workspace) = turn.manifest.workspace.as_ref() {
            let (workspace_changed, errors, paths) = self.restore_workspace(workspace);
            changed += workspace_changed;
            restored_paths.extend(paths);
            if !errors.is_empty() {
                state.last_errors.extend(errors);
                failed = true;
            }
        }
        for file in &turn.manifest.files {
            if restored_paths.contains(&file.path) {
                continue;
            }
            if !self.roots.iter().any(|root| file.path.starts_with(root)) {
                state
                    .last_errors
                    .push(format!("{}: outside workspace", file.path.display()));
                failed = true;
                continue;
            }
            let result = match &file.before {
                Some(blob) => std::fs::read(turn.dir.join(blob))
                    .and_then(|bytes| std::fs::write(&file.path, bytes)),
                None => match std::fs::remove_file(&file.path) {
                    Ok(()) => Ok(()),
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
                    Err(error) => Err(error),
                },
            };
            match result {
                Ok(()) => changed += 1,
                Err(error) => {
                    state
                        .last_errors
                        .push(format!("{}: {error}", file.path.display()));
                    failed = true;
                }
            }
        }
        if failed {
            state.turns.push(turn);
        } else {
            let _ = std::fs::remove_dir_all(&turn.dir);
            Self::gc_workspace_objects(&self.root);
        }
        changed
    }

    /// Per-file errors from the most recent [`Self::undo_last_turn`].
    pub fn last_undo_errors(&self) -> Vec<String> {
        self.state
            .lock()
            .map(|state| state.last_errors.clone())
            .unwrap_or_default()
    }

    fn new_turn(&self, state: &mut SnapshotState) -> bool {
        let id = state.next_id.max(1);
        state.next_id = id.saturating_add(1);
        let dir = self.root.join(format!("turn-{id:06}"));
        if private_dir(&dir).is_err() {
            return false;
        }
        let turn = SnapshotTurn {
            id,
            dir,
            manifest: SnapshotManifest {
                files: Vec::new(),
                workspace: self.capture_workspace_snapshot(),
            },
        };
        if Self::write_manifest(&turn).is_err() {
            let _ = std::fs::remove_dir_all(&turn.dir);
            return false;
        }
        state.turns.push(turn);
        let mut pruned = false;
        while state.turns.len() > SNAPSHOT_MAX_TURNS {
            let old = state.turns.remove(0);
            let _ = std::fs::remove_dir_all(old.dir);
            pruned = true;
        }
        if pruned {
            Self::gc_workspace_objects(&self.root);
        }
        true
    }

    fn capture_workspace_snapshot(&self) -> Option<WorkspaceSnapshot> {
        let captured_at = SystemTime::now();
        let mut dirs = BTreeSet::new();
        let mut pending: BTreeMap<PathBuf, WorkspaceKind> = BTreeMap::new();
        let mut total_bytes = 0u64;
        for root in &self.roots {
            if !root.exists() {
                continue;
            }
            for result in workspace_walker(root, self.root.clone()).build() {
                let entry = result.ok()?;
                let path = entry.path().to_path_buf();
                let Some(file_type) = entry.file_type() else {
                    continue;
                };
                if file_type.is_dir() {
                    dirs.insert(path);
                } else if file_type.is_symlink() {
                    if pending.len() >= CHECKPOINT_MAX_FILES {
                        return None;
                    }
                    let target = std::fs::read_link(&path).ok()?;
                    pending.insert(path, WorkspaceKind::Symlink { target });
                } else if file_type.is_file() {
                    if pending.len() >= CHECKPOINT_MAX_FILES {
                        return None;
                    }
                    let size = entry.metadata().ok()?.len();
                    if size > SNAPSHOT_MAX_BYTES {
                        return None;
                    }
                    total_bytes = total_bytes.checked_add(size)?;
                    if total_bytes > CHECKPOINT_MAX_TOTAL_BYTES {
                        return None;
                    }
                    pending.insert(
                        path,
                        WorkspaceKind::File {
                            hash: String::new(),
                        },
                    );
                }
            }
        }
        let mut entries = Vec::with_capacity(pending.len());
        let mut read_bytes = 0u64;
        for (path, kind) in pending {
            let kind = match kind {
                WorkspaceKind::Symlink { target } => WorkspaceKind::Symlink { target },
                WorkspaceKind::File { .. } => {
                    let bytes = std::fs::read(&path).ok()?;
                    if bytes.len() as u64 > SNAPSHOT_MAX_BYTES {
                        return None;
                    }
                    read_bytes = read_bytes.checked_add(bytes.len() as u64)?;
                    if read_bytes > CHECKPOINT_MAX_TOTAL_BYTES {
                        return None;
                    }
                    let hash = blake3::hash(&bytes).to_hex().to_string();
                    self.store_workspace_object(&hash, &bytes).ok()?;
                    WorkspaceKind::File { hash }
                }
            };
            entries.push(WorkspaceEntry { path, kind });
        }
        Some(WorkspaceSnapshot {
            captured_at,
            dirs: dirs.into_iter().collect(),
            entries,
        })
    }

    fn store_workspace_object(&self, hash: &str, bytes: &[u8]) -> std::io::Result<()> {
        let dir = workspace_objects_dir(&self.root);
        private_dir(&dir)?;
        let target = dir.join(hash);
        if target.exists() {
            return Ok(());
        }
        let temp = dir.join(format!(".{hash}.tmp-{}", storage::random_token()));
        write_private_new_file(&temp, bytes)?;
        let result = std::fs::rename(&temp, &target);
        if result.is_err() {
            let _ = std::fs::remove_file(&temp);
            if target.exists() {
                return Ok(());
            }
            return result;
        }
        Ok(())
    }

    fn scan_current_workspace(&self) -> Option<(Vec<PathBuf>, Vec<PathBuf>)> {
        let mut dirs = BTreeSet::new();
        let mut entries = BTreeSet::new();
        for root in &self.roots {
            if !root.exists() {
                continue;
            }
            for result in workspace_walker(root, self.root.clone()).build() {
                let entry = result.ok()?;
                let path = entry.path().to_path_buf();
                let Some(file_type) = entry.file_type() else {
                    continue;
                };
                if file_type.is_dir() {
                    dirs.insert(path);
                } else if file_type.is_symlink() || file_type.is_file() {
                    entries.insert(path);
                }
            }
        }
        Some((dirs.into_iter().collect(), entries.into_iter().collect()))
    }

    fn workspace_path_has_symlink_ancestor(&self, path: &Path) -> bool {
        let Some(root) = self.roots.iter().find(|root| path.starts_with(root)) else {
            return true;
        };
        let mut current = path.parent();
        while let Some(parent) = current {
            if !parent.starts_with(root) {
                break;
            }
            if std::fs::symlink_metadata(parent)
                .map(|meta| meta.file_type().is_symlink())
                .unwrap_or(false)
            {
                return true;
            }
            if parent == root.as_path() {
                break;
            }
            current = parent.parent();
        }
        false
    }

    fn restore_workspace(
        &self,
        snapshot: &WorkspaceSnapshot,
    ) -> (usize, Vec<String>, HashSet<PathBuf>) {
        let mut changed = 0usize;
        let mut errors = Vec::new();
        let mut restored_paths = HashSet::new();
        for entry in &snapshot.entries {
            if !self.roots.iter().any(|root| entry.path.starts_with(root)) {
                errors.push(format!("{}: outside workspace", entry.path.display()));
            }
        }
        for dir in &snapshot.dirs {
            if !self.roots.iter().any(|root| dir.starts_with(root)) {
                errors.push(format!("{}: outside workspace", dir.display()));
            }
        }
        if !errors.is_empty() {
            return (changed, errors, restored_paths);
        }
        let Some((current_dirs, current_entries)) = self.scan_current_workspace() else {
            errors.push("cannot scan workspace for checkpoint restore".to_string());
            return (changed, errors, restored_paths);
        };
        let desired: HashMap<&Path, &WorkspaceEntry> = snapshot
            .entries
            .iter()
            .map(|entry| (entry.path.as_path(), entry))
            .collect();
        for path in &current_entries {
            if desired.contains_key(path.as_path()) {
                continue;
            }
            let modified = std::fs::symlink_metadata(path)
                .and_then(|meta| meta.modified())
                .ok();
            if !modified.is_some_and(|modified| modified_since(modified, snapshot.captured_at)) {
                continue;
            }
            match std::fs::remove_file(path) {
                Ok(()) => {
                    changed += 1;
                    restored_paths.insert(path.clone());
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => errors.push(format!("{}: {error}", path.display())),
            }
        }
        for dir in &snapshot.dirs {
            if std::fs::symlink_metadata(dir)
                .map(|meta| meta.is_dir())
                .unwrap_or(false)
            {
                continue;
            }
            if std::fs::symlink_metadata(dir)
                .map(|meta| meta.file_type().is_symlink())
                .unwrap_or(false)
            {
                errors.push(format!("{}: symlinked directory", dir.display()));
                continue;
            }
            if self.workspace_path_has_symlink_ancestor(dir) {
                errors.push(format!("{}: symlinked parent directory", dir.display()));
                continue;
            }
            if let Err(error) = std::fs::create_dir_all(dir) {
                errors.push(format!("{}: {error}", dir.display()));
            }
        }
        for entry in &snapshot.entries {
            let path = &entry.path;
            if self.workspace_path_has_symlink_ancestor(path) {
                errors.push(format!("{}: symlinked parent directory", path.display()));
                continue;
            }
            match &entry.kind {
                WorkspaceKind::File { hash } => {
                    let matches = std::fs::symlink_metadata(path)
                        .map(|meta| meta.is_file())
                        .unwrap_or(false)
                        && std::fs::read(path)
                            .map(|bytes| blake3::hash(&bytes).to_hex().to_string() == *hash)
                            .unwrap_or(false);
                    if matches {
                        continue;
                    }
                    let object = workspace_object_path(&self.root, hash);
                    let bytes = match std::fs::read(&object) {
                        Ok(bytes) => bytes,
                        Err(error) => {
                            errors.push(format!(
                                "{}: checkpoint object missing ({error})",
                                path.display()
                            ));
                            continue;
                        }
                    };
                    if let Some(parent) = path.parent() {
                        if let Err(error) = std::fs::create_dir_all(parent) {
                            errors.push(format!("{}: {error}", path.display()));
                            continue;
                        }
                    }
                    if let Ok(meta) = std::fs::symlink_metadata(path) {
                        if !meta.is_file() {
                            if meta.is_dir() {
                                errors.push(format!(
                                    "{}: checkpoint target is a directory",
                                    path.display()
                                ));
                                continue;
                            }
                            if let Err(error) = std::fs::remove_file(path) {
                                errors.push(format!("{}: {error}", path.display()));
                                continue;
                            }
                        }
                    }
                    match std::fs::write(path, &bytes) {
                        Ok(()) => {
                            changed += 1;
                            restored_paths.insert(path.clone());
                        }
                        Err(error) => errors.push(format!("{}: {error}", path.display())),
                    }
                }
                WorkspaceKind::Symlink { target } => {
                    let matches = std::fs::read_link(path)
                        .map(|existing| existing == *target)
                        .unwrap_or(false);
                    if matches {
                        continue;
                    }
                    if std::fs::symlink_metadata(path).is_ok() {
                        if let Err(error) = std::fs::remove_file(path) {
                            errors.push(format!("{}: {error}", path.display()));
                            continue;
                        }
                    }
                    if let Some(parent) = path.parent() {
                        if let Err(error) = std::fs::create_dir_all(parent) {
                            errors.push(format!("{}: {error}", path.display()));
                            continue;
                        }
                    }
                    match create_workspace_symlink(target, path) {
                        Ok(()) => {
                            changed += 1;
                            restored_paths.insert(path.clone());
                        }
                        Err(error) => errors.push(format!("{}: {error}", path.display())),
                    }
                }
            }
        }
        let desired_dirs: HashSet<&Path> = snapshot.dirs.iter().map(PathBuf::as_path).collect();
        let mut dirs = current_dirs;
        dirs.sort_by_key(|path| std::cmp::Reverse(path.components().count()));
        for dir in dirs {
            if desired_dirs.contains(dir.as_path()) {
                continue;
            }
            if self.roots.iter().any(|root| root == &dir) {
                continue;
            }
            let modified = std::fs::symlink_metadata(&dir)
                .and_then(|meta| meta.modified())
                .ok();
            if !modified.is_some_and(|modified| modified_since(modified, snapshot.captured_at)) {
                continue;
            }
            let empty = std::fs::read_dir(&dir)
                .map(|mut entries| entries.next().is_none())
                .unwrap_or(false);
            if empty {
                let _ = std::fs::remove_dir(&dir);
            }
        }
        (changed, errors, restored_paths)
    }

    fn gc_workspace_objects(root: &Path) {
        let mut referenced = HashSet::new();
        if let Ok(entries) = std::fs::read_dir(root) {
            for entry in entries.flatten() {
                let Some(name) = entry.file_name().to_str().map(str::to_string) else {
                    continue;
                };
                if !name.starts_with("turn-") {
                    continue;
                }
                let Ok(manifest) = Self::read_manifest(&entry.path()) else {
                    continue;
                };
                let Some(workspace) = manifest.workspace else {
                    continue;
                };
                for entry in workspace.entries {
                    if let WorkspaceKind::File { hash } = entry.kind {
                        referenced.insert(hash);
                    }
                }
            }
        }
        let Ok(entries) = std::fs::read_dir(workspace_objects_dir(root)) else {
            return;
        };
        for entry in entries.flatten() {
            let Some(name) = entry.file_name().to_str().map(str::to_string) else {
                continue;
            };
            if name.starts_with('.') || referenced.contains(&name) {
                continue;
            }
            let _ = std::fs::remove_file(entry.path());
        }
    }

    fn read_manifest(dir: &Path) -> std::io::Result<SnapshotManifest> {
        let bytes = std::fs::read(dir.join("manifest.json"))?;
        serde_json::from_slice(&bytes)
            .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error))
    }

    fn write_manifest(turn: &SnapshotTurn) -> std::io::Result<()> {
        let bytes = serde_json::to_vec(&turn.manifest)
            .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error))?;
        let temp = turn
            .dir
            .join(format!("manifest-{}.tmp", storage::random_token()));
        write_private_new_file(&temp, &bytes)?;
        if let Err(error) = std::fs::rename(&temp, turn.dir.join("manifest.json")) {
            let _ = std::fs::remove_file(&temp);
            return Err(error);
        }
        Ok(())
    }
}

fn read_snapshot_turn_dirs(root: &Path) -> std::io::Result<Vec<PathBuf>> {
    let entries = match std::fs::read_dir(root) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error),
    };
    let mut turns = Vec::new();
    for entry in entries {
        let entry = entry?;
        let Some(name) = entry.file_name().to_str().map(str::to_string) else {
            continue;
        };
        let Some(id) = name
            .strip_prefix("turn-")
            .and_then(|value| value.parse::<u64>().ok())
        else {
            continue;
        };
        let dir = entry.path();
        if FileSnapshots::read_manifest(&dir).is_ok() {
            turns.push((id, dir));
        }
    }
    turns.sort_by_key(|(id, _)| *id);
    Ok(turns.into_iter().map(|(_, dir)| dir).collect())
}

/// Copies snapshot turns from ordered source roots into `target_root`,
/// renumbering them 1..N and keeping the latest [`SNAPSHOT_MAX_TURNS`].
///
/// Sources are ordered from oldest to newest; duplicate source paths are
/// ignored. `target_root` may be one of the sources: the replacement is
/// staged in a sibling directory before swapping.
pub fn copy_undo_turns(sources: &[&Path], target_root: &Path) -> std::io::Result<()> {
    let mut turns = Vec::new();
    let mut seen = HashSet::new();
    for source in sources {
        if !seen.insert(*source) {
            continue;
        }
        turns.extend(read_snapshot_turn_dirs(source)?);
    }
    if turns.len() > SNAPSHOT_MAX_TURNS {
        let drop = turns.len() - SNAPSHOT_MAX_TURNS;
        turns.drain(..drop);
    }
    let parent = target_root.parent().ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("snapshot root {} has no parent", target_root.display()),
        )
    })?;
    std::fs::create_dir_all(parent)?;
    let name = target_root
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("undo");
    let nonce = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or(0);
    let mut suffix = 0u32;
    let mut temp = parent.join(format!(".{name}.tmp-{}-{nonce}", std::process::id()));
    while temp.exists() {
        suffix += 1;
        temp = parent.join(format!(
            ".{name}.tmp-{}-{nonce}-{suffix}",
            std::process::id()
        ));
    }
    let mut objects = HashSet::new();
    let copy_result = (|| -> std::io::Result<()> {
        private_dir(&temp)?;
        for (index, turn_dir) in turns.iter().enumerate() {
            let dest = temp.join(format!("turn-{:06}", index + 1));
            std::fs::create_dir_all(&dest)?;
            if let Ok(manifest) = FileSnapshots::read_manifest(turn_dir) {
                if let Some(workspace) = manifest.workspace {
                    for entry in workspace.entries {
                        if let WorkspaceKind::File { hash } = entry.kind {
                            objects.insert(hash);
                        }
                    }
                }
            }
            for entry in std::fs::read_dir(turn_dir)? {
                let entry = entry?;
                let Some(file_name) = entry.file_name().to_str().map(str::to_string) else {
                    continue;
                };
                if (file_name == "manifest.json" || file_name.starts_with("blob-"))
                    && entry.file_type()?.is_file()
                {
                    std::fs::copy(entry.path(), dest.join(file_name))?;
                }
            }
        }
        if !objects.is_empty() {
            let dest_objects = temp.join("objects");
            std::fs::create_dir_all(&dest_objects)?;
            for hash in &objects {
                let dest = dest_objects.join(hash);
                if dest.exists() {
                    continue;
                }
                let mut copied = false;
                for source in sources {
                    let candidate = workspace_object_path(source, hash);
                    if !candidate.is_file() {
                        continue;
                    }
                    if std::fs::hard_link(&candidate, &dest).is_err() {
                        std::fs::copy(&candidate, &dest)?;
                        let _ = storage::tighten_file(&dest);
                    }
                    copied = true;
                    break;
                }
                if !copied {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::NotFound,
                        format!("missing checkpoint object {hash}"),
                    ));
                }
            }
        }
        Ok(())
    })();
    if let Err(error) = copy_result {
        let _ = std::fs::remove_dir_all(&temp);
        return Err(error);
    }
    let mut suffix = 0u32;
    let mut backup = parent.join(format!(".{name}.old-{}-{nonce}", std::process::id()));
    while backup.exists() {
        suffix += 1;
        backup = parent.join(format!(
            ".{name}.old-{}-{nonce}-{suffix}",
            std::process::id()
        ));
    }
    let had_target = target_root.exists();
    if had_target {
        std::fs::rename(target_root, &backup)?;
    }
    if let Err(error) = std::fs::rename(&temp, target_root) {
        if had_target {
            let _ = std::fs::rename(&backup, target_root);
        }
        let _ = std::fs::remove_dir_all(&temp);
        return Err(error);
    }
    if had_target {
        let _ = std::fs::remove_dir_all(&backup);
    }
    Ok(())
}

#[derive(Debug)]
pub struct ToolContext {
    cwd: PathBuf,
    roots: Vec<PathBuf>,
    blob_dir: PathBuf,
    snapshots: Arc<FileSnapshots>,
    output_budget: OutputBudget,
    activity: Arc<WorkspaceActivity>,
    agent: String,
    write_scope: Option<Arc<WriteScope>>,
    lsp_servers: Arc<Vec<(String, LspServerConfig)>>,
    state: Mutex<ToolState>,
}

/// Agent, build and CI files that must not be silently accepted by auto mode.
/// Shared with subagent approvers so workers cannot bypass protected writes.
pub fn is_protected_write(tool: &str, args: &serde_json::Value) -> bool {
    if !matches!(tool, "write" | "edit") {
        return false;
    }
    let path = args
        .get("path")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("");
    is_protected_path(Path::new(path))
}

/// Path-based protection check. Matching is case-insensitive so a case-variant
/// spelling on a case-insensitive filesystem cannot slip past the raw-name
/// comparison.
///
/// The list follows Claude Code's protected paths: repository state and the
/// agent's own configuration. Project files such as `Cargo.toml`, `package.json`
/// or `AGENTS.md` are ordinary working files in Claude Code, codex, pi, omp and
/// jcode, so they are not protected here either.
pub fn is_protected_path(path: &Path) -> bool {
    let normalized = path.to_string_lossy().replace('\\', "/").to_lowercase();
    let name = normalized.rsplit('/').next().unwrap_or("");
    matches!(
        name,
        ".gitconfig"
            | ".gitmodules"
            | ".bashrc"
            | ".bash_profile"
            | ".bash_login"
            | ".bash_aliases"
            | ".bash_logout"
            | ".zshrc"
            | ".zprofile"
            | ".zshenv"
            | ".zlogin"
            | ".zlogout"
            | ".profile"
            | ".envrc"
            | ".npmrc"
            | ".yarnrc"
            | ".yarnrc.yml"
            | ".mcp.json"
            | ".claude.json"
            | ".bunfig.toml"
            | "bunfig.toml"
    ) || PROTECTED_DIRS
        .iter()
        .any(|dir| normalized_has_dir(&normalized, dir))
}

/// Directories whose contents hold repository state or agent configuration.
const PROTECTED_DIRS: &[&str] = &[
    ".git",
    ".cargo",
    ".tilde",
    ".claude",
    ".vscode",
    ".idea",
    ".husky",
    ".devcontainer",
    ".yarn",
    ".mvn",
    ".config/git",
];

/// Whether `normalized` names `dir` or lives inside it, using `/` separators.
fn normalized_has_dir(normalized: &str, dir: &str) -> bool {
    let nested = format!("/{dir}/");
    let at_root = format!("{dir}/");
    let leaf = format!("/{dir}");
    normalized.contains(&nested)
        || normalized.starts_with(&at_root)
        || normalized == dir
        || normalized.ends_with(&leaf)
}

/// Path fragments whose contents are credentials or secrets. Shell review and
/// `read` share this list: read-only inspection is allowed anywhere else, even
/// outside the workspace roots.
pub const SENSITIVE_PATH_FRAGMENTS: &[&str] = &[
    "/.ssh",
    "/.aws",
    "/.gnupg",
    "/.netrc",
    "/.npmrc",
    "/.pypirc",
    "/.kube/config",
    "/.docker/config.json",
    "/.config/tilde",
    "/.config/gh",
    "/.git-credentials",
    "/.cargo/credentials",
    "/.bash_history",
    "/.zsh_history",
    "/etc/passwd",
    "/etc/shadow",
    "id_rsa",
    "id_ed25519",
];

/// Case-insensitive check against [`SENSITIVE_PATH_FRAGMENTS`].
pub fn is_sensitive_path(path: &Path) -> bool {
    let normalized = path.to_string_lossy().replace('\\', "/").to_lowercase();
    SENSITIVE_PATH_FRAGMENTS
        .iter()
        .any(|needle| normalized.contains(needle))
}

/// Checks protection against the path the write/edit tool will actually use,
/// after resolving `..` and following symlinks, so an alias inside the
/// workspace cannot target a protected file.
pub fn is_protected_resolved_write(
    context: &ToolContext,
    tool: &str,
    args: &serde_json::Value,
) -> bool {
    if !matches!(tool, "write" | "edit") {
        return false;
    }
    let Some(path) = args.get("path").and_then(serde_json::Value::as_str) else {
        return false;
    };
    match context.resolve(path, true) {
        Ok(resolved) => is_protected_path(&resolved),
        // Unresolvable paths are denied by the tool itself; the raw-path
        // check still applies for the approval request.
        Err(_) => false,
    }
}

/// Undo snapshots are namespaced per workspace. A single shared store let
/// concurrent sessions in different projects evict each other's turns and mix
/// their undo histories together.
fn undo_root(blob_dir: &Path, cwd: &Path) -> PathBuf {
    let key = blake3::hash(cwd.as_os_str().as_encoded_bytes()).to_hex();
    blob_dir.with_extension(format!("undo-{}", &key[..16]))
}

impl ToolContext {
    pub fn new(cwd: impl AsRef<Path>, add_dirs: &[PathBuf]) -> std::io::Result<Self> {
        let blob_dir = storage::data_root().join("blobs");
        Self::new_with_blob_dir(cwd, add_dirs, blob_dir)
    }

    pub fn new_with_blob_dir(
        cwd: impl AsRef<Path>,
        add_dirs: &[PathBuf],
        blob_dir: impl Into<PathBuf>,
    ) -> std::io::Result<Self> {
        let cwd = cwd.as_ref().canonicalize()?;
        let mut roots = vec![cwd.clone()];
        for dir in add_dirs {
            let dir = dir.canonicalize().map_err(|error| {
                std::io::Error::new(
                    error.kind(),
                    format!("cannot add {}: {error}", dir.display()),
                )
            })?;
            if !roots.iter().any(|root| root == &dir) {
                roots.push(dir);
            }
        }
        let blob_dir = blob_dir.into();
        let blob_dir = if blob_dir.is_absolute() {
            blob_dir
        } else {
            cwd.join(blob_dir)
        };
        let snapshots = Arc::new(FileSnapshots::new(
            undo_root(&blob_dir, &cwd),
            roots.clone(),
        )?);
        Ok(Self {
            cwd,
            roots,
            blob_dir,
            snapshots,
            output_budget: OutputBudget::default(),
            activity: Arc::new(WorkspaceActivity::default()),
            agent: "main".to_string(),
            write_scope: None,
            lsp_servers: Arc::new(Vec::new()),
            state: Mutex::new(ToolState::default()),
        })
    }

    pub fn current_dir() -> std::io::Result<Self> {
        Self::new(std::env::current_dir()?, &[])
    }

    pub fn cwd(&self) -> &Path {
        &self.cwd
    }

    pub fn roots(&self) -> &[PathBuf] {
        &self.roots
    }

    pub fn blob_dir(&self) -> &Path {
        &self.blob_dir
    }

    /// Undo snapshot root that a context would use for `blob_dir`.
    pub fn snapshot_root_for(&self, blob_dir: &Path) -> PathBuf {
        let blob_dir = if blob_dir.is_absolute() {
            blob_dir.to_path_buf()
        } else {
            self.cwd.join(blob_dir)
        };
        undo_root(&blob_dir, &self.cwd)
    }

    /// Creates a fresh context for the same workspace and roots with another
    /// session blob directory. Used when a live session switches via `/resume`
    /// or `/fork`, so blobs, undo snapshots and subagent persistence follow the
    /// newly active session instead of the original one.
    pub fn rebase_blob_dir(&self, blob_dir: impl Into<PathBuf>) -> std::io::Result<Self> {
        let mut context = Self::new_with_blob_dir(&self.cwd, &self.roots, blob_dir)?;
        context.output_budget = self.output_budget;
        context.agent = self.agent.clone();
        context.write_scope = self.write_scope.clone();
        context.lsp_servers = Arc::clone(&self.lsp_servers);
        Ok(context)
    }

    pub fn output_budget(&self) -> OutputBudget {
        self.output_budget
    }

    pub fn with_output_budget(mut self, budget: OutputBudget) -> Self {
        self.output_budget = budget;
        self
    }

    pub fn with_tool_output_tokens(mut self, tokens: usize) -> Self {
        self.output_budget = OutputBudget::from_tokens(tokens);
        self
    }

    pub fn snapshots(&self) -> &FileSnapshots {
        self.snapshots.as_ref()
    }

    pub fn activity(&self) -> &WorkspaceActivity {
        self.activity.as_ref()
    }

    pub fn activity_handle(&self) -> Arc<WorkspaceActivity> {
        Arc::clone(&self.activity)
    }

    pub fn agent_name(&self) -> &str {
        &self.agent
    }

    pub fn with_agent_name(mut self, agent: impl Into<String>) -> Self {
        self.agent = agent.into();
        self
    }

    /// Creates an isolated agent context in the same workspace:
    /// - shares undo snapshots, so the coordinator's `/undo` restores worker writes;
    /// - shares the file-activity tracker for peer notices.
    pub fn child_context(&self, agent: impl Into<String>) -> Self {
        Self {
            cwd: self.cwd.clone(),
            roots: self.roots.clone(),
            blob_dir: self.blob_dir.clone(),
            snapshots: Arc::clone(&self.snapshots),
            output_budget: self.output_budget,
            activity: Arc::clone(&self.activity),
            agent: agent.into(),
            write_scope: self.write_scope.clone(),
            lsp_servers: Arc::clone(&self.lsp_servers),
            state: Mutex::new(ToolState::default()),
        }
    }

    /// Creates an isolated fork context in the same workspace.
    ///
    /// The fork gets its own blob and undo storage (so its writes never mix
    /// into the parent session's undo history) while sharing the workspace
    /// activity tracker, so both branches still see each other's file changes.
    pub fn fork_context(
        &self,
        blob_dir: impl Into<PathBuf>,
        agent: impl Into<String>,
    ) -> std::io::Result<Self> {
        let blob_dir = blob_dir.into();
        let blob_dir = if blob_dir.is_absolute() {
            blob_dir
        } else {
            self.cwd.join(blob_dir)
        };
        let snapshots = Arc::new(FileSnapshots::new(
            undo_root(&blob_dir, &self.cwd),
            self.roots.clone(),
        )?);
        Ok(Self {
            cwd: self.cwd.clone(),
            roots: self.roots.clone(),
            blob_dir,
            snapshots,
            output_budget: self.output_budget,
            activity: Arc::clone(&self.activity),
            agent: agent.into(),
            write_scope: self.write_scope.clone(),
            lsp_servers: Arc::clone(&self.lsp_servers),
            state: Mutex::new(ToolState::default()),
        })
    }

    pub fn with_write_scope(mut self, scope: WriteScope) -> Self {
        self.write_scope = Some(Arc::new(scope));
        self
    }

    pub fn write_scope(&self) -> Option<&WriteScope> {
        self.write_scope.as_deref()
    }

    pub fn with_lsp_servers(mut self, servers: Vec<(String, LspServerConfig)>) -> Self {
        self.lsp_servers = Arc::new(servers);
        self
    }

    pub fn lsp_servers(&self) -> &[(String, LspServerConfig)] {
        self.lsp_servers.as_slice()
    }

    pub fn record_workspace_read(&self, path: &Path, lines: Option<(usize, usize)>) {
        self.activity
            .record_read(&self.agent, path, &self.display_path(path), lines);
    }

    pub fn record_workspace_write(&self, path: &Path, op: FileOp, lines: Option<(usize, usize)>) {
        self.activity
            .record_write(&self.agent, path, &self.display_path(path), op, lines);
    }

    pub fn take_workspace_notices(&self) -> Vec<String> {
        self.activity.take_notices(&self.agent)
    }

    pub fn last_peer_write(&self, path: &Path) -> Option<FileTouch> {
        self.activity.last_writer_excluding(path, &self.agent)
    }

    /// Validates a content-addressed hex handle. Supports `blob://<hash>` and bare hex.
    pub fn blob_path(&self, handle: &str) -> Option<PathBuf> {
        let hash = handle.strip_prefix("blob://").unwrap_or(handle);
        if hash.len() != 64 || !hash.chars().all(|ch| ch.is_ascii_hexdigit()) {
            return None;
        }
        Some(self.blob_dir.join(hash))
    }

    /// Resolves a user path and enforces the workspace roots. Existing files
    /// are canonicalized; new files resolve through their nearest existing
    /// ancestor so missing parent directories do not fail the jail check.
    pub fn resolve(&self, raw: &str, for_write: bool) -> Result<PathBuf, ToolError> {
        let resolved = self.resolve_candidate(raw, for_write)?;
        if !self.roots.iter().any(|root| resolved.starts_with(root)) {
            return Err(ToolError::PathDenied(format!(
                "{} is outside {}",
                resolved.display(),
                self.root_display()
            )));
        }
        if for_write {
            if let Some(scope) = &self.write_scope {
                if !scope.allows(&self.cwd, &resolved) {
                    return Err(ToolError::PathDenied(format!(
                        "{} is outside this subagent's write scope ({})",
                        self.display_path(&resolved),
                        scope.patterns().join(", ")
                    )));
                }
            }
        }
        Ok(resolved)
    }

    /// Resolves a path for read-only access. Reads are not confined to the
    /// workspace roots; credential stores stay denied.
    pub fn resolve_read(&self, raw: &str) -> Result<PathBuf, ToolError> {
        let resolved = self.resolve_candidate(raw, false)?;
        if is_sensitive_path(&resolved) {
            return Err(ToolError::PathDenied(format!(
                "{} is a credential store and cannot be read",
                resolved.display()
            )));
        }
        Ok(resolved)
    }

    fn resolve_candidate(&self, raw: &str, for_write: bool) -> Result<PathBuf, ToolError> {
        if raw.trim().is_empty() {
            return Err(ToolError::Message("empty path".to_string()));
        }
        let raw_path = Path::new(raw);
        let candidate = if raw_path.is_absolute() {
            raw_path.to_path_buf()
        } else {
            self.cwd.join(raw_path)
        };

        if candidate.exists() {
            candidate
                .canonicalize()
                .map_err(|error| ToolError::PathDenied(format!("{}: {error}", candidate.display())))
        } else if for_write {
            Self::resolve_missing(&candidate)
        } else {
            Err(ToolError::PathDenied(format!(
                "{} does not exist",
                candidate.display()
            )))
        }
    }

    /// Resolves a not-yet-existing write target through its nearest existing
    /// ancestor, keeping the missing suffix for the jail check.
    fn resolve_missing(candidate: &Path) -> Result<PathBuf, ToolError> {
        let mut probe = candidate.to_path_buf();
        let mut missing: Vec<std::ffi::OsString> = Vec::new();
        loop {
            if probe.exists() {
                let mut resolved = probe.canonicalize().map_err(|error| {
                    ToolError::PathDenied(format!("{}: {error}", probe.display()))
                })?;
                for part in missing.iter().rev() {
                    resolved.push(part);
                }
                return Ok(resolved);
            }
            let Some(name) = probe.file_name() else {
                break;
            };
            missing.push(name.to_os_string());
            if !probe.pop() {
                break;
            }
        }
        candidate
            .canonicalize()
            .map_err(|error| ToolError::PathDenied(format!("{}: {error}", candidate.display())))
    }

    pub fn display_path(&self, path: &Path) -> String {
        let display = path
            .strip_prefix(&self.cwd)
            .unwrap_or(path)
            .display()
            .to_string();
        if cfg!(windows) {
            display.replace('\\', "/")
        } else {
            display
        }
    }

    fn root_display(&self) -> String {
        self.roots
            .iter()
            .map(|root| root.display().to_string())
            .collect::<Vec<_>>()
            .join(", ")
    }

    pub fn with_state<T>(&self, f: impl FnOnce(&mut ToolState) -> T) -> T {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        f(&mut state)
    }
}

#[derive(Default, Clone)]
pub struct ToolRegistry {
    tools: HashMap<String, Arc<dyn Tool>>,
}

impl ToolRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn register<T: Tool + 'static>(&mut self, tool: T) {
        self.tools.insert(tool.name().to_string(), Arc::new(tool));
    }

    pub fn get(&self, name: &str) -> Option<Arc<dyn Tool>> {
        self.tools.get(name).cloned()
    }

    pub fn spec(&self, name: &str) -> Option<ToolSpec> {
        self.tools.get(name).map(|tool| ToolSpec {
            name: tool.name().to_string(),
            description: tool.description().to_string(),
            parameters: tool.schema(),
        })
    }

    pub fn lazy_tool_names(&self) -> Vec<String> {
        self.tools
            .values()
            .filter(|tool| tool.lazy())
            .map(|tool| tool.name().to_string())
            .collect()
    }

    pub fn is_empty(&self) -> bool {
        self.tools.is_empty()
    }

    /// Returns a copy of the registry without the named tools.
    pub fn without(&self, names: &[&str]) -> Self {
        let mut tools = self.tools.clone();
        for name in names {
            tools.remove(*name);
        }
        Self { tools }
    }

    /// Propagates live model/effort changes to stateful tools such as subagents.
    pub fn notify_model_change(&self, model: &str, reasoning_effort: Option<&str>) {
        for tool in self.tools.values() {
            tool.on_model_change(model, reasoning_effort);
        }
    }

    /// Collects deduplicated prompt guidelines from active tools in stable
    /// name order so prompt prefixes stay cache-friendly.
    pub fn prompt_guidelines(&self, active: &HashSet<String>) -> Vec<String> {
        let mut names: Vec<&String> = active.iter().collect();
        names.sort();
        let mut seen = HashSet::new();
        let mut out = Vec::new();
        for name in names {
            let Some(tool) = self.tools.get(name) else {
                continue;
            };
            for rule in tool.prompt_guidelines() {
                let rule = rule.trim();
                if !rule.is_empty() && seen.insert(rule.to_string()) {
                    out.push(rule.to_string());
                }
            }
        }
        out
    }

    /// Deterministic order keeps provider tool schemas cache-stable.
    pub fn specs(&self) -> Vec<ToolSpec> {
        let mut specs: Vec<ToolSpec> = self
            .tools
            .values()
            .map(|tool| ToolSpec {
                name: tool.name().to_string(),
                description: tool.description().to_string(),
                parameters: tool.schema(),
            })
            .collect();
        specs.sort_by(|a, b| a.name.cmp(&b.name));
        specs
    }
}

/// Parses a streamed argument string into a JSON value. An empty string means
/// the model called a no-argument tool.
pub fn parse_arguments(raw: &str) -> Result<Value, ToolError> {
    if raw.trim().is_empty() {
        return Ok(Value::Object(Default::default()));
    }
    serde_json::from_str(raw)
        .map_err(|error| ToolError::Message(format!("invalid JSON args: {error}")))
}

/// Rewrites quoted scalars into the type the tool schema declares (`"3"` → `3`,
/// `"true"` → `true`). Models regularly send numbers and booleans as JSON
/// strings, and strict serde parsing would reject the whole call. Only
/// properties whose schema is `integer`, `number` or `boolean` are touched;
/// string fields keep their text and values that do not parse stay as they are
/// for the tool to reject.
pub fn coerce_tool_arguments(schema: &Value, args: &mut Value) {
    coerce_schema_value(schema, args, 0);
}

fn coerce_schema_value(schema: &Value, value: &mut Value, depth: usize) {
    if depth > 32 {
        return;
    }
    let Some(schema) = schema.as_object() else {
        return;
    };
    if let Value::String(text) = value {
        if let Some(kind) = scalar_type(schema) {
            if let Some(coerced) = coerce_scalar(text, kind) {
                *value = coerced;
            }
        }
        return;
    }
    match value {
        Value::Object(map) => {
            let properties = schema.get("properties").and_then(Value::as_object);
            if let Some(properties) = properties {
                for (key, property) in properties {
                    if let Some(entry) = map.get_mut(key) {
                        coerce_schema_value(property, entry, depth + 1);
                    }
                }
            }
            if let Some(additional) = schema.get("additionalProperties") {
                for (key, entry) in map.iter_mut() {
                    let declared = properties.is_some_and(|props| props.contains_key(key));
                    if !declared {
                        coerce_schema_value(additional, entry, depth + 1);
                    }
                }
            }
        }
        Value::Array(items) => {
            if let Some(item_schema) = schema.get("items") {
                for item in items {
                    coerce_schema_value(item_schema, item, depth + 1);
                }
            }
        }
        _ => {}
    }
}

fn scalar_type(schema: &serde_json::Map<String, Value>) -> Option<&'static str> {
    fn kind(ty: &str) -> Option<&'static str> {
        match ty {
            "integer" => Some("integer"),
            "number" => Some("number"),
            "boolean" => Some("boolean"),
            _ => None,
        }
    }
    match schema.get("type")? {
        Value::String(ty) => kind(ty),
        // Type arrays (`["integer", "null"]`) coerce only when they name a
        // single scalar kind.
        Value::Array(types) => {
            let mut scalar = None;
            for ty in types {
                let ty = ty.as_str()?;
                if ty == "null" {
                    continue;
                }
                let ty = kind(ty)?;
                if scalar.is_some_and(|existing| existing != ty) {
                    return None;
                }
                scalar = Some(ty);
            }
            scalar
        }
        _ => None,
    }
}

fn coerce_scalar(text: &str, kind: &str) -> Option<Value> {
    let trimmed = text.trim();
    match kind {
        "boolean" => match trimmed.to_ascii_lowercase().as_str() {
            "true" => Some(Value::Bool(true)),
            "false" => Some(Value::Bool(false)),
            _ => None,
        },
        "integer" => {
            if !is_numeric_text(trimmed) || trimmed.contains(['.', 'e', 'E']) {
                return None;
            }
            trimmed.parse::<i64>().ok().map(Value::from)
        }
        "number" => {
            if !is_numeric_text(trimmed) {
                return None;
            }
            let parsed: f64 = trimmed.parse().ok()?;
            serde_json::Number::from_f64(parsed).map(Value::Number)
        }
        _ => None,
    }
}

/// Digits plus JSON number punctuation, with at least one digit: keeps `inf`,
/// `NaN`, `1,5` and `3ms` from reaching the parser.
fn is_numeric_text(text: &str) -> bool {
    !text.is_empty()
        && text.bytes().any(|b| b.is_ascii_digit())
        && text
            .bytes()
            .all(|b| b.is_ascii_digit() || matches!(b, b'+' | b'-' | b'.' | b'e' | b'E'))
}

#[derive(Debug, Default)]
pub struct ToolCallAccumulator {
    builders: BTreeMap<usize, ToolCallBuilder>,
}

#[derive(Debug, Default)]
struct ToolCallBuilder {
    id: Option<Arc<str>>,
    name: Option<Arc<str>>,
    arguments: String,
}

impl ToolCallAccumulator {
    pub fn push(
        &mut self,
        index: usize,
        id: Option<Arc<str>>,
        name: Option<Arc<str>>,
        arguments: &str,
    ) {
        let builder = self.builders.entry(index).or_default();
        if id.is_some() {
            builder.id = id;
        }
        if name.is_some() {
            builder.name = name;
        }
        builder.arguments.push_str(arguments);
    }

    /// Number of calls started so far.
    pub fn started(&self) -> usize {
        self.builders.len()
    }

    pub fn finish(self) -> Result<Vec<ToolCall>, ToolError> {
        self.builders
            .into_iter()
            .map(|(index, builder)| {
                let name = builder
                    .name
                    .ok_or_else(|| ToolError::Message(format!("tool call {index} has no name")))?;
                let id = builder
                    .id
                    .unwrap_or_else(|| Arc::from(format!("call_{index}")));
                Ok(ToolCall {
                    id,
                    name,
                    arguments: Arc::from(builder.arguments),
                })
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{SystemTime, UNIX_EPOCH};

    static NEXT_TEMP: AtomicU64 = AtomicU64::new(0);

    fn temp_dir() -> PathBuf {
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let serial = NEXT_TEMP.fetch_add(1, Ordering::Relaxed);
        std::env::temp_dir().join(format!(
            "tilde-snapshots-{}-{stamp}-{serial}",
            std::process::id()
        ))
    }

    #[test]
    fn restores_existing_and_removes_new_files_per_turn() {
        let root = temp_dir();
        let workspace = root.join("ws");
        std::fs::create_dir_all(&workspace).unwrap();
        let file = workspace.join("a.txt");
        let new_file = workspace.join("new.txt");
        std::fs::write(&file, "old").unwrap();

        let snapshots = FileSnapshots::new(root.join("undo"), vec![workspace.clone()]).unwrap();
        snapshots.begin_turn();
        snapshots.snapshot_before_write(&file).unwrap();
        std::fs::write(&file, "first").unwrap();
        snapshots.snapshot_before_write(&new_file).unwrap();
        std::fs::write(&new_file, "created").unwrap();

        assert_eq!(snapshots.undo_last_turn(), 2);
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "old");
        assert!(!new_file.exists());

        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn keeps_one_snapshot_per_file_per_turn_and_survives_reload() {
        let root = temp_dir();
        let workspace = root.join("ws");
        std::fs::create_dir_all(&workspace).unwrap();
        let file = workspace.join("a.txt");
        std::fs::write(&file, "old").unwrap();

        let snapshots = FileSnapshots::new(root.join("undo"), vec![workspace.clone()]).unwrap();
        snapshots.begin_turn();
        snapshots.snapshot_before_write(&file).unwrap();
        std::fs::write(&file, "first").unwrap();
        snapshots.snapshot_before_write(&file).unwrap();
        std::fs::write(&file, "second").unwrap();
        assert_eq!(snapshots.undo_last_turn(), 1);
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "old");

        snapshots.begin_turn();
        snapshots.snapshot_before_write(&file).unwrap();
        std::fs::write(&file, "third").unwrap();
        drop(snapshots);
        let reloaded = FileSnapshots::new(root.join("undo"), vec![workspace.clone()]).unwrap();
        assert_eq!(reloaded.undo_last_turn(), 1);
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "old");

        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn merges_undo_histories_in_chronological_order_and_swaps_the_target() {
        let root = temp_dir();
        let workspace = root.join("ws");
        std::fs::create_dir_all(&workspace).unwrap();
        let file = workspace.join("a.txt");
        std::fs::write(&file, "v0").unwrap();

        let older_root = root.join("older-undo");
        let newer_root = root.join("newer-undo");
        {
            let older = FileSnapshots::new(older_root.clone(), vec![workspace.clone()]).unwrap();
            older.begin_turn();
            older.snapshot_before_write(&file).unwrap();
            std::fs::write(&file, "v1").unwrap();
            older.begin_turn();
            older.snapshot_before_write(&file).unwrap();
            std::fs::write(&file, "v2").unwrap();

            let newer = FileSnapshots::new(newer_root.clone(), vec![workspace.clone()]).unwrap();
            newer.begin_turn();
            newer.snapshot_before_write(&file).unwrap();
            std::fs::write(&file, "v3").unwrap();
            newer.begin_turn();
            newer.snapshot_before_write(&file).unwrap();
            std::fs::write(&file, "v4").unwrap();
        }

        // The target is also the newest source, matching /btw promotion.
        copy_undo_turns(&[&older_root, &newer_root], &newer_root).unwrap();
        let merged = FileSnapshots::new(newer_root, vec![workspace.clone()]).unwrap();
        assert_eq!(merged.undo_last_turn(), 1);
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "v3");
        assert_eq!(merged.undo_last_turn(), 1);
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "v2");
        assert_eq!(merged.undo_last_turn(), 1);
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "v1");
        assert_eq!(merged.undo_last_turn(), 1);
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "v0");
        assert_eq!(merged.undo_last_turn(), 0);

        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn undo_history_merge_keeps_the_latest_twenty_turns() {
        let root = temp_dir();
        let workspace = root.join("ws");
        std::fs::create_dir_all(&workspace).unwrap();
        let file = workspace.join("a.txt");
        std::fs::write(&file, "init").unwrap();
        let older_root = root.join("older-undo");
        let newer_root = root.join("newer-undo");
        {
            let older = FileSnapshots::new(older_root.clone(), vec![workspace.clone()]).unwrap();
            for index in 0..15 {
                older.begin_turn();
                older.snapshot_before_write(&file).unwrap();
                std::fs::write(&file, format!("o{index}")).unwrap();
            }
            let newer = FileSnapshots::new(newer_root.clone(), vec![workspace.clone()]).unwrap();
            for index in 0..10 {
                newer.begin_turn();
                newer.snapshot_before_write(&file).unwrap();
                std::fs::write(&file, format!("n{index}")).unwrap();
            }
        }
        copy_undo_turns(&[&older_root, &newer_root], &newer_root).unwrap();
        let merged = FileSnapshots::new(newer_root.clone(), vec![workspace.clone()]).unwrap();
        assert_eq!(merged.undo_last_turn(), 1);
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "n8");
        for _ in 0..9 {
            assert_eq!(merged.undo_last_turn(), 1);
        }
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "o14");
        for _ in 0..10 {
            assert_eq!(merged.undo_last_turn(), 1);
        }
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "o4");
        assert_eq!(merged.undo_last_turn(), 0);

        let dirs = std::fs::read_dir(&newer_root)
            .unwrap()
            .flatten()
            .filter(|entry| entry.file_name().to_string_lossy().starts_with("turn-"))
            .count();
        assert_eq!(dirs, 0);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn workspace_checkpoint_restores_bash_side_effects_and_removes_created_files() {
        let root = temp_dir();
        let workspace = root.join("ws");
        std::fs::create_dir_all(workspace.join("src/nested")).unwrap();
        let existing = workspace.join("src/a.txt");
        let deleted = workspace.join("src/nested/b.txt");
        std::fs::write(&existing, "original").unwrap();
        std::fs::write(&deleted, "keep me").unwrap();
        #[cfg(unix)]
        let old_link = workspace.join("old-link");
        #[cfg(unix)]
        std::os::unix::fs::symlink("src/a.txt", &old_link).unwrap();
        let snapshots = FileSnapshots::new(root.join("undo"), vec![workspace.clone()]).unwrap();
        snapshots.begin_turn();
        // Side effects a bash command could make without going through write/edit.
        std::fs::write(&existing, "changed by shell").unwrap();
        std::fs::remove_file(&deleted).unwrap();
        std::fs::create_dir_all(workspace.join("generated/deep")).unwrap();
        std::fs::write(workspace.join("generated/deep/new.txt"), "new").unwrap();
        let created = workspace.join("created.txt");
        std::fs::write(&created, "new").unwrap();
        #[cfg(unix)]
        {
            std::fs::remove_file(&old_link).unwrap();
            let created_link = workspace.join("created-link");
            std::os::unix::fs::symlink("src/a.txt", &created_link).unwrap();
        }

        let changed = snapshots.undo_last_turn();
        let expected = if cfg!(unix) { 6 } else { 4 };
        assert_eq!(changed, expected);
        assert_eq!(std::fs::read_to_string(&existing).unwrap(), "original");
        assert_eq!(std::fs::read_to_string(&deleted).unwrap(), "keep me");
        assert!(!created.exists());
        assert!(!workspace.join("generated").exists());
        #[cfg(unix)]
        {
            assert_eq!(
                std::fs::read_link(&old_link).unwrap(),
                PathBuf::from("src/a.txt")
            );
            assert!(std::fs::symlink_metadata(workspace.join("created-link")).is_err());
        }
        assert_eq!(snapshots.undo_last_turn(), 0);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn ignored_files_still_use_write_edit_preimages() {
        let root = temp_dir();
        let workspace = root.join("ws");
        std::fs::create_dir_all(&workspace).unwrap();
        std::fs::write(workspace.join(".gitignore"), "ignored.log\n").unwrap();
        let ignored = workspace.join("ignored.log");
        std::fs::write(&ignored, "before").unwrap();
        let snapshots = FileSnapshots::new(root.join("undo"), vec![workspace.clone()]).unwrap();
        snapshots.begin_turn();
        snapshots.snapshot_before_write(&ignored).unwrap();
        std::fs::write(&ignored, "after").unwrap();
        assert_eq!(snapshots.undo_last_turn(), 1);
        assert_eq!(std::fs::read_to_string(&ignored).unwrap(), "before");
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn workspace_checkpoint_survives_fork_copy() {
        let root = temp_dir();
        let workspace = root.join("ws");
        std::fs::create_dir_all(&workspace).unwrap();
        let file = workspace.join("a.txt");
        std::fs::write(&file, "before").unwrap();
        let source_root = root.join("source-undo");
        {
            let snapshots =
                FileSnapshots::new(source_root.clone(), vec![workspace.clone()]).unwrap();
            snapshots.begin_turn();
            std::fs::write(&file, "changed by bash").unwrap();
            std::fs::write(workspace.join("new.txt"), "new").unwrap();
        }
        let target_root = root.join("target-undo");
        copy_undo_turns(&[source_root.as_path()], &target_root).unwrap();
        let snapshots = FileSnapshots::new(target_root.clone(), vec![workspace.clone()]).unwrap();
        assert_eq!(snapshots.undo_last_turn(), 2);
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "before");
        assert!(!workspace.join("new.txt").exists());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn oversized_workspace_falls_back_to_write_edit_preimages() {
        let root = temp_dir();
        let workspace = root.join("ws");
        std::fs::create_dir_all(&workspace).unwrap();
        let large = workspace.join("large.bin");
        let file = std::fs::File::create(&large).unwrap();
        file.set_len(SNAPSHOT_MAX_BYTES + 1).unwrap();
        drop(file);
        let small = workspace.join("small.txt");
        std::fs::write(&small, "before").unwrap();
        let snapshots = FileSnapshots::new(root.join("undo"), vec![workspace.clone()]).unwrap();
        snapshots.begin_turn();
        snapshots.snapshot_before_write(&small).unwrap();
        std::fs::write(&small, "after").unwrap();
        assert_eq!(snapshots.undo_last_turn(), 1);
        assert_eq!(std::fs::read_to_string(&small).unwrap(), "before");
        assert_eq!(
            std::fs::metadata(&large).unwrap().len(),
            SNAPSHOT_MAX_BYTES + 1
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn workspace_checkpoint_garbage_collects_pruned_turn_objects() {
        let root = temp_dir();
        let workspace = root.join("ws");
        std::fs::create_dir_all(&workspace).unwrap();
        let file = workspace.join("a.txt");
        std::fs::write(&file, "v0").unwrap();
        let undo_root = root.join("undo");
        let snapshots = FileSnapshots::new(undo_root.clone(), vec![workspace.clone()]).unwrap();
        for index in 1..=SNAPSHOT_MAX_TURNS + 2 {
            snapshots.begin_turn();
            std::fs::write(&file, format!("v{index}")).unwrap();
        }
        let objects = std::fs::read_dir(undo_root.join("objects"))
            .unwrap()
            .flatten()
            .filter(|entry| {
                entry
                    .file_type()
                    .map(|kind| kind.is_file())
                    .unwrap_or(false)
            })
            .count();
        assert_eq!(objects, SNAPSHOT_MAX_TURNS);
        let turns = std::fs::read_dir(&undo_root)
            .unwrap()
            .flatten()
            .filter(|entry| entry.file_name().to_string_lossy().starts_with("turn-"))
            .count();
        assert_eq!(turns, SNAPSHOT_MAX_TURNS);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn workspace_checkpoint_refuses_tampered_paths_outside_the_workspace() {
        let root = temp_dir();
        let workspace = root.join("ws");
        let outside = root.join("outside.txt");
        std::fs::create_dir_all(&workspace).unwrap();
        std::fs::write(&outside, "safe").unwrap();
        std::fs::write(workspace.join("a.txt"), "before").unwrap();
        let undo_root = root.join("undo");
        {
            let snapshots = FileSnapshots::new(undo_root.clone(), vec![workspace.clone()]).unwrap();
            snapshots.begin_turn();
        }
        let turn_dir = undo_root.join("turn-000001");
        let mut manifest = FileSnapshots::read_manifest(&turn_dir).unwrap();
        manifest
            .workspace
            .as_mut()
            .unwrap()
            .entries
            .push(WorkspaceEntry {
                path: outside.clone(),
                kind: WorkspaceKind::File {
                    hash: "deadbeef".to_string(),
                },
            });
        std::fs::write(
            turn_dir.join("manifest.json"),
            serde_json::to_vec(&manifest).unwrap(),
        )
        .unwrap();
        std::fs::write(workspace.join("a.txt"), "changed").unwrap();
        let snapshots = FileSnapshots::new(undo_root.clone(), vec![workspace.clone()]).unwrap();
        assert_eq!(snapshots.undo_last_turn(), 0);
        assert_eq!(std::fs::read_to_string(&outside).unwrap(), "safe");
        assert_eq!(
            std::fs::read_to_string(workspace.join("a.txt")).unwrap(),
            "changed"
        );
        assert!(!snapshots.last_undo_errors().is_empty());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn workspace_checkpoint_refuses_writes_through_symlinked_directories() {
        let root = temp_dir();
        let workspace = root.join("ws");
        let outside_dir = root.join("outside");
        std::fs::create_dir_all(&workspace).unwrap();
        std::fs::create_dir_all(&outside_dir).unwrap();
        let link = workspace.join("linkdir");
        std::os::unix::fs::symlink(&outside_dir, &link).unwrap();
        let undo_root = root.join("undo");
        {
            let snapshots = FileSnapshots::new(undo_root.clone(), vec![workspace.clone()]).unwrap();
            snapshots.begin_turn();
        }
        let turn_dir = undo_root.join("turn-000001");
        let mut manifest = FileSnapshots::read_manifest(&turn_dir).unwrap();
        manifest
            .workspace
            .as_mut()
            .unwrap()
            .entries
            .push(WorkspaceEntry {
                path: link.join("escape.txt"),
                kind: WorkspaceKind::File {
                    hash: "deadbeef".to_string(),
                },
            });
        std::fs::write(
            turn_dir.join("manifest.json"),
            serde_json::to_vec(&manifest).unwrap(),
        )
        .unwrap();
        let snapshots = FileSnapshots::new(undo_root.clone(), vec![workspace.clone()]).unwrap();
        assert_eq!(snapshots.undo_last_turn(), 0);
        assert!(!outside_dir.join("escape.txt").exists());
        assert!(snapshots
            .last_undo_errors()
            .iter()
            .any(|error| error.contains("symlinked parent directory")));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn rejects_paths_outside_the_workspace() {
        let root = temp_dir();
        let workspace = root.join("ws");
        std::fs::create_dir_all(&workspace).unwrap();
        let snapshots = FileSnapshots::new(root.join("undo"), vec![workspace]).unwrap();
        let error = snapshots
            .snapshot_before_write(Path::new("/etc/hosts"))
            .unwrap_err();
        assert!(matches!(error, ToolError::PathDenied(_)));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn resolve_read_skips_the_workspace_jail_but_denies_credentials() {
        let root = temp_dir();
        let workspace = root.join("ws");
        std::fs::create_dir_all(&workspace).unwrap();
        let outside = root.join("notes.txt");
        std::fs::write(&outside, "hi").unwrap();
        let context = ToolContext::new_with_blob_dir(&workspace, &[], root.join("blobs")).unwrap();

        let outside_str = outside.to_str().unwrap();
        assert!(context.resolve_read(outside_str).is_ok());
        let error = context.resolve(outside_str, false).unwrap_err();
        assert!(matches!(error, ToolError::PathDenied(_)));

        let key = root.join(".ssh").join("id_rsa");
        std::fs::create_dir_all(key.parent().unwrap()).unwrap();
        std::fs::write(&key, "private").unwrap();
        let error = context.resolve_read(key.to_str().unwrap()).unwrap_err();
        assert!(matches!(error, ToolError::PathDenied(_)), "{error}");
        assert!(error.to_string().contains("credential"));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn coerces_quoted_scalars_for_typed_schema_properties() {
        let schema = serde_json::json!({
            "type": "object",
            "properties": {
                "id": {"type": "integer"},
                "timeout_ms": {"type": "number"},
                "force": {"type": "boolean"},
                "path": {"type": "string"},
                "count": {"type": "integer"},
                "items": {"type": "array", "items": {"type": "integer"}},
                "nested": {"type": "object", "properties": {"limit": {"type": "integer"}}},
            },
        });
        let mut args = serde_json::json!({
            "id": "3",
            "timeout_ms": "1500.5",
            "force": "TRUE",
            "path": "3",
            "count": "abc",
            "items": ["1", 2, "x"],
            "nested": {"limit": "7"},
        });
        coerce_tool_arguments(&schema, &mut args);
        assert_eq!(
            args,
            serde_json::json!({
                "id": 3,
                "timeout_ms": 1500.5,
                "force": true,
                "path": "3",
                "count": "abc",
                "items": [1, 2, "x"],
                "nested": {"limit": 7},
            })
        );

        let mut garbage = serde_json::json!({"id": "3.5", "force": "yes", "timeout_ms": "inf"});
        coerce_tool_arguments(&schema, &mut garbage);
        assert_eq!(
            garbage,
            serde_json::json!({"id": "3.5", "force": "yes", "timeout_ms": "inf"})
        );
    }

    #[test]
    fn protected_paths_match_case_insensitively_and_through_aliases() {
        assert!(is_protected_path(Path::new(".git/hooks/pre-commit")));
        assert!(is_protected_path(Path::new(".Git/hooks/pre-commit")));
        assert!(is_protected_path(Path::new(".tilde/permissions.json")));
        assert!(is_protected_path(Path::new(".claude/settings.json")));
        assert!(is_protected_path(Path::new(".bashrc")));
        assert!(!is_protected_path(Path::new("AGENTS.md")));
        assert!(!is_protected_path(Path::new("Cargo.toml")));
        assert!(!is_protected_path(Path::new("src/main.rs")));

        let root = temp_dir();
        let workspace = root.join("ws");
        std::fs::create_dir_all(workspace.join(".git")).unwrap();
        std::fs::create_dir_all(workspace.join("docs")).unwrap();
        std::fs::write(workspace.join(".git/config"), "[core]\n").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(workspace.join(".git/config"), workspace.join("notes.txt"))
            .unwrap();
        let context = ToolContext::new_with_blob_dir(&workspace, &[], root.join("blobs")).unwrap();

        let alias = serde_json::json!({"path": "notes.txt"});
        let traversal = serde_json::json!({"path": "docs/../.git/config"});
        #[cfg(unix)]
        assert!(is_protected_resolved_write(&context, "write", &alias));
        assert!(is_protected_resolved_write(&context, "edit", &traversal));
        assert!(!is_protected_resolved_write(
            &context,
            "write",
            &serde_json::json!({"path": "docs/guide.md"})
        ));
        assert!(!is_protected_resolved_write(&context, "read", &alias));
        std::fs::remove_dir_all(root).unwrap();
    }
}
