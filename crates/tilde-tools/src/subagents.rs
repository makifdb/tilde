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
use tilde_core::{
    AgentProfile, Message, Role, Tool, ToolContext, ToolError, ToolOutput, ToolTier, Usage,
    UserPrompt, WriteScope,
};
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

use crate::helpers::parse_args;
use crate::jobs::JobManager;
use crate::subagent::SubagentRole;
use tilde_core::util::truncate_bytes;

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
                output.push_str(&truncate_bytes(report, 16_000));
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
                    text: truncate_bytes(initial_prompt.trim(), 4_000),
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
                text: truncate_bytes(prompt.trim(), 4_000),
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

mod activity;
mod persist;
mod result_tool;
use activity::*;
pub use activity::{SubagentStep, SubagentStepKind};
use persist::*;
pub use result_tool::TaskResultTool;

#[cfg(test)]
mod tests;
