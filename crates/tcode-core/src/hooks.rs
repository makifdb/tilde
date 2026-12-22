//! Deterministic lifecycle hooks.
//!
//! Hooks are shell commands configured in `config.toml` under `[hooks]`.
//! Each command receives one JSON object on stdin describing the event. A
//! non-zero exit status 2 or a JSON response with `"decision": "deny"` blocks
//! the action; other failures are reported as warnings and never crash the
//! agent. Output text is surfaced as a notice.

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;
use tokio::io::AsyncWriteExt;
use tokio::process::Command;
use tokio_util::sync::CancellationToken;

pub const HOOK_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_HOOK_OUTPUT: usize = 8 * 1024;
pub const HOOKS_DISABLE_ENV: &str = "TCODE_HOOKS_DISABLED";

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct HooksConfig {
    pub session_start: Vec<String>,
    pub user_prompt_submit: Vec<String>,
    pub pre_tool_use: Vec<String>,
    pub post_tool_use: Vec<String>,
    pub pre_compact: Vec<String>,
    pub post_compact: Vec<String>,
    pub run_end: Vec<String>,
}

impl HooksConfig {
    pub fn is_empty(&self) -> bool {
        self.session_start.is_empty()
            && self.user_prompt_submit.is_empty()
            && self.pre_tool_use.is_empty()
            && self.post_tool_use.is_empty()
            && self.pre_compact.is_empty()
            && self.post_compact.is_empty()
            && self.run_end.is_empty()
    }

    pub fn merge(&mut self, other: &HooksConfig) {
        self.session_start
            .extend(other.session_start.iter().cloned());
        self.user_prompt_submit
            .extend(other.user_prompt_submit.iter().cloned());
        self.pre_tool_use.extend(other.pre_tool_use.iter().cloned());
        self.post_tool_use
            .extend(other.post_tool_use.iter().cloned());
        self.pre_compact.extend(other.pre_compact.iter().cloned());
        self.post_compact.extend(other.post_compact.iter().cloned());
        self.run_end.extend(other.run_end.iter().cloned());
    }

    pub fn commands(&self, event: HookEvent) -> &[String] {
        match event {
            HookEvent::SessionStart => &self.session_start,
            HookEvent::UserPromptSubmit => &self.user_prompt_submit,
            HookEvent::PreToolUse => &self.pre_tool_use,
            HookEvent::PostToolUse => &self.post_tool_use,
            HookEvent::PreCompact => &self.pre_compact,
            HookEvent::PostCompact => &self.post_compact,
            HookEvent::RunEnd => &self.run_end,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HookEvent {
    SessionStart,
    UserPromptSubmit,
    PreToolUse,
    PostToolUse,
    PreCompact,
    PostCompact,
    RunEnd,
}

impl HookEvent {
    pub fn label(self) -> &'static str {
        match self {
            Self::SessionStart => "session_start",
            Self::UserPromptSubmit => "user_prompt_submit",
            Self::PreToolUse => "pre_tool_use",
            Self::PostToolUse => "post_tool_use",
            Self::PreCompact => "pre_compact",
            Self::PostCompact => "post_compact",
            Self::RunEnd => "run_end",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct HookOutcome {
    /// Blocking reason when a hook denied the action.
    pub denied: Option<String>,
    /// Text output and non-blocking warnings, in command order.
    pub messages: Vec<String>,
}

impl HookOutcome {
    pub fn is_allowed(&self) -> bool {
        self.denied.is_none()
    }

    pub fn push_message(&mut self, message: impl Into<String>) {
        let message = message.into();
        let message = message.trim();
        if !message.is_empty() {
            let truncated: String = message.chars().take(2000).collect();
            self.messages.push(truncated);
        }
    }
}

fn hooks_disabled() -> bool {
    std::env::var(HOOKS_DISABLE_ENV).is_ok_and(|value| {
        matches!(
            value.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "yes" | "on"
        )
    })
}

/// Runs every configured command for `event` in order. Empty config returns
/// an allowed, message-free outcome without spawning anything.
pub async fn run_hooks(
    config: &HooksConfig,
    event: HookEvent,
    payload: Value,
    cwd: &Path,
    cancel: &CancellationToken,
) -> HookOutcome {
    let commands = config.commands(event);
    if commands.is_empty() || hooks_disabled() {
        return HookOutcome::default();
    }
    let mut outcome = HookOutcome::default();
    let input = json!({
        "event": event.label(),
        "cwd": cwd.to_string_lossy(),
        "payload": payload,
    })
    .to_string();
    for command in commands {
        if cancel.is_cancelled() {
            break;
        }
        match run_one(command, event, &input, cwd, cancel).await {
            Ok(CommandResult {
                status,
                stdout,
                stderr,
            }) => {
                let parsed = parse_hook_output(&stdout);
                if parsed.deny.is_some()
                    || parsed.decision == Some("deny".to_string())
                    || status == Some(2)
                {
                    let reason = parsed
                        .deny
                        .or(parsed.reason)
                        .filter(|reason| !reason.trim().is_empty())
                        .or_else(|| {
                            let text = stderr.trim();
                            (!text.is_empty()).then(|| text.to_string())
                        })
                        .or_else(|| {
                            let text = stdout.trim();
                            (!text.is_empty()).then(|| text.to_string())
                        })
                        .unwrap_or_else(|| format!("{} hook denied the action", event.label()));
                    outcome.denied = Some(truncate(&reason, 500));
                    break;
                }
                if let Some(message) = parsed.message {
                    outcome.push_message(message);
                }
                let status_code = status.unwrap_or(0);
                if status_code != 0 {
                    let detail = if stderr.trim().is_empty() {
                        stdout.trim().to_string()
                    } else {
                        stderr.trim().to_string()
                    };
                    outcome.push_message(format!(
                        "hook exited {status_code}: {}",
                        truncate(&detail, 400)
                    ));
                }
            }
            Err(error) => outcome.push_message(format!("hook failed: {error}")),
        }
    }
    outcome
}

struct CommandResult {
    status: Option<i32>,
    stdout: String,
    stderr: String,
}

#[derive(Default)]
struct ParsedHook {
    decision: Option<String>,
    deny: Option<String>,
    reason: Option<String>,
    message: Option<String>,
}

fn parse_hook_output(stdout: &str) -> ParsedHook {
    let trimmed = stdout.trim();
    if trimmed.is_empty() {
        return ParsedHook::default();
    }
    let Ok(value) = serde_json::from_str::<Value>(trimmed) else {
        return ParsedHook {
            message: Some(trimmed.to_string()),
            ..ParsedHook::default()
        };
    };
    let Some(object) = value.as_object() else {
        return ParsedHook {
            message: Some(trimmed.to_string()),
            ..ParsedHook::default()
        };
    };
    let text = |key: &str| object.get(key).and_then(Value::as_str).map(str::to_string);
    let decision = text("decision").or_else(|| {
        object
            .get("hookSpecificOutput")
            .and_then(|value| value.get("permissionDecision"))
            .and_then(Value::as_str)
            .map(str::to_string)
    });
    let deny = match decision.as_deref() {
        Some("deny") | Some("block") => Some(
            text("reason")
                .or_else(|| text("message"))
                .unwrap_or_else(|| "policy denied".to_string()),
        ),
        _ => None,
    };
    let message = text("message").or_else(|| {
        object
            .get("hookSpecificOutput")
            .and_then(|value| value.get("additionalContext"))
            .and_then(Value::as_str)
            .map(str::to_string)
    });
    ParsedHook {
        decision,
        deny,
        reason: text("reason"),
        message: message.or_else(|| text("output")),
    }
}

async fn run_one(
    command: &str,
    event: HookEvent,
    input: &str,
    cwd: &Path,
    cancel: &CancellationToken,
) -> Result<CommandResult, String> {
    let command = command.trim();
    if command.is_empty() {
        return Ok(CommandResult {
            status: Some(0),
            stdout: String::new(),
            stderr: String::new(),
        });
    }
    #[cfg(windows)]
    let mut child_command = {
        let mut builder = Command::new("cmd");
        builder.args(["/C", command]);
        builder
    };
    #[cfg(not(windows))]
    let mut child_command = {
        let mut builder = Command::new("sh");
        builder.args(["-c", command]);
        builder
    };
    child_command
        .current_dir(cwd)
        .env("TCODE_HOOK_EVENT", event.label())
        .env("TCODE_HOOK_CWD", cwd)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let mut child = child_command
        .spawn()
        .map_err(|error| format!("cannot spawn hook: {error}"))?;
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(input.as_bytes()).await;
        let _ = stdin.write_all(b"\n").await;
        let _ = stdin.shutdown().await;
    }
    let stdout_pipe = child.stdout.take();
    let stderr_pipe = child.stderr.take();
    let stdout_task = tokio::spawn(async move {
        let mut buffer = Vec::new();
        if let Some(mut pipe) = stdout_pipe {
            use tokio::io::AsyncReadExt;
            let _ = pipe.read_to_end(&mut buffer).await;
        }
        buffer
    });
    let stderr_task = tokio::spawn(async move {
        let mut buffer = Vec::new();
        if let Some(mut pipe) = stderr_pipe {
            use tokio::io::AsyncReadExt;
            let _ = pipe.read_to_end(&mut buffer).await;
        }
        buffer
    });
    let status = tokio::select! {
        _ = cancel.cancelled() => {
            let _ = child.kill().await;
            let _ = child.wait().await;
            stdout_task.abort();
            stderr_task.abort();
            return Err("cancelled".to_string());
        }
        result = tokio::time::timeout(HOOK_TIMEOUT, child.wait()) => {
            match result {
                Err(_) => {
                    let _ = child.kill().await;
                    let _ = child.wait().await;
                    stdout_task.abort();
                    stderr_task.abort();
                    return Err(format!("timed out after {}s", HOOK_TIMEOUT.as_secs()));
                }
                Ok(Err(error)) => return Err(format!("wait failed: {error}")),
                Ok(Ok(status)) => status,
            }
        }
    };
    let stdout = tokio::time::timeout(Duration::from_millis(200), stdout_task)
        .await
        .ok()
        .and_then(Result::ok)
        .unwrap_or_default();
    let stderr = tokio::time::timeout(Duration::from_millis(200), stderr_task)
        .await
        .ok()
        .and_then(Result::ok)
        .unwrap_or_default();
    Ok(CommandResult {
        status: status.code(),
        stdout: truncate(&String::from_utf8_lossy(&stdout), MAX_HOOK_OUTPUT),
        stderr: truncate(&String::from_utf8_lossy(&stderr), MAX_HOOK_OUTPUT),
    })
}

fn truncate(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_string();
    }
    text.chars().take(max).collect::<String>() + "…"
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_decision_json_and_plain_messages() {
        let parsed = parse_hook_output(r#"{"decision":"deny","reason":"no writes"}"#);
        assert_eq!(parsed.deny.as_deref(), Some("no writes"));
        let parsed = parse_hook_output(r#"{"decision":"allow","message":"ok"}"#);
        assert!(parsed.deny.is_none());
        assert_eq!(parsed.message.as_deref(), Some("ok"));
        let parsed = parse_hook_output("plain text");
        assert_eq!(parsed.message.as_deref(), Some("plain text"));
    }

    #[test]
    fn compaction_hooks_are_configured_and_merged() {
        let mut config = HooksConfig {
            pre_compact: vec!["echo pre".to_string()],
            ..HooksConfig::default()
        };
        assert!(!config.is_empty());
        config.merge(&HooksConfig {
            post_compact: vec!["echo post".to_string()],
            ..HooksConfig::default()
        });
        assert_eq!(config.commands(HookEvent::PreCompact), ["echo pre"]);
        assert_eq!(config.commands(HookEvent::PostCompact), ["echo post"]);
        assert_eq!(HookEvent::PreCompact.label(), "pre_compact");
        assert_eq!(HookEvent::PostCompact.label(), "post_compact");
    }

    #[tokio::test]
    async fn empty_hooks_and_disabled_env_are_noops() {
        let cwd = std::env::temp_dir();
        let outcome = run_hooks(
            &HooksConfig::default(),
            HookEvent::PreToolUse,
            serde_json::json!({}),
            &cwd,
            &CancellationToken::new(),
        )
        .await;
        assert!(outcome.is_allowed());
        assert!(outcome.messages.is_empty());
    }
}
