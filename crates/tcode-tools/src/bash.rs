use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::VecDeque;
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tcode_core::{Tool, ToolContext, ToolError, ToolOutput, ToolReview, ToolTier, ToolUi};
use tokio::io::AsyncReadExt;
use tokio::process::Command;
use tokio_util::sync::CancellationToken;

use crate::helpers::{lossy, parse_args};

const SHELL_FILE_EDIT_HINT: &str = "Note: this command edits files in place. Next time use `edit` (exact replacements, all-or-nothing, pass `edits` for several) or `write` (complete rewrites); they report a reviewable diff and reject ambiguous matches.";
use crate::jobs::JobManager;
use crate::minimizer::{minimize_command, normalize_terminal_text};
use crate::sandbox::Sandbox;

const MIN_TIMEOUT_MS: u64 = 100;
const MAX_TIMEOUT_MS: u64 = 3_600_000;
/// Total bytes retained per stream in memory: a leading window plus the tail.
/// Anything between is dropped and replaced by an omission notice.
const CAPTURE_LIMIT_BYTES: usize = 1024 * 1024;
const CAPTURE_HEAD_BYTES: usize = 64 * 1024;
/// How long to keep reading inherited pipes after the shell exits before a
/// quiet background descendant is abandoned. Re-armed on every chunk.
const EXIT_STDIO_GRACE: Duration = Duration::from_millis(100);
/// Time allowed for readers to drain after the process group is killed.
const KILL_DRAIN: Duration = Duration::from_millis(200);

#[derive(Debug, Deserialize)]
struct BashArgs {
    command: String,
    #[serde(default)]
    timeout_ms: Option<u64>,
    #[serde(default)]
    background: bool,
    /// Required only when re-issuing a destructive command after reflection.
    #[serde(default)]
    justification: Option<String>,
}

#[derive(Default)]
pub struct BashTool {
    sandbox: Option<Sandbox>,
    jobs: Option<Arc<JobManager>>,
}

impl BashTool {
    pub fn new(sandbox: Option<Sandbox>) -> Self {
        Self {
            sandbox,
            jobs: None,
        }
    }

    pub fn with_jobs(sandbox: Option<Sandbox>, jobs: Arc<JobManager>) -> Self {
        Self {
            sandbox,
            jobs: Some(jobs),
        }
    }
}

#[async_trait]
impl Tool for BashTool {
    fn name(&self) -> &str {
        "bash"
    }

    fn description(&self) -> &str {
        if self.jobs.is_some() {
            "Run a foreground bash command in the workspace. Output is capped; on timeout the running command is promoted to a background job instead of being killed. timeout_ms defaults to 30000 and must be between 100 and 3600000; use background: true to start a job directly."
        } else {
            "Run a foreground bash command in the workspace. Output is capped; the process group is killed on timeout or cancel. timeout_ms defaults to 30000 and must be between 100 and 3600000."
        }
    }

    fn prompt_guidelines(&self) -> &'static [&'static str] {
        if self.jobs.is_some() {
            &[
                "Use bash for builds, tests, git, package commands, and other terminal work. Prefer read/grep/glob/index for code inspection; large shell output burns context.",
                "Prefer edit/write for source changes so diffs are reviewable and tracked.",
                "A destructive command may be refused until re-issued with a `justification` field naming the user request it serves; catastrophic commands cannot be unlocked.",
                "Prefer foreground commands. A foreground command that exceeds timeout_ms continues as a background job; use job action output or wait to read its progress, and job_kill to stop it. Do not rerun a promoted command; use job wait instead of sleep loops.",
            ]
        } else {
            &[
                "Use bash for builds, tests, git, package commands, and other terminal work. Prefer read/grep/glob/index for code inspection; large shell output burns context.",
                "Prefer edit/write for source changes so diffs are reviewable and tracked.",
                "A destructive command may be refused until re-issued with a `justification` field naming the user request it serves; catastrophic commands cannot be unlocked.",
                "Foreground commands time out after timeout_ms (default 30000, max 3600000).",
            ]
        }
    }

    fn schema(&self) -> Value {
        let timeout_description = if self.jobs.is_some() {
            "Timeout in milliseconds (default 30000, max 3600000); a command still running at the deadline continues as a background job"
        } else {
            "Timeout in milliseconds (default 30000, max 3600000)"
        };
        let mut properties = json!({
            "command": { "type": "string" },
            "timeout_ms": { "type": "integer", "minimum": MIN_TIMEOUT_MS, "maximum": MAX_TIMEOUT_MS, "description": timeout_description },
            "justification": { "type": "string", "description": "Only when re-issuing a destructive command refused for missing justification: explain which user request it serves (at least 25 characters)" }
        });
        if self.jobs.is_some() {
            properties["background"] = json!({
                "type": "boolean",
                "description": "Start the command as a background job; use the job tool to read or stop it."
            });
        }
        json!({
            "type": "object",
            "properties": properties,
            "required": ["command"],
            "additionalProperties": false
        })
    }

    fn tier(&self) -> ToolTier {
        ToolTier::Exec
    }

    fn review(&self, args: &Value) -> Result<ToolReview, ToolError> {
        let args: BashArgs = parse_args(args.clone())?;
        Ok(crate::bash_review::review_command(&args.command))
    }

    fn preflight(&self, ctx: &ToolContext, args: &Value) -> Result<(), ToolError> {
        let args: BashArgs = parse_args(args.clone())?;
        if args.command.trim().is_empty() {
            return Ok(());
        }
        match crate::bash_review::reflection_prompt(
            &args.command,
            ctx.cwd(),
            args.justification.as_deref(),
        ) {
            Some(prompt) => Err(ToolError::Message(prompt)),
            None => Ok(()),
        }
    }

    async fn execute(
        &self,
        ctx: &ToolContext,
        args: Value,
        cancel: CancellationToken,
    ) -> Result<ToolOutput, ToolError> {
        let args: BashArgs = parse_args(args)?;
        if args.command.trim().is_empty() {
            return Err(ToolError::Message("command must not be empty".to_string()));
        }
        if args.background {
            let Some(jobs) = &self.jobs else {
                return Err(ToolError::Message(
                    "background jobs are not enabled".to_string(),
                ));
            };
            let id = jobs
                .start(ctx.cwd(), &args.command)
                .map_err(ToolError::Message)?;
            return Ok(ToolOutput::new(
                format!("started background job {id}\ncommand: {}", args.command),
                format!("bash background #{id}"),
            )
            .with_ui(ToolUi::Job {
                id: Some(id),
                status: "started".to_string(),
            }));
        }
        let timeout_ms = match args.timeout_ms {
            Some(ms) if !(MIN_TIMEOUT_MS..=MAX_TIMEOUT_MS).contains(&ms) => {
                let hint = if self.jobs.is_some() {
                    " Use background: true for longer commands."
                } else {
                    ""
                };
                return Err(ToolError::Message(format!(
                    "timeout_ms must be between {MIN_TIMEOUT_MS} and {MAX_TIMEOUT_MS}; got {ms}.{hint}"
                )));
            }
            Some(ms) => ms,
            None => 30_000,
        };
        let timeout = Duration::from_millis(timeout_ms);

        let (shell, shell_args) = shell_invocation(&args.command);
        let (program, shell_args) = if let Some(sandbox) = &self.sandbox {
            sandbox.wrap(&shell, &shell_args)
        } else {
            (shell, shell_args)
        };
        let mut command = Command::new(program);
        crate::helpers::scrub_child_credentials(&mut command);
        command.args(shell_args);
        command
            .current_dir(ctx.cwd())
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        #[cfg(unix)]
        command.process_group(0);

        let started = std::time::Instant::now();
        let mut child = command
            .spawn()
            .map_err(|error| ToolError::Message(format!("cannot spawn command: {error}")))?;
        let pid = child.id();
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| ToolError::Message("stdout pipe missing".to_string()))?;
        let stderr = child
            .stderr
            .take()
            .ok_or_else(|| ToolError::Message("stderr pipe missing".to_string()))?;
        let stdout_capture = Arc::new(Mutex::new(BoundedCapture::new()));
        let stderr_capture = Arc::new(Mutex::new(BoundedCapture::new()));
        let (activity_tx, mut activity_rx) = tokio::sync::mpsc::channel(1);
        let mut stdout_task = tokio::spawn(read_pipe(
            stdout,
            stdout_capture.clone(),
            activity_tx.clone(),
        ));
        let mut stderr_task = tokio::spawn(read_pipe(stderr, stderr_capture.clone(), activity_tx));

        let deadline = tokio::time::Instant::now() + timeout;
        let mut child_done = false;
        let mut stdout_done = false;
        let mut stderr_done = false;
        let mut exit_status = None;
        let mut idle_deadline: Option<tokio::time::Instant> = None;
        let mut abandoned_output = false;
        let mut timed_out = false;

        while !(child_done && stdout_done && stderr_done) {
            let idle_at = idle_deadline
                .unwrap_or_else(|| tokio::time::Instant::now() + Duration::from_secs(86_400));
            tokio::select! {
                _ = cancel.cancelled() => {
                    kill_group(pid);
                    let _ = child.kill().await;
                    stdout_task.abort();
                    stderr_task.abort();
                    return Err(ToolError::Cancelled);
                }
                _ = tokio::time::sleep_until(deadline) => {
                    timed_out = true;
                    break;
                }
                status = child.wait(), if !child_done => {
                    match status {
                        Ok(status) => {
                            exit_status = Some(status);
                            child_done = true;
                            idle_deadline = Some(tokio::time::Instant::now() + EXIT_STDIO_GRACE);
                        }
                        Err(error) => {
                            kill_group(pid);
                            stdout_task.abort();
                            stderr_task.abort();
                            return Err(ToolError::Message(format!("bash wait failed: {error}")));
                        }
                    }
                }
                _ = activity_rx.recv(), if child_done && !(stdout_done && stderr_done) => {
                    idle_deadline = Some(tokio::time::Instant::now() + EXIT_STDIO_GRACE);
                }
                _ = tokio::time::sleep_until(idle_at), if child_done && !(stdout_done && stderr_done) => {
                    abandoned_output = true;
                    break;
                }
                _ = &mut stdout_task, if !stdout_done => {
                    stdout_done = true;
                }
                _ = &mut stderr_task, if !stderr_done => {
                    stderr_done = true;
                }
            }
        }

        let mut promotion_note = None;
        if timed_out {
            if !child_done {
                if let Some(jobs) = &self.jobs {
                    match jobs.adopt(
                        &args.command,
                        child,
                        Arc::clone(&stdout_capture),
                        Arc::clone(&stderr_capture),
                        started,
                    ) {
                        Ok(id) => {
                            // Capture tasks keep reading the pipes; dropping
                            // their handles detaches them.
                            drop(stdout_task);
                            drop(stderr_task);
                            let content = format!(
                                "command exceeded foreground timeout after {} ms and is continuing in background (not killed).\njob: #{id}\ncommand: {}\nUse job action output or wait with id {id} to read progress; job_kill stops it.\nThe timeout_ms parameter is in milliseconds; pass a larger value or omit it for commands expected to take longer.",
                                timeout.as_millis(),
                                args.command
                            );
                            return Ok(ToolOutput::new(
                                content,
                                format!("bash promoted to job #{id}"),
                            )
                            .with_ui(ToolUi::Job {
                                id: Some(id),
                                status: "running".to_string(),
                            }));
                        }
                        Err(boxed) => {
                            let (reason, returned_child) = *boxed;
                            child = returned_child;
                            promotion_note = Some(reason);
                        }
                    }
                }
            }
            // Kill the group even when the shell already exited: on Unix that
            // still reaches background descendants holding the pipes.
            kill_group(pid);
            let _ = child.kill().await;
            let drain_deadline = tokio::time::Instant::now() + KILL_DRAIN;
            while !(stdout_done && stderr_done) {
                tokio::select! {
                    _ = tokio::time::sleep_until(drain_deadline) => break,
                    _ = &mut stdout_task, if !stdout_done => stdout_done = true,
                    _ = &mut stderr_task, if !stderr_done => stderr_done = true,
                }
            }
        }
        if abandoned_output || timed_out {
            if !stdout_done {
                stdout_task.abort();
                let _ = stdout_task.await;
            }
            if !stderr_done {
                stderr_task.abort();
                let _ = stderr_task.await;
            }
        }

        let stdout = stdout_capture
            .lock()
            .map(|capture| capture.finish())
            .unwrap_or_default();
        let stderr = stderr_capture
            .lock()
            .map(|capture| capture.finish())
            .unwrap_or_default();
        if timed_out {
            let out = lossy(&stdout);
            let err = lossy(&stderr);
            let mut raw = format!(
                "exit_code: 124\ncommand timed out after {} ms{}\n",
                timeout.as_millis(),
                promotion_note
                    .as_deref()
                    .map(|note| format!(" (not promoted to background: {note})"))
                    .unwrap_or_default()
            );
            if !out.is_empty() {
                raw.push_str("stdout:\n");
                raw.push_str(&out);
                if !raw.ends_with('\n') {
                    raw.push('\n');
                }
            }
            if !err.is_empty() {
                raw.push_str("stderr:\n");
                raw.push_str(&err);
                if !raw.ends_with('\n') {
                    raw.push('\n');
                }
            }
            return Ok(ToolOutput::error(
                raw,
                format!("bash timeout ({} ms)", timeout.as_millis()),
            )
            .with_ui(ToolUi::Bash {
                command: args.command.clone(),
                exit_code: Some(124),
            }));
        }
        let status = exit_status
            .ok_or_else(|| ToolError::Message("bash exit status missing".to_string()))?;
        let code = exit_code(&status);
        let stdout_raw = lossy(&stdout);
        let stderr_raw = lossy(&stderr);
        let minimized = minimize_command(&args.command, &stdout_raw, &stderr_raw);
        let format_content = |out: &str, err: &str| {
            let mut content = format!("exit_code: {code}\n");
            if !out.is_empty() {
                content.push_str("stdout:\n");
                content.push_str(out);
                if !content.ends_with('\n') {
                    content.push('\n');
                }
            }
            if !err.is_empty() {
                content.push_str("stderr:\n");
                content.push_str(err);
                if !content.ends_with('\n') {
                    content.push('\n');
                }
            }
            content
        };
        let mut content = format_content(&minimized.stdout, &minimized.stderr);
        if let Some(hint) = shell_file_edit_hint(&args.command) {
            content.push_str(hint);
            content.push('\n');
        }
        if abandoned_output {
            content.push_str(
                "[shell exited; background process kept output open; stopped reading after 100 ms]\n",
            );
        }
        let mut output = if status.success() {
            ToolOutput::new(content, format!("bash exit {code}"))
        } else {
            ToolOutput::error(content, format!("bash exit {code}"))
        };
        if minimized.changed() && minimized.worth_spilling() {
            let full = format_content(&stdout_raw, &stderr_raw);
            if let Some(note) = minimized.note() {
                output = output.with_trailer(note);
            }
            output = output.with_full(full);
        }
        let output = output.with_ui(ToolUi::Bash {
            command: args.command.clone(),
            exit_code: Some(code),
        });
        Ok(output)
    }
}

/// Detect shell commands that rewrite source files in place, where a missed
/// match can silently do nothing. The command still runs; the model is nudged
/// toward the tracked edit/write tools next time.
fn shell_file_edit_hint(command: &str) -> Option<&'static str> {
    let compact = command.split_whitespace().collect::<Vec<_>>().join(" ");
    let sed_in_place = compact.split(['|', ';', '&']).any(|segment| {
        let mut words = segment.split_whitespace();
        words.next() == Some("sed")
            && words.any(|word| {
                word == "--in-place"
                    || word.starts_with("--in-place=")
                    || (word.starts_with('-') && !word.starts_with("--") && word[1..].contains('i'))
            })
    });
    let perl_in_place = compact
        .split_whitespace()
        .collect::<Vec<_>>()
        .windows(2)
        .any(|pair| pair[0] == "perl" && pair[1].starts_with('-') && pair[1].contains('i'));
    let script_rewrite = (compact.contains("python") || compact.contains("node "))
        && (compact.contains(".replace(") || compact.contains("re.sub("))
        && (compact.contains(",'w')")
            || compact.contains(",\"w\")")
            || compact.contains(", 'w')")
            || compact.contains(", \"w\")")
            || compact.contains("write_text(")
            || compact.contains("writeFileSync("));
    (sed_in_place || perl_in_place || script_rewrite).then_some(SHELL_FILE_EDIT_HINT)
}

/// Output of a `!` shell command the TUI ran directly, outside the agent loop.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ShellResult {
    pub exit_code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
    pub cancelled: bool,
}

/// Lines kept per stream in a `!` command result before an omission marker.
const SHELL_OUTPUT_LINES: usize = 120;

/// Runs a shell command in the workspace for the TUI's `!` prefix. Unlike the
/// `bash` tool this bypasses approval and the model context: the process group
/// is killed on cancel, output is stripped of terminal control noise and
/// capped, and the exit code comes back for the transcript.
pub async fn run_shell_foreground(
    cwd: &std::path::Path,
    command: &str,
    sandbox: Option<&Sandbox>,
    cancel: CancellationToken,
) -> Result<ShellResult, String> {
    if command.trim().is_empty() {
        return Err("command must not be empty".to_string());
    }
    let (shell, shell_args) = shell_invocation(command);
    let (program, shell_args) = if let Some(sandbox) = sandbox {
        sandbox.wrap(&shell, &shell_args)
    } else {
        (shell, shell_args)
    };
    let mut process = Command::new(program);
    process
        .args(shell_args)
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    #[cfg(unix)]
    process.process_group(0);
    let mut child = process
        .spawn()
        .map_err(|error| format!("cannot run command: {error}"))?;
    let pid = child.id();
    let stdout_pipe = child
        .stdout
        .take()
        .ok_or_else(|| "stdout pipe missing".to_string())?;
    let stderr_pipe = child
        .stderr
        .take()
        .ok_or_else(|| "stderr pipe missing".to_string())?;
    let stdout_capture = Arc::new(Mutex::new(BoundedCapture::new()));
    let stderr_capture = Arc::new(Mutex::new(BoundedCapture::new()));
    let (activity_tx, _activity_rx) = tokio::sync::mpsc::channel(1);
    let mut stdout_task = tokio::spawn(read_pipe(
        stdout_pipe,
        stdout_capture.clone(),
        activity_tx.clone(),
    ));
    let mut stderr_task = tokio::spawn(read_pipe(stderr_pipe, stderr_capture.clone(), activity_tx));

    let status = tokio::select! {
        status = child.wait() => Some(
            status.map_err(|error| format!("shell wait failed: {error}"))?,
        ),
        _ = cancel.cancelled() => None,
    };
    let mut cancelled = false;
    let exit_code = match status {
        Some(status) => Some(exit_code(&status)),
        None => {
            cancelled = true;
            kill_group(pid);
            let _ = child.kill().await;
            None
        }
    };
    // Give the readers a moment to drain, but never hang on a background
    // descendant that inherited the pipes.
    let drain = if cancelled {
        KILL_DRAIN
    } else {
        EXIT_STDIO_GRACE
    };
    let drained = tokio::time::timeout(drain, async {
        let _ = (&mut stdout_task).await;
        let _ = (&mut stderr_task).await;
    });
    if drained.await.is_err() {
        stdout_task.abort();
        stderr_task.abort();
    }

    let stdout_raw = stdout_capture
        .lock()
        .map(|capture| capture.finish())
        .unwrap_or_default();
    let stderr_raw = stderr_capture
        .lock()
        .map(|capture| capture.finish())
        .unwrap_or_default();
    let stdout = crate::jobs::cap_lines(
        normalize_terminal_text(&lossy(&stdout_raw)).trim_end(),
        SHELL_OUTPUT_LINES,
    );
    let stderr = crate::jobs::cap_lines(
        normalize_terminal_text(&lossy(&stderr_raw)).trim_end(),
        SHELL_OUTPUT_LINES,
    );
    Ok(ShellResult {
        exit_code,
        stdout,
        stderr,
        cancelled,
    })
}

/// Bounded per-stream capture: keeps a leading window and a rolling tail,
/// dropping the middle with an explicit omission count instead of growing
/// without limit.
pub(crate) struct BoundedCapture {
    head: Vec<u8>,
    tail: VecDeque<u8>,
    tail_limit: usize,
    dropped: u64,
}

impl BoundedCapture {
    pub(crate) fn new() -> Self {
        Self {
            head: Vec::with_capacity(CAPTURE_HEAD_BYTES),
            tail: VecDeque::with_capacity(CAPTURE_LIMIT_BYTES - CAPTURE_HEAD_BYTES),
            tail_limit: CAPTURE_LIMIT_BYTES - CAPTURE_HEAD_BYTES,
            dropped: 0,
        }
    }

    pub(crate) fn push(&mut self, mut bytes: &[u8]) {
        if self.head.len() < CAPTURE_HEAD_BYTES {
            let take = (CAPTURE_HEAD_BYTES - self.head.len()).min(bytes.len());
            self.head.extend_from_slice(&bytes[..take]);
            bytes = &bytes[take..];
        }
        if bytes.is_empty() {
            return;
        }
        if bytes.len() >= self.tail_limit {
            let skip = bytes.len() - self.tail_limit;
            self.dropped += (self.tail.len() + skip) as u64;
            self.tail.clear();
            self.tail.extend(&bytes[skip..]);
            return;
        }
        let overflow = (self.tail.len() + bytes.len()).saturating_sub(self.tail_limit);
        if overflow > 0 {
            let removed = self.tail.drain(..overflow).count();
            self.dropped += removed as u64;
        }
        self.tail.extend(bytes);
    }

    pub(crate) fn finish(&self) -> Vec<u8> {
        if self.dropped == 0 {
            let mut out = Vec::with_capacity(self.head.len() + self.tail.len());
            out.extend_from_slice(&self.head);
            out.extend(self.tail.iter().copied());
            return out;
        }
        let marker = format!("\n[... {} bytes omitted ...]\n", self.dropped);
        let mut out = Vec::with_capacity(self.head.len() + marker.len() + self.tail.len());
        out.extend_from_slice(&self.head);
        out.extend_from_slice(marker.as_bytes());
        out.extend(self.tail.iter().copied());
        out
    }
}

async fn read_pipe(
    mut pipe: impl tokio::io::AsyncRead + Unpin,
    capture: Arc<Mutex<BoundedCapture>>,
    activity: tokio::sync::mpsc::Sender<()>,
) {
    let mut buffer = [0u8; 8192];
    loop {
        match pipe.read(&mut buffer).await {
            Ok(0) | Err(_) => break,
            Ok(read) => {
                if let Ok(mut capture) = capture.lock() {
                    capture.push(&buffer[..read]);
                }
                let _ = activity.try_send(());
            }
        }
    }
}

fn exit_code(status: &std::process::ExitStatus) -> i32 {
    if let Some(code) = status.code() {
        return code;
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        if let Some(signal) = status.signal() {
            return 128 + signal;
        }
    }
    -1
}

#[cfg(unix)]
pub(crate) fn kill_group(pid: Option<u32>) {
    if let Some(pid) = pid {
        // `process_group(0)` makes the child its own group leader.
        unsafe {
            libc::kill(-(pid as i32), libc::SIGKILL);
        }
    }
}

#[cfg(windows)]
pub(crate) fn kill_group(pid: Option<u32>) {
    if let Some(pid) = pid {
        let _ = std::process::Command::new("taskkill")
            .args(["/T", "/F", "/PID", &pid.to_string()])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
}

#[cfg(not(any(unix, windows)))]
pub(crate) fn kill_group(_pid: Option<u32>) {}

#[cfg(not(windows))]
fn shell_invocation(command: &str) -> (std::path::PathBuf, Vec<String>) {
    (
        std::path::PathBuf::from("/bin/bash"),
        vec!["-lc".to_string(), command.to_string()],
    )
}

#[cfg(windows)]
fn shell_invocation(command: &str) -> (std::path::PathBuf, Vec<String>) {
    let candidates = [
        r"C:\Program Files\Git\bin\bash.exe",
        r"C:\Program Files\Git\usr\bin\bash.exe",
        r"C:\Program Files (x86)\Git\bin\bash.exe",
    ];
    for candidate in candidates {
        if std::path::Path::new(candidate).is_file() {
            return (
                std::path::PathBuf::from(candidate),
                vec!["-lc".to_string(), command.to_string()],
            );
        }
    }
    (
        std::path::PathBuf::from("cmd.exe"),
        vec!["/C".to_string(), command.to_string()],
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shell_in_place_edits_get_a_tracked_tool_hint() {
        assert!(shell_file_edit_hint("sed -i 's/a/b/' src/lib.rs").is_some());
        assert!(shell_file_edit_hint(
            "python3 -c \"p='x'; open(p,'w').write(p.replace('a','b'))\""
        )
        .is_some());
        assert!(shell_file_edit_hint("cargo test").is_none());
        assert!(shell_file_edit_hint("git status").is_none());
    }

    #[tokio::test]
    async fn timeout_between_old_and_new_max_is_accepted() {
        let tool = BashTool::new(None);
        let ctx = ToolContext::new(std::env::temp_dir(), &[]).unwrap();
        let output = tool
            .execute(
                &ctx,
                json!({ "command": "true", "timeout_ms": 900_000 }),
                CancellationToken::new(),
            )
            .await
            .unwrap();
        assert!(output.summary.contains("bash exit 0"), "{}", output.summary);
    }

    #[tokio::test]
    async fn timeout_above_schema_max_is_rejected() {
        let tool = BashTool::new(None);
        let ctx = ToolContext::new(std::env::temp_dir(), &[]).unwrap();
        let error = tool
            .execute(
                &ctx,
                json!({ "command": "true", "timeout_ms": MAX_TIMEOUT_MS + 1 }),
                CancellationToken::new(),
            )
            .await
            .unwrap_err();
        let message = error.to_string();
        assert!(message.contains("timeout_ms"), "{message}");
        assert!(
            message.contains(&format!("got {}", MAX_TIMEOUT_MS + 1)),
            "{message}"
        );
    }

    #[tokio::test]
    async fn output_flood_stays_bounded_with_omission_notice() {
        let tool = BashTool::new(None);
        let ctx = ToolContext::new(std::env::temp_dir(), &[]).unwrap();
        let output = tool
            .execute(
                &ctx,
                json!({ "command": "head -c 4000000 /dev/zero | tr '\\0' a" }),
                CancellationToken::new(),
            )
            .await
            .unwrap();
        assert!(
            output.content.contains("bytes omitted"),
            "{}",
            output.content.len()
        );
        assert!(output.content.len() < 2_000_000, "{}", output.content.len());
    }

    #[tokio::test]
    async fn background_process_holding_pipes_returns_after_grace() {
        let tool = BashTool::new(None);
        let ctx = ToolContext::new(std::env::temp_dir(), &[]).unwrap();
        let started = std::time::Instant::now();
        let output = tool
            .execute(
                &ctx,
                json!({ "command": "sleep 2 & echo started" }),
                CancellationToken::new(),
            )
            .await
            .unwrap();
        assert!(output.content.contains("started"), "{}", output.content);
        assert!(output
            .content
            .contains("background process kept output open"));
        assert!(started.elapsed() < Duration::from_millis(1500));
    }

    #[test]
    fn preflight_requires_justification_for_destructive_commands() {
        let workspace = std::env::current_dir().unwrap();
        let ctx = ToolContext::new(&workspace, &[]).unwrap();
        let tool = BashTool::default();
        let refused = tool
            .preflight(&ctx, &json!({"command": "rm -f src/main.rs"}))
            .unwrap_err()
            .to_string();
        assert!(refused.contains("re-issue"), "{refused}");
        assert!(refused.contains("justification"), "{refused}");
        tool.preflight(
            &ctx,
            &json!({
                "command": "rm -f src/main.rs",
                "justification": "User asked to delete the obsolete entry file"
            }),
        )
        .unwrap();
        tool.preflight(&ctx, &json!({"command": "rm -f /tmp/tcode-scratch"}))
            .unwrap();
        let blocked = tool
            .preflight(&ctx, &json!({"command": "rm -rf /"}))
            .unwrap_err()
            .to_string();
        assert!(blocked.starts_with("blocked:"), "{blocked}");
    }

    #[tokio::test]
    async fn timeout_promotes_running_command_to_a_background_job() {
        let jobs = Arc::new(JobManager::new(None));
        let tool = BashTool::with_jobs(None, jobs.clone());
        let ctx = ToolContext::new(std::env::temp_dir(), &[]).unwrap();
        let started = std::time::Instant::now();
        let output = tool
            .execute(
                &ctx,
                json!({"command": "sleep 30", "timeout_ms": 150}),
                CancellationToken::new(),
            )
            .await
            .unwrap();
        assert!(!output.is_error, "{}", output.content);
        assert!(
            output.content.contains("continuing in background"),
            "{}",
            output.content
        );
        let job = jobs.list().into_iter().next().expect("promoted job");
        assert!(job.running, "{:?}", job);
        assert!(
            output.content.contains(&format!("job: #{}", job.id)),
            "{}",
            output.content
        );
        assert!(started.elapsed() < Duration::from_secs(2));
        jobs.kill(job.id).unwrap();
    }

    #[tokio::test]
    async fn timeout_kills_group_and_reports_exit_code_124() {
        let tool = BashTool::new(None);
        let ctx = ToolContext::new(std::env::temp_dir(), &[]).unwrap();
        let started = std::time::Instant::now();
        let output = tool
            .execute(
                &ctx,
                json!({ "command": "sleep 30", "timeout_ms": 100 }),
                CancellationToken::new(),
            )
            .await
            .unwrap();
        assert!(output.is_error);
        assert!(
            output.content.starts_with("exit_code: 124\n"),
            "{}",
            output.content
        );
        assert!(output.content.contains("command timed out after 100 ms"));
        assert!(matches!(
            output.ui,
            Some(ToolUi::Bash {
                exit_code: Some(124),
                ..
            })
        ));
        assert!(started.elapsed() < Duration::from_secs(2));
    }

    #[tokio::test]
    async fn timeout_after_shell_exit_kills_background_writer() {
        let tool = BashTool::new(None);
        let ctx = ToolContext::new(std::env::temp_dir(), &[]).unwrap();
        let started = std::time::Instant::now();
        let output = tool
            .execute(
                &ctx,
                json!({
                    "command": "sh -c 'while true; do echo tick; sleep 0.02; done' &",
                    "timeout_ms": 400
                }),
                CancellationToken::new(),
            )
            .await
            .unwrap();
        assert!(output.is_error);
        assert!(output.content.contains("command timed out after 400 ms"));
        let elapsed = started.elapsed();
        assert!(elapsed >= Duration::from_millis(350), "{elapsed:?}");
        assert!(elapsed < Duration::from_secs(2), "{elapsed:?}");
    }

    #[tokio::test]
    async fn signal_terminated_shell_reports_128_plus_signal() {
        let tool = BashTool::new(None);
        let ctx = ToolContext::new(std::env::temp_dir(), &[]).unwrap();
        let output = tool
            .execute(
                &ctx,
                json!({ "command": "kill -TERM $$" }),
                CancellationToken::new(),
            )
            .await
            .unwrap();
        assert!(output.is_error);
        assert!(
            output.content.starts_with("exit_code: 143\n"),
            "{}",
            output.content
        );
    }

    #[tokio::test]
    async fn foreground_shell_captures_streams_and_exit_code() {
        let result = run_shell_foreground(
            &std::env::temp_dir(),
            "echo out; echo err >&2; exit 3",
            None,
            CancellationToken::new(),
        )
        .await
        .unwrap();
        assert_eq!(result.exit_code, Some(3));
        assert!(!result.cancelled);
        assert!(result.stdout.contains("out"), "{}", result.stdout);
        assert!(result.stderr.contains("err"), "{}", result.stderr);
    }

    #[tokio::test]
    async fn foreground_shell_runs_in_the_given_cwd() {
        let dir = std::env::temp_dir().join(format!(
            "tcode-shell-cwd-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("marker.txt"), "marker").unwrap();
        let result = run_shell_foreground(&dir, "cat marker.txt", None, CancellationToken::new())
            .await
            .unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(result.stdout.trim(), "marker");
        assert_eq!(result.exit_code, Some(0));
    }

    #[tokio::test]
    async fn foreground_shell_strips_ansi_and_caps_lines() {
        let result = run_shell_foreground(
            &std::env::temp_dir(),
            "printf '\\033[31mhi\\033[0m\\n'",
            None,
            CancellationToken::new(),
        )
        .await
        .unwrap();
        assert_eq!(result.stdout, "hi\n");
        let result = run_shell_foreground(
            &std::env::temp_dir(),
            "for i in $(seq 1 200); do echo line$i; done",
            None,
            CancellationToken::new(),
        )
        .await
        .unwrap();
        assert!(result.stdout.contains("... +80 lines"), "{}", result.stdout);
        assert!(!result.stdout.contains("line121"), "{}", result.stdout);
    }

    #[tokio::test]
    async fn foreground_shell_is_killed_on_cancel() {
        let cancel = CancellationToken::new();
        let token = cancel.clone();
        let started = std::time::Instant::now();
        let handle = tokio::spawn(async move {
            run_shell_foreground(std::env::temp_dir().as_path(), "sleep 30", None, token).await
        });
        tokio::time::sleep(Duration::from_millis(150)).await;
        cancel.cancel();
        let result = handle.await.unwrap().unwrap();
        assert!(result.cancelled);
        assert_eq!(result.exit_code, None);
        assert!(started.elapsed() < Duration::from_secs(5));
    }

    #[tokio::test]
    async fn foreground_shell_rejects_empty_command() {
        let error =
            run_shell_foreground(&std::env::temp_dir(), "   ", None, CancellationToken::new())
                .await
                .unwrap_err();
        assert!(error.contains("empty"), "{error}");
    }
}
