use async_trait::async_trait;
use portable_pty::{native_pty_system, CommandBuilder, PtySize};
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::VecDeque;
use std::process::Stdio;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tcode_core::{
    Tool, ToolContext, ToolError, ToolOutput, ToolProgress, ToolReview, ToolTier, ToolUi,
};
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
                "Prefer foreground commands. A foreground command that exceeds timeout_ms continues as a background job; use job action tail or wait to read its progress, and job action cancel to stop it. Do not rerun a promoted command; use job wait instead of sleep loops.",
                "For long-running servers, watchers or batch jobs, use `background: true` and wait with the job tool. Do not start a command with `nohup` or a trailing `&` in the foreground and poll it with `sleep`; that untracked process cannot be waited on or cancelled through the job tool.",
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
        self.execute_inner(ctx, args, cancel, None).await
    }

    async fn execute_with_progress(
        &self,
        ctx: &ToolContext,
        args: Value,
        cancel: CancellationToken,
        progress: Option<ToolProgress>,
    ) -> Result<ToolOutput, ToolError> {
        self.execute_inner(ctx, args, cancel, progress).await
    }
}

impl BashTool {
    async fn execute_inner(
        &self,
        ctx: &ToolContext,
        args: Value,
        cancel: CancellationToken,
        progress: Option<ToolProgress>,
    ) -> Result<ToolOutput, ToolError> {
        let args: BashArgs = parse_args(args)?;
        if args.command.trim().is_empty() {
            return Err(ToolError::Message("command must not be empty".to_string()));
        }
        if args.background {
            return self.start_background(ctx, &args.command);
        }
        let timeout = self.timeout(args.timeout_ms)?;
        let mut command = self.command(ctx, &args.command);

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
        let combined_capture = Arc::new(Mutex::new(BoundedCapture::new()));
        let (activity_tx, mut activity_rx) = tokio::sync::mpsc::channel(1);
        let mut stdout_task = tokio::spawn(read_pipe(
            stdout,
            stdout_capture.clone(),
            activity_tx.clone(),
            None,
            Some(combined_capture.clone()),
            progress.clone(),
        ));
        let mut stderr_task = tokio::spawn(read_pipe(
            stderr,
            stderr_capture.clone(),
            activity_tx,
            None,
            Some(combined_capture.clone()),
            progress,
        ));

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
                        Some(Arc::clone(&combined_capture)),
                        started,
                    ) {
                        Ok(id) => {
                            // Capture tasks keep reading the pipes; dropping
                            // their handles detaches them.
                            drop(stdout_task);
                            drop(stderr_task);
                            let content = format!(
                                "command exceeded foreground timeout after {} ms and is continuing in background (not killed).\njob: #{id}\ncommand: {}\nUse job action tail or wait with id {id} to read progress; job action cancel stops it.\nThe timeout_ms parameter is in milliseconds; pass a larger value or omit it for commands expected to take longer.",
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
            return Ok(timeout_output(
                &args.command,
                timeout,
                promotion_note.as_deref(),
                &lossy(&stdout),
                &lossy(&stderr),
            ));
        }
        let status = exit_status
            .ok_or_else(|| ToolError::Message("bash exit status missing".to_string()))?;
        Ok(exit_output(
            &args.command,
            &status,
            abandoned_output,
            &lossy(&stdout),
            &lossy(&stderr),
        ))
    }

    fn start_background(&self, ctx: &ToolContext, command: &str) -> Result<ToolOutput, ToolError> {
        let Some(jobs) = &self.jobs else {
            return Err(ToolError::Message(
                "background jobs are not enabled".to_string(),
            ));
        };
        let id = jobs
            .start_with_owner(ctx.cwd(), command, Some(ctx.agent_name().to_string()))
            .map_err(ToolError::Message)?;
        Ok(ToolOutput::new(
            format!("started background job {id}\ncommand: {command}"),
            format!("bash background #{id}"),
        )
        .with_ui(ToolUi::Job {
            id: Some(id),
            status: "started".to_string(),
        }))
    }

    fn timeout(&self, requested_ms: Option<u64>) -> Result<Duration, ToolError> {
        let ms = requested_ms.unwrap_or(30_000);
        if !(MIN_TIMEOUT_MS..=MAX_TIMEOUT_MS).contains(&ms) {
            let hint = if self.jobs.is_some() {
                " Use background: true for longer commands."
            } else {
                ""
            };
            return Err(ToolError::Message(format!(
                "timeout_ms must be between {MIN_TIMEOUT_MS} and {MAX_TIMEOUT_MS}; got {ms}.{hint}"
            )));
        }
        Ok(Duration::from_millis(ms))
    }

    /// Builds the sandboxed, credential-scrubbed command in its own process group.
    fn command(&self, ctx: &ToolContext, script: &str) -> Command {
        let (shell, shell_args) = shell_invocation(script);
        let (program, shell_args) = if let Some(sandbox) = &self.sandbox {
            sandbox.wrap(&shell, &shell_args)
        } else {
            (shell, shell_args)
        };
        let mut command = Command::new(program);
        crate::helpers::scrub_child_credentials(&mut command);
        command
            .args(shell_args)
            .current_dir(ctx.cwd())
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        #[cfg(unix)]
        crate::helpers::detach_from_terminal(&mut command);
        command
    }
}

/// Appends the non-empty streams to `content` under their labels.
fn push_streams(content: &mut String, stdout: &str, stderr: &str) {
    for (label, text) in [("stdout", stdout), ("stderr", stderr)] {
        if text.is_empty() {
            continue;
        }
        content.push_str(label);
        content.push_str(":\n");
        content.push_str(text);
        if !content.ends_with('\n') {
            content.push('\n');
        }
    }
}

fn timeout_output(
    command: &str,
    timeout: Duration,
    promotion_note: Option<&str>,
    stdout: &str,
    stderr: &str,
) -> ToolOutput {
    let ms = timeout.as_millis();
    let note = promotion_note
        .map(|note| format!(" (not promoted to background: {note})"))
        .unwrap_or_default();
    let mut content = format!("exit_code: 124\ncommand timed out after {ms} ms{note}\n");
    push_streams(&mut content, stdout, stderr);
    ToolOutput::error(content, format!("bash timeout ({ms} ms)")).with_ui(ToolUi::Bash {
        command: command.to_string(),
        exit_code: Some(124),
    })
}

fn exit_output(
    command: &str,
    status: &std::process::ExitStatus,
    abandoned_output: bool,
    stdout: &str,
    stderr: &str,
) -> ToolOutput {
    let code = exit_code(status);
    let minimized = minimize_command(command, stdout, stderr);
    let mut content = format!("exit_code: {code}\n");
    push_streams(&mut content, &minimized.stdout, &minimized.stderr);
    if let Some(hint) = shell_file_edit_hint(command) {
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
        let mut full = format!("exit_code: {code}\n");
        push_streams(&mut full, stdout, stderr);
        if let Some(note) = minimized.note() {
            output = output.with_trailer(note);
        }
        output = output.with_full(full);
    }
    output.with_ui(ToolUi::Bash {
        command: command.to_string(),
        exit_code: Some(code),
    })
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

/// Which pipe a streamed shell output chunk came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShellStreamKind {
    Stdout,
    Stderr,
}

/// One normalized chunk of `!` command output, sent while it runs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShellChunk {
    pub stream: ShellStreamKind,
    pub text: String,
    /// When true, `text` replaces the shell modal's live preview region rather
    /// than appending to scrollback.
    pub preview: bool,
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
    run_shell_foreground_inner(cwd, command, sandbox, cancel, None).await
}

/// Streaming variant of [`run_shell_foreground`]: sends normalized stdout and
/// stderr chunks as they arrive so the TUI can render output live.
pub async fn run_shell_foreground_stream(
    cwd: &std::path::Path,
    command: &str,
    sandbox: Option<&Sandbox>,
    cancel: CancellationToken,
    chunks: tokio::sync::mpsc::UnboundedSender<ShellChunk>,
) -> Result<ShellResult, String> {
    run_shell_foreground_inner(cwd, command, sandbox, cancel, Some(chunks)).await
}

/// Input/resize control messages for a PTY-backed `!` shell command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ShellPtyControl {
    Input(Vec<u8>),
    Resize { cols: u16, rows: u16 },
}

/// Options for [`run_shell_pty_stream`].
pub struct ShellPtyOptions {
    pub cols: u16,
    pub rows: u16,
    pub control: tokio::sync::mpsc::UnboundedReceiver<ShellPtyControl>,
}

/// Runs a shell command attached to a real PTY so interactive prompts can
/// read from stdin. Output is merged (stdout/stderr) and streamed through the
/// same line-based normalizer as the pipe runner; there is no VT grid yet.
pub async fn run_shell_pty_stream(
    cwd: &std::path::Path,
    command: &str,
    sandbox: Option<&Sandbox>,
    cancel: CancellationToken,
    mut options: ShellPtyOptions,
    chunks: tokio::sync::mpsc::UnboundedSender<ShellChunk>,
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
    let initial_cols = options.cols.max(1);
    let initial_rows = options.rows.max(1);
    let pty_system = native_pty_system();
    let pair = pty_system
        .openpty(PtySize {
            rows: initial_rows,
            cols: initial_cols,
            pixel_width: 0,
            pixel_height: 0,
        })
        .map_err(|error| format!("cannot open pty: {error}"))?;
    let mut cmd = CommandBuilder::new(&program);
    crate::helpers::scrub_child_credentials_builder(&mut cmd);
    cmd.args(&shell_args);
    cmd.cwd(cwd);
    let pwd = std::fs::canonicalize(cwd).unwrap_or_else(|_| cwd.to_path_buf());
    cmd.env("PWD", &pwd);
    if std::env::var("TERM").map_or(true, |value| value.is_empty() || value == "dumb") {
        cmd.env("TERM", "xterm-256color");
    }
    cmd.set_controlling_tty(true);
    let mut child = pair
        .slave
        .spawn_command(cmd)
        .map_err(|error| format!("cannot run command: {error}"))?;
    drop(pair.slave);
    let pid = child.process_id();
    let master = pair.master;
    let size = Arc::new(AtomicU32::new(pack_pty_size(initial_cols, initial_rows)));
    let capture = Arc::new(Mutex::new(BoundedCapture::new()));
    #[cfg_attr(unix, allow(unused_mut))]
    let (pty_tx, mut pty_rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
    let processor = PtyOutputProcessor::new(capture.clone(), chunks, pty_tx.clone(), size.clone());

    #[cfg(unix)]
    let (mut reader_task, mut writer_task) = {
        use std::os::fd::OwnedFd;
        let raw_fd = master
            .as_raw_fd()
            .ok_or_else(|| "pty master has no file descriptor".to_string())?;
        let read_fd =
            dup_nonblocking(raw_fd).map_err(|error| format!("pty dup failed: {error}"))?;
        let write_fd =
            dup_nonblocking(raw_fd).map_err(|error| format!("pty dup failed: {error}"))?;
        // SAFETY: `OwnedFd` owns the duplicated descriptor and we keep it
        // alive until the AsyncFd is dropped.
        let reader = unsafe { tokio::io::unix::AsyncFd::<OwnedFd>::register(read_fd) }
            .map_err(|error| format!("pty read registration failed: {error:?}"))?;
        let writer = unsafe { tokio::io::unix::AsyncFd::<OwnedFd>::register(write_fd) }
            .map_err(|error| format!("pty write registration failed: {error:?}"))?;
        (
            tokio::spawn(read_pty_unix(reader, processor)),
            tokio::spawn(write_pty_unix(writer, pty_rx)),
        )
    };

    #[cfg(not(unix))]
    let (mut reader_task, mut writer_task) = {
        use std::io::{Read, Write};
        let mut reader = master
            .try_clone_reader()
            .map_err(|error| format!("pty reader failed: {error}"))?;
        let writer = master
            .take_writer()
            .map_err(|error| format!("pty writer failed: {error}"))?;
        let mut reader_processor = processor;
        let reader_task = tokio::task::spawn_blocking(move || {
            let mut buffer = [0u8; 8192];
            loop {
                match reader.read(&mut buffer) {
                    Ok(0) | Err(_) => break,
                    Ok(read) => reader_processor.process(&buffer[..read], false),
                }
            }
            reader_processor.process(&[], true);
        });
        let writer_task = tokio::task::spawn_blocking(move || {
            let mut writer = writer;
            while let Some(bytes) = pty_rx.blocking_recv() {
                if writer.write_all(&bytes).is_err() {
                    break;
                }
                let _ = writer.flush();
            }
        });
        (reader_task, writer_task)
    };

    let mut cancelled = false;
    let mut kill_deadline: Option<tokio::time::Instant> = None;
    let mut status = None;
    let mut wait_error = None;
    let mut control_open = true;
    loop {
        tokio::select! {
            _ = cancel.cancelled(), if !cancelled => {
                cancelled = true;
                kill_deadline = Some(tokio::time::Instant::now() + Duration::from_secs(2));
                kill_group(pid);
                let _ = child.kill();
            }
            control = options.control.recv(), if control_open => {
                match control {
                    Some(ShellPtyControl::Input(bytes)) => {
                        if !bytes.is_empty() {
                            let _ = pty_tx.send(bytes);
                        }
                    }
                    Some(ShellPtyControl::Resize { cols, rows }) => {
                        let cols = cols.max(1);
                        let rows = rows.max(1);
                        let _ = master.resize(PtySize {
                            rows,
                            cols,
                            pixel_width: 0,
                            pixel_height: 0,
                        });
                        size.store(pack_pty_size(cols, rows), Ordering::Relaxed);
                    }
                    None => control_open = false,
                }
            }
            _ = tokio::time::sleep(Duration::from_millis(10)) => {
                match child.try_wait() {
                    Ok(Some(exit)) => {
                        status = Some(exit);
                        break;
                    }
                    Ok(None) => {
                        if kill_deadline.is_some_and(|deadline| tokio::time::Instant::now() >= deadline) {
                            break;
                        }
                    }
                    Err(error) => {
                        wait_error = Some(format!("shell wait failed: {error}"));
                        break;
                    }
                }
            }
        }
    }

    let drain = if cancelled {
        KILL_DRAIN
    } else {
        EXIT_STDIO_GRACE
    };
    if tokio::time::timeout(drain, &mut reader_task).await.is_err() {
        reader_task.abort();
    }
    drop(pty_tx);
    if tokio::time::timeout(Duration::from_millis(100), &mut writer_task)
        .await
        .is_err()
    {
        writer_task.abort();
    }
    if let Some(error) = wait_error {
        return Err(error);
    }
    let exit_code = if cancelled {
        None
    } else {
        status.map(|status| status.exit_code() as i32)
    };
    let raw = capture
        .lock()
        .map(|capture| capture.finish())
        .unwrap_or_default();
    let mut clean = String::new();
    let mut replies = Vec::new();
    let mut normalizer = StreamNormalizer::new();
    let packed = size.load(Ordering::Relaxed);
    let cols = (packed & 0xffff) as u16;
    let rows = (packed >> 16) as u16;
    normalizer.push_with_replies(&raw, true, &mut clean, &mut replies, cols, rows);
    let stdout = crate::jobs::cap_lines(
        &normalize_terminal_text(clean.trim_end()),
        SHELL_OUTPUT_LINES,
    );
    Ok(ShellResult {
        exit_code,
        stdout,
        stderr: String::new(),
        cancelled,
    })
}

fn pack_pty_size(cols: u16, rows: u16) -> u32 {
    (u32::from(rows) << 16) | u32::from(cols)
}

struct PtyOutputProcessor {
    normalizer: StreamNormalizer,
    capture: Arc<Mutex<BoundedCapture>>,
    chunks: tokio::sync::mpsc::UnboundedSender<ShellChunk>,
    replies: tokio::sync::mpsc::UnboundedSender<Vec<u8>>,
    size: Arc<AtomicU32>,
    last_preview: String,
}

impl PtyOutputProcessor {
    fn new(
        capture: Arc<Mutex<BoundedCapture>>,
        chunks: tokio::sync::mpsc::UnboundedSender<ShellChunk>,
        replies: tokio::sync::mpsc::UnboundedSender<Vec<u8>>,
        size: Arc<AtomicU32>,
    ) -> Self {
        Self {
            normalizer: StreamNormalizer::new(),
            capture,
            chunks,
            replies,
            size,
            last_preview: String::new(),
        }
    }

    fn process(&mut self, data: &[u8], flush: bool) {
        if !data.is_empty() {
            if let Ok(mut capture) = self.capture.lock() {
                capture.push(data);
            }
        }
        let packed = self.size.load(Ordering::Relaxed);
        let cols = (packed & 0xffff) as u16;
        let rows = (packed >> 16) as u16;
        let mut text = String::new();
        let mut replies = Vec::new();
        self.normalizer
            .push_with_replies(data, flush, &mut text, &mut replies, cols, rows);
        if !text.is_empty() {
            let _ = self.chunks.send(ShellChunk {
                stream: ShellStreamKind::Stdout,
                text,
                preview: false,
            });
        }
        let preview = self.normalizer.preview();
        if preview != self.last_preview {
            self.last_preview = preview.clone();
            let _ = self.chunks.send(ShellChunk {
                stream: ShellStreamKind::Stdout,
                text: preview,
                preview: true,
            });
        }
        if !replies.is_empty() {
            let _ = self.replies.send(replies);
        }
    }
}

#[cfg(unix)]
fn dup_nonblocking(fd: libc::c_int) -> std::io::Result<std::os::fd::OwnedFd> {
    use std::os::fd::{FromRawFd, OwnedFd};
    unsafe {
        let duplicate = libc::dup(fd);
        if duplicate < 0 {
            return Err(std::io::Error::last_os_error());
        }
        let fd_flags = libc::fcntl(duplicate, libc::F_GETFD);
        if fd_flags < 0 || libc::fcntl(duplicate, libc::F_SETFD, fd_flags | libc::FD_CLOEXEC) < 0 {
            let error = std::io::Error::last_os_error();
            libc::close(duplicate);
            return Err(error);
        }
        let status_flags = libc::fcntl(duplicate, libc::F_GETFL);
        if status_flags < 0
            || libc::fcntl(duplicate, libc::F_SETFL, status_flags | libc::O_NONBLOCK) < 0
        {
            let error = std::io::Error::last_os_error();
            libc::close(duplicate);
            return Err(error);
        }
        Ok(OwnedFd::from_raw_fd(duplicate))
    }
}

#[cfg(unix)]
async fn read_pty_unix(
    reader: tokio::io::unix::AsyncFd<std::os::fd::OwnedFd>,
    mut processor: PtyOutputProcessor,
) {
    use std::os::fd::AsRawFd;
    let mut buffer = [0u8; 8192];
    loop {
        let mut guard = match reader.readable().await {
            Ok(guard) => guard,
            Err(_) => break,
        };
        let read = match guard.try_io(|inner| {
            let count =
                unsafe { libc::read(inner.as_raw_fd(), buffer.as_mut_ptr().cast(), buffer.len()) };
            if count < 0 {
                let error = std::io::Error::last_os_error();
                if error.raw_os_error() == Some(libc::EIO) {
                    return Ok(0);
                }
                Err(error)
            } else {
                Ok(count as usize)
            }
        }) {
            Ok(Ok(count)) => count,
            Ok(Err(_)) => break,
            Err(_) => continue,
        };
        if read == 0 {
            break;
        }
        processor.process(&buffer[..read], false);
    }
    processor.process(&[], true);
}

#[cfg(unix)]
async fn write_pty_unix(
    writer: tokio::io::unix::AsyncFd<std::os::fd::OwnedFd>,
    mut rx: tokio::sync::mpsc::UnboundedReceiver<Vec<u8>>,
) {
    use std::os::fd::AsRawFd;
    while let Some(bytes) = rx.recv().await {
        let mut offset = 0;
        while offset < bytes.len() {
            let mut guard = match writer.writable().await {
                Ok(guard) => guard,
                Err(_) => return,
            };
            let written = match guard.try_io(|inner| {
                let count = unsafe {
                    libc::write(
                        inner.as_raw_fd(),
                        bytes[offset..].as_ptr().cast(),
                        bytes.len() - offset,
                    )
                };
                if count < 0 {
                    let error = std::io::Error::last_os_error();
                    if error.kind() == std::io::ErrorKind::WouldBlock {
                        Err(error)
                    } else if error.raw_os_error() == Some(libc::EIO) {
                        Ok(0)
                    } else {
                        Err(error)
                    }
                } else {
                    Ok(count as usize)
                }
            }) {
                Ok(Ok(count)) => count,
                Ok(Err(_)) => return,
                Err(_) => continue,
            };
            if written == 0 {
                return;
            }
            offset += written;
        }
    }
}

async fn run_shell_foreground_inner(
    cwd: &std::path::Path,
    command: &str,
    sandbox: Option<&Sandbox>,
    cancel: CancellationToken,
    chunks: Option<tokio::sync::mpsc::UnboundedSender<ShellChunk>>,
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
    crate::helpers::scrub_child_credentials(&mut process);
    let pwd = std::fs::canonicalize(cwd).unwrap_or_else(|_| cwd.to_path_buf());
    process
        .args(shell_args)
        .current_dir(cwd)
        .env("PWD", pwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    #[cfg(unix)]
    crate::helpers::detach_from_terminal(&mut process);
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
    let (stdout_stream, stderr_stream) = match chunks {
        Some(tx) => (
            Some((ShellStreamKind::Stdout, tx.clone())),
            Some((ShellStreamKind::Stderr, tx)),
        ),
        None => (None, None),
    };
    let mut stdout_task = tokio::spawn(read_pipe(
        stdout_pipe,
        stdout_capture.clone(),
        activity_tx.clone(),
        stdout_stream,
        None,
        None,
    ));
    let mut stderr_task = tokio::spawn(read_pipe(
        stderr_pipe,
        stderr_capture.clone(),
        activity_tx,
        stderr_stream,
        None,
        None,
    ));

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
    stream: Option<(
        ShellStreamKind,
        tokio::sync::mpsc::UnboundedSender<ShellChunk>,
    )>,
    combined: Option<Arc<Mutex<BoundedCapture>>>,
    progress: Option<ToolProgress>,
) {
    let mut buffer = [0u8; 8192];
    let mut normalizer = StreamNormalizer::new();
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
                if stream.is_some() || progress.is_some() {
                    let mut text = String::new();
                    normalizer.push(&buffer[..read], false, &mut text);
                    if !text.is_empty() {
                        if let Some((kind, tx)) = &stream {
                            let _ = tx.send(ShellChunk {
                                stream: *kind,
                                text: text.clone(),
                                preview: false,
                            });
                        }
                        if let Some(progress) = &progress {
                            progress(&text);
                        }
                    }
                }
                let _ = activity.try_send(());
            }
        }
    }
    if stream.is_some() || progress.is_some() {
        let mut text = String::new();
        normalizer.push(&[], true, &mut text);
        if !text.is_empty() {
            if let Some((kind, tx)) = &stream {
                let _ = tx.send(ShellChunk {
                    stream: *kind,
                    text: text.clone(),
                    preview: false,
                });
            }
            if let Some(progress) = &progress {
                progress(&text);
            }
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum AnsiState {
    Normal,
    Esc,
    EscCharset,
    Csi,
    Osc,
    OscEsc,
    StringData,
    StringEsc,
}

/// Small line-oriented screen model for the subset of terminal output the
/// shell modal needs to render cleanly. It tracks cursor movement and erase
/// sequences so synchronized redraws (for example Homebrew's multi-line
/// download progress) overwrite pending rows instead of accumulating as
/// repeated lines and blank lines.
struct LineScreen {
    lines: Vec<Vec<char>>,
    cursor_row: usize,
    cursor_col: usize,
    sync_update: bool,
}

impl LineScreen {
    fn new() -> Self {
        Self {
            lines: vec![Vec::new()],
            cursor_row: 0,
            cursor_col: 0,
            sync_update: false,
        }
    }

    fn ensure_row(&mut self, row: usize) {
        if self.lines.len() <= row {
            self.lines.resize_with(row + 1, Vec::new);
        }
    }

    fn write_char(&mut self, ch: char) {
        self.ensure_row(self.cursor_row);
        let line = &mut self.lines[self.cursor_row];
        if self.cursor_col > line.len() {
            line.resize(self.cursor_col, ' ');
        }
        if self.cursor_col == line.len() {
            line.push(ch);
        } else {
            line[self.cursor_col] = ch;
        }
        self.cursor_col += 1;
    }

    fn newline(&mut self, out: &mut String) {
        self.cursor_row += 1;
        self.cursor_col = 0;
        self.ensure_row(self.cursor_row);
        if !self.sync_update {
            self.commit_above_cursor(out);
        }
    }

    fn carriage_return(&mut self) {
        self.cursor_col = 0;
    }

    fn backspace(&mut self) {
        self.cursor_col = self.cursor_col.saturating_sub(1);
    }

    fn commit_above_cursor(&mut self, out: &mut String) {
        let count = self.cursor_row.min(self.lines.len());
        if count == 0 {
            return;
        }
        for line in self.lines.drain(..count) {
            out.extend(line);
            out.push('\n');
        }
        self.cursor_row -= count;
    }

    fn finish(&mut self, out: &mut String) {
        self.commit_above_cursor(out);
        while self.lines.last().is_some_and(Vec::is_empty) {
            self.lines.pop();
        }
        for line in self.lines.drain(..) {
            out.extend(line);
            out.push('\n');
        }
        self.lines.push(Vec::new());
        self.cursor_row = 0;
        self.cursor_col = 0;
        self.sync_update = false;
    }

    fn preview(&self) -> String {
        let end = self
            .lines
            .iter()
            .rposition(|line| !line.is_empty())
            .map(|index| index + 1)
            .unwrap_or(0);
        let mut out = String::new();
        for (index, line) in self.lines[..end].iter().enumerate() {
            if index > 0 {
                out.push('\n');
            }
            out.extend(line.iter());
        }
        out
    }

    fn erase_in_line(&mut self, mode: usize) {
        self.ensure_row(self.cursor_row);
        let line = &mut self.lines[self.cursor_row];
        match mode {
            0 => {
                if self.cursor_col < line.len() {
                    line.truncate(self.cursor_col);
                }
            }
            1 => {
                let end = (self.cursor_col + 1).min(line.len());
                for cell in &mut line[..end] {
                    *cell = ' ';
                }
            }
            2 => line.clear(),
            _ => {}
        }
    }

    fn erase_in_display(&mut self, mode: usize) {
        match mode {
            0 => {
                self.ensure_row(self.cursor_row);
                if self.cursor_col < self.lines[self.cursor_row].len() {
                    self.lines[self.cursor_row].truncate(self.cursor_col);
                }
                self.lines.truncate(self.cursor_row + 1);
            }
            1 => {
                self.ensure_row(self.cursor_row);
                for line in &mut self.lines[..self.cursor_row] {
                    line.clear();
                }
                let end = (self.cursor_col + 1).min(self.lines[self.cursor_row].len());
                for cell in &mut self.lines[self.cursor_row][..end] {
                    *cell = ' ';
                }
            }
            2 => {
                self.lines.clear();
                self.lines.push(Vec::new());
                self.cursor_row = 0;
                self.cursor_col = 0;
            }
            _ => {}
        }
    }

    fn csi(&mut self, body: &str, final_byte: char, out: &mut String) {
        if body.starts_with('?') {
            if body == "?2026" {
                match final_byte {
                    'h' => self.sync_update = true,
                    'l' => {
                        self.sync_update = false;
                        self.commit_above_cursor(out);
                    }
                    _ => {}
                }
            }
            return;
        }
        let mut parts = body.split(';');
        let raw_first = parts.next().unwrap_or("");
        let first = parse_csi_num(raw_first, 1);
        match final_byte {
            'A' => {
                let count = first.max(1);
                self.cursor_row = self.cursor_row.saturating_sub(count);
            }
            'B' => {
                let count = first.max(1);
                self.cursor_row += count;
                self.ensure_row(self.cursor_row);
            }
            'C' => {
                let count = first.max(1);
                self.cursor_col += count;
            }
            'D' => {
                let count = first.max(1);
                self.cursor_col = self.cursor_col.saturating_sub(count);
            }
            'E' => {
                let count = first.max(1);
                self.cursor_row += count;
                self.cursor_col = 0;
                self.ensure_row(self.cursor_row);
            }
            'F' => {
                let count = first.max(1);
                self.cursor_row = self.cursor_row.saturating_sub(count);
                self.cursor_col = 0;
            }
            'G' => {
                self.cursor_col = first.saturating_sub(1);
            }
            'H' | 'f' => {
                let row = first.saturating_sub(1);
                let col = parse_csi_num(parts.next().unwrap_or(""), 1).saturating_sub(1);
                self.cursor_row = row;
                self.cursor_col = col;
                self.ensure_row(row);
            }
            'K' => self.erase_in_line(parse_csi_num(raw_first, 0)),
            'J' => self.erase_in_display(parse_csi_num(raw_first, 0)),
            'P' => {
                let count = first.max(1);
                self.ensure_row(self.cursor_row);
                let line = &mut self.lines[self.cursor_row];
                if self.cursor_col < line.len() {
                    let end = (self.cursor_col + count).min(line.len());
                    line.drain(self.cursor_col..end);
                }
            }
            'd' => {
                let row = first.saturating_sub(1);
                self.cursor_row = row;
                self.ensure_row(row);
            }
            _ => {}
        }
    }
}

fn parse_csi_num(value: &str, default: usize) -> usize {
    let digits: String = value.chars().take_while(char::is_ascii_digit).collect();
    if digits.is_empty() {
        default
    } else {
        digits.parse().unwrap_or(default)
    }
}

/// Incrementally strips ANSI CSI/OSC/DCS/SOS/PM/APC sequences from a byte
/// stream without splitting UTF-8 sequences or escape codes across read
/// chunks. Also answers the small set of terminal queries line-based TUIs
/// need (DSR, cursor position, window size, DEC mode queries).
struct StreamNormalizer {
    bytes: Vec<u8>,
    ansi: AnsiState,
    csi: String,
    pending_cr: bool,
    screen: LineScreen,
}

impl StreamNormalizer {
    fn new() -> Self {
        Self {
            bytes: Vec::new(),
            ansi: AnsiState::Normal,
            csi: String::new(),
            pending_cr: false,
            screen: LineScreen::new(),
        }
    }

    fn push(&mut self, data: &[u8], flush: bool, out: &mut String) {
        let mut replies = Vec::new();
        self.push_with_replies(data, flush, out, &mut replies, 80, 24);
    }

    fn preview(&self) -> String {
        self.screen.preview()
    }

    fn push_with_replies(
        &mut self,
        data: &[u8],
        flush: bool,
        out: &mut String,
        replies: &mut Vec<u8>,
        cols: u16,
        rows: u16,
    ) {
        self.bytes.extend_from_slice(data);
        while !self.bytes.is_empty() {
            let chunk = match std::str::from_utf8(&self.bytes) {
                Ok(text) => {
                    let text = text.to_string();
                    self.bytes.clear();
                    text
                }
                Err(error) => {
                    let valid = error.valid_up_to();
                    match error.error_len() {
                        Some(invalid) => {
                            let end = valid + invalid;
                            let text = String::from_utf8_lossy(&self.bytes[..end]).into_owned();
                            self.bytes.drain(..end);
                            text
                        }
                        None => {
                            if valid == 0 {
                                break;
                            }
                            let text = String::from_utf8_lossy(&self.bytes[..valid]).into_owned();
                            self.bytes.drain(..valid);
                            text
                        }
                    }
                }
            };
            self.filter(&chunk, out, replies, cols, rows);
        }
        if flush && !self.bytes.is_empty() {
            let text = String::from_utf8_lossy(&self.bytes).into_owned();
            self.bytes.clear();
            self.filter(&text, out, replies, cols, rows);
        }
        if flush {
            if self.pending_cr {
                self.screen.carriage_return();
                self.pending_cr = false;
            }
            self.screen.finish(out);
            self.ansi = AnsiState::Normal;
            self.csi.clear();
        }
    }

    fn filter(
        &mut self,
        text: &str,
        out: &mut String,
        replies: &mut Vec<u8>,
        cols: u16,
        rows: u16,
    ) {
        for ch in text.chars() {
            if self.pending_cr {
                self.pending_cr = false;
                if ch != '\n' {
                    self.screen.carriage_return();
                }
            }
            match self.ansi {
                AnsiState::Normal => match ch {
                    '\x1b' => self.ansi = AnsiState::Esc,
                    '\r' => self.pending_cr = true,
                    '\n' => self.screen.newline(out),
                    '\x08' => self.screen.backspace(),
                    _ => self.screen.write_char(ch),
                },
                AnsiState::Esc => match ch {
                    '[' => {
                        self.csi.clear();
                        self.ansi = AnsiState::Csi;
                    }
                    ']' => self.ansi = AnsiState::Osc,
                    'P' | 'X' | '^' | '_' => self.ansi = AnsiState::StringData,
                    '(' | ')' | '*' | '+' | '-' | '.' | '/' => {
                        self.ansi = AnsiState::EscCharset;
                    }
                    '\x1b' => {}
                    _ => self.ansi = AnsiState::Normal,
                },
                AnsiState::EscCharset => {
                    self.ansi = if ch == '\x1b' {
                        AnsiState::Esc
                    } else {
                        AnsiState::Normal
                    };
                }
                AnsiState::Csi => {
                    if ch == '\x1b' {
                        self.csi.clear();
                        self.ansi = AnsiState::Esc;
                    } else if ch == '\n' || ch == '\r' {
                        self.csi.clear();
                        self.ansi = AnsiState::Normal;
                        if ch == '\n' {
                            self.screen.newline(out);
                        } else {
                            self.pending_cr = true;
                        }
                    } else if ('@'..='~').contains(&ch) {
                        let body = std::mem::take(&mut self.csi);
                        self.ansi = AnsiState::Normal;
                        handle_csi(&body, ch, out, replies, cols, rows, &mut self.screen);
                    } else if (' '..='?').contains(&ch) {
                        if self.csi.len() < 64 {
                            self.csi.push(ch);
                        }
                    } else {
                        self.csi.clear();
                        self.ansi = AnsiState::Normal;
                    }
                }
                AnsiState::Osc => match ch {
                    '\x07' => self.ansi = AnsiState::Normal,
                    '\x1b' => self.ansi = AnsiState::OscEsc,
                    _ => {}
                },
                AnsiState::OscEsc => match ch {
                    '\\' => self.ansi = AnsiState::Normal,
                    '\x1b' => {}
                    _ => self.ansi = AnsiState::Osc,
                },
                AnsiState::StringData => {
                    if ch == '\x1b' {
                        self.ansi = AnsiState::StringEsc;
                    }
                }
                AnsiState::StringEsc => {
                    self.ansi = if ch == '\\' {
                        AnsiState::Normal
                    } else if ch == '\x1b' {
                        AnsiState::StringEsc
                    } else {
                        AnsiState::StringData
                    };
                }
            }
        }
    }
}

fn handle_csi(
    body: &str,
    final_byte: char,
    out: &mut String,
    replies: &mut Vec<u8>,
    cols: u16,
    rows: u16,
    screen: &mut LineScreen,
) {
    match final_byte {
        'n' => match body {
            "5" => replies.extend_from_slice(b"\x1b[0n"),
            "6" => replies.extend_from_slice(b"\x1b[1;1R"),
            _ => {}
        },
        't' if body == "18" => {
            let cols = cols.max(1);
            let rows = rows.max(1);
            replies.extend_from_slice(format!("\x1b[8;{rows};{cols}t").as_bytes());
        }
        'p' => {
            if let Some(mode) = body
                .strip_prefix('?')
                .and_then(|rest| rest.strip_suffix('$'))
            {
                if !mode.is_empty() && mode.bytes().all(|byte| byte.is_ascii_digit()) {
                    replies.extend_from_slice(format!("\x1b[?{mode};0$y").as_bytes());
                }
            }
        }
        _ => screen.csi(body, final_byte, out),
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
        // `detach_from_terminal` makes the child its own session and group
        // leader, so its pid is the process group id.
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
        // `.tcode` is protected agent metadata; project manifests are not.
        let refused = tool
            .preflight(&ctx, &json!({"command": "rm -rf .tcode/plans"}))
            .unwrap_err()
            .to_string();
        assert!(refused.contains("re-issue"), "{refused}");
        assert!(refused.contains("justification"), "{refused}");
        tool.preflight(
            &ctx,
            &json!({
                "command": "rm -rf .tcode/plans",
                "justification": "User asked to delete the obsolete entry file"
            }),
        )
        .unwrap();
        // Ordinary workspace files do not need a justification.
        tool.preflight(&ctx, &json!({"command": "rm -f src/main.rs"}))
            .unwrap();
        tool.preflight(&ctx, &json!({"command": "rm -f Cargo.toml"}))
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
    async fn foreground_command_streams_live_progress() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = ToolContext::new(dir.path(), &[]).unwrap();
        let chunks = Arc::new(Mutex::new(Vec::<String>::new()));
        let sink = Arc::clone(&chunks);
        let progress: ToolProgress = Arc::new(move |chunk: &str| {
            sink.lock().unwrap().push(chunk.to_string());
        });
        let out = BashTool::new(None)
            .execute_with_progress(
                &ctx,
                json!({"command": "printf 'live-one\\n'; sleep 0.25; printf 'live-two\\n'"}),
                CancellationToken::new(),
                Some(progress),
            )
            .await
            .unwrap();
        assert!(out.content.contains("live-one"), "{}", out.content);
        let joined = chunks.lock().unwrap().join("");
        assert!(joined.contains("live-one"), "{joined}");
        assert!(joined.contains("live-two"), "{joined}");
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

    #[cfg(unix)]
    #[tokio::test]
    async fn bash_child_cannot_open_the_tty() {
        let tool = BashTool::new(None);
        let ctx = ToolContext::new(std::env::temp_dir(), &[]).unwrap();
        let output = tool
            .execute(
                &ctx,
                json!({ "command": "if (exec 3</dev/tty) 2>/dev/null; then echo HAS_TTY; else echo NO_TTY; fi" }),
                CancellationToken::new(),
            )
            .await
            .unwrap();
        assert!(output.content.contains("NO_TTY"), "{}", output.content);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn foreground_shell_cannot_open_the_tty() {
        let result = run_shell_foreground(
            &std::env::temp_dir(),
            "if (exec 3</dev/tty) 2>/dev/null; then echo HAS_TTY; else echo NO_TTY; fi",
            None,
            CancellationToken::new(),
        )
        .await
        .unwrap();
        assert_eq!(result.stdout.trim(), "NO_TTY");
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
    async fn foreground_shell_streams_normalized_chunks() {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let result = run_shell_foreground_stream(
            &std::env::temp_dir(),
            "printf '\\033[31mred\\033[0m\\n'; echo err >&2; exit 2",
            None,
            CancellationToken::new(),
            tx,
        )
        .await
        .unwrap();
        let mut stdout = String::new();
        let mut stderr = String::new();
        while let Some(chunk) = rx.recv().await {
            match chunk.stream {
                ShellStreamKind::Stdout => stdout.push_str(&chunk.text),
                ShellStreamKind::Stderr => stderr.push_str(&chunk.text),
            }
        }
        assert_eq!(stdout, "red\n");
        assert!(stderr.contains("err"), "{stderr:?}");
        assert_eq!(result.exit_code, Some(2));
    }

    #[test]
    fn stream_normalizer_handles_split_utf8_and_escape_sequences() {
        let mut normalizer = StreamNormalizer::new();
        let mut out = String::new();
        let bytes = "h\u{e9}llo \x1b[31mred\x1b[0m\n".as_bytes();
        for byte in bytes {
            normalizer.push(std::slice::from_ref(byte), false, &mut out);
        }
        normalizer.push(&[], true, &mut out);
        assert_eq!(out, "h\u{e9}llo red\n");
    }

    #[test]
    fn stream_normalizer_normalizes_crlf_across_chunks() {
        let mut normalizer = StreamNormalizer::new();
        let mut out = String::new();
        normalizer.push(b"one\r", false, &mut out);
        normalizer.push(b"\ntwo\r\n", false, &mut out);
        normalizer.push(&[], true, &mut out);
        assert_eq!(out, "one\ntwo\n");
    }

    #[test]
    fn stream_normalizer_strips_osc_and_answers_terminal_queries() {
        let mut normalizer = StreamNormalizer::new();
        let mut out = String::new();
        let mut replies = Vec::new();
        let bytes = b"\x1b]0;title\x07ok\x1b[5n\x1b[18t\x1b[6n\x1b[?2026$p10%\r\x1b[2K20%\r";
        for byte in bytes {
            normalizer.push_with_replies(
                std::slice::from_ref(byte),
                false,
                &mut out,
                &mut replies,
                100,
                30,
            );
        }
        normalizer.push_with_replies(&[], true, &mut out, &mut replies, 100, 30);
        assert_eq!(out, "20%\n");
        assert_eq!(
            String::from_utf8(replies).unwrap(),
            "\x1b[0n\x1b[8;30;100t\x1b[1;1R\x1b[?2026;0$y"
        );
    }

    #[test]
    fn stream_normalizer_rewrites_synchronized_progress_frames() {
        let mut normalizer = StreamNormalizer::new();
        let mut out = String::new();
        let mut replies = Vec::new();
        let frame = |a: &str, b: &str, c: &str| {
            format!("\x1b[?2026h\rA {a}%\x1b[K\n\rB {b}%\x1b[K\n\rC {c}%\x1b[K\x1b[2F\x1b[?2026l")
        };
        normalizer.push_with_replies(
            frame("50", "10", "20").as_bytes(),
            false,
            &mut out,
            &mut replies,
            80,
            24,
        );
        assert!(out.is_empty(), "pending rows must not append: {out:?}");
        assert_eq!(normalizer.preview(), "A 50%\nB 10%\nC 20%");

        normalizer.push_with_replies(
            frame("100", "20", "30").as_bytes(),
            false,
            &mut out,
            &mut replies,
            80,
            24,
        );
        assert!(out.is_empty(), "redraw must replace pending rows: {out:?}");
        assert_eq!(normalizer.preview(), "A 100%\nB 20%\nC 30%");

        let finish_a = "\x1b[?2026h\rA 100%\x1b[K\n\rB 20%\x1b[K\n\rC 30%\x1b[K\x1b[1F\x1b[?2026l";
        normalizer.push_with_replies(finish_a.as_bytes(), false, &mut out, &mut replies, 80, 24);
        assert_eq!(out, "A 100%\n");
        assert_eq!(normalizer.preview(), "B 20%\nC 30%");

        let finish_b = "\x1b[?2026h\rB 100%\x1b[K\n\rC 40%\x1b[K\x1b[0G\x1b[?2026l";
        normalizer.push_with_replies(finish_b.as_bytes(), false, &mut out, &mut replies, 80, 24);
        assert_eq!(out, "A 100%\nB 100%\n");
        assert_eq!(normalizer.preview(), "C 40%");

        normalizer.push_with_replies(
            "\x1b[?2026h\rC 100%\x1b[K\n\x1b[?2026l".as_bytes(),
            true,
            &mut out,
            &mut replies,
            80,
            24,
        );
        assert_eq!(out, "A 100%\nB 100%\nC 100%\n");
        assert_eq!(normalizer.preview(), "");
        assert!(!out.contains("\n\n"), "blank lines leaked: {out:?}");
    }

    #[test]
    fn stream_normalizer_erase_line_does_not_add_blank_lines() {
        let mut normalizer = StreamNormalizer::new();
        let mut out = String::new();
        let mut replies = Vec::new();
        normalizer.push_with_replies(b"\rhello\x1b[K\n", true, &mut out, &mut replies, 80, 24);
        assert_eq!(out, "hello\n");
    }

    #[cfg(unix)]
    async fn pty_run(
        command: &str,
        cols: u16,
        rows: u16,
    ) -> (
        tokio::sync::mpsc::UnboundedSender<ShellPtyControl>,
        tokio::sync::mpsc::UnboundedReceiver<ShellChunk>,
        tokio::task::JoinHandle<Result<ShellResult, String>>,
    ) {
        let (control_tx, control_rx) = tokio::sync::mpsc::unbounded_channel();
        let (chunk_tx, chunk_rx) = tokio::sync::mpsc::unbounded_channel();
        let command = command.to_string();
        let cwd = std::env::temp_dir();
        let handle = tokio::spawn(async move {
            run_shell_pty_stream(
                &cwd,
                &command,
                None,
                CancellationToken::new(),
                ShellPtyOptions {
                    cols,
                    rows,
                    control: control_rx,
                },
                chunk_tx,
            )
            .await
        });
        (control_tx, chunk_rx, handle)
    }

    #[cfg(unix)]
    async fn chunks_until(
        rx: &mut tokio::sync::mpsc::UnboundedReceiver<ShellChunk>,
        needle: &str,
    ) -> String {
        let mut output = String::new();
        loop {
            let chunk = tokio::time::timeout(Duration::from_secs(5), rx.recv())
                .await
                .expect("pty output timed out")
                .expect("pty output closed");
            output.push_str(&chunk.text);
            if output.contains(needle) {
                return output;
            }
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn pty_shell_reads_interactive_input_and_returns_output() {
        let (control, mut chunks, handle) =
            pty_run("printf 'Continue? '; read answer; echo got=$answer", 80, 24).await;
        let prompt = chunks_until(&mut chunks, "Continue?").await;
        assert!(prompt.contains("Continue?"), "{prompt:?}");
        control
            .send(ShellPtyControl::Input(b"y\r".to_vec()))
            .unwrap();
        let result = handle.await.unwrap().unwrap();
        assert_eq!(result.exit_code, Some(0));
        assert!(result.stdout.contains("got=y"), "{:?}", result.stdout);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn pty_shell_resize_updates_child_window_size() {
        let (control, mut chunks, handle) =
            pty_run("stty size; read line; stty size", 100, 30).await;
        let first = chunks_until(&mut chunks, "30 100").await;
        assert!(first.contains("30 100"), "{first:?}");
        control
            .send(ShellPtyControl::Resize {
                cols: 120,
                rows: 40,
            })
            .unwrap();
        control
            .send(ShellPtyControl::Input(b"ok\r".to_vec()))
            .unwrap();
        let result = handle.await.unwrap().unwrap();
        assert_eq!(result.exit_code, Some(0));
        assert!(result.stdout.contains("40 120"), "{:?}", result.stdout);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn pty_shell_rewrites_brew_style_progress_frames() {
        let command = r#"printf '\033[?2026h\rA 50%%\033[K\n\rB 10%%\033[K\033[1F\033[?2026l'; sleep 0.02; printf '\033[?2026h\rA 100%%\033[K\n\rB 20%%\033[K\033[0G\033[?2026l'; sleep 0.02; printf '\033[?2026h\rB 100%%\033[K\n\033[?2026l'"#;
        let (_control, mut chunks, handle) = pty_run(command, 80, 24).await;
        let result = handle.await.unwrap().unwrap();
        let mut output = String::new();
        let mut previews = Vec::new();
        while let Ok(chunk) = chunks.try_recv() {
            if chunk.preview {
                previews.push(chunk.text);
            } else {
                output.push_str(&chunk.text);
            }
        }
        assert_eq!(result.exit_code, Some(0));
        assert_eq!(result.stdout, "A 100%\nB 100%\n");
        assert!(output.contains("A 100%\nB 100%\n"), "{output:?}");
        assert!(
            previews.iter().any(|preview| preview == "A 50%\nB 10%"),
            "{previews:?}"
        );
        assert!(
            previews.iter().any(|preview| preview == "B 20%"),
            "{previews:?}"
        );
        assert_eq!(previews.last().map(String::as_str), Some(""));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn pty_shell_is_killed_on_cancel() {
        let (control_tx, control_rx) = tokio::sync::mpsc::unbounded_channel();
        let (chunk_tx, _chunk_rx) = tokio::sync::mpsc::unbounded_channel();
        let cancel = CancellationToken::new();
        let token = cancel.clone();
        let started = std::time::Instant::now();
        let cwd = std::env::temp_dir();
        let handle = tokio::spawn(async move {
            run_shell_pty_stream(
                &cwd,
                "sleep 30",
                None,
                token,
                ShellPtyOptions {
                    cols: 80,
                    rows: 24,
                    control: control_rx,
                },
                chunk_tx,
            )
            .await
        });
        tokio::time::sleep(Duration::from_millis(150)).await;
        cancel.cancel();
        let result = handle.await.unwrap().unwrap();
        drop(control_tx);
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
