//! Structured JSON-lines diagnostics.
//!
//! Logging is opt-in: nothing is written until the CLI initializes a sink.
//! Records are one JSON object per line with a timestamp, level, component
//! and message. Callers are responsible for keeping secrets out of fields.

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::fs::OpenOptions;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

pub const LOG_LEVEL_ENV: &str = "TCODE_LOG_LEVEL";
pub const LOG_FILE_ENV: &str = "TCODE_LOG_FILE";

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LogLevel {
    Error,
    Warn,
    Info,
    Debug,
}

impl LogLevel {
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "error" => Some(Self::Error),
            "warn" | "warning" => Some(Self::Warn),
            "info" => Some(Self::Info),
            "debug" | "trace" => Some(Self::Debug),
            "off" | "none" | "silent" => None,
            _ => None,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Error => "error",
            Self::Warn => "warn",
            Self::Info => "info",
            Self::Debug => "debug",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LogStatus {
    pub enabled: bool,
    pub level: Option<LogLevel>,
    pub path: Option<PathBuf>,
    pub stderr: bool,
}

struct LogSink {
    path: Option<PathBuf>,
    level: LogLevel,
    stderr: bool,
}

static LOGGER: OnceLock<Mutex<Option<LogSink>>> = OnceLock::new();

fn sink() -> &'static Mutex<Option<LogSink>> {
    LOGGER.get_or_init(|| Mutex::new(None))
}

pub fn default_log_path() -> Option<PathBuf> {
    if let Some(base) = std::env::var_os("XDG_STATE_HOME").filter(|value| !value.is_empty()) {
        return Some(PathBuf::from(base).join("tcode").join("tcode.log"));
    }
    let home = std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .filter(|value| !value.is_empty())?;
    Some(
        PathBuf::from(home)
            .join(".local")
            .join("state")
            .join("tcode")
            .join("tcode.log"),
    )
}

/// Initializes the process logger from CLI flags and environment.
///
/// `verbose` selects debug logging when no explicit level is configured.
/// An empty level string or "off" disables logging. Returns the effective
/// status so callers can report it in `/doctor`.
pub fn init(
    verbose: bool,
    path_override: Option<PathBuf>,
    level_override: Option<&str>,
) -> LogStatus {
    let env_level = std::env::var(LOG_LEVEL_ENV).ok();
    let level = level_override
        .map(str::to_string)
        .or(env_level)
        .or_else(|| verbose.then(|| "debug".to_string()));
    let level = match level {
        None => return status(),
        Some(value) => LogLevel::parse(&value),
    };
    let path = path_override
        .or_else(|| {
            std::env::var_os(LOG_FILE_ENV)
                .filter(|value| !value.is_empty())
                .map(PathBuf::from)
        })
        .or_else(default_log_path);
    let stderr = std::env::var("TCODE_LOG_STDERR").is_ok_and(|value| {
        matches!(
            value.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "yes" | "on"
        )
    });
    let Some(level) = level else {
        *sink().lock().unwrap_or_else(|poison| poison.into_inner()) = None;
        return status();
    };
    if let Some(path) = path.as_deref() {
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700));
            }
        }
    }
    *sink().lock().unwrap_or_else(|poison| poison.into_inner()) = Some(LogSink {
        path,
        level,
        stderr,
    });
    status()
}

pub fn status() -> LogStatus {
    let guard = sink().lock().unwrap_or_else(|poison| poison.into_inner());
    match guard.as_ref() {
        Some(sink) => LogStatus {
            enabled: true,
            level: Some(sink.level),
            path: sink.path.clone(),
            stderr: sink.stderr,
        },
        None => LogStatus {
            enabled: false,
            level: None,
            path: None,
            stderr: false,
        },
    }
}

pub fn is_enabled(level: LogLevel) -> bool {
    let guard = sink().lock().unwrap_or_else(|poison| poison.into_inner());
    guard.as_ref().is_some_and(|sink| level <= sink.level)
}

/// Appends one structured record. Never panics and never propagates I/O errors.
pub fn log_event(level: LogLevel, component: &str, message: &str, fields: Value) {
    let now_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or(0);
    let record = serde_json::json!({
        "ts_ms": now_ms,
        "pid": std::process::id(),
        "level": level.label(),
        "component": component,
        "message": message,
        "fields": fields,
    });
    let line = record.to_string();
    let mut guard = sink().lock().unwrap_or_else(|poison| poison.into_inner());
    let Some(sink) = guard.as_mut() else {
        return;
    };
    if level > sink.level {
        return;
    }
    if let Some(path) = sink.path.as_deref() {
        append_line(path, &line);
    }
    if sink.stderr {
        eprintln!("[{}/{}] {message}", level.label(), component);
    }
}

fn append_line(path: &Path, line: &str) {
    let mut options = OpenOptions::new();
    options.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    if let Ok(mut file) = options.open(path) {
        let _ = file.write_all(line.as_bytes());
        let _ = file.write_all(b"\n");
    }
}

pub fn debug(component: &str, message: &str, fields: Value) {
    if is_enabled(LogLevel::Debug) {
        log_event(LogLevel::Debug, component, message, fields);
    }
}

pub fn info(component: &str, message: &str, fields: Value) {
    if is_enabled(LogLevel::Info) {
        log_event(LogLevel::Info, component, message, fields);
    }
}

pub fn warn(component: &str, message: &str, fields: Value) {
    if is_enabled(LogLevel::Warn) {
        log_event(LogLevel::Warn, component, message, fields);
    }
}

pub fn error(component: &str, message: &str, fields: Value) {
    if is_enabled(LogLevel::Error) {
        log_event(LogLevel::Error, component, message, fields);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn writes_json_lines_and_filters_levels() {
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let path =
            std::env::temp_dir().join(format!("tcode-log-{}-{stamp}.jsonl", std::process::id()));
        let status = init(false, Some(path.clone()), Some("info"));
        assert!(status.enabled);
        assert_eq!(status.level, Some(LogLevel::Info));
        info("agent", "hello", serde_json::json!({"turn": 1}));
        debug("agent", "hidden", Value::Null);
        warn("tools", "careful", serde_json::json!({"tool": "bash"}));
        let text = std::fs::read_to_string(&path).unwrap();
        let lines: Vec<Value> = text
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0]["level"], "info");
        assert_eq!(lines[0]["fields"]["turn"], 1);
        assert_eq!(lines[1]["component"], "tools");
        // Disable again for other tests in this process.
        init(false, None, Some("off"));
        let _ = std::fs::remove_file(path);
    }
}
