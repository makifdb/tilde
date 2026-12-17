//! Prompt history shared by every tcode workspace.
//!
//! One JSON-lines file under the per-user data root. Each record keeps the
//! prompt text, the workspace it was typed in and a unix timestamp. Reads are
//! tolerant: malformed lines are skipped and the newest entries win.

use serde::{Deserialize, Serialize};
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::storage;

pub const HISTORY_FILE: &str = "history.jsonl";

/// Size cap for the history file; older entries are dropped once it is reached.
pub const HISTORY_MAX_BYTES: u64 = 2 * 1024 * 1024;
/// Prompts longer than this stay in the session history but are not written to
/// disk, so one huge paste cannot flush every earlier entry.
pub const HISTORY_MAX_ENTRY_BYTES: usize = 32 * 1024;
/// Number of newest entries loaded into memory.
pub const HISTORY_LOAD_MAX: usize = 2000;

/// Rewrites keep the newest entries within this budget so consecutive appends
/// do not each trigger another rewrite.
const HISTORY_TRIM_BYTES: u64 = HISTORY_MAX_BYTES / 2;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HistoryEntry {
    #[serde(default)]
    pub ts: u64,
    pub cwd: String,
    pub text: String,
}

/// Path of the prompt history file: `$XDG_DATA_HOME/tcode/history.jsonl`.
pub fn history_path() -> PathBuf {
    storage::data_root().join(HISTORY_FILE)
}

/// Stable workspace key: the canonical path when it exists, the raw path
/// otherwise. Symlinked checkouts share one key.
pub fn project_key(cwd: &Path) -> String {
    let canonical = fs::canonicalize(cwd).unwrap_or_else(|_| cwd.to_path_buf());
    canonical.to_string_lossy().into_owned()
}

/// Reads persisted entries oldest first. Missing or unreadable files yield an
/// empty list; malformed lines are skipped.
pub fn load(path: &Path) -> Vec<HistoryEntry> {
    let Ok(contents) = fs::read_to_string(path) else {
        return Vec::new();
    };
    let mut entries: Vec<HistoryEntry> = contents
        .lines()
        .filter_map(|line| serde_json::from_str::<HistoryEntry>(line).ok())
        .filter(|entry| !entry.text.trim().is_empty())
        .collect();
    if entries.len() > HISTORY_LOAD_MAX {
        entries.drain(..entries.len() - HISTORY_LOAD_MAX);
    }
    entries
}

/// Appends one prompt typed in `cwd`, creating the file 0600 on first use.
pub fn append(path: &Path, cwd: &Path, text: &str) -> io::Result<()> {
    let text = text.trim();
    if text.is_empty() || text.len() > HISTORY_MAX_ENTRY_BYTES {
        return Ok(());
    }
    if let Some(parent) = path.parent() {
        storage::private_dir(parent)?;
    }
    let entry = HistoryEntry {
        ts: now_unix(),
        cwd: project_key(cwd),
        text: text.to_string(),
    };
    let mut line = serde_json::to_string(&entry).map_err(io::Error::other)?;
    line.push('\n');
    {
        let mut file = storage::open_private_append(path)?;
        file.write_all(line.as_bytes())?;
    }
    trim(path)
}

fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0)
}

/// Rewrites an oversized history file down to its newest entries.
fn trim(path: &Path) -> io::Result<()> {
    if fs::metadata(path)?.len() <= HISTORY_MAX_BYTES {
        return Ok(());
    }
    let contents = fs::read_to_string(path)?;
    let mut kept: Vec<&str> = Vec::new();
    let mut bytes = 0u64;
    for line in contents.lines().rev() {
        let line_bytes = line.len() as u64 + 1;
        if bytes + line_bytes > HISTORY_TRIM_BYTES {
            break;
        }
        kept.push(line);
        bytes += line_bytes;
    }
    kept.reverse();
    let mut rewritten = kept.join("\n");
    if !rewritten.is_empty() {
        rewritten.push('\n');
    }
    let tmp = path.with_extension(format!("jsonl.tmp-{}", storage::random_token()));
    let result = storage::write_private_new_file(&tmp, rewritten.as_bytes())
        .and_then(|_| fs::rename(&tmp, path));
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(label: &str) -> PathBuf {
        std::env::temp_dir().join(format!(
            "tcode-history-{label}-{}-{}",
            std::process::id(),
            storage::random_token()
        ))
    }

    #[test]
    fn append_and_load_roundtrip_per_workspace() {
        let dir = temp_dir("roundtrip");
        let path = dir.join(HISTORY_FILE);
        let first = temp_dir("proj-a");
        let second = temp_dir("proj-b");
        fs::create_dir_all(&first).unwrap();
        fs::create_dir_all(&second).unwrap();

        append(&path, &first, "first prompt").unwrap();
        append(&path, &second, "other project").unwrap();
        append(&path, &first, "  second prompt  ").unwrap();
        append(&path, &first, "   ").unwrap();

        let entries = load(&path);
        assert_eq!(entries.len(), 3);
        assert_eq!(entries[0].text, "first prompt");
        assert_eq!(entries[0].cwd, project_key(&first));
        assert_eq!(entries[1].cwd, project_key(&second));
        assert_eq!(entries[2].text, "second prompt");
        assert!(entries[2].ts > 0);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                fs::metadata(&path).unwrap().permissions().mode() & 0o777,
                0o600
            );
            assert_eq!(
                fs::metadata(&dir).unwrap().permissions().mode() & 0o777,
                0o700
            );
        }
        let _ = fs::remove_dir_all(&dir);
        let _ = fs::remove_dir_all(&first);
        let _ = fs::remove_dir_all(&second);
    }

    #[test]
    fn load_skips_malformed_lines_and_missing_files() {
        let dir = temp_dir("malformed");
        let path = dir.join(HISTORY_FILE);
        assert!(load(&path).is_empty());
        fs::create_dir_all(&dir).unwrap();
        let entry = serde_json::to_string(&HistoryEntry {
            ts: 1,
            cwd: "/tmp/proj".to_string(),
            text: "kept".to_string(),
        })
        .unwrap();
        fs::write(&path, format!("not json\n{entry}\n{{\"cwd\":\"/\"}}\n")).unwrap();
        let entries = load(&path);
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].text, "kept");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn append_skips_oversized_prompts() {
        let dir = temp_dir("oversized");
        let path = dir.join(HISTORY_FILE);
        let cwd = temp_dir("cwd");
        let huge = "x".repeat(HISTORY_MAX_ENTRY_BYTES + 1);
        append(&path, &cwd, &huge).unwrap();
        append(&path, &cwd, "small").unwrap();
        let entries = load(&path);
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].text, "small");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn append_trims_the_file_down_to_newest_entries() {
        let dir = temp_dir("trim");
        let path = dir.join(HISTORY_FILE);
        let cwd = temp_dir("cwd");
        let chunk = "x".repeat(HISTORY_MAX_ENTRY_BYTES - 64);
        let per_line = chunk.len() + 64;
        let needed = (HISTORY_MAX_BYTES as usize / per_line) + 4;
        for index in 0..needed {
            append(&path, &cwd, &format!("{index:04}{chunk}")).unwrap();
        }
        assert!(fs::metadata(&path).unwrap().len() <= HISTORY_MAX_BYTES);
        let entries = load(&path);
        assert!(entries.len() < needed);
        let newest = entries.last().unwrap();
        assert!(newest.text.starts_with(&format!("{:04}", needed - 1)));
        let oldest = entries.first().unwrap();
        assert!(!oldest.text.starts_with("0000"));
        let _ = fs::remove_dir_all(&dir);
    }
}
