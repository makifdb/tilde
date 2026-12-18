use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tcode_core::{
    RiskLevel, Tool, ToolContext, ToolError, ToolOutput, ToolReview, ToolTier, ToolUi,
};
use tokio::io::AsyncReadExt;
use tokio::process::Command;
use tokio_util::sync::CancellationToken;

use crate::bash::{kill_group, BoundedCapture};
use crate::helpers::{lossy, parse_args};
use crate::sandbox::Sandbox;

const MAX_LIVE_JOBS: usize = 8;
const MAX_FINISHED_JOBS: usize = 8;
const OUTPUT_LINES: usize = 120;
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
    pid: Option<u32>,
    state: Arc<Mutex<JobState>>,
    stdout: Arc<Mutex<BoundedCapture>>,
    stderr: Arc<Mutex<BoundedCapture>>,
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
}

impl JobManager {
    pub fn new(sandbox: Option<Sandbox>) -> Self {
        Self {
            inner: Arc::new(Mutex::new(Inner {
                jobs: BTreeMap::new(),
                next_id: 1,
                sandbox,
            })),
        }
    }

    pub fn start(&self, cwd: &Path, command: &str) -> Result<u64, String> {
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
        process.process_group(0);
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
        tokio::spawn(capture_job_pipe(stdout_pipe, stdout.clone()));
        tokio::spawn(capture_job_pipe(stderr_pipe, stderr.clone()));
        let state = Arc::new(Mutex::new(JobState::running()));
        let state_task = state.clone();
        let inner_task = Arc::clone(&inner);
        tokio::spawn(async move {
            let result = child.wait().await;
            if let Ok(mut current) = state_task.lock() {
                if current.is_running() {
                    current.finish(match result {
                        Ok(status) => JobStatus::Exited(status.code().unwrap_or(-1)),
                        Err(_) => JobStatus::Error,
                    });
                }
            }
            // The registry lock is taken only after the state lock is released:
            // kill() holds the registry lock while it takes a state lock, so never
            // nest them the other way round here.
            if let Ok(mut guard) = inner_task.lock() {
                prune_finished(&mut guard);
            }
        });
        guard.jobs.insert(
            id,
            Job {
                id,
                command: command.to_string(),
                pid,
                state,
                stdout,
                stderr,
                started: Instant::now(),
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
        let state = Arc::new(Mutex::new(JobState::running()));
        let state_task = Arc::clone(&state);
        let inner_task = Arc::clone(&inner);
        let mut child = child;
        tokio::spawn(async move {
            let result = child.wait().await;
            if let Ok(mut current) = state_task.lock() {
                if current.is_running() {
                    current.finish(match result {
                        Ok(status) => JobStatus::Exited(status.code().unwrap_or(-1)),
                        Err(_) => JobStatus::Error,
                    });
                }
            }
            if let Ok(mut guard) = inner_task.lock() {
                prune_finished(&mut guard);
            }
        });
        guard.jobs.insert(
            id,
            Job {
                id,
                command: command.to_string(),
                pid,
                state,
                stdout,
                stderr,
                started,
            },
        );
        Ok(id)
    }

    /// Wait for `id` to finish (or `timeout` to elapse) and return its output.
    pub async fn wait_output(&self, id: u64, timeout: Duration) -> Result<String, String> {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            let running = {
                let guard = self
                    .inner
                    .lock()
                    .map_err(|_| "job manager lock poisoned".to_string())?;
                let job = guard
                    .jobs
                    .get(&id)
                    .ok_or_else(|| format!("job {id} not found"))?;
                job.is_running()
            };
            if !running || tokio::time::Instant::now() >= deadline {
                let mut output = self
                    .output(id)
                    .ok_or_else(|| format!("job {id} not found"))?;
                if running {
                    output.push_str(&format!(
                        "\n[still running after {} ms; use job action wait again or job_kill]\n",
                        timeout.as_millis()
                    ));
                }
                return Ok(output);
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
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
                }
            })
            .collect()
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

    pub fn kill(&self, id: u64) -> Result<(), String> {
        let guard = self
            .inner
            .lock()
            .map_err(|_| "job manager lock poisoned".to_string())?;
        let job = guard
            .jobs
            .get(&id)
            .ok_or_else(|| format!("job {id} not found"))?;
        let mut state = job
            .state
            .lock()
            .map_err(|_| "job status lock poisoned".to_string())?;
        if !state.is_running() {
            return Err(format!("job {id} is {}", state.status.label()));
        }
        kill_group(job.pid);
        state.finish(JobStatus::Killed);
        Ok(())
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

async fn capture_job_pipe(
    mut pipe: impl tokio::io::AsyncRead + Unpin,
    capture: Arc<Mutex<BoundedCapture>>,
) {
    let mut buffer = [0u8; 8192];
    loop {
        match pipe.read(&mut buffer).await {
            Ok(0) | Err(_) => break,
            Ok(read) => {
                if let Ok(mut capture) = capture.lock() {
                    capture.push(&buffer[..read]);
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

#[derive(Debug, Deserialize)]
struct JobArgs {
    action: String,
    #[serde(default)]
    id: Option<u64>,
    #[serde(default)]
    timeout_ms: Option<u64>,
}

#[async_trait]
impl Tool for JobTool {
    fn name(&self) -> &str {
        "job"
    }

    fn description(&self) -> &str {
        "List background jobs, read a job's capped stdout/stderr, or wait until a job finishes. Use job_kill to stop one."
    }

    fn prompt_guidelines(&self) -> &'static [&'static str] {
        &["Use job to inspect background bash jobs, wait for a job's outcome, and job_kill to stop one when it is no longer needed. Do not poll with sleep loops; use job action wait instead."]
    }

    fn schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "action": { "type": "string", "enum": ["list", "output", "wait"] },
                "id": { "type": "integer", "minimum": 1 },
                "timeout_ms": { "type": "integer", "minimum": 100, "maximum": MAX_WAIT_TIMEOUT_MS, "description": format!("For action wait: maximum time to wait (default 30000, max {MAX_WAIT_TIMEOUT_MS})") }
            },
            "required": ["action"],
            "additionalProperties": false
        })
    }

    fn tier(&self) -> ToolTier {
        ToolTier::Read
    }

    async fn execute(
        &self,
        _ctx: &ToolContext,
        args: Value,
        _cancel: CancellationToken,
    ) -> Result<ToolOutput, ToolError> {
        let args: JobArgs = parse_args(args)?;
        if args.action == "list" {
            let jobs = self.manager.list();
            if jobs.is_empty() {
                return Ok(ToolOutput::new("no background jobs", "jobs: 0 running"));
            }
            let running = jobs.iter().filter(|job| job.running).count();
            let mut content = format!("jobs: {running} running\n");
            for job in &jobs {
                content.push_str(&format!(
                    "#{} {} {}s {}\n",
                    job.id, job.status, job.elapsed_secs, job.command
                ));
            }
            return Ok(ToolOutput::new(content, format!("jobs: {running} running")));
        }
        if args.action == "output" {
            let id = args
                .id
                .ok_or_else(|| ToolError::Message("job output requires an id".to_string()))?;
            return self
                .manager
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
                .ok_or_else(|| ToolError::Message(format!("job {id} not found")));
        }
        if args.action == "wait" {
            let id = args
                .id
                .ok_or_else(|| ToolError::Message("job wait requires an id".to_string()))?;
            let timeout_ms = args
                .timeout_ms
                .unwrap_or(30_000)
                .clamp(100, MAX_WAIT_TIMEOUT_MS);
            let content = self
                .manager
                .wait_output(id, Duration::from_millis(timeout_ms))
                .await
                .map_err(ToolError::Message)?;
            let status = content
                .lines()
                .next()
                .and_then(|line| line.strip_prefix(&format!("job #{id} ")))
                .unwrap_or("unknown")
                .to_string();
            return Ok(
                ToolOutput::new(content, format!("job {id} {status}")).with_ui(ToolUi::Job {
                    id: Some(id),
                    status,
                }),
            );
        }
        Err(ToolError::Message(
            "action must be list, output or wait".to_string(),
        ))
    }
}

pub struct JobKillTool {
    manager: Arc<JobManager>,
}

impl JobKillTool {
    pub fn new(manager: Arc<JobManager>) -> Self {
        Self { manager }
    }
}

#[derive(Debug, Deserialize)]
struct JobKillArgs {
    id: u64,
}

#[async_trait]
impl Tool for JobKillTool {
    fn name(&self) -> &str {
        "job_kill"
    }

    fn description(&self) -> &str {
        "Kill a running background job by id."
    }

    fn prompt_guidelines(&self) -> &'static [&'static str] {
        &["Use job_kill to stop a background job that is no longer needed."]
    }

    fn schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": { "id": { "type": "integer", "minimum": 1 } },
            "required": ["id"],
            "additionalProperties": false
        })
    }

    fn tier(&self) -> ToolTier {
        ToolTier::Exec
    }

    fn review(&self, args: &Value) -> Result<ToolReview, ToolError> {
        let args: JobKillArgs = parse_args(args.clone())?;
        Ok(ToolReview::new(
            format!("kill job {}", args.id),
            RiskLevel::Confirm,
        ))
    }

    async fn execute(
        &self,
        _ctx: &ToolContext,
        args: Value,
        _cancel: CancellationToken,
    ) -> Result<ToolOutput, ToolError> {
        let args: JobKillArgs = parse_args(args)?;
        self.manager
            .kill(args.id)
            .map(|_| ToolOutput::new(format!("job {} killed", args.id), "job killed"))
            .map_err(ToolError::Message)
    }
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
}
