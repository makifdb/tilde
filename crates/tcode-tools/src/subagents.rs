//! In-process registry of running and finished subagents.
//!
//! The TUI `/tasks` panel, background `task`/`worker` runs and the model-facing
//! `task_result` tool share one [`SubagentManager`]. It tracks live progress
//! (turn, current tool, usage), supports steering queued user messages into a
//! running child agent, cancelling one task without cancelling its siblings,
//! and waiting for a task to finish.

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
use tcode_core::{
    AgentProfile, Message, Role, Tool, ToolContext, ToolError, ToolOutput, ToolTier, Usage,
    UserPrompt, WriteScope,
};
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

use crate::helpers::{parse_args, truncate_chars};
use crate::jobs::JobManager;
use crate::subagent::SubagentRole;

const MAX_FINISHED_TASKS: usize = 16;
const MAX_ACTIVITY_STEPS: usize = 600;

type SteeringQueue = Arc<Mutex<VecDeque<UserPrompt>>>;
type ResumeStart = (SteeringQueue, u64);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum SubagentStatus {
    Queued,
    Running,
    Completed,
    Partial,
    Failed,
    Cancelled,
    /// A queued/running task recovered from a previous session. It is loaded
    /// for inspection/resume but never restarted automatically.
    Interrupted,
}

impl SubagentStatus {
    pub fn label(self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::Running => "running",
            Self::Completed => "completed",
            Self::Partial => "partial",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
            Self::Interrupted => "interrupted",
        }
    }

    pub fn is_active(self) -> bool {
        matches!(self, Self::Queued | Self::Running)
    }

    pub fn is_finished(self) -> bool {
        matches!(
            self,
            Self::Completed | Self::Partial | Self::Failed | Self::Cancelled | Self::Interrupted
        )
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SubagentResult {
    pub content: String,
    pub summary: String,
    pub trailer: String,
    pub usage: Usage,
    pub changed_files: Vec<String>,
    pub worktree: Option<String>,
    pub partial: bool,
}

#[derive(Debug, Clone)]
pub struct SubagentEntry {
    pub id: u64,
    pub role: SubagentRole,
    pub label: String,
    pub prompt: String,
    pub status: SubagentStatus,
    pub background: bool,
    pub turns: u32,
    pub current_tool: Option<String>,
    pub usage: Usage,
    pub result: Option<SubagentResult>,
    pub error: Option<String>,
    pub started_at: Instant,
    pub finished_at: Option<Instant>,
    pub model: String,
    pub variant: Option<String>,
}

impl SubagentEntry {
    pub fn elapsed_secs(&self) -> u64 {
        self.finished_at
            .unwrap_or_else(Instant::now)
            .saturating_duration_since(self.started_at)
            .as_secs()
    }
}

struct RunHandle {
    cancel: CancellationToken,
    steering: Arc<Mutex<VecDeque<UserPrompt>>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct ResumeWorktree {
    pub repo_root: PathBuf,
    pub base_sha: String,
    pub main_dirty: bool,
}

/// Saved child conversation and workspace template for follow-up/resume.
pub(crate) struct ResumeState {
    pub role: SubagentRole,
    pub label: String,
    pub model: String,
    pub variant: Option<String>,
    pub search: bool,
    pub context: ToolContext,
    pub messages: Vec<Message>,
    pub notify_agent: String,
    pub context_window_tokens: usize,
    pub worktree: Option<ResumeWorktree>,
    pub profile: Option<AgentProfile>,
}

/// On-disk form of a finished task and its resumable child transcript.
/// Stored under `<session>.blobs/subagents/agent-<id>.json` so `--resume`
/// can restore the `/tasks` history and continue a partial agent. The child
/// transcript is kept in a sidecar file written only when a run reaches a
/// message boundary, so live turn/tool/usage updates stay small.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct PersistedTask {
    id: u64,
    role: SubagentRole,
    label: String,
    prompt: String,
    status: SubagentStatus,
    background: bool,
    turns: u32,
    usage: Usage,
    result: Option<SubagentResult>,
    error: Option<String>,
    model: String,
    variant: Option<String>,
    claimed_usage: bool,
    search: bool,
    #[serde(default, skip_serializing)]
    messages: Vec<Message>,
    notify_agent: String,
    context_window_tokens: usize,
    worktree: Option<ResumeWorktree>,
    cwd: PathBuf,
    scope: Vec<String>,
    #[serde(default)]
    profile: Option<AgentProfile>,
}

/// A completed background child run delivered to the coordinator so it can
/// wake up and consume the report without polling.
#[derive(Debug, Clone)]
pub struct BackgroundDelivery {
    pub id: u64,
    pub role: SubagentRole,
    pub label: String,
    pub status: SubagentStatus,
    pub content: String,
    pub summary: String,
    pub trailer: String,
    pub error: Option<String>,
    pub usage: Usage,
}

impl BackgroundDelivery {
    pub fn status_text(&self) -> &'static str {
        match self.status {
            SubagentStatus::Completed => "completed",
            SubagentStatus::Partial => "partial (max turns reached)",
            SubagentStatus::Failed => "failed",
            SubagentStatus::Cancelled => "cancelled",
            SubagentStatus::Interrupted => "interrupted (not restarted)",
            SubagentStatus::Queued | SubagentStatus::Running => self.status.label(),
        }
    }

    pub fn notice(&self) -> String {
        format!(
            "background {} #{} ({}) {}",
            self.role.label_prefix(),
            self.id,
            self.label,
            self.status_text()
        )
    }

    /// Synthetic coordinator prompt delivered as an automated event, mirroring
    /// OpenCode's `<background-result>` message and Claude's completion
    /// notification. The full report is included so the coordinator can act
    /// without polling or re-running the child.
    pub fn prompt_text(&self) -> String {
        let mut output = String::new();
        output.push_str("[background-task-result]\n");
        output.push_str(&format!(
            "Background subagent task #{} ({}, {}) finished with status {}.\nThis is an automated event, not a user message.\n",
            self.id,
            self.role.label_prefix(),
            self.label,
            self.status_text()
        ));
        if !self.summary.is_empty() {
            output.push_str(&format!("summary: {}\n", self.summary));
        }
        if !self.trailer.is_empty() {
            output.push_str(&format!("{}\n", self.trailer));
        }
        if let Some(error) = &self.error {
            output.push_str(&format!("error: {error}\n"));
        }
        let report = self.content.trim();
        if !report.is_empty() {
            output.push_str("report:\n");
            if report.chars().count() > 16_000 {
                output.push_str(&truncate_chars(report, 16_000));
                output.push_str("\n[report truncated; call task_result for the full findings]\n");
            } else {
                output.push_str(report);
                output.push('\n');
            }
        }
        output.push_str(&format!(
            "Use task_result id={} to inspect details",
            self.id
        ));
        if matches!(
            self.status,
            SubagentStatus::Completed | SubagentStatus::Partial | SubagentStatus::Failed
        ) {
            output.push_str(&format!(
                " or {} resume={} with a follow-up prompt to continue this child",
                self.role.tool_name(),
                self.id
            ));
        }
        output.push_str(
            ".\nContinue the user's work using this report; do not ask the user to re-run the task.\n[/background-task-result]",
        );
        output
    }

    pub fn prompt_parts(&self) -> (String, String) {
        (self.prompt_text(), self.notice())
    }
}

/// One live/recorded step inside a child subagent for the TUI detail modal.
#[derive(Debug, Clone)]
pub enum SubagentStepKind {
    User {
        text: String,
    },
    Assistant {
        text: String,
    },
    Tool {
        call_id: String,
        name: String,
        preview: String,
        output: Option<String>,
        ok: Option<bool>,
        summary: Option<String>,
        duration_ms: Option<u64>,
    },
    Error {
        message: String,
    },
}

#[derive(Debug, Clone)]
pub struct SubagentStep {
    pub turn: u32,
    pub kind: SubagentStepKind,
}

/// Metadata needed to persist an in-flight task before its transcript exists.
#[derive(Debug, Clone)]
pub(crate) struct TaskMeta {
    pub search: bool,
    pub notify_agent: String,
    pub context_window_tokens: usize,
    pub blob_dir: PathBuf,
    pub cwd: PathBuf,
    pub scope: Vec<String>,
    pub worktree: Option<ResumeWorktree>,
    pub profile: Option<AgentProfile>,
}

/// Launches a background resume from the TUI `/tasks send` path.
pub trait ResumeLauncher: Send + Sync {
    fn launch(&self, id: u64, prompt: String) -> Result<(), String>;
}

enum WriteJob {
    Write { path: PathBuf, bytes: Vec<u8> },
    Flush(Sender<()>),
}

#[derive(Default)]
struct WriterState {
    tx: Option<Sender<WriteJob>>,
    handle: Option<JoinHandle<()>>,
}

/// Debounced atomic writer for task metadata. The mutex-protected turn loop
/// only enqueues small snapshots; a dedicated thread coalesces updates and
/// replaces files atomically so readers never observe truncated JSON.
#[derive(Default)]
struct TaskWriter {
    state: Mutex<WriterState>,
}

impl TaskWriter {
    fn enqueue(&self, path: PathBuf, bytes: Vec<u8>) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if state.tx.is_none() {
            let (tx, rx) = mpsc::channel::<WriteJob>();
            match std::thread::Builder::new()
                .name("tcode-task-writer".to_string())
                .spawn(move || writer_loop(rx))
            {
                Ok(handle) => {
                    state.handle = Some(handle);
                    state.tx = Some(tx);
                }
                Err(_) => {
                    drop(state);
                    let _ = write_atomic(&path, &bytes);
                    return;
                }
            }
        }
        if let Some(tx) = &state.tx {
            let job = WriteJob::Write {
                path: path.clone(),
                bytes,
            };
            if let Err(error) = tx.send(job) {
                if let WriteJob::Write { path, bytes } = error.0 {
                    drop(state);
                    let _ = write_atomic(&path, &bytes);
                }
            }
        }
    }

    fn flush(&self) {
        let tx = {
            let state = self
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            state.tx.clone()
        };
        let Some(tx) = tx else {
            return;
        };
        let (ack_tx, ack_rx) = mpsc::channel();
        if tx.send(WriteJob::Flush(ack_tx)).is_ok() {
            let _ = ack_rx.recv();
        }
    }
}

impl Drop for TaskWriter {
    fn drop(&mut self) {
        let (tx, handle) = {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            (state.tx.take(), state.handle.take())
        };
        drop(tx);
        if let Some(handle) = handle {
            let _ = handle.join();
        }
    }
}

fn writer_loop(rx: Receiver<WriteJob>) {
    let mut batch: HashMap<PathBuf, Vec<u8>> = HashMap::new();
    let mut flushes: Vec<Sender<()>> = Vec::new();
    loop {
        match rx.recv() {
            Ok(WriteJob::Write { path, bytes }) => {
                batch.insert(path, bytes);
            }
            Ok(WriteJob::Flush(ack)) => {
                flushes.push(ack);
            }
            Err(_) => {
                flush_write_batch(&mut batch);
                break;
            }
        }
        while let Ok(job) = rx.try_recv() {
            match job {
                WriteJob::Write { path, bytes } => {
                    batch.insert(path, bytes);
                }
                WriteJob::Flush(ack) => flushes.push(ack),
            }
        }
        flush_write_batch(&mut batch);
        for ack in flushes.drain(..) {
            let _ = ack.send(());
        }
    }
}

fn flush_write_batch(batch: &mut HashMap<PathBuf, Vec<u8>>) {
    for (path, bytes) in batch.drain() {
        let _ = write_atomic(&path, &bytes);
    }
}

static TEMP_FILE_COUNTER: AtomicU64 = AtomicU64::new(0);

fn write_atomic(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("task");
    let temp = path.with_file_name(format!(
        ".{file_name}.{}.{}.tmp",
        std::process::id(),
        TEMP_FILE_COUNTER.fetch_add(1, Ordering::Relaxed)
    ));
    if let Err(error) = std::fs::write(&temp, bytes) {
        let _ = std::fs::remove_file(&temp);
        return Err(error);
    }
    if let Err(error) = std::fs::rename(&temp, path) {
        let _ = std::fs::remove_file(&temp);
        return Err(error);
    }
    Ok(())
}

#[derive(Default)]
struct Inner {
    entries: BTreeMap<u64, SubagentEntry>,
    handles: HashMap<u64, RunHandle>,
    claimed_usage: HashSet<u64>,
    awaited: HashMap<u64, usize>,
    resumes: HashMap<u64, ResumeState>,
    meta: HashMap<u64, TaskMeta>,
    activity: HashMap<u64, Vec<SubagentStep>>,
    launchers: HashMap<String, Arc<dyn ResumeLauncher>>,
    jobs: Option<Arc<JobManager>>,
    delivery: Option<Arc<dyn Fn(BackgroundDelivery) + Send + Sync>>,
    next_id: u64,
    run_tokens: HashMap<u64, u64>,
    next_token: u64,
    writer: TaskWriter,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WaitError {
    NotFound,
    Cancelled,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TaskWaitMode {
    Any,
    All,
    FirstFailure,
}

impl TaskWaitMode {
    fn parse(value: Option<&str>) -> Result<Self, String> {
        match value.unwrap_or("all") {
            "any" => Ok(Self::Any),
            "all" => Ok(Self::All),
            "first_failure" => Ok(Self::FirstFailure),
            other => Err(format!(
                "unknown wait_mode {other:?}; use any, all or first_failure"
            )),
        }
    }

    fn done(self, entries: &[SubagentEntry]) -> bool {
        match self {
            Self::Any => entries.iter().any(|entry| entry.status.is_finished()),
            Self::All => entries.iter().all(|entry| entry.status.is_finished()),
            Self::FirstFailure => {
                entries.iter().all(|entry| entry.status.is_finished())
                    || entries.iter().any(|entry| {
                        entry.status.is_finished()
                            && matches!(
                                entry.status,
                                SubagentStatus::Failed | SubagentStatus::Cancelled
                            )
                    })
            }
        }
    }
}

/// Shared registry for subagents started by `task`/`worker`.
pub struct SubagentManager {
    inner: Arc<Mutex<Inner>>,
    notify: Arc<Notify>,
}

impl Default for SubagentManager {
    fn default() -> Self {
        Self::new()
    }
}

impl SubagentManager {
    pub fn new() -> Self {
        Self {
            inner: Arc::new(Mutex::new(Inner {
                entries: BTreeMap::new(),
                handles: HashMap::new(),
                claimed_usage: HashSet::new(),
                awaited: HashMap::new(),
                resumes: HashMap::new(),
                meta: HashMap::new(),
                activity: HashMap::new(),
                launchers: HashMap::new(),
                jobs: None,
                delivery: None,
                next_id: 1,
                run_tokens: HashMap::new(),
                next_token: 1,
                writer: TaskWriter::default(),
            })),
            notify: Arc::new(Notify::new()),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Registers a subagent before its semaphore slot is acquired. Returns the
    /// task id and the steering queue that must be attached to the child Agent.
    #[allow(clippy::too_many_arguments)]
    pub fn register(
        &self,
        role: SubagentRole,
        label: String,
        prompt: String,
        background: bool,
        model: String,
        variant: Option<String>,
        cancel: CancellationToken,
    ) -> (u64, Arc<Mutex<VecDeque<UserPrompt>>>) {
        let (id, steering, _) =
            self.register_inner(role, label, prompt, background, model, variant, cancel);
        (id, steering)
    }

    /// Registers a run and returns its token. Mutations from this run are
    /// ignored after a session switch retires it.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn register_scoped(
        &self,
        role: SubagentRole,
        label: String,
        prompt: String,
        background: bool,
        model: String,
        variant: Option<String>,
        cancel: CancellationToken,
    ) -> (u64, Arc<Mutex<VecDeque<UserPrompt>>>, u64) {
        self.register_inner(role, label, prompt, background, model, variant, cancel)
    }

    #[allow(clippy::too_many_arguments)]
    fn register_inner(
        &self,
        role: SubagentRole,
        label: String,
        prompt: String,
        background: bool,
        model: String,
        variant: Option<String>,
        cancel: CancellationToken,
    ) -> (u64, Arc<Mutex<VecDeque<UserPrompt>>>, u64) {
        let steering = Arc::new(Mutex::new(VecDeque::new()));
        let mut inner = self.lock();
        let id = inner.next_id.max(1);
        inner.next_id = id.saturating_add(1);
        let token = inner.next_token.max(1);
        inner.next_token = token.saturating_add(1);
        let initial_prompt = prompt.clone();
        inner.entries.insert(
            id,
            SubagentEntry {
                id,
                role,
                label,
                prompt,
                status: SubagentStatus::Queued,
                background,
                turns: 0,
                current_tool: None,
                usage: Usage::default(),
                result: None,
                error: None,
                started_at: Instant::now(),
                finished_at: None,
                model,
                variant,
            },
        );
        inner.handles.insert(
            id,
            RunHandle {
                cancel,
                steering: Arc::clone(&steering),
            },
        );
        inner.run_tokens.insert(id, token);
        inner.activity.insert(
            id,
            vec![SubagentStep {
                turn: 0,
                kind: SubagentStepKind::User {
                    text: truncate_chars(initial_prompt.trim(), 4_000),
                },
            }],
        );
        prune_finished(&mut inner);
        (id, steering, token)
    }

    fn token_matches(inner: &Inner, id: u64, token: u64) -> bool {
        inner.run_tokens.get(&id) == Some(&token)
    }

    pub fn set_running(&self, id: u64) {
        self.set_running_inner(id, None);
    }

    pub(crate) fn set_running_for(&self, id: u64, token: u64) {
        self.set_running_inner(id, Some(token));
    }

    fn set_running_inner(&self, id: u64, token: Option<u64>) {
        let mut inner = self.lock();
        if let Some(token) = token {
            if !Self::token_matches(&inner, id, token) {
                return;
            }
        }
        if let Some(entry) = inner.entries.get_mut(&id) {
            if !entry.status.is_finished() {
                entry.status = SubagentStatus::Running;
            }
        }
        persist_locked(&inner, id);
        inner.writer.flush();
    }

    pub fn set_turn(&self, id: u64, turn: u32) {
        self.set_turn_inner(id, turn, None);
    }

    pub(crate) fn set_turn_for(&self, id: u64, token: u64, turn: u32) {
        self.set_turn_inner(id, turn, Some(token));
    }

    fn set_turn_inner(&self, id: u64, turn: u32, token: Option<u64>) {
        let mut inner = self.lock();
        if let Some(token) = token {
            if !Self::token_matches(&inner, id, token) {
                return;
            }
        }
        if let Some(entry) = inner.entries.get_mut(&id) {
            if !entry.status.is_finished() {
                entry.turns = turn;
            }
        }
        persist_locked(&inner, id);
    }

    pub fn set_tool(&self, id: u64, tool: Option<String>) {
        self.set_tool_inner(id, tool, None);
    }

    pub(crate) fn set_tool_for(&self, id: u64, token: u64, tool: Option<String>) {
        self.set_tool_inner(id, tool, Some(token));
    }

    fn set_tool_inner(&self, id: u64, tool: Option<String>, token: Option<u64>) {
        let mut inner = self.lock();
        if let Some(token) = token {
            if !Self::token_matches(&inner, id, token) {
                return;
            }
        }
        if let Some(entry) = inner.entries.get_mut(&id) {
            if !entry.status.is_finished() {
                entry.current_tool = tool;
            }
        }
        persist_locked(&inner, id);
    }

    pub fn add_usage(&self, id: u64, usage: Usage) {
        self.add_usage_inner(id, usage, None);
    }

    pub(crate) fn add_usage_for(&self, id: u64, token: u64, usage: Usage) {
        self.add_usage_inner(id, usage, Some(token));
    }

    fn add_usage_inner(&self, id: u64, usage: Usage, token: Option<u64>) {
        let mut inner = self.lock();
        if let Some(token) = token {
            if !Self::token_matches(&inner, id, token) {
                return;
            }
        }
        if let Some(entry) = inner.entries.get_mut(&id) {
            entry.usage.merge(usage);
        }
        persist_locked(&inner, id);
    }

    fn mutate_activity_for(
        &self,
        id: u64,
        token: u64,
        update: impl FnOnce(&mut Vec<SubagentStep>),
    ) {
        let mut inner = self.lock();
        if !Self::token_matches(&inner, id, token) {
            return;
        }
        if let Some(steps) = inner.activity.get_mut(&id) {
            update(steps);
            trim_activity(steps);
        }
    }

    pub(crate) fn record_assistant_for(&self, id: u64, token: u64, turn: u32, text: String) {
        let trimmed = text.trim();
        if trimmed.is_empty() {
            return;
        }
        let text = truncate_chars(trimmed, 16_000);
        self.mutate_activity_for(id, token, |steps| {
            steps.push(SubagentStep {
                turn: turn.max(1),
                kind: SubagentStepKind::Assistant { text },
            });
        });
    }

    pub(crate) fn record_tool_start_for(
        &self,
        id: u64,
        token: u64,
        turn: u32,
        call_id: String,
        name: String,
        preview: String,
    ) {
        let preview = truncate_chars(preview.trim(), 500);
        self.mutate_activity_for(id, token, |steps| {
            steps.push(SubagentStep {
                turn: turn.max(1),
                kind: SubagentStepKind::Tool {
                    call_id,
                    name,
                    preview,
                    output: None,
                    ok: None,
                    summary: None,
                    duration_ms: None,
                },
            });
        });
    }

    pub(crate) fn record_tool_output_for(
        &self,
        id: u64,
        token: u64,
        call_id: &str,
        content: String,
    ) {
        let output = truncate_chars(content.trim(), 8_000);
        self.mutate_activity_for(id, token, |steps| {
            if let Some(step) = steps.iter_mut().rev().find(|step| {
                matches!(
                    &step.kind,
                    SubagentStepKind::Tool { call_id: existing, .. } if existing == call_id
                )
            }) {
                if let SubagentStepKind::Tool { output: slot, .. } = &mut step.kind {
                    *slot = Some(output);
                }
            }
        });
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn record_tool_finish_for(
        &self,
        id: u64,
        token: u64,
        turn: u32,
        call_id: &str,
        ok: bool,
        summary: String,
        duration_ms: u64,
    ) {
        let summary = truncate_chars(summary.trim(), 600);
        self.mutate_activity_for(id, token, |steps| {
            if let Some(step) = steps.iter_mut().rev().find(|step| {
                matches!(
                    &step.kind,
                    SubagentStepKind::Tool { call_id: existing, .. } if existing == call_id
                )
            }) {
                if let SubagentStepKind::Tool {
                    ok: ok_slot,
                    summary: summary_slot,
                    duration_ms: duration_slot,
                    ..
                } = &mut step.kind
                {
                    *ok_slot = Some(ok);
                    *summary_slot = Some(summary);
                    *duration_slot = Some(duration_ms);
                }
            } else {
                steps.push(SubagentStep {
                    turn: turn.max(1),
                    kind: SubagentStepKind::Tool {
                        call_id: call_id.to_string(),
                        name: "tool".to_string(),
                        preview: String::new(),
                        output: None,
                        ok: Some(ok),
                        summary: Some(summary),
                        duration_ms: Some(duration_ms),
                    },
                });
            }
        });
    }

    pub(crate) fn record_error_for(&self, id: u64, token: u64, turn: u32, message: String) {
        let message = truncate_chars(message.trim(), 4_000);
        self.mutate_activity_for(id, token, |steps| {
            steps.push(SubagentStep {
                turn: turn.max(1),
                kind: SubagentStepKind::Error { message },
            });
        });
    }

    /// Returns live activity for a running task, or reconstructs a transcript
    /// view from the saved child messages for a restored/finished task.
    pub fn steps(&self, id: u64) -> Option<Vec<SubagentStep>> {
        let inner = self.lock();
        if let Some(steps) = inner.activity.get(&id) {
            return Some(steps.clone());
        }
        inner
            .resumes
            .get(&id)
            .map(|state| steps_from_messages(&state.messages))
    }

    pub fn complete(&self, id: u64, result: SubagentResult) {
        self.finish_result(id, SubagentStatus::Completed, result, None);
    }

    pub(crate) fn complete_for(&self, id: u64, token: u64, result: SubagentResult) {
        self.finish_result(id, SubagentStatus::Completed, result, Some(token));
    }

    /// Marks a run that hit its turn limit as a usable partial result rather
    /// than a failure. The child transcript remains resumable.
    pub fn complete_partial(&self, id: u64, result: SubagentResult) {
        self.finish_result(id, SubagentStatus::Partial, result, None);
    }

    pub(crate) fn complete_partial_for(&self, id: u64, token: u64, result: SubagentResult) {
        self.finish_result(id, SubagentStatus::Partial, result, Some(token));
    }

    fn finish_result(
        &self,
        id: u64,
        status: SubagentStatus,
        result: SubagentResult,
        token: Option<u64>,
    ) {
        let mut inner = self.lock();
        if let Some(token) = token {
            if !Self::token_matches(&inner, id, token) {
                return;
            }
        }
        if let Some(entry) = inner.entries.get_mut(&id) {
            if !entry.status.is_finished() {
                entry.status = status;
                entry.usage = result.usage;
                entry.result = Some(result);
                entry.current_tool = None;
                entry.finished_at = Some(Instant::now());
            }
        }
        inner.handles.remove(&id);
        inner.run_tokens.remove(&id);
        prune_finished(&mut inner);
        persist_locked(&inner, id);
        inner.writer.flush();
        drop(inner);
        self.notify.notify_waiters();
    }

    pub fn fail(&self, id: u64, error: String) {
        self.fail_inner(id, error, None);
    }

    pub(crate) fn fail_for(&self, id: u64, token: u64, error: String) {
        self.fail_inner(id, error, Some(token));
    }

    fn fail_inner(&self, id: u64, error: String, token: Option<u64>) {
        let mut inner = self.lock();
        if let Some(token) = token {
            if !Self::token_matches(&inner, id, token) {
                return;
            }
        }
        if let Some(entry) = inner.entries.get_mut(&id) {
            if !entry.status.is_finished() {
                entry.status = SubagentStatus::Failed;
                entry.error = Some(error);
                entry.current_tool = None;
                entry.finished_at = Some(Instant::now());
            }
        }
        inner.handles.remove(&id);
        inner.run_tokens.remove(&id);
        prune_finished(&mut inner);
        persist_locked(&inner, id);
        inner.writer.flush();
        drop(inner);
        self.notify.notify_waiters();
    }

    pub fn mark_cancelled(&self, id: u64) {
        self.mark_cancelled_inner(id, None);
    }

    pub(crate) fn mark_cancelled_for(&self, id: u64, token: u64) {
        self.mark_cancelled_inner(id, Some(token));
    }

    fn mark_cancelled_inner(&self, id: u64, token: Option<u64>) {
        let mut inner = self.lock();
        if let Some(token) = token {
            if !Self::token_matches(&inner, id, token) {
                return;
            }
        }
        if let Some(entry) = inner.entries.get_mut(&id) {
            if !entry.status.is_finished() {
                entry.status = SubagentStatus::Cancelled;
                entry.current_tool = None;
                entry.finished_at = Some(Instant::now());
            }
        }
        let label = inner.entries.get(&id).map(|entry| entry.label.clone());
        inner.handles.remove(&id);
        inner.run_tokens.remove(&id);
        remove_persisted_locked(&inner, id);
        inner.resumes.remove(&id);
        inner.meta.remove(&id);
        prune_finished(&mut inner);
        drop(inner);
        if let Some(label) = label {
            self.kill_owned_jobs(&label);
        }
        self.notify.notify_waiters();
    }

    /// Cancels one running or queued task; leaves sibling tasks untouched.
    pub fn cancel(&self, id: u64) -> bool {
        let (handle, label) = {
            let mut inner = self.lock();
            let Some(entry) = inner.entries.get_mut(&id) else {
                return false;
            };
            if entry.status.is_finished() {
                return false;
            }
            entry.status = SubagentStatus::Cancelled;
            entry.current_tool = None;
            entry.finished_at = Some(Instant::now());
            let label = entry.label.clone();
            let handle = inner.handles.remove(&id);
            remove_persisted_locked(&inner, id);
            inner.resumes.remove(&id);
            inner.meta.remove(&id);
            prune_finished(&mut inner);
            (handle, label)
        };
        if let Some(handle) = handle {
            handle.cancel.cancel();
        }
        self.kill_owned_jobs(&label);
        self.notify.notify_waiters();
        true
    }

    /// Queues a user steering message for a running or queued subagent. The
    /// child agent injects it at the start of its next model turn.
    pub fn steer(&self, id: u64, message: impl Into<String>) -> Result<(), String> {
        let message = message.into();
        if message.trim().is_empty() {
            return Err("message must not be empty".to_string());
        }
        let steering = {
            let inner = self.lock();
            let Some(entry) = inner.entries.get(&id) else {
                return Err(format!("no task #{id}"));
            };
            if entry.status.is_finished() {
                return Err(format!(
                    "task #{id} is {} and cannot be steered",
                    entry.status.label()
                ));
            }
            inner
                .handles
                .get(&id)
                .map(|handle| Arc::clone(&handle.steering))
        };
        let Some(steering) = steering else {
            return Err(format!("task #{id} is no longer running"));
        };
        let mut queue = steering
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        queue.push_back(UserPrompt::text(message));
        Ok(())
    }

    pub fn set_launcher(&self, tool: String, launcher: Arc<dyn ResumeLauncher>) {
        self.lock().launchers.insert(tool, launcher);
    }

    /// Shares the background job registry so cancelling a task also stops the
    /// jobs its shell started.
    pub fn set_job_manager(&self, jobs: Arc<JobManager>) {
        self.lock().jobs = Some(jobs);
    }

    fn kill_owned_jobs(&self, label: &str) {
        let jobs = self.lock().jobs.clone();
        if let Some(jobs) = jobs {
            jobs.kill_by_owner(label);
        }
    }

    /// Registers the coordinator's background-result delivery hook. When set,
    /// background completions are delivered as synthetic prompts that wake the
    /// agent instead of waiting in the workspace notice queue.
    pub fn set_delivery_listener(&self, listener: Arc<dyn Fn(BackgroundDelivery) + Send + Sync>) {
        self.lock().delivery = Some(listener);
    }

    #[cfg(test)]
    pub(crate) fn deliver_background(&self, delivery: BackgroundDelivery) -> bool {
        self.deliver_background_inner(None, delivery)
    }

    pub(crate) fn deliver_background_for(&self, token: u64, delivery: BackgroundDelivery) -> bool {
        self.deliver_background_inner(Some(token), delivery)
    }

    fn deliver_background_inner(&self, token: Option<u64>, delivery: BackgroundDelivery) -> bool {
        let listener = {
            let mut inner = self.lock();
            if let Some(token) = token {
                if !Self::token_matches(&inner, delivery.id, token) {
                    // The task belonged to a retired session; drop the result
                    // silently instead of waking the newly resumed session.
                    return true;
                }
            }
            if inner.awaited.get(&delivery.id).copied().unwrap_or(0) > 0 {
                // An inline `task_result` waiter is consuming this result; do
                // not deliver a duplicate synthetic wake-up afterwards. When
                // no host listener exists, keep the workspace-notice fallback.
                return inner.delivery.is_some();
            }
            let listener = inner.delivery.clone();
            if listener.is_some() {
                // The synthetic wake-up carries this usage into the session
                // total, so a later `task_result` must not count it again.
                inner.claimed_usage.insert(delivery.id);
            }
            listener
        };
        if let Some(listener) = listener {
            listener(delivery);
            true
        } else {
            false
        }
    }

    /// Sends a follow-up: running/queued tasks get a steering message, while a
    /// finished task is resumed in the background with its saved history.
    pub fn follow_up(&self, id: u64, message: impl Into<String>) -> Result<String, String> {
        let message = message.into();
        if message.trim().is_empty() {
            return Err("message must not be empty".to_string());
        }
        let launcher = {
            let inner = self.lock();
            let Some(entry) = inner.entries.get(&id).cloned() else {
                return Err(format!("no task #{id}"));
            };
            if !entry.status.is_finished() {
                let Some(handle) = inner.handles.get(&id) else {
                    return Err(format!("task #{id} is no longer running"));
                };
                let steering = Arc::clone(&handle.steering);
                drop(inner);
                steering
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .push_back(UserPrompt::text(message));
                return Ok(format!(
                    "sent message to task #{id} (delivered at its next turn)"
                ));
            }
            if entry.status == SubagentStatus::Cancelled {
                return Err(format!("task #{id} was cancelled and cannot be resumed"));
            }
            let launcher_key = inner
                .meta
                .get(&id)
                .and_then(|meta| meta.profile.as_ref())
                .map(|profile| format!("agent_{}", profile.name))
                .unwrap_or_else(|| entry.role.tool_name().to_string());
            let Some(launcher) = inner.launchers.get(&launcher_key).cloned() else {
                return Err(format!(
                    "task #{id} is {} and has no launcher available to resume it",
                    entry.status.label()
                ));
            };
            launcher
        };
        launcher.launch(id, message)?;
        Ok(format!("resumed task #{id} in background"))
    }

    pub(crate) fn save_resume_for(&self, id: u64, token: u64, state: ResumeState) {
        self.save_resume_inner(id, state, Some(token));
    }

    fn save_resume_inner(&self, id: u64, state: ResumeState, token: Option<u64>) {
        let mut inner = self.lock();
        if let Some(token) = token {
            if !Self::token_matches(&inner, id, token) {
                return;
            }
        }
        if inner.entries.contains_key(&id) {
            inner.resumes.insert(id, state);
            persist_messages_locked(&inner, id);
            persist_locked(&inner, id);
            inner.writer.flush();
        }
    }

    /// Restores persisted subagent records from the session blob directory.
    /// Tasks that were still queued/running when the previous process ended
    /// are restored as `Interrupted` and are **never restarted automatically**:
    /// they only become runnable when the user/coordinator explicitly resumes.
    pub fn restore(&self, parent: &ToolContext) {
        let dir = parent.blob_dir().join("subagents");
        let Ok(entries) = std::fs::read_dir(&dir) else {
            return;
        };
        let mut files: Vec<PathBuf> = entries
            .flatten()
            .map(|entry| entry.path())
            .filter(|path| path.extension().is_some_and(|ext| ext == "json"))
            .collect();
        files.sort();
        let mut inner = self.lock();
        inner.writer.flush();
        for file in files {
            let Ok(bytes) = std::fs::read(&file) else {
                continue;
            };
            let Ok(task) = serde_json::from_slice::<PersistedTask>(&bytes) else {
                continue;
            };
            let was_running = matches!(
                task.status,
                SubagentStatus::Queued | SubagentStatus::Running
            );
            let status = if was_running {
                SubagentStatus::Interrupted
            } else {
                task.status
            };
            let scope = if task.scope.is_empty() {
                None
            } else {
                match WriteScope::new(&task.scope) {
                    Ok(scope) => Some(scope),
                    Err(_) => continue,
                }
            };
            let context = if task.worktree.is_some() {
                if !task.cwd.exists() {
                    continue;
                }
                let mut context =
                    match ToolContext::new_with_blob_dir(&task.cwd, &[], parent.blob_dir()) {
                        Ok(context) => context
                            .with_output_budget(parent.output_budget())
                            .with_agent_name(task.label.clone()),
                        Err(_) => continue,
                    };
                if let Some(scope) = scope {
                    context = context.with_write_scope(scope);
                }
                context
            } else {
                let mut context = parent.child_context(task.label.clone());
                if let Some(scope) = scope {
                    context = context.with_write_scope(scope);
                }
                context
            };
            let messages_file = task_messages_file(parent.blob_dir(), task.id);
            let sidecar = std::fs::read(&messages_file)
                .ok()
                .and_then(|bytes| serde_json::from_slice::<Vec<Message>>(&bytes).ok());
            let had_sidecar = sidecar.is_some();
            let migrate_messages = !had_sidecar && !task.messages.is_empty();
            let mut messages = sidecar.unwrap_or(task.messages);
            if was_running && messages.is_empty() {
                // No final transcript survived; keep the original prompt so an
                // explicit resume starts from the task's instructions.
                messages.push(Message::user(task.prompt.clone()));
            }
            let result = if was_running { None } else { task.result };
            let error = if was_running {
                Some(
                    "interrupted when the previous session ended; not restarted automatically. Resume explicitly to continue."
                        .to_string(),
                )
            } else {
                task.error
            };
            let entry = SubagentEntry {
                id: task.id,
                role: task.role,
                label: task.label.clone(),
                prompt: task.prompt,
                status,
                background: task.background,
                turns: task.turns,
                current_tool: None,
                usage: task.usage,
                result,
                error,
                started_at: Instant::now(),
                finished_at: Some(Instant::now()),
                model: task.model.clone(),
                variant: task.variant.clone(),
            };
            let meta = TaskMeta {
                search: task.search,
                notify_agent: task.notify_agent.clone(),
                context_window_tokens: task.context_window_tokens,
                blob_dir: parent.blob_dir().to_path_buf(),
                cwd: task.cwd.clone(),
                scope: task.scope.clone(),
                worktree: task.worktree.clone(),
                profile: task.profile.clone(),
            };
            let state = ResumeState {
                role: task.role,
                label: task.label,
                model: task.model,
                variant: task.variant,
                search: task.search,
                context,
                messages,
                notify_agent: task.notify_agent,
                context_window_tokens: task.context_window_tokens,
                worktree: task.worktree,
                profile: task.profile,
            };
            inner.entries.insert(task.id, entry);
            inner.resumes.insert(task.id, state);
            inner.meta.insert(task.id, meta);
            if task.claimed_usage {
                inner.claimed_usage.insert(task.id);
            }
            inner.next_id = inner.next_id.max(task.id.saturating_add(1));
            if migrate_messages {
                persist_messages_locked(&inner, task.id);
            }
            if was_running {
                persist_locked(&inner, task.id);
            }
        }
        inner.writer.flush();
        prune_finished(&mut inner);
    }

    /// Cancels every child owned by the previous session view and clears the
    /// in-memory task registry while keeping launchers/listeners installed.
    pub fn clear_session(&self) {
        let handles: Vec<CancellationToken> = {
            let mut inner = self.lock();
            let handles = inner
                .handles
                .values()
                .map(|handle| handle.cancel.clone())
                .collect::<Vec<_>>();
            inner.entries.clear();
            inner.handles.clear();
            inner.claimed_usage.clear();
            inner.awaited.clear();
            inner.resumes.clear();
            inner.meta.clear();
            inner.activity.clear();
            inner.run_tokens.clear();
            inner.next_id = 1;
            handles
        };
        for handle in handles {
            handle.cancel();
        }
        self.notify.notify_waiters();
    }

    /// Drops the previous session's in-memory task view, cancels any active
    /// children, and loads persisted tasks for `parent`'s session without
    /// starting them.
    pub fn switch_session(&self, parent: &ToolContext) {
        self.clear_session();
        self.restore(parent);
        self.notify.notify_waiters();
    }

    pub(crate) fn attach_meta(&self, id: u64, meta: TaskMeta) {
        let mut inner = self.lock();
        if inner.entries.contains_key(&id) {
            inner.meta.insert(id, meta);
            persist_locked(&inner, id);
        }
    }

    pub(crate) fn set_worktree_meta_for(
        &self,
        id: u64,
        token: u64,
        cwd: PathBuf,
        worktree: ResumeWorktree,
    ) {
        let mut inner = self.lock();
        if !Self::token_matches(&inner, id, token) {
            return;
        }
        if let Some(meta) = inner.meta.get_mut(&id) {
            meta.cwd = cwd;
            meta.worktree = Some(worktree);
        }
        persist_locked(&inner, id);
    }

    /// Returns a fresh child context plus the saved transcript for resuming a
    /// finished task. The stored template context is kept for later resumes.
    pub(crate) fn resume_snapshot(&self, id: u64) -> Option<ResumeState> {
        let inner = self.lock();
        let entry = inner.entries.get(&id)?;
        if !entry.status.is_finished() || entry.status == SubagentStatus::Cancelled {
            return None;
        }
        let stored = inner.resumes.get(&id)?;
        Some(ResumeState {
            role: stored.role,
            label: stored.label.clone(),
            model: stored.model.clone(),
            variant: stored.variant.clone(),
            search: stored.search,
            context: stored.context.child_context(stored.label.clone()),
            messages: stored.messages.clone(),
            notify_agent: stored.notify_agent.clone(),
            context_window_tokens: stored.context_window_tokens,
            worktree: stored.worktree.clone(),
            profile: stored.profile.clone(),
        })
    }

    /// Transitions a finished/interrupted task back to queued and installs a
    /// new run handle + token for the resumed execution.
    pub(crate) fn start_resume_scoped(
        &self,
        id: u64,
        background: bool,
        prompt: String,
        cancel: CancellationToken,
    ) -> Result<ResumeStart, String> {
        let steering = Arc::new(Mutex::new(VecDeque::new()));
        let mut inner = self.lock();
        let (status, has_resume) = {
            let Some(entry) = inner.entries.get(&id) else {
                return Err(format!("no task #{id}"));
            };
            (entry.status, inner.resumes.contains_key(&id))
        };
        if !status.is_finished() {
            return Err(format!(
                "task #{id} is {}; use steering to send a message to the running task",
                status.label()
            ));
        }
        if status == SubagentStatus::Cancelled {
            return Err(format!("task #{id} was cancelled and cannot be resumed"));
        }
        if !has_resume {
            return Err(format!("task #{id} has no saved history to resume"));
        }
        let mut seeded = inner
            .resumes
            .get(&id)
            .map(|state| steps_from_messages(&state.messages))
            .unwrap_or_default();
        seeded.push(SubagentStep {
            turn: 0,
            kind: SubagentStepKind::User {
                text: truncate_chars(prompt.trim(), 4_000),
            },
        });
        remove_persisted_locked(&inner, id);
        inner.resumes.remove(&id);
        inner.meta.remove(&id);
        inner.run_tokens.remove(&id);
        inner.activity.insert(id, seeded);
        let entry = inner.entries.get_mut(&id).expect("checked task exists");
        entry.status = SubagentStatus::Queued;
        entry.background = background;
        entry.prompt = prompt;
        entry.turns = 0;
        entry.current_tool = None;
        entry.usage = Usage::default();
        entry.result = None;
        entry.error = None;
        entry.started_at = Instant::now();
        entry.finished_at = None;
        inner.claimed_usage.remove(&id);
        let token = inner.next_token.max(1);
        inner.next_token = token.saturating_add(1);
        inner.run_tokens.insert(id, token);
        inner.handles.insert(
            id,
            RunHandle {
                cancel,
                steering: Arc::clone(&steering),
            },
        );
        Ok((steering, token))
    }

    pub fn list(&self) -> Vec<SubagentEntry> {
        self.lock().entries.values().cloned().collect()
    }

    pub fn get(&self, id: u64) -> Option<SubagentEntry> {
        self.lock().entries.get(&id).cloned()
    }

    pub fn running_count(&self) -> usize {
        self.lock()
            .entries
            .values()
            .filter(|entry| !entry.status.is_finished())
            .count()
    }

    /// Claims a background task's child usage exactly once, so repeated
    /// `task_result` calls do not double-count tokens in `/usage`.
    pub fn claim_background_usage(&self, id: u64) -> Option<Usage> {
        let mut inner = self.lock();
        let usage = {
            let entry = inner.entries.get(&id)?;
            if !entry.background || inner.claimed_usage.contains(&id) {
                return None;
            }
            if !entry.status.is_finished() {
                return None;
            }
            entry.usage
        };
        inner.claimed_usage.insert(id);
        persist_locked(&inner, id);
        Some(usage)
    }

    /// Waits until task `id` finishes. Cancelling the wait does not cancel the
    /// task itself (a background worker keeps running after a parent abort).
    pub async fn wait(
        &self,
        id: u64,
        cancel: &CancellationToken,
    ) -> Result<SubagentEntry, WaitError> {
        {
            let mut inner = self.lock();
            *inner.awaited.entry(id).or_default() += 1;
        }
        let result = self.wait_inner(id, cancel).await;
        {
            let mut inner = self.lock();
            if let Some(count) = inner.awaited.get_mut(&id) {
                *count = count.saturating_sub(1);
                if *count == 0 {
                    inner.awaited.remove(&id);
                }
            }
        }
        result
    }

    async fn wait_inner(
        &self,
        id: u64,
        cancel: &CancellationToken,
    ) -> Result<SubagentEntry, WaitError> {
        loop {
            let notified = self.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            match self.get(id) {
                None => return Err(WaitError::NotFound),
                Some(entry) if entry.status.is_finished() => return Ok(entry),
                Some(_) => {}
            }
            tokio::select! {
                _ = cancel.cancelled() => return Err(WaitError::Cancelled),
                _ = &mut notified => {}
            }
        }
    }

    /// Waits until the requested tasks satisfy `mode`, the timeout elapses, or
    /// the wait is cancelled. Returns the current entries for `ids` in order;
    /// entries that are still running indicate a timeout.
    pub async fn wait_many(
        &self,
        ids: &[u64],
        mode: TaskWaitMode,
        timeout: Duration,
        cancel: &CancellationToken,
    ) -> Result<Vec<SubagentEntry>, WaitError> {
        {
            let mut inner = self.lock();
            for id in ids {
                if !inner.entries.contains_key(id) {
                    return Err(WaitError::NotFound);
                }
            }
            for id in ids {
                *inner.awaited.entry(*id).or_default() += 1;
            }
        }
        struct AwaitGuard<'a> {
            manager: &'a SubagentManager,
            ids: &'a [u64],
        }
        impl Drop for AwaitGuard<'_> {
            fn drop(&mut self) {
                let mut inner = self.manager.lock();
                for id in self.ids {
                    if let Some(count) = inner.awaited.get_mut(id) {
                        *count = count.saturating_sub(1);
                        if *count == 0 {
                            inner.awaited.remove(id);
                        }
                    }
                }
            }
        }
        let _guard = AwaitGuard { manager: self, ids };
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            let entries: Vec<SubagentEntry> = ids.iter().filter_map(|id| self.get(*id)).collect();
            if mode.done(&entries) || tokio::time::Instant::now() >= deadline {
                return Ok(entries);
            }
            let notified = self.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            tokio::select! {
                _ = cancel.cancelled() => return Err(WaitError::Cancelled),
                _ = &mut notified => {}
                _ = tokio::time::sleep_until(deadline) => {}
            }
        }
    }
}

fn task_file(blob_dir: &Path, id: u64) -> PathBuf {
    blob_dir.join("subagents").join(format!("agent-{id}.json"))
}

fn task_messages_file(blob_dir: &Path, id: u64) -> PathBuf {
    blob_dir
        .join("subagents")
        .join(format!("agent-{id}.messages.json"))
}

fn persist_messages_locked(inner: &Inner, id: u64) {
    let Some(state) = inner.resumes.get(&id) else {
        return;
    };
    let path = task_messages_file(state.context.blob_dir(), id);
    if let Ok(bytes) = serde_json::to_vec(&state.messages) {
        let _ = write_atomic(&path, &bytes);
    }
}

fn persist_locked(inner: &Inner, id: u64) {
    let Some(entry) = inner.entries.get(&id) else {
        return;
    };
    let state = inner.resumes.get(&id);
    let meta = inner.meta.get(&id);
    if state.is_none() && meta.is_none() {
        return;
    }
    let Some(blob_dir) = state
        .map(|state| state.context.blob_dir().to_path_buf())
        .or_else(|| meta.map(|meta| meta.blob_dir.clone()))
    else {
        return;
    };
    let path = task_file(&blob_dir, id);
    let payload = PersistedTask {
        id: entry.id,
        role: entry.role,
        label: entry.label.clone(),
        prompt: entry.prompt.clone(),
        status: entry.status,
        background: entry.background,
        turns: entry.turns,
        usage: entry.usage,
        result: entry.result.clone(),
        error: entry.error.clone(),
        model: entry.model.clone(),
        variant: entry.variant.clone(),
        claimed_usage: inner.claimed_usage.contains(&id),
        search: state
            .map(|state| state.search)
            .or_else(|| meta.map(|meta| meta.search))
            .unwrap_or(false),
        messages: Vec::new(),
        notify_agent: state
            .map(|state| state.notify_agent.clone())
            .or_else(|| meta.map(|meta| meta.notify_agent.clone()))
            .unwrap_or_else(|| "main".to_string()),
        context_window_tokens: state
            .map(|state| state.context_window_tokens)
            .or_else(|| meta.map(|meta| meta.context_window_tokens))
            .unwrap_or(0),
        worktree: state
            .and_then(|state| state.worktree.clone())
            .or_else(|| meta.and_then(|meta| meta.worktree.clone())),
        cwd: state
            .map(|state| state.context.cwd().to_path_buf())
            .or_else(|| meta.map(|meta| meta.cwd.clone()))
            .unwrap_or_default(),
        scope: state
            .and_then(|state| {
                state
                    .context
                    .write_scope()
                    .map(|scope| scope.patterns().to_vec())
            })
            .or_else(|| meta.map(|meta| meta.scope.clone()))
            .unwrap_or_default(),
        profile: state
            .and_then(|state| state.profile.clone())
            .or_else(|| meta.and_then(|meta| meta.profile.clone())),
    };
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    if let Ok(bytes) = serde_json::to_vec_pretty(&payload) {
        inner.writer.enqueue(path, bytes);
    }
}

fn remove_persisted_locked(inner: &Inner, id: u64) {
    let blob_dir = inner
        .resumes
        .get(&id)
        .map(|state| state.context.blob_dir().to_path_buf())
        .or_else(|| inner.meta.get(&id).map(|meta| meta.blob_dir.clone()));
    if let Some(blob_dir) = blob_dir {
        inner.writer.flush();
        let _ = std::fs::remove_file(task_file(&blob_dir, id));
        let _ = std::fs::remove_file(task_messages_file(&blob_dir, id));
    }
}

fn trim_activity(steps: &mut Vec<SubagentStep>) {
    while steps.len() > MAX_ACTIVITY_STEPS {
        if steps.len() > 1 {
            steps.remove(1);
        } else {
            steps.remove(0);
        }
    }
}

fn steps_from_messages(messages: &[Message]) -> Vec<SubagentStep> {
    let mut steps = Vec::new();
    let mut turn = 0u32;
    for message in messages {
        match message.role {
            Role::User => {
                let text = message.text();
                let trimmed = text.trim();
                if !trimmed.is_empty() && !trimmed.starts_with("Turn limit reached for this run.") {
                    steps.push(SubagentStep {
                        turn,
                        kind: SubagentStepKind::User {
                            text: truncate_chars(trimmed, 4_000),
                        },
                    });
                }
            }
            Role::Assistant => {
                turn = turn.saturating_add(1).max(1);
                let text = message.text();
                if !text.trim().is_empty() {
                    steps.push(SubagentStep {
                        turn,
                        kind: SubagentStepKind::Assistant {
                            text: truncate_chars(text.trim(), 16_000),
                        },
                    });
                }
                for call in message.tool_calls() {
                    steps.push(SubagentStep {
                        turn,
                        kind: SubagentStepKind::Tool {
                            call_id: call.id.to_string(),
                            name: call.name.to_string(),
                            preview: truncate_chars(call.arguments.trim(), 500),
                            output: None,
                            ok: None,
                            summary: None,
                            duration_ms: None,
                        },
                    });
                }
            }
            Role::Tool => {
                for result in message.tool_results() {
                    let content = truncate_chars(result.content.trim(), 8_000);
                    if let Some(step) = steps.iter_mut().rev().find(|step| {
                        matches!(
                            &step.kind,
                            SubagentStepKind::Tool { call_id, output: None, .. }
                                if call_id == result.call_id.as_ref()
                        )
                    }) {
                        if let SubagentStepKind::Tool { output, ok, .. } = &mut step.kind {
                            *output = Some(content);
                            *ok = Some(!result.is_error);
                        }
                    } else {
                        steps.push(SubagentStep {
                            turn,
                            kind: SubagentStepKind::Tool {
                                call_id: result.call_id.to_string(),
                                name: "tool".to_string(),
                                preview: String::new(),
                                output: Some(content),
                                ok: Some(!result.is_error),
                                summary: None,
                                duration_ms: None,
                            },
                        });
                    }
                }
            }
            _ => {}
        }
    }
    trim_activity(&mut steps);
    steps
}

fn prune_finished(inner: &mut Inner) {
    let mut finished: Vec<(Instant, u64)> = inner
        .entries
        .values()
        .filter(|entry| entry.status.is_finished())
        .map(|entry| (entry.finished_at.unwrap_or(entry.started_at), entry.id))
        .collect();
    finished.sort_by_key(|(at, id)| (*at, *id));
    while finished.len() > MAX_FINISHED_TASKS {
        let (_, id) = finished.remove(0);
        remove_persisted_locked(inner, id);
        inner.entries.remove(&id);
        inner.claimed_usage.remove(&id);
        inner.resumes.remove(&id);
        inner.meta.remove(&id);
        inner.activity.remove(&id);
        inner.run_tokens.remove(&id);
    }
}

#[derive(Debug, Deserialize)]
struct TaskResultArgs {
    #[serde(default)]
    action: Option<String>,
    #[serde(default)]
    id: Option<u64>,
    #[serde(default)]
    ids: Option<Vec<u64>>,
    #[serde(default)]
    wait_mode: Option<String>,
    #[serde(default)]
    timeout_ms: Option<u64>,
    #[serde(default)]
    message: Option<String>,
}

const DEFAULT_TASK_WAIT_MS: u64 = 30_000;
const MAX_TASK_WAIT_MS: u64 = 3_600_000;

/// Model-facing tool to inspect, wait on, cancel or message a subagent.
pub struct TaskResultTool {
    manager: Arc<SubagentManager>,
}

impl TaskResultTool {
    pub fn new(manager: Arc<SubagentManager>) -> Self {
        Self { manager }
    }

    fn entry_output(&self, entry: &SubagentEntry) -> ToolOutput {
        let label = entry.role.label_prefix();
        match entry.status {
            SubagentStatus::Queued | SubagentStatus::Running => ToolOutput::new(
                format!(
                    "{label} #{} ({}) is {} · turn {}{}",
                    entry.id,
                    entry.label,
                    entry.status.label(),
                    entry.turns,
                    entry
                        .current_tool
                        .as_deref()
                        .map(|tool| format!(" · {tool}"))
                        .unwrap_or_default()
                ),
                format!("{label} #{}: {}", entry.id, entry.status.label()),
            ),
            SubagentStatus::Completed | SubagentStatus::Partial => {
                let result = entry.result.clone().unwrap_or(SubagentResult {
                    content: String::new(),
                    summary: format!("{label}: {} turns", entry.turns),
                    trailer: String::new(),
                    usage: entry.usage,
                    changed_files: Vec::new(),
                    worktree: None,
                    partial: entry.status == SubagentStatus::Partial,
                });
                let mut output =
                    ToolOutput::new(result.content, result.summary).with_trailer(result.trailer);
                if let Some(usage) = self.manager.claim_background_usage(entry.id) {
                    output = output.with_usage(usage);
                }
                output
            }
            SubagentStatus::Failed => {
                let mut output = ToolOutput::new(
                    format!(
                        "task #{} ({}) failed: {}",
                        entry.id,
                        entry.label,
                        entry.error.as_deref().unwrap_or("subagent failed")
                    ),
                    format!("{label} #{}: failed", entry.id),
                );
                if let Some(usage) = self.manager.claim_background_usage(entry.id) {
                    output = output.with_usage(usage);
                }
                output
            }
            SubagentStatus::Cancelled => ToolOutput::new(
                format!("task #{} ({}) was cancelled", entry.id, entry.label),
                format!("{label} #{}: cancelled", entry.id),
            ),
            SubagentStatus::Interrupted => {
                let mut output = ToolOutput::new(
                    format!(
                        "task #{} ({}) was interrupted when the previous session ended and was not restarted; inspect /tasks or resume it explicitly with `{} resume={}` plus a prompt",
                        entry.id,
                        entry.label,
                        entry.role.tool_name(),
                        entry.id
                    ),
                    format!("{label} #{}: interrupted", entry.id),
                );
                if let Some(usage) = self.manager.claim_background_usage(entry.id) {
                    output = output.with_usage(usage);
                }
                output
            }
        }
    }

    fn list_output(&self) -> ToolOutput {
        let entries = self.manager.list();
        if entries.is_empty() {
            return ToolOutput::new("no subagents", "tasks: 0");
        }
        let active = entries
            .iter()
            .filter(|entry| entry.status.is_active())
            .count();
        let mut content = format!("tasks: {active} active · {} total\n", entries.len());
        for entry in &entries {
            let tokens = entry.usage.input.saturating_add(entry.usage.output);
            content.push_str(&format!(
                "#{} {} · {} · {} · turn {} · {} tok{}\n",
                entry.id,
                entry.label,
                entry.role.label_prefix(),
                entry.status.label(),
                entry.turns,
                tcode_core::token_label(tokens),
                entry
                    .current_tool
                    .as_deref()
                    .map(|tool| format!(" · {tool}"))
                    .unwrap_or_default()
            ));
        }
        ToolOutput::new(content, format!("tasks: {active} active"))
    }

    fn wait_output(&self, entries: Vec<SubagentEntry>, timed_out: bool) -> ToolOutput {
        if entries.len() == 1 {
            let mut output = self.entry_output(&entries[0]);
            if timed_out && entries[0].status.is_active() {
                output
                    .content
                    .push_str("\n[still running after timeout; wait again or continue other work]");
            }
            return output;
        }
        let mut content = String::new();
        let mut trailer = String::new();
        let mut usage = Usage::default();
        let mut any_usage = false;
        let mut statuses = Vec::new();
        for entry in &entries {
            let output = self.entry_output(entry);
            if let Some(next) = output.usage {
                usage.merge(next);
                any_usage = true;
            }
            if !entry.status.is_active() {
                statuses.push(format!("#{} {}", entry.id, entry.status.label()));
            } else {
                statuses.push(format!("#{} running", entry.id));
            }
            content.push_str(&format!(
                "task #{} ({}) {}:\n{}\n",
                entry.id,
                entry.label,
                entry.status.label(),
                output.content.trim()
            ));
            if !output.trailer.trim().is_empty() {
                trailer.push_str(&format!("#{}: {}\n", entry.id, output.trailer.trim()));
            }
        }
        if timed_out {
            content.push_str("\n[some tasks are still running after timeout]\n");
        }
        let mut out = ToolOutput::new(content, format!("tasks: {}", statuses.join(", ")));
        if !trailer.is_empty() {
            out = out.with_trailer(trailer.trim_end().to_string());
        }
        if any_usage {
            out = out.with_usage(usage);
        }
        out
    }
}

#[async_trait::async_trait]
impl Tool for TaskResultTool {
    fn name(&self) -> &str {
        "task_result"
    }

    fn description(&self) -> &str {
        "Inspect, list, wait on, cancel or message subagents started by task/worker. Background tasks deliver reports automatically, so prefer action result or list for snapshots; use action wait only when you cannot continue without the results. action send steers a running task or resumes a finished one; action cancel stops a running task."
    }

    fn prompt_guidelines(&self) -> &'static [&'static str] {
        &["Background subagent reports arrive automatically; use task_result with action result or list for a snapshot, action wait with ids only when you cannot continue without the result, action send to steer or resume, and action cancel to stop a task."]
    }

    fn schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "action": {
                    "type": "string",
                    "enum": ["result", "list", "wait", "cancel", "send"],
                    "description": "Operation; defaults to result when id is given, wait when ids is given, otherwise list."
                },
                "id": {
                    "type": "integer",
                    "minimum": 1,
                    "description": "Task id returned by task/worker."
                },
                "ids": {
                    "type": "array",
                    "items": { "type": "integer", "minimum": 1 },
                    "description": "Task ids for action wait."
                },
                "wait_mode": {
                    "type": "string",
                    "enum": ["any", "all", "first_failure"],
                    "description": "For action wait: wait until any task finishes, all finish, or the first failure (default all)."
                },
                "timeout_ms": {
                    "type": "integer",
                    "minimum": 100,
                    "maximum": MAX_TASK_WAIT_MS,
                    "description": format!("For action wait: maximum time to wait (default {DEFAULT_TASK_WAIT_MS}, max {MAX_TASK_WAIT_MS}).")
                },
                "message": {
                    "type": "string",
                    "description": "For action send: steering message or resume follow-up prompt."
                }
            },
            "additionalProperties": false
        })
    }

    fn tier(&self) -> ToolTier {
        ToolTier::Read
    }

    fn parallel_safe(&self) -> bool {
        true
    }

    async fn execute(
        &self,
        _ctx: &ToolContext,
        args: Value,
        cancel: CancellationToken,
    ) -> Result<ToolOutput, ToolError> {
        let args: TaskResultArgs = parse_args(args)?;
        let action = args.action.clone().unwrap_or_else(|| {
            if args.id.is_some() {
                "result".to_string()
            } else if args.ids.is_some() {
                "wait".to_string()
            } else {
                "list".to_string()
            }
        });
        match action.as_str() {
            "list" => Ok(self.list_output()),
            "result" => {
                let id = args.id.ok_or_else(|| {
                    ToolError::Message("action result requires an id".to_string())
                })?;
                let entry = self
                    .manager
                    .get(id)
                    .ok_or_else(|| ToolError::Message(format!("no task #{id}")))?;
                Ok(self.entry_output(&entry))
            }
            "wait" => {
                let mut ids = args.ids.clone().unwrap_or_default();
                if let Some(id) = args.id {
                    ids.push(id);
                }
                ids.sort_unstable();
                ids.dedup();
                if ids.is_empty() {
                    return Err(ToolError::Message(
                        "action wait requires an id or ids".to_string(),
                    ));
                }
                let mode =
                    TaskWaitMode::parse(args.wait_mode.as_deref()).map_err(ToolError::Message)?;
                let timeout_ms = args
                    .timeout_ms
                    .unwrap_or(DEFAULT_TASK_WAIT_MS)
                    .clamp(100, MAX_TASK_WAIT_MS);
                let entries = self
                    .manager
                    .wait_many(&ids, mode, Duration::from_millis(timeout_ms), &cancel)
                    .await
                    .map_err(|error| match error {
                        WaitError::NotFound => {
                            ToolError::Message("one or more task ids were not found".to_string())
                        }
                        WaitError::Cancelled => ToolError::Cancelled,
                    })?;
                let timed_out = entries.iter().any(|entry| entry.status.is_active());
                Ok(self.wait_output(entries, timed_out))
            }
            "cancel" => {
                let id = args.id.ok_or_else(|| {
                    ToolError::Message("action cancel requires an id".to_string())
                })?;
                if self.manager.cancel(id) {
                    Ok(ToolOutput::new(
                        format!("cancelling task #{id}"),
                        format!("task #{id}: cancelling"),
                    ))
                } else if self.manager.get(id).is_some() {
                    Ok(ToolOutput::new(
                        format!("task #{id} is already finished"),
                        format!("task #{id}: not running"),
                    ))
                } else {
                    Err(ToolError::Message(format!("no task #{id}")))
                }
            }
            "send" => {
                let id = args
                    .id
                    .ok_or_else(|| ToolError::Message("action send requires an id".to_string()))?;
                let message = args
                    .message
                    .as_deref()
                    .map(str::trim)
                    .filter(|message| !message.is_empty())
                    .ok_or_else(|| {
                        ToolError::Message("action send requires a non-empty message".to_string())
                    })?;
                let result = self
                    .manager
                    .follow_up(id, message.to_string())
                    .map_err(ToolError::Message)?;
                Ok(ToolOutput::new(
                    result.clone(),
                    format!("task #{id}: message sent"),
                ))
            }
            other => Err(ToolError::Message(format!(
                "unknown task_result action {other:?}; expected result, list, wait, cancel or send"
            ))),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn manager_tracks_progress_steering_and_cancel() {
        let manager = SubagentManager::new();
        let cancel = CancellationToken::new();
        let (id, steering) = manager.register(
            SubagentRole::Worker,
            "worker-1".to_string(),
            "fix parser".to_string(),
            true,
            "deepseek-flash".to_string(),
            Some("high".to_string()),
            cancel.clone(),
        );
        assert_eq!(id, 1);
        let entry = manager.get(id).unwrap();
        assert_eq!(entry.status, SubagentStatus::Queued);
        assert!(entry.background);
        assert_eq!(entry.model, "deepseek-flash");
        assert_eq!(entry.variant.as_deref(), Some("high"));
        assert_eq!(manager.running_count(), 1);

        manager.set_running(id);
        manager.set_turn(id, 2);
        manager.set_tool(id, Some("read: src/a.rs".to_string()));
        manager.add_usage(
            id,
            Usage {
                input: 10,
                output: 5,
                ..Usage::default()
            },
        );
        let entry = manager.get(id).unwrap();
        assert_eq!(entry.status, SubagentStatus::Running);
        assert_eq!(entry.turns, 2);
        assert_eq!(entry.current_tool.as_deref(), Some("read: src/a.rs"));
        assert_eq!(entry.usage.input, 10);

        manager.steer(id, "focus on the lexer").unwrap();
        {
            let queue = steering.lock().unwrap();
            assert_eq!(queue.len(), 1);
            assert_eq!(queue[0].text, "focus on the lexer");
        }
        assert!(manager.steer(id, "  ").is_err());

        assert!(manager.cancel(id));
        assert!(cancel.is_cancelled());
        assert_eq!(manager.get(id).unwrap().status, SubagentStatus::Cancelled);
        assert_eq!(manager.running_count(), 0);
        assert!(!manager.cancel(id));
        assert!(manager.steer(id, "too late").is_err());
        assert!(manager.claim_background_usage(id).is_some());
        assert!(manager.claim_background_usage(id).is_none());
    }

    #[tokio::test]
    async fn wait_wakes_on_completion_and_usage_is_claimed_once() {
        let manager = Arc::new(SubagentManager::new());
        let usage = Usage {
            input: 10,
            output: 5,
            ..Usage::default()
        };
        let (id, _steering) = manager.register(
            SubagentRole::Worker,
            "worker-1".to_string(),
            "task".to_string(),
            true,
            "model".to_string(),
            None,
            CancellationToken::new(),
        );
        let waiter_manager = Arc::clone(&manager);
        let waiter = tokio::spawn(async move {
            let cancel = CancellationToken::new();
            waiter_manager.wait(id, &cancel).await
        });
        tokio::task::yield_now().await;
        manager.set_running(id);
        manager.complete(
            id,
            SubagentResult {
                content: "done".to_string(),
                summary: "worker: 1 turns · 15 tokens".to_string(),
                trailer: "files changed: none".to_string(),
                usage,
                changed_files: Vec::new(),
                worktree: None,
                partial: false,
            },
        );
        let entry = waiter.await.unwrap().unwrap();
        assert_eq!(entry.status, SubagentStatus::Completed);
        assert_eq!(entry.result.as_ref().unwrap().content, "done");
        assert_eq!(manager.claim_background_usage(id), Some(usage));
        assert_eq!(manager.claim_background_usage(id), None);
    }

    #[tokio::test]
    async fn wait_can_be_cancelled_without_cancelling_the_task() {
        let manager = SubagentManager::new();
        let (id, _) = manager.register(
            SubagentRole::Worker,
            "worker-1".to_string(),
            "task".to_string(),
            true,
            "model".to_string(),
            None,
            CancellationToken::new(),
        );
        let cancel = CancellationToken::new();
        cancel.cancel();
        assert_eq!(
            manager.wait(id, &cancel).await.unwrap_err(),
            WaitError::Cancelled
        );
        assert_eq!(manager.get(id).unwrap().status, SubagentStatus::Queued);
    }

    #[test]
    fn background_delivery_renders_automated_report_prompt() {
        let delivery = BackgroundDelivery {
            id: 3,
            role: SubagentRole::Worker,
            label: "worker-1 (fix parser)".to_string(),
            status: SubagentStatus::Completed,
            content: "Fixed the parser.\nTests pass.".to_string(),
            summary: "worker: 4 turns · 120 tokens".to_string(),
            trailer: "files changed: src/parser.rs".to_string(),
            error: None,
            usage: Usage::default(),
        };
        let notice = delivery.notice();
        assert!(notice.contains("background worker #3"), "{notice}");
        let prompt = delivery.prompt_text();
        assert!(prompt.starts_with("[background-task-result]"), "{prompt}");
        assert!(
            prompt.contains("automated event, not a user message"),
            "{prompt}"
        );
        assert!(prompt.contains("Fixed the parser."), "{prompt}");
        assert!(prompt.contains("files changed: src/parser.rs"), "{prompt}");
        assert!(prompt.contains("worker resume=3"), "{prompt}");

        let failed = BackgroundDelivery {
            status: SubagentStatus::Failed,
            error: Some("provider timeout".to_string()),
            content: String::new(),
            ..delivery
        };
        let prompt = failed.prompt_text();
        assert!(prompt.contains("status failed"), "{prompt}");
        assert!(prompt.contains("error: provider timeout"), "{prompt}");
        assert!(prompt.contains("resume=3"), "{prompt}");
    }

    #[tokio::test]
    async fn awaiting_waiter_suppresses_duplicate_delivery() {
        let manager = Arc::new(SubagentManager::new());
        let delivered = Arc::new(Mutex::new(Vec::new()));
        let captured = Arc::clone(&delivered);
        manager.set_delivery_listener(Arc::new(move |delivery| {
            captured.lock().unwrap().push(delivery);
        }));
        let (id, _) = manager.register(
            SubagentRole::Explorer,
            "task-1".to_string(),
            "inspect".to_string(),
            true,
            "model".to_string(),
            None,
            CancellationToken::new(),
        );
        let waiting_manager = Arc::clone(&manager);
        let waiter = tokio::spawn(async move {
            waiting_manager
                .wait(id, &CancellationToken::new())
                .await
                .unwrap()
        });
        while manager.lock().awaited.get(&id).copied().unwrap_or(0) == 0 {
            tokio::task::yield_now().await;
        }
        let delivery = BackgroundDelivery {
            id,
            role: SubagentRole::Explorer,
            label: "task-1".to_string(),
            status: SubagentStatus::Completed,
            content: "inline".to_string(),
            summary: String::new(),
            trailer: String::new(),
            error: None,
            usage: Usage::default(),
        };
        assert!(manager.deliver_background(delivery));
        assert!(delivered.lock().unwrap().is_empty());
        manager.complete(
            id,
            SubagentResult {
                content: "inline".to_string(),
                summary: "task: 1 turns".to_string(),
                trailer: String::new(),
                usage: Usage::default(),
                changed_files: Vec::new(),
                worktree: None,
                partial: false,
            },
        );
        let entry = waiter.await.unwrap();
        assert_eq!(entry.result.unwrap().content, "inline");
    }

    #[test]
    fn switch_session_cancels_old_runs_and_ignores_stale_updates() {
        let dir = tempfile::tempdir().unwrap();
        let old_blob = dir.path().join("old-blobs");
        let new_blob = dir.path().join("new-blobs");
        let cwd = dir.path().canonicalize().unwrap();
        let seed = SubagentManager::new();
        let seed_cancel = CancellationToken::new();
        let (id, _steer, seed_token) = seed.register_scoped(
            SubagentRole::Explorer,
            "task-1".to_string(),
            "persisted task".to_string(),
            true,
            "model".to_string(),
            None,
            seed_cancel,
        );
        seed.attach_meta(
            id,
            TaskMeta {
                search: false,
                notify_agent: "main".to_string(),
                context_window_tokens: 200_000,
                blob_dir: new_blob.clone(),
                cwd: cwd.clone(),
                scope: Vec::new(),
                worktree: None,
                profile: None,
            },
        );
        seed.set_running_for(id, seed_token);
        drop(seed);

        let manager = Arc::new(SubagentManager::new());
        let deliveries = Arc::new(Mutex::new(Vec::new()));
        let captured = Arc::clone(&deliveries);
        manager.set_delivery_listener(Arc::new(move |delivery| {
            captured.lock().unwrap().push(delivery);
        }));
        let old_cancel = CancellationToken::new();
        let (old_id, _old_steer, old_token) = manager.register_scoped(
            SubagentRole::Explorer,
            "task-1".to_string(),
            "old running".to_string(),
            true,
            "model".to_string(),
            None,
            old_cancel.clone(),
        );
        manager.attach_meta(
            old_id,
            TaskMeta {
                search: false,
                notify_agent: "main".to_string(),
                context_window_tokens: 200_000,
                blob_dir: old_blob,
                cwd: cwd.clone(),
                scope: Vec::new(),
                worktree: None,
                profile: None,
            },
        );
        manager.set_running_for(old_id, old_token);

        let new_ctx = ToolContext::new_with_blob_dir(&cwd, &[], &new_blob).unwrap();
        manager.switch_session(&new_ctx);
        assert!(old_cancel.is_cancelled());
        let entry = manager.get(1).expect("restored task");
        assert_eq!(entry.status, SubagentStatus::Interrupted);
        assert_eq!(entry.prompt, "persisted task");
        assert_eq!(entry.turns, 0);
        assert!(deliveries.lock().unwrap().is_empty());

        manager.set_turn_for(1, old_token, 77);
        manager.complete_for(
            1,
            old_token,
            SubagentResult {
                content: "stale result".to_string(),
                summary: "stale".to_string(),
                trailer: String::new(),
                usage: Usage::default(),
                changed_files: Vec::new(),
                worktree: None,
                partial: false,
            },
        );
        let entry = manager.get(1).expect("restored task");
        assert_eq!(entry.status, SubagentStatus::Interrupted);
        assert_eq!(entry.turns, 0);
        assert!(entry.result.is_none());
        assert!(deliveries.lock().unwrap().is_empty());
    }

    #[test]
    fn clear_session_cancels_active_children_and_drops_tasks() {
        let manager = Arc::new(SubagentManager::new());
        let deliveries = Arc::new(Mutex::new(Vec::new()));
        let captured = Arc::clone(&deliveries);
        manager.set_delivery_listener(Arc::new(move |delivery| {
            captured.lock().unwrap().push(delivery);
        }));
        let cancel = CancellationToken::new();
        let (id, _steer, token) = manager.register_scoped(
            SubagentRole::Explorer,
            "task-1".to_string(),
            "old running".to_string(),
            true,
            "model".to_string(),
            None,
            cancel.clone(),
        );
        manager.set_running_for(id, token);
        manager.clear_session();
        assert!(cancel.is_cancelled());
        assert!(manager.list().is_empty());
        assert_eq!(manager.running_count(), 0);
        let stale = BackgroundDelivery {
            id,
            role: SubagentRole::Explorer,
            label: "task-1".to_string(),
            status: SubagentStatus::Failed,
            content: String::new(),
            summary: String::new(),
            trailer: String::new(),
            error: Some("stale".to_string()),
            usage: Usage::default(),
        };
        assert!(manager.deliver_background_for(token, stale));
        assert!(deliveries.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn task_result_tool_reports_progress_and_collects_results() {
        let manager = Arc::new(SubagentManager::new());
        let (id, _) = manager.register(
            SubagentRole::Explorer,
            "task-1".to_string(),
            "find it".to_string(),
            true,
            "model".to_string(),
            None,
            CancellationToken::new(),
        );
        let tool = TaskResultTool::new(Arc::clone(&manager));
        let ctx = ToolContext::new(std::env::temp_dir(), &[]).unwrap();
        manager.set_running(id);
        manager.set_turn(id, 1);
        let out = tool
            .execute(&ctx, json!({"id": id}), CancellationToken::new())
            .await
            .unwrap();
        assert!(out.content.contains("is running"), "{}", out.content);
        assert!(out.content.contains("turn 1"), "{}", out.content);

        let usage = Usage {
            input: 7,
            output: 3,
            ..Usage::default()
        };
        manager.complete(
            id,
            SubagentResult {
                content: "findings".to_string(),
                summary: "task: 1 turns · 10 tokens".to_string(),
                trailer: "files changed: none".to_string(),
                usage,
                changed_files: Vec::new(),
                worktree: None,
                partial: false,
            },
        );
        let out = tool
            .execute(&ctx, json!({"id": id}), CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(out.content, "findings");
        assert_eq!(out.trailer, "files changed: none");
        assert_eq!(out.usage, Some(usage));
        let again = tool
            .execute(&ctx, json!({"id": id}), CancellationToken::new())
            .await
            .unwrap();
        assert!(again.usage.is_none());

        let (failed_id, _) = manager.register(
            SubagentRole::Worker,
            "worker-2".to_string(),
            "bad".to_string(),
            true,
            "model".to_string(),
            None,
            CancellationToken::new(),
        );
        manager.fail(failed_id, "boom".to_string());
        let failed = tool
            .execute(&ctx, json!({"id": failed_id}), CancellationToken::new())
            .await
            .unwrap();
        assert!(
            failed.content.contains("failed: boom"),
            "{}",
            failed.content
        );

        let missing = tool
            .execute(&ctx, json!({"id": 999}), CancellationToken::new())
            .await
            .unwrap_err();
        assert!(missing.to_string().contains("no task #999"), "{missing}");
    }

    #[tokio::test]
    async fn task_result_actions_list_wait_cancel_and_send() {
        let manager = Arc::new(SubagentManager::new());
        let (id, _steer) = manager.register(
            SubagentRole::Explorer,
            "task-1".to_string(),
            "find it".to_string(),
            true,
            "model".to_string(),
            None,
            CancellationToken::new(),
        );
        manager.set_running(id);
        let tool = TaskResultTool::new(Arc::clone(&manager));
        let ctx = ToolContext::new(std::env::temp_dir(), &[]).unwrap();
        let list = tool
            .execute(&ctx, json!({"action": "list"}), CancellationToken::new())
            .await
            .unwrap();
        assert!(list.content.contains("#1 task-1"), "{}", list.content);
        let cancel = tool
            .execute(
                &ctx,
                json!({"action": "cancel", "id": id}),
                CancellationToken::new(),
            )
            .await
            .unwrap();
        assert!(cancel.content.contains("cancelling task #1"));
        let entry = manager.get(id).unwrap();
        assert_eq!(entry.status, SubagentStatus::Cancelled);
    }

    #[tokio::test]
    async fn cancelling_task_kills_its_owned_jobs() {
        let manager = SubagentManager::new();
        let jobs = Arc::new(crate::jobs::JobManager::new(None));
        manager.set_job_manager(Arc::clone(&jobs));
        let id = jobs
            .start_with_owner(
                &std::env::temp_dir(),
                "sleep 5",
                Some("worker-1".to_string()),
            )
            .unwrap();
        let (task_id, _) = manager.register(
            SubagentRole::Worker,
            "worker-1".to_string(),
            "p".to_string(),
            true,
            "model".to_string(),
            None,
            CancellationToken::new(),
        );
        manager.set_running(task_id);
        assert!(manager.cancel(task_id));
        assert_eq!(jobs.running_len(), 0);
        assert!(jobs.output(id).unwrap().contains("killed"));
    }

    #[test]
    fn finished_tasks_are_pruned_but_running_tasks_stay_visible() {
        let manager = SubagentManager::new();
        let (_running_id, _) = manager.register(
            SubagentRole::Worker,
            "running".to_string(),
            "p".to_string(),
            false,
            "m".to_string(),
            None,
            CancellationToken::new(),
        );
        manager.set_running(1);
        for index in 0..20 {
            let (id, _) = manager.register(
                SubagentRole::Explorer,
                format!("explorer-{index}"),
                "p".to_string(),
                false,
                "m".to_string(),
                None,
                CancellationToken::new(),
            );
            manager.complete(
                id,
                SubagentResult {
                    content: "ok".to_string(),
                    summary: "task: 1 turns".to_string(),
                    trailer: String::new(),
                    usage: Usage::default(),
                    changed_files: Vec::new(),
                    worktree: None,
                    partial: false,
                },
            );
        }
        let entries = manager.list();
        assert!(entries.len() <= MAX_FINISHED_TASKS + 1, "{}", entries.len());
        assert!(entries.iter().any(|entry| entry.id == 1));
        assert!(entries.iter().all(|entry| entry.id != 2));
    }

    #[test]
    fn metadata_stays_small_and_transcript_restores_from_sidecar() {
        let dir = tempfile::tempdir().unwrap();
        let blob = dir.path().join("blobs");
        let cwd = dir.path().canonicalize().unwrap();
        let manager = SubagentManager::new();
        let cancel = CancellationToken::new();
        let (id, _steer, token) = manager.register_scoped(
            SubagentRole::Explorer,
            "task-1".to_string(),
            "inspect".to_string(),
            true,
            "model".to_string(),
            None,
            cancel,
        );
        manager.attach_meta(
            id,
            TaskMeta {
                search: false,
                notify_agent: "main".to_string(),
                context_window_tokens: 200_000,
                blob_dir: blob.clone(),
                cwd: cwd.clone(),
                scope: Vec::new(),
                worktree: None,
                profile: None,
            },
        );
        manager.set_running_for(id, token);
        let messages: Vec<Message> = (0..64)
            .map(|index| Message::user(format!("message {index} {}", "x".repeat(256))))
            .collect();
        let context = ToolContext::new_with_blob_dir(&cwd, &[], &blob).unwrap();
        manager.save_resume_for(
            id,
            token,
            ResumeState {
                role: SubagentRole::Explorer,
                label: "task-1".to_string(),
                model: "model".to_string(),
                variant: None,
                search: false,
                context,
                messages: messages.clone(),
                notify_agent: "main".to_string(),
                context_window_tokens: 200_000,
                worktree: None,
                profile: None,
            },
        );
        manager.set_turn_for(id, token, 7);
        manager.add_usage_for(
            id,
            token,
            Usage {
                input: 12,
                output: 3,
                ..Usage::default()
            },
        );
        manager.lock().writer.flush();

        let meta_path = blob.join("subagents").join("agent-1.json");
        let metadata: Value = serde_json::from_slice(&std::fs::read(&meta_path).unwrap()).unwrap();
        assert!(metadata.get("messages").is_none(), "{metadata}");
        assert_eq!(metadata["turns"], 7);
        let sidecar_path = blob.join("subagents").join("agent-1.messages.json");
        let first = std::fs::read(&sidecar_path).unwrap();
        let restored_messages: Vec<Message> = serde_json::from_slice(&first).unwrap();
        assert_eq!(restored_messages.len(), messages.len());

        manager.set_turn_for(id, token, 9);
        let second = std::fs::read(&sidecar_path).unwrap();
        assert_eq!(first, second, "turn updates must not rewrite transcript");
        drop(manager);

        let restored = SubagentManager::new();
        let parent = ToolContext::new_with_blob_dir(&cwd, &[], &blob).unwrap();
        restored.restore(&parent);
        let snapshot = restored.resume_snapshot(id).unwrap();
        assert_eq!(snapshot.messages.len(), messages.len());
        assert_eq!(snapshot.messages[63].role, Role::User);
    }

    #[test]
    fn rapid_metadata_updates_leave_valid_json_without_temp_leftovers() {
        let dir = tempfile::tempdir().unwrap();
        let blob = dir.path().join("blobs");
        let cwd = dir.path().canonicalize().unwrap();
        let manager = SubagentManager::new();
        let (id, _steer, token) = manager.register_scoped(
            SubagentRole::Explorer,
            "task-1".to_string(),
            "inspect".to_string(),
            true,
            "model".to_string(),
            None,
            CancellationToken::new(),
        );
        manager.attach_meta(
            id,
            TaskMeta {
                search: false,
                notify_agent: "main".to_string(),
                context_window_tokens: 200_000,
                blob_dir: blob.clone(),
                cwd: cwd.clone(),
                scope: Vec::new(),
                worktree: None,
                profile: None,
            },
        );
        let meta_path = blob.join("subagents").join("agent-1.json");
        for turn in 0..100u32 {
            manager.set_turn_for(id, token, turn);
            if let Ok(bytes) = std::fs::read(&meta_path) {
                let _: Value =
                    serde_json::from_slice(&bytes).expect("metadata must stay valid JSON");
            }
        }
        manager.lock().writer.flush();
        let entries: Vec<String> = std::fs::read_dir(blob.join("subagents"))
            .unwrap()
            .flatten()
            .filter_map(|entry| entry.file_name().into_string().ok())
            .collect();
        assert!(
            entries.iter().all(|name| !name.ends_with(".tmp")),
            "leftover temp files: {entries:?}"
        );
        let metadata: Value = serde_json::from_slice(&std::fs::read(&meta_path).unwrap()).unwrap();
        assert_eq!(metadata["turns"], 99);
        let _ = cwd;
    }
}
