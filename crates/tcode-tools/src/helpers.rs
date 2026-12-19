use serde::de::DeserializeOwned;
use serde_json::Value;
use similar::{ChangeTag, TextDiff};
use std::collections::HashMap;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex as StdMutex, OnceLock};
use tcode_core::{ToolContext, ToolError};
use tokio::sync::{Mutex as AsyncMutex, OwnedMutexGuard};

pub fn parse_args<T: DeserializeOwned>(args: Value) -> Result<T, ToolError> {
    serde_json::from_value(args)
        .map_err(|error| ToolError::Message(format!("invalid args: {error}")))
}

pub fn read_bytes(path: &Path) -> Result<Vec<u8>, ToolError> {
    fs::read(path).map_err(|error| ToolError::Message(format!("{}: {error}", path.display())))
}

pub fn is_binary(bytes: &[u8]) -> bool {
    bytes.iter().take(8192).any(|byte| *byte == 0)
}

pub fn lossy(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

/// Decodes file text for a tool that writes it back: invalid UTF-8 is refused
/// instead of being replaced with U+FFFD, which would corrupt the file.
pub fn utf8<'a>(bytes: &'a [u8], display: &str) -> Result<&'a str, ToolError> {
    std::str::from_utf8(bytes).map_err(|error| {
        ToolError::Message(format!(
            "{display} is not valid UTF-8 (byte {}); refusing to rewrite it",
            error.valid_up_to()
        ))
    })
}

/// Serialises read-modify-write cycles on one path across tool calls.
pub async fn lock_file(path: &Path) -> OwnedMutexGuard<()> {
    static LOCKS: OnceLock<StdMutex<HashMap<PathBuf, Arc<AsyncMutex<()>>>>> = OnceLock::new();
    let lock = {
        let mut locks = LOCKS
            .get_or_init(|| StdMutex::new(HashMap::new()))
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        locks
            .entry(path.to_path_buf())
            .or_insert_with(|| Arc::new(AsyncMutex::new(())))
            .clone()
    };
    lock.lock_owned().await
}

pub fn write_atomic(path: &Path, bytes: &[u8]) -> Result<(), ToolError> {
    let parent = path
        .parent()
        .ok_or_else(|| ToolError::Message("path has no parent".to_string()))?;
    if !parent.exists() {
        return Err(ToolError::Message(format!(
            "parent directory does not exist: {}",
            parent.display()
        )));
    }
    let existing_permissions = fs::metadata(path).ok().map(|meta| meta.permissions());
    let tmp = parent.join(format!(
        ".tcode-tmp-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
    ));
    let result = (|| {
        let mut file = fs::File::create(&tmp)?;
        file.write_all(bytes)?;
        file.flush()?;
        if let Some(permissions) = existing_permissions {
            let _ = fs::set_permissions(&tmp, permissions);
        }
        fs::rename(&tmp, path)?;
        Ok::<(), std::io::Error>(())
    })();
    if let Err(error) = result {
        let _ = fs::remove_file(&tmp);
        return Err(ToolError::Message(format!("{}: {error}", path.display())));
    }
    Ok(())
}

/// Caps a body at a byte limit, cutting on a line boundary when possible.
///
/// Returns the body, the number of complete lines it still contains, and
/// whether anything was dropped. A single line wider than `max_bytes` is
/// shortened in place and reported as zero complete lines.
pub fn cap_body(text: &str, max_bytes: usize) -> (String, usize, bool) {
    if text.len() <= max_bytes {
        return (text.to_string(), text.lines().count(), false);
    }
    let mut end = max_bytes.min(text.len());
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    match text[..end].rfind('\n') {
        Some(newline) => {
            let out = text[..newline].to_string();
            let complete = out.lines().count();
            (out, complete, true)
        }
        None => (text[..end].to_string(), 0, true),
    }
}

fn line_count(count: usize) -> String {
    if count == 1 {
        "1 line".to_string()
    } else {
        format!("{count} lines")
    }
}

/// Formats a confirmation diff for tool output. Large rewrites return a one-line
/// summary instead of a multi-kilobyte diff: the model already knows the
/// content it sent, and long diffs only burn context.
pub fn format_change_diff(
    before: &str,
    after: &str,
    max_changed_lines: usize,
    max_bytes: usize,
) -> Option<String> {
    let diff = TextDiff::from_lines(before, after);
    let (removed, added) =
        diff.iter_all_changes()
            .fold((0usize, 0usize), |(removed, added), change| {
                match change.tag() {
                    ChangeTag::Delete => (removed + 1, added),
                    ChangeTag::Insert => (removed, added + 1),
                    ChangeTag::Equal => (removed, added),
                }
            });
    if removed == 0 && added == 0 {
        return None;
    }
    if removed + added > max_changed_lines {
        return Some(format!(
            "replaced {} with {} (diff omitted)",
            line_count(removed),
            line_count(added)
        ));
    }
    let unified = diff
        .unified_diff()
        .context_radius(3)
        .header("before", "after")
        .to_string();
    if unified.len() <= max_bytes {
        Some(unified)
    } else {
        Some(format!(
            "replaced {} with {} (diff omitted)",
            line_count(removed),
            line_count(added)
        ))
    }
}

pub fn truncate_chars(text: &str, max: usize) -> String {
    if text.len() <= max {
        return text.to_string();
    }
    let mut end = max;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…", &text[..end])
}

pub fn display_relative(ctx: &ToolContext, path: &Path) -> String {
    ctx.display_path(path)
}

pub fn ensure_within(ctx: &ToolContext, path: &Path) -> Result<PathBuf, ToolError> {
    let canonical = path
        .canonicalize()
        .map_err(|error| ToolError::PathDenied(format!("{}: {error}", path.display())))?;
    if !ctx.roots().iter().any(|root| canonical.starts_with(root)) {
        return Err(ToolError::PathDenied(format!(
            "{} is outside the workspace",
            canonical.display()
        )));
    }
    Ok(canonical)
}

/// Removes built-in provider and search credentials from a model-invoked
/// child process environment.
pub(crate) fn scrub_child_credentials(command: &mut tokio::process::Command) {
    for name in tcode_core::auth::CHILD_SCRUBBED_ENV_VARS {
        command.env_remove(name);
    }
}

/// Same environment scrub for portable-pty command builders.
pub(crate) fn scrub_child_credentials_builder(command: &mut portable_pty::CommandBuilder) {
    for name in tcode_core::auth::CHILD_SCRUBBED_ENV_VARS {
        command.env_remove(*name);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_binary() {
        assert!(is_binary(b"abc\0def"));
        assert!(!is_binary(b"abc def"));
    }

    #[test]
    fn cap_body_keeps_short_text_whole() {
        let (body, complete, truncated) = cap_body("a\nb\nc", 1024);
        assert_eq!(body, "a\nb\nc");
        assert_eq!(complete, 3);
        assert!(!truncated);
    }

    #[test]
    fn cap_body_cuts_on_line_boundaries() {
        let text = (0..200)
            .map(|index| format!("{index:04}{}", "x".repeat(39)))
            .collect::<Vec<_>>()
            .join("\n");
        let (body, complete, truncated) = cap_body(&text, 1024);
        assert!(truncated);
        assert!(body.len() <= 1024);
        assert_eq!(complete, body.lines().count());
        // No half line at the cut.
        assert!(body.lines().all(|line| line.len() == 43));
    }

    #[test]
    fn cap_body_reports_wide_single_line() {
        let text = "x".repeat(1034);
        let (body, complete, truncated) = cap_body(&text, 1024);
        assert!(truncated);
        assert_eq!(complete, 0);
        assert!(body.len() <= 1024);
    }

    #[test]
    fn utf8_refuses_invalid_bytes() {
        assert_eq!(utf8(b"abc", "f.txt").unwrap(), "abc");
        let error = utf8(b"a\xffb", "f.txt").unwrap_err().to_string();
        assert!(
            error.contains("f.txt is not valid UTF-8 (byte 1)"),
            "{error}"
        );
    }

    #[tokio::test]
    async fn lock_file_serialises_holders() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::time::Duration;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("f.txt");
        let active = Arc::new(AtomicUsize::new(0));
        let peak = Arc::new(AtomicUsize::new(0));
        let mut handles = Vec::new();
        for _ in 0..4 {
            let (path, active, peak) = (path.clone(), active.clone(), peak.clone());
            handles.push(tokio::spawn(async move {
                let _guard = lock_file(&path).await;
                let now = active.fetch_add(1, Ordering::SeqCst) + 1;
                peak.fetch_max(now, Ordering::SeqCst);
                tokio::time::sleep(Duration::from_millis(10)).await;
                active.fetch_sub(1, Ordering::SeqCst);
            }));
        }
        for handle in handles {
            handle.await.unwrap();
        }
        assert_eq!(peak.load(Ordering::SeqCst), 1);
    }
}
