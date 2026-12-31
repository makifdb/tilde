use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tcode_core::{Tool, ToolContext, ToolError, ToolOutput, ToolTier, ToolUi};
use tokio::io::AsyncReadExt;
use tokio::process::Command;
use tokio_util::sync::CancellationToken;

use crate::bash::{kill_group, BoundedCapture};
use crate::helpers::{lossy, parse_args};
use crate::sandbox::Sandbox;

const MAX_LIVE_JOBS: usize = 8;
const MAX_FINISHED_JOBS: usize = 8;
const OUTPUT_LINES: usize = 120;
const TAIL_PREVIEW_LINES: usize = 20;
const MAX_WAIT_TIMEOUT_MS: u64 = 3_600_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum JobStatus {
    Running,
    Exited(i32),
    Killed,
    Error,
}

impl JobStatus {
    fn label(self) -> String {
        match self {
            Self::Running => "running".to_string(),
            Self::Exited(code) => format!("exited {code}"),
            Self::Killed => "killed".to_string(),
            Self::Error => "error".to_string(),
        }
    }
}

/// Status plus the moment the process stopped: a finished job reports how long it
/// ran instead of a timer that keeps growing while it sits in the registry.
#[derive(Debug, Clone, Copy)]
struct JobState {
    status: JobStatus,
    ended: Option<Instant>,
}

impl JobState {
    fn running() -> Self {
        Self {
            status: JobStatus::Running,
            ended: None,
        }
    }

    fn is_running(self) -> bool {
        self.status == JobStatus::Running
    }

    fn finish(&mut self, status: JobStatus) {
        self.status = status;
        self.ended = Some(Instant::now());
    }

    fn elapsed_secs(self, started: Instant) -> u64 {
        self.ended
            .unwrap_or_else(Instant::now)
            .saturating_duration_since(started)
            .as_secs()
    }
}

struct Job {
    id: u64,
    command: String,
    owner: Option<String>,
    pid: Option<u32>,
    state: Arc<Mutex<JobState>>,
    stdout: Arc<Mutex<BoundedCapture>>,
    stderr: Arc<Mutex<BoundedCapture>>,
    /// Chronological merged capture used by `tail`/`wait` previews.
    combined: Arc<Mutex<BoundedCapture>>,
    started: Instant,
}

impl Job {
    fn state(&self) -> JobState {
        self.state.lock().map(|state| *state).unwrap_or(JobState {
            status: JobStatus::Error,
            ended: None,
        })
    }

    fn is_running(&self) -> bool {
        self.state().is_running()
    }
}

struct Inner {
    jobs: BTreeMap<u64, Job>,
    next_id: u64,
    sandbox: Option<Sandbox>,
    awaited: HashMap<u64, usize>,
    /// Jobs explicitly cancelled by the agent: their terminal state was
    /// already reported by the cancel result, so no completion notice follows.
    silenced: HashSet<u64>,
    listener: Option<Arc<dyn Fn(JobNotice) + Send + Sync>>,
}

/// Shared background process registry used by the TUI and the Agent tools.
pub struct JobManager {
    inner: Arc<Mutex<Inner>>,
}

#[derive(Debug, Clone)]
pub struct JobInfo {
    pub id: u64,
    pub command: String,
    pub status: String,
    pub running: bool,
    pub elapsed_secs: u64,
    pub owner: Option<String>,
}

/// Snapshot of a job used for paginated tail reads.
#[derive(Debug, Clone)]
pub struct JobTail {
    pub id: u64,
    pub status: String,
    pub running: bool,
    pub elapsed_secs: u64,
    pub command: String,
    pub offset: usize,
    pub next_offset: usize,
    pub total_lines: usize,
    pub lines: Vec<String>,
}

/// Completion delivery delivered to the agent when a background job exits
/// without an active inline waiter.
#[derive(Debug, Clone)]
pub struct JobNotice {
    pub id: u64,
    pub command: String,
    pub status: String,
    pub elapsed_secs: u64,
    pub owner: Option<String>,
    pub tail: String,
}

impl JobNotice {
    pub fn notice(&self) -> String {
        format!(
            "background job #{} {} · {}s · {}",
            self.id,
            self.status,
            self.elapsed_secs,
            command_summary(&self.command)
        )
    }

    pub fn prompt_text(&self) -> String {
        let mut output = String::new();
        output.push_str("[background-job-result]\n");
        output.push_str(&format!(
            "Background job #{} finished with status {} after {}s.\nThis is an automated event, not a user message.\n",
            self.id, self.status, self.elapsed_secs
        ));
        if let Some(owner) = &self.owner {
            output.push_str(&format!("owner: {owner}\n"));
        }
        output.push_str(&format!("command: {}\n", self.command));
        if !self.tail.trim().is_empty() {
            output.push_str("recent output:\n");
            output.push_str(self.tail.trim_end());
            output.push('\n');
        }
        output.push_str(&format!(
            "Use job action output id={} to read the captured stdout/stderr.\nContinue the user's work using this report; do not ask the user to re-run the command.\n[/background-job-result]",
            self.id
        ));
        output
    }
}

/// One-line preview of a job command for notices; keeps multi-line heredocs
/// and long paths from flooding the transcript.
fn command_summary(command: &str) -> String {
    const MAX_CHARS: usize = 60;
    let mut lines = command
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty());
    let first = lines.next().unwrap_or("");
    let truncated = first.chars().count() > MAX_CHARS || lines.next().is_some();
    let mut summary: String = first.chars().take(MAX_CHARS).collect();
    if truncated {
        summary.push('…');
    }
    summary
}

/// Keeps a job's completion notification suppressed while an inline `job wait`
/// consumes it.
pub struct JobWatcher {
    inner: Arc<Mutex<Inner>>,
    ids: Vec<u64>,
}

impl Drop for JobWatcher {
    fn drop(&mut self) {
        if let Ok(mut inner) = self.inner.lock() {
            for id in &self.ids {
                if let Some(count) = inner.awaited.get_mut(id) {
                    *count = count.saturating_sub(1);
                    if *count == 0 {
                        inner.awaited.remove(id);
                    }
                }
            }
        }
    }
}

impl JobManager {
    pub fn new(sandbox: Option<Sandbox>) -> Self {
        Self {
            inner: Arc::new(Mutex::new(Inner {
                jobs: BTreeMap::new(),
                next_id: 1,
                sandbox,
                awaited: HashMap::new(),
                silenced: HashSet::new(),
                listener: None,
            })),
        }
    }

    /// Registers the coordinator's completion listener so finished jobs can
    /// wake the agent through the same synthetic-message channel as subagents.
    pub fn set_listener(&self, listener: Arc<dyn Fn(JobNotice) + Send + Sync>) {
        if let Ok(mut inner) = self.inner.lock() {
            inner.listener = Some(listener);
        }
    }

    pub fn start(&self, cwd: &Path, command: &str) -> Result<u64, String> {
        self.start_with_owner(cwd, command, None)
    }

    pub fn start_with_owner(
        &self,
        cwd: &Path,
        command: &str,
        owner: Option<String>,
    ) -> Result<u64, String> {
        if command.trim().is_empty() {
            return Err("command must not be empty".to_string());
        }
        let inner = Arc::clone(&self.inner);
        let mut guard = inner
            .lock()
            .map_err(|_| "job manager lock poisoned".to_string())?;
        let live = guard.jobs.values().filter(|job| job.is_running()).count();
        if live >= MAX_LIVE_JOBS {
            return Err(format!("job limit reached ({MAX_LIVE_JOBS} running)"));
        }
        let id = guard.next_id;
        guard.next_id = guard.next_id.saturating_add(1);
        let shell_args = vec!["-lc".to_string(), command.to_string()];
        let (program, args) = if let Some(sandbox) = &guard.sandbox {
            sandbox.wrap(Path::new("/bin/bash"), &shell_args)
        } else {
            (PathBuf::from("/bin/bash"), shell_args)
        };
        let mut process = Command::new(program);
        crate::helpers::scrub_child_credentials(&mut process);
        process
            .args(args)
            .current_dir(cwd)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(false);
        #[cfg(unix)]
        crate::helpers::detach_from_terminal(&mut process);
        let mut child = process
            .spawn()
            .map_err(|error| format!("cannot start background command: {error}"))?;
        let pid = child.id();
        let stdout_pipe = child
            .stdout
            .take()
            .ok_or_else(|| "background job stdout pipe missing".to_string())?;
        let stderr_pipe = child
            .stderr
            .take()
            .ok_or_else(|| "background job stderr pipe missing".to_string())?;
        let stdout = Arc::new(Mutex::new(BoundedCapture::new()));
        let stderr = Arc::new(Mutex::new(BoundedCapture::new()));
        let combined = Arc::new(Mutex::new(BoundedCapture::new()));
        tokio::spawn(capture_job_pipe(
            stdout_pipe,
            stdout.clone(),
            Some(combined.clone()),
        ));
        tokio::spawn(capture_job_pipe(
            stderr_pipe,
            stderr.clone(),
            Some(combined.clone()),
        ));
        let state = Arc::new(Mutex::new(JobState::running()));
        let started = Instant::now();
        tokio::spawn(monitor_job(
            child,
            state.clone(),
            Arc::clone(&inner),
            id,
            command.to_string(),
            owner.clone(),
            stdout.clone(),
            stderr.clone(),
            combined.clone(),
            started,
        ));
        guard.jobs.insert(
            id,
            Job {
                id,
                command: command.to_string(),
                owner,
                pid,
                state,
                stdout,
                stderr,
                combined,
                started,
            },
        );
        Ok(id)
    }

    /// Take ownership of a command that already outlived its foreground
    /// timeout, keeping its process, output captures and status observable as a
    /// normal background job. On failure the child is returned so the caller
    /// can fall back to killing it.
    pub(crate) fn adopt(
        &self,
        command: &str,
        child: tokio::process::Child,
        stdout: Arc<Mutex<BoundedCapture>>,
        stderr: Arc<Mutex<BoundedCapture>>,
        combined: Option<Arc<Mutex<BoundedCapture>>>,
        started: Instant,
    ) -> Result<u64, Box<(String, tokio::process::Child)>> {
        let inner = Arc::clone(&self.inner);
        let mut guard = match inner.lock() {
            Ok(guard) => guard,
            Err(_) => return Err(Box::new(("job manager lock poisoned".to_string(), child))),
        };
        let live = guard.jobs.values().filter(|job| job.is_running()).count();
        if live >= MAX_LIVE_JOBS {
            return Err(Box::new((
                format!("job limit reached ({MAX_LIVE_JOBS} running)"),
                child,
            )));
        }
        let id = guard.next_id;
        guard.next_id = guard.next_id.saturating_add(1);
        let pid = child.id();
        let combined = combined.unwrap_or_else(|| {
            let seeded = Arc::new(Mutex::new(BoundedCapture::new()));
            if let Ok(mut capture) = seeded.lock() {
                if let Ok(stdout) = stdout.lock() {
                    capture.push(&stdout.finish());
                }
                if let Ok(stderr) = stderr.lock() {
                    capture.push(&stderr.finish());
                }
            }
            seeded
        });
        let state = Arc::new(Mutex::new(JobState::running()));
        tokio::spawn(monitor_job(
            child,
            state.clone(),
            Arc::clone(&inner),
            id,
            command.to_string(),
            None,
            stdout.clone(),
            stderr.clone(),
            combined.clone(),
            started,
        ));
        guard.jobs.insert(
            id,
            Job {
                id,
                command: command.to_string(),
                owner: None,
                pid,
                state,
                stdout,
                stderr,
                combined,
                started,
            },
        );
        Ok(id)
    }

    /// Reserves inline-wait slots for `ids` so completion notifications are
    /// suppressed until the guard is dropped.
    pub fn watch(&self, ids: &[u64]) -> Result<JobWatcher, String> {
        let mut inner = self
            .inner
            .lock()
            .map_err(|_| "job manager lock poisoned".to_string())?;
        for id in ids {
            if !inner.jobs.contains_key(id) {
                return Err(format!("job {id} not found"));
            }
        }
        for id in ids {
            *inner.awaited.entry(*id).or_default() += 1;
        }
        Ok(JobWatcher {
            inner: Arc::clone(&self.inner),
            ids: ids.to_vec(),
        })
    }

    /// Wait for a single job with a timeout and return its summary output.
    pub async fn wait_output(&self, id: u64, timeout: Duration) -> Result<String, String> {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            let running = self.is_running(id)?;
            if !running || tokio::time::Instant::now() >= deadline {
                let mut output = self
                    .output(id)
                    .ok_or_else(|| format!("job {id} not found"))?;
                if running {
                    output.push_str(&format!(
                        "\n[still running after {} ms; use job action wait again or job action cancel]\n",
                        timeout.as_millis()
                    ));
                }
                return Ok(output);
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    pub fn is_running(&self, id: u64) -> Result<bool, String> {
        let guard = self
            .inner
            .lock()
            .map_err(|_| "job manager lock poisoned".to_string())?;
        let job = guard
            .jobs
            .get(&id)
            .ok_or_else(|| format!("job {id} not found"))?;
        Ok(job.is_running())
    }

    /// The sandbox jobs run under; callers that execute a command themselves
    /// (the TUI's `!` prefix) wrap it the same way.
    pub fn sandbox(&self) -> Option<Sandbox> {
        self.inner
            .lock()
            .ok()
            .and_then(|guard| guard.sandbox.clone())
    }

    /// Every tracked job, finished ones included, oldest first.
    pub fn list(&self) -> Vec<JobInfo> {
        let Ok(guard) = self.inner.lock() else {
            return Vec::new();
        };
        guard
            .jobs
            .values()
            .map(|job| {
                let state = job.state();
                JobInfo {
                    id: job.id,
                    command: job.command.clone(),
                    status: state.status.label(),
                    running: state.is_running(),
                    elapsed_secs: state.elapsed_secs(job.started),
                    owner: job.owner.clone(),
                }
            })
            .collect()
    }

    pub fn infos(&self, ids: &[u64]) -> Result<Vec<JobInfo>, String> {
        let guard = self
            .inner
            .lock()
            .map_err(|_| "job manager lock poisoned".to_string())?;
        let mut out = Vec::with_capacity(ids.len());
        for id in ids {
            let job = guard
                .jobs
                .get(id)
                .ok_or_else(|| format!("job {id} not found"))?;
            let state = job.state();
            out.push(JobInfo {
                id: job.id,
                command: job.command.clone(),
                status: state.status.label(),
                running: state.is_running(),
                elapsed_secs: state.elapsed_secs(job.started),
                owner: job.owner.clone(),
            });
        }
        Ok(out)
    }

    /// Jobs whose process is still alive; this is what background indicators show.
    pub fn running(&self) -> Vec<JobInfo> {
        self.list().into_iter().filter(|job| job.running).collect()
    }

    pub fn running_len(&self) -> usize {
        let Ok(guard) = self.inner.lock() else {
            return 0;
        };
        guard.jobs.values().filter(|job| job.is_running()).count()
    }

    pub fn output(&self, id: u64) -> Option<String> {
        let (command, status, stdout_capture, stderr_capture) = {
            let guard = self.inner.lock().ok()?;
            let job = guard.jobs.get(&id)?;
            let status = job.state().status;
            (
                job.command.clone(),
                status.label(),
                Arc::clone(&job.stdout),
                Arc::clone(&job.stderr),
            )
        };
        let stdout = stdout_capture
            .lock()
            .map(|capture| lossy(&capture.finish()))
            .unwrap_or_default();
        let stderr = stderr_capture
            .lock()
            .map(|capture| lossy(&capture.finish()))
            .unwrap_or_default();
        let mut output = format!("job #{id} {status}\ncommand: {command}\nstdout:\n");
        if stdout.trim().is_empty() {
            output.push_str("(empty)\n");
        } else {
            output.push_str(&cap_lines(&stdout, OUTPUT_LINES));
        }
        if !stderr.trim().is_empty() {
            output.push_str("\nstderr:\n");
            output.push_str(&cap_lines(&stderr, OUTPUT_LINES));
        }
        Some(output)
    }

    fn combined_text(&self, id: u64) -> Option<String> {
        let capture = {
            let guard = self.inner.lock().ok()?;
            Arc::clone(&guard.jobs.get(&id)?.combined)
        };
        capture.lock().ok().map(|capture| lossy(&capture.finish()))
    }

    /// Paginated view over the chronological combined output. `offset` is the
    /// number of output lines already consumed; `next_offset` is the cursor
    /// for the following `tail` call.
    pub fn tail(&self, id: u64, offset: usize, max_lines: usize) -> Result<JobTail, String> {
        let (status, running, elapsed_secs, command) = {
            let guard = self
                .inner
                .lock()
                .map_err(|_| "job manager lock poisoned".to_string())?;
            let job = guard
                .jobs
                .get(&id)
                .ok_or_else(|| format!("job {id} not found"))?;
            let state = job.state();
            (
                state.status.label(),
                state.is_running(),
                state.elapsed_secs(job.started),
                job.command.clone(),
            )
        };
        let text = self.combined_text(id).unwrap_or_default();
        let all: Vec<&str> = text.lines().collect();
        let total_lines = all.len();
        let max_lines = max_lines.clamp(1, OUTPUT_LINES);
        let start = offset.min(total_lines);
        let end = start.saturating_add(max_lines).min(total_lines);
        let lines = all[start..end]
            .iter()
            .map(|line| (*line).to_string())
            .collect();
        Ok(JobTail {
            id,
            status,
            running,
            elapsed_secs,
            command,
            offset: start,
            next_offset: end,
            total_lines,
            lines,
        })
    }

    /// Last `max_lines` lines of combined output, used by wait previews and
    /// completion notifications.
    pub fn tail_text(&self, id: u64, max_lines: usize) -> Result<String, String> {
        let text = self
            .combined_text(id)
            .ok_or_else(|| format!("job {id} not found"))?;
        let lines: Vec<&str> = text.lines().collect();
        let max_lines = max_lines.clamp(1, OUTPUT_LINES);
        let start = lines.len().saturating_sub(max_lines);
        let mut out = String::new();
        if start > 0 {
            out.push_str(&format!("... +{start} earlier lines\n"));
        }
        for line in &lines[start..] {
            out.push_str(line);
            out.push('\n');
        }
        Ok(out)
    }

    pub fn kill(&self, id: u64) -> Result<(), String> {
        let mut guard = self
            .inner
            .lock()
            .map_err(|_| "job manager lock poisoned".to_string())?;
        let (pid, job_state) = {
            let job = guard
                .jobs
                .get(&id)
                .ok_or_else(|| format!("job {id} not found"))?;
            (job.pid, Arc::clone(&job.state))
        };
        let mut state = job_state
            .lock()
            .map_err(|_| "job status lock poisoned".to_string())?;
        if !state.is_running() {
            return Err(format!("job {id} is {}", state.status.label()));
        }
        kill_group(pid);
        state.finish(JobStatus::Killed);
        drop(state);
        guard.silenced.insert(id);
        Ok(())
    }

    /// Kills every running job owned by `owner`, returning how many were
    /// signalled. Used when a subagent is cancelled so its background shell
    /// processes do not outlive it.
    pub fn kill_by_owner(&self, owner: &str) -> usize {
        let ids: Vec<u64> = match self.inner.lock() {
            Ok(guard) => guard
                .jobs
                .values()
                .filter(|job| job.owner.as_deref() == Some(owner) && job.is_running())
                .map(|job| job.id)
                .collect(),
            Err(_) => return 0,
        };
        let mut killed = 0;
        for id in ids {
            if self.kill(id).is_ok() {
                killed += 1;
            }
        }
        killed
    }

    /// Removes finished jobs older than `max_age`, returning how many were
    /// dropped.
    pub fn cleanup(&self, max_age: Duration) -> usize {
        let Ok(mut guard) = self.inner.lock() else {
            return 0;
        };
        let remove: Vec<u64> = guard
            .jobs
            .values()
            .filter(|job| {
                let state = job.state();
                !state.is_running() && state.ended.is_some_and(|ended| ended.elapsed() >= max_age)
            })
            .map(|job| job.id)
            .collect();
        for id in &remove {
            guard.jobs.remove(id);
            guard.awaited.remove(id);
            guard.silenced.remove(id);
        }
        remove.len()
    }
}

impl Drop for Inner {
    fn drop(&mut self) {
        for job in self.jobs.values() {
            if job.is_running() {
                kill_group(job.pid);
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn monitor_job(
    mut child: tokio::process::Child,
    state: Arc<Mutex<JobState>>,
    inner: Arc<Mutex<Inner>>,
    id: u64,
    command: String,
    owner: Option<String>,
    stdout: Arc<Mutex<BoundedCapture>>,
    stderr: Arc<Mutex<BoundedCapture>>,
    combined: Arc<Mutex<BoundedCapture>>,
    started: Instant,
) {
    let result = child.wait().await;
    if let Ok(mut current) = state.lock() {
        if current.is_running() {
            current.finish(match result {
                Ok(status) => JobStatus::Exited(status.code().unwrap_or(-1)),
                Err(_) => JobStatus::Error,
            });
        }
    }
    // Never hold the registry lock while building the notice: kill() takes
    // the registry lock before the state lock, so keep that order elsewhere.
    let delivery = {
        match inner.lock() {
            Ok(mut guard) => {
                prune_finished(&mut guard);
                let awaited = guard.awaited.get(&id).copied().unwrap_or(0) > 0;
                if awaited || guard.silenced.contains(&id) {
                    None
                } else {
                    guard.listener.clone().map(|listener| {
                        let (status, elapsed_secs) = state
                            .lock()
                            .map(|current| (current.status.label(), current.elapsed_secs(started)))
                            .unwrap_or_else(|_| ("error".to_string(), 0));
                        let text = combined
                            .lock()
                            .map(|capture| lossy(&capture.finish()))
                            .unwrap_or_default();
                        let lines: Vec<&str> = text.lines().collect();
                        let start = lines.len().saturating_sub(TAIL_PREVIEW_LINES);
                        let mut tail = String::new();
                        if start > 0 {
                            tail.push_str(&format!("... +{start} earlier lines\n"));
                        }
                        for line in &lines[start..] {
                            tail.push_str(line);
                            tail.push('\n');
                        }
                        (
                            listener,
                            JobNotice {
                                id,
                                command,
                                status,
                                elapsed_secs,
                                owner,
                                tail,
                            },
                        )
                    })
                }
            }
            Err(_) => None,
        }
    };
    if let Some((listener, notice)) = delivery {
        listener(notice);
    }
    // Keep the captures alive until after the notice is built.
    drop(stdout);
    drop(stderr);
}

async fn capture_job_pipe(
    mut pipe: impl tokio::io::AsyncRead + Unpin,
    capture: Arc<Mutex<BoundedCapture>>,
    combined: Option<Arc<Mutex<BoundedCapture>>>,
) {
    let mut buffer = [0u8; 8192];
    loop {
        match pipe.read(&mut buffer).await {
            Ok(0) | Err(_) => break,
            Ok(read) => {
                if let Ok(mut capture) = capture.lock() {
                    capture.push(&buffer[..read]);
                }
                if let Some(combined) = &combined {
                    if let Ok(mut capture) = combined.lock() {
                        capture.push(&buffer[..read]);
                    }
                }
            }
        }
    }
}

/// Drop the oldest finished jobs once more than `MAX_FINISHED_JOBS` are kept, so the
/// registry only grows with live work and finished jobs cannot fill the live cap.
fn prune_finished(inner: &mut Inner) {
    let mut finished: Vec<(u64, Instant)> = inner
        .jobs
        .values()
        .filter(|job| !job.is_running())
        .map(|job| {
            let state = job.state();
            (job.id, state.ended.unwrap_or(job.started))
        })
        .collect();
    let excess = finished.len().saturating_sub(MAX_FINISHED_JOBS);
    if excess == 0 {
        return;
    }
    finished.sort_by_key(|(_, ended)| *ended);
    for (id, _) in finished.into_iter().take(excess) {
        inner.jobs.remove(&id);
        inner.awaited.remove(&id);
        inner.silenced.remove(&id);
    }
}

pub(crate) fn cap_lines(text: &str, max_lines: usize) -> String {
    if text.is_empty() {
        return String::new();
    }
    let mut lines: Vec<&str> = text.lines().collect();
    let total = lines.len();
    lines.truncate(max_lines);
    let mut out = lines.join("\n");
    if !out.ends_with('\n') {
        out.push('\n');
    }
    if total > max_lines {
        out.push_str(&format!("... +{} lines\n", total - max_lines));
    }
    out
}

pub struct JobTool {
    manager: Arc<JobManager>,
}

impl JobTool {
    pub fn new(manager: Arc<JobManager>) -> Self {
        Self { manager }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(untagged)]
enum JobIds {
    One(u64),
    Many(Vec<u64>),
}

impl JobIds {
    fn into_vec(self) -> Vec<u64> {
        match self {
            Self::One(id) => vec![id],
            Self::Many(ids) => ids,
        }
    }
}

#[derive(Debug, Deserialize)]
struct JobArgs {
    action: String,
    #[serde(default)]
    id: Option<u64>,
    #[serde(default)]
    ids: Option<JobIds>,
    #[serde(default)]
    wait_mode: Option<String>,
    #[serde(default)]
    timeout_ms: Option<u64>,
    #[serde(default)]
    tail_lines: Option<usize>,
    #[serde(default)]
    offset: Option<usize>,
    #[serde(default)]
    max_age_hours: Option<u64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WaitMode {
    Any,
    All,
    FirstFailure,
}

impl WaitMode {
    fn parse(value: Option<&str>) -> Result<Self, ToolError> {
        match value.unwrap_or("all") {
            "any" => Ok(Self::Any),
            "all" => Ok(Self::All),
            "first_failure" => Ok(Self::FirstFailure),
            other => Err(ToolError::Message(format!(
                "unknown wait_mode {other:?}; use any, all or first_failure"
            ))),
        }
    }

    fn done(self, jobs: &[JobInfo]) -> bool {
        match self {
            Self::Any => jobs.iter().any(|job| !job.running),
            Self::All => jobs.iter().all(|job| !job.running),
            Self::FirstFailure => {
                jobs.iter().all(|job| !job.running)
                    || jobs
                        .iter()
                        .any(|job| !job.running && status_is_failure(&job.status))
            }
        }
    }
}

fn status_is_failure(status: &str) -> bool {
    match status {
        "killed" | "error" => true,
        value => value
            .strip_prefix("exited ")
            .and_then(|code| code.parse::<i32>().ok())
            .is_some_and(|code| code != 0),
    }
}

#[async_trait]
impl Tool for JobTool {
    fn name(&self) -> &str {
        "job"
    }

    fn description(&self) -> &str {
        "Manage background jobs: list, status, output, tail, wait, cancel or cleanup. Use action wait (with ids and wait_mode) instead of polling or sleeping; tail with offset returns new output lines."
    }

    fn prompt_guidelines(&self) -> &'static [&'static str] {
        &["Use job to inspect background bash jobs, wait for a job's outcome, read new output with action tail, and stop one with action cancel when it is no longer needed. Do not poll with sleep loops; use job action wait instead."]
    }

    fn schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "action": {
                    "type": "string",
                    "enum": ["list", "status", "output", "tail", "wait", "cancel", "cleanup"],
                    "description": "Job operation to perform."
                },
                "id": { "type": "integer", "minimum": 1 },
                "ids": {
                    "type": "array",
                    "items": { "type": "integer", "minimum": 1 },
                    "description": "Multiple job ids for action wait."
                },
                "wait_mode": {
                    "type": "string",
                    "enum": ["any", "all", "first_failure"],
                    "description": "Wait until any job finishes, all jobs finish, or the first failure; defaults to all."
                },
                "timeout_ms": {
                    "type": "integer",
                    "minimum": 100,
                    "maximum": MAX_WAIT_TIMEOUT_MS,
                    "description": format!("For action wait: maximum time to wait (default 30000, max {MAX_WAIT_TIMEOUT_MS})")
                },
                "tail_lines": {
                    "type": "integer",
                    "minimum": 1,
                    "maximum": OUTPUT_LINES,
                    "description": "Lines returned by tail/wait (default 40 for tail, 20 for wait)."
                },
                "offset": {
                    "type": "integer",
                    "minimum": 0,
                    "description": "For action tail: number of output lines already read."
                },
                "max_age_hours": {
                    "type": "integer",
                    "minimum": 1,
                    "description": "For action cleanup: remove finished jobs older than this (default 24)."
                }
            },
            "required": ["action"],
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
        let args: JobArgs = parse_args(args)?;
        match args.action.as_str() {
            "list" => {
                let jobs = self.manager.list();
                if jobs.is_empty() {
                    return Ok(ToolOutput::new("no background jobs", "jobs: 0 running"));
                }
                let running = jobs.iter().filter(|job| job.running).count();
                let mut content = format!("jobs: {running} running\n");
                for job in &jobs {
                    content.push_str(&format!(
                        "#{} {} {}s {}{}\n",
                        job.id,
                        job.status,
                        job.elapsed_secs,
                        job.command,
                        job.owner
                            .as_deref()
                            .map(|owner| format!(" · owner: {owner}"))
                            .unwrap_or_default()
                    ));
                }
                Ok(ToolOutput::new(content, format!("jobs: {running} running")))
            }
            "status" => {
                let id = require_id(&args)?;
                let job = self
                    .manager
                    .infos(&[id])
                    .map_err(ToolError::Message)?
                    .into_iter()
                    .next()
                    .ok_or_else(|| ToolError::Message(format!("job {id} not found")))?;
                let content = format!(
                    "job #{} {} · {}s\ncommand: {}{}",
                    job.id,
                    job.status,
                    job.elapsed_secs,
                    job.command,
                    job.owner
                        .as_deref()
                        .map(|owner| format!("\nowner: {owner}"))
                        .unwrap_or_default()
                );
                Ok(ToolOutput::new(content, format!("job {id} {}", job.status)).with_ui(
                    ToolUi::Job {
                        id: Some(id),
                        status: job.status,
                    },
                ))
            }
            "output" => {
                let id = require_id(&args)?;
                self.manager
                    .output(id)
                    .map(|content| {
                        let status = content
                            .lines()
                            .next()
                            .and_then(|line| line.strip_prefix(&format!("job #{id} ")))
                            .unwrap_or("unknown")
                            .to_string();
                        ToolOutput::new(content, format!("job {id}")).with_ui(ToolUi::Job {
                            id: Some(id),
                            status,
                        })
                    })
                    .ok_or_else(|| ToolError::Message(format!("job {id} not found")))
            }
            "tail" => {
                let id = require_id(&args)?;
                let offset = args.offset.unwrap_or(0);
                let lines = args.tail_lines.unwrap_or(40).clamp(1, OUTPUT_LINES);
                let tail = self
                    .manager
                    .tail(id, offset, lines)
                    .map_err(ToolError::Message)?;
                let mut content = format!(
                    "job #{} {} · {}s · command: {}\nlines {}-{} of {}\n",
                    tail.id,
                    tail.status,
                    tail.elapsed_secs,
                    tail.command,
                    tail.offset.saturating_add(1),
                    tail.next_offset,
                    tail.total_lines
                );
                if tail.lines.is_empty() {
                    if tail.running {
                        content.push_str("(no new output)\n");
                    } else {
                        content.push_str("(end of output)\n");
                    }
                } else {
                    content.push_str(&tail.lines.join("\n"));
                    content.push('\n');
                }
                content.push_str(&format!(
                    "[next: offset={}{}]\n",
                    tail.next_offset,
                    if tail.running {
                        " · still running"
                    } else {
                        ""
                    }
                ));
                Ok(
                    ToolOutput::new(content, format!("job {id} {}", tail.status)).with_ui(
                        ToolUi::Job {
                            id: Some(id),
                            status: tail.status,
                        },
                    ),
                )
            }
            "wait" => self.wait(args, cancel).await,
            "cancel" => {
                let id = require_id(&args)?;
                match self.manager.kill(id) {
                    Ok(()) => Ok(ToolOutput::new(
                        format!("job {id} cancelled"),
                        format!("job {id} cancelled"),
                    )
                    .with_ui(ToolUi::Job {
                        id: Some(id),
                        status: "cancelled".to_string(),
                    })),
                    Err(error) => {
                        let finished = self
                            .manager
                            .infos(&[id])
                            .ok()
                            .and_then(|jobs| jobs.into_iter().find(|job| job.id == id))
                            .filter(|job| !job.running);
                        match finished {
                            Some(job) => Ok(ToolOutput::new(
                                format!("job {id} already {}", job.status),
                                format!("job {id} {}", job.status),
                            )
                            .with_ui(ToolUi::Job {
                                id: Some(id),
                                status: job.status,
                            })),
                            None => Err(ToolError::Message(error)),
                        }
                    }
                }
            }
            "cleanup" => {
                let hours = args.max_age_hours.unwrap_or(24).max(1);
                let removed = self.manager.cleanup(Duration::from_secs(hours * 3600));
                Ok(ToolOutput::new(
                    format!("removed {removed} finished job(s) older than {hours}h"),
                    format!("jobs: removed {removed}"),
                ))
            }
            other => Err(ToolError::Message(format!(
                "unknown job action {other:?}; expected list, status, output, tail, wait, cancel or cleanup"
            ))),
        }
    }
}

impl JobTool {
    async fn wait(
        &self,
        args: JobArgs,
        cancel: CancellationToken,
    ) -> Result<ToolOutput, ToolError> {
        let mut ids = args.ids.clone().map(JobIds::into_vec).unwrap_or_default();
        if let Some(id) = args.id {
            ids.push(id);
        }
        ids.sort_unstable();
        ids.dedup();
        if ids.is_empty() {
            return Err(ToolError::Message(
                "job wait requires an id or ids".to_string(),
            ));
        }
        let mode = WaitMode::parse(args.wait_mode.as_deref())?;
        let timeout_ms = args
            .timeout_ms
            .unwrap_or(30_000)
            .clamp(100, MAX_WAIT_TIMEOUT_MS);
        let deadline = tokio::time::Instant::now() + Duration::from_millis(timeout_ms);
        // Suppress completion notifications while we consume the result inline.
        let _watcher = self.manager.watch(&ids).map_err(ToolError::Message)?;
        loop {
            let jobs = self.manager.infos(&ids).map_err(ToolError::Message)?;
            if mode.done(&jobs) || tokio::time::Instant::now() >= deadline {
                break;
            }
            tokio::select! {
                _ = cancel.cancelled() => return Err(ToolError::Cancelled),
                _ = tokio::time::sleep(Duration::from_millis(50)) => {}
            }
        }
        let jobs = self.manager.infos(&ids).map_err(ToolError::Message)?;
        let tail_lines = args
            .tail_lines
            .unwrap_or(TAIL_PREVIEW_LINES)
            .clamp(1, OUTPUT_LINES);
        let mut content = String::new();
        let mut running = 0usize;
        for job in &jobs {
            if job.running {
                running += 1;
            }
            content.push_str(&format!(
                "#{} {} · {}s · {}\n",
                job.id, job.status, job.elapsed_secs, job.command
            ));
            if let Ok(tail) = self.manager.tail_text(job.id, tail_lines) {
                if !tail.trim().is_empty() {
                    content.push_str(&tail);
                }
            }
        }
        if running > 0 && tokio::time::Instant::now() >= deadline {
            content.push_str(&format!(
                "\n[{running} job(s) still running after {timeout_ms} ms; wait again or cancel]\n"
            ));
        }
        let summary = if ids.len() == 1 {
            format!("job {} {}", jobs[0].id, jobs[0].status)
        } else {
            format!(
                "jobs: {} ({} running)",
                jobs.iter()
                    .map(|job| format!("#{} {}", job.id, job.status))
                    .collect::<Vec<_>>()
                    .join(", "),
                running
            )
        };
        let ui = if ids.len() == 1 {
            Some(ToolUi::Job {
                id: Some(ids[0]),
                status: jobs[0].status.clone(),
            })
        } else {
            None
        };
        let mut output = ToolOutput::new(content, summary);
        output.ui = ui;
        Ok(output)
    }
}

fn require_id(args: &JobArgs) -> Result<u64, ToolError> {
    args.id
        .ok_or_else(|| ToolError::Message(format!("job {} requires an id", args.action)))
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn wait_until_exited(manager: &JobManager, id: u64) -> String {
        let mut output = String::new();
        for _ in 0..100 {
            output = manager.output(id).unwrap_or_default();
            if !output.lines().next().unwrap_or("").contains("running") {
                return output;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        output
    }

    #[test]
    fn notice_summarizes_long_and_multiline_commands() {
        let notice = JobNotice {
            id: 3,
            command: "grep -o 'pattern' /Users/makifdb/.local/share/tcode/sessions/freeride/session-1797501452060.jsonl | head -3"
                .to_string(),
            status: "killed".to_string(),
            elapsed_secs: 31,
            owner: None,
            tail: String::new(),
        };
        let text = notice.notice();
        assert!(
            text.starts_with("background job #3 killed · 31s · grep -o 'pattern'"),
            "{text}"
        );
        assert!(text.ends_with('…'), "{text}");
        assert!(text.chars().count() < 100, "{text}");

        let multiline = JobNotice {
            command: "cat > /tmp/out <<'EOF'\nbody\nEOF".to_string(),
            ..notice
        };
        assert_eq!(
            multiline.notice(),
            "background job #3 killed · 31s · cat > /tmp/out <<'EOF'…"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn background_job_cannot_open_the_tty() {
        let dir = std::env::temp_dir();
        let manager = JobManager::new(None);
        let id = manager
            .start(
                &dir,
                "if (exec 3</dev/tty) 2>/dev/null; then echo HAS_TTY; else echo NO_TTY; fi",
            )
            .unwrap();
        let output = wait_until_exited(&manager, id).await;
        assert!(output.contains("NO_TTY"), "{output}");
    }

    #[tokio::test]
    async fn starts_reads_and_kills_jobs() {
        let dir = std::env::temp_dir();
        let manager = JobManager::new(None);
        let id = manager.start(&dir, "printf 'job-ok\\n'").unwrap();
        let mut output = String::new();
        for _ in 0..50 {
            output = manager.output(id).unwrap_or_default();
            if output.contains("job-ok") {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        assert!(output.contains("job-ok"), "{output}");
        assert!(manager.list().iter().any(|job| job.id == id));

        let sleeper = manager.start(&dir, "sleep 5").unwrap();
        assert!(manager.kill(sleeper).is_ok());
        assert!(matches!(
            manager.output(sleeper).as_deref(),
            Some(text) if text.contains("killed")
        ));
    }

    #[tokio::test]
    async fn finished_jobs_stop_counting_as_running() {
        let dir = std::env::temp_dir();
        let manager = JobManager::new(None);
        let id = manager.start(&dir, "printf 'done\\n'").unwrap();
        assert_eq!(manager.running_len(), 1);
        let output = wait_until_exited(&manager, id).await;
        assert!(output.contains("exited 0"), "{output}");
        assert_eq!(manager.running_len(), 0);
        assert!(manager.running().is_empty());
        assert_eq!(manager.list().len(), 1);
    }

    #[tokio::test]
    async fn finished_jobs_do_not_block_new_jobs() {
        let dir = std::env::temp_dir();
        let manager = JobManager::new(None);
        for _ in 0..MAX_LIVE_JOBS {
            let id = manager.start(&dir, "printf 'cycle\\n'").unwrap();
            wait_until_exited(&manager, id).await;
        }
        assert_eq!(manager.running_len(), 0);
        assert!(manager.start(&dir, "printf 'again\\n'").is_ok());
    }

    #[tokio::test]
    async fn keeps_only_the_newest_finished_jobs() {
        let dir = std::env::temp_dir();
        let manager = JobManager::new(None);
        for _ in 0..MAX_FINISHED_JOBS + 3 {
            let id = manager.start(&dir, "printf 'cycle\\n'").unwrap();
            wait_until_exited(&manager, id).await;
        }
        let jobs = manager.list();
        assert!(
            jobs.len() <= MAX_FINISHED_JOBS,
            "kept {} finished jobs",
            jobs.len()
        );
        assert!(jobs.iter().all(|job| !job.running));
    }

    #[tokio::test]
    async fn live_job_cap_still_applies() {
        let dir = std::env::temp_dir();
        let manager = JobManager::new(None);
        for _ in 0..MAX_LIVE_JOBS {
            manager.start(&dir, "sleep 5").unwrap();
        }
        let error = manager.start(&dir, "sleep 5").unwrap_err();
        assert!(error.contains("job limit reached"), "{error}");
        assert_eq!(manager.running_len(), MAX_LIVE_JOBS);
    }

    #[tokio::test]
    async fn job_output_flood_stays_bounded_with_notice() {
        let dir = std::env::temp_dir();
        let manager = JobManager::new(None);
        let id = manager.start(&dir, "seq 1 400000; sleep 0.1").unwrap();
        let output = wait_until_exited(&manager, id).await;
        assert!(
            output.contains("exited 0"),
            "{}",
            &output[..output.len().min(200)]
        );
        assert!(
            output.len() < 512 * 1024,
            "job output was not bounded: {} bytes",
            output.len()
        );
        assert!(
            output.contains("lines") || output.contains("omitted"),
            "missing truncation notice: {}",
            &output[..output.len().min(500)]
        );
    }

    #[tokio::test]
    async fn tail_paginates_combined_output() {
        let dir = std::env::temp_dir();
        let manager = JobManager::new(None);
        let id = manager
            .start(&dir, "for i in 1 2 3 4 5; do echo line-$i; done")
            .unwrap();
        wait_until_exited(&manager, id).await;
        let first = manager.tail(id, 0, 2).unwrap();
        assert_eq!(first.lines, vec!["line-1", "line-2"]);
        assert_eq!(first.next_offset, 2);
        assert_eq!(first.total_lines, 5);
        let rest = manager.tail(id, first.next_offset, 10).unwrap();
        assert_eq!(rest.lines, vec!["line-3", "line-4", "line-5"]);
        assert_eq!(rest.next_offset, 5);
        assert!(manager.tail(id, 5, 10).unwrap().lines.is_empty());
    }

    #[tokio::test]
    async fn completion_listener_fires_unless_awaited() {
        let dir = std::env::temp_dir();
        let manager = JobManager::new(None);
        let seen: Arc<Mutex<Vec<u64>>> = Arc::new(Mutex::new(Vec::new()));
        let seen_clone = Arc::clone(&seen);
        manager.set_listener(Arc::new(move |notice| {
            seen_clone.lock().unwrap().push(notice.id);
        }));
        let id = manager.start(&dir, "printf 'notify\\n'").unwrap();
        for _ in 0..100 {
            if !seen.lock().unwrap().is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert_eq!(*seen.lock().unwrap(), vec![id]);

        let awaited = manager.start(&dir, "sleep 0.2").unwrap();
        let watcher = manager.watch(&[awaited]).unwrap();
        wait_until_exited(&manager, awaited).await;
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(!seen.lock().unwrap().contains(&awaited));
        drop(watcher);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn cancelled_job_does_not_fire_completion_listener() {
        let dir = std::env::temp_dir();
        let manager = JobManager::new(None);
        let seen: Arc<Mutex<Vec<u64>>> = Arc::new(Mutex::new(Vec::new()));
        let seen_clone = Arc::clone(&seen);
        manager.set_listener(Arc::new(move |notice| {
            seen_clone.lock().unwrap().push(notice.id);
        }));
        let id = manager.start(&dir, "sleep 5").unwrap();
        manager.kill(id).unwrap();
        wait_until_exited(&manager, id).await;
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(
            !seen.lock().unwrap().contains(&id),
            "cancelled job must not send a completion notice"
        );
    }

    #[test]
    fn wait_accepts_scalar_ids_and_finished_cancel_is_idempotent() {
        let args: JobArgs = serde_json::from_value(json!({"action": "wait", "ids": 26})).unwrap();
        assert_eq!(args.ids.unwrap().into_vec(), vec![26]);
    }

    #[tokio::test]
    async fn cancel_already_finished_job_reports_status() {
        let dir = std::env::temp_dir();
        let manager = Arc::new(JobManager::new(None));
        let id = manager.start(&dir, "printf 'done\\n'").unwrap();
        wait_until_exited(&manager, id).await;
        let tool = JobTool::new(manager.clone());
        let ctx = ToolContext::new(&dir, &[]).unwrap();
        let out = tool
            .execute(
                &ctx,
                json!({"action": "cancel", "id": id}),
                CancellationToken::new(),
            )
            .await
            .unwrap();
        assert_eq!(out.content, format!("job {id} already exited 0"));
        assert_eq!(out.summary, format!("job {id} exited 0"));
    }

    #[tokio::test]
    async fn cleanup_removes_old_finished_jobs() {
        let dir = std::env::temp_dir();
        let manager = JobManager::new(None);
        let id = manager.start(&dir, "printf 'cleanup\\n'").unwrap();
        wait_until_exited(&manager, id).await;
        assert_eq!(manager.cleanup(Duration::from_secs(3600)), 0);
        assert_eq!(manager.cleanup(Duration::ZERO), 1);
        assert!(manager.list().is_empty());
    }
}
