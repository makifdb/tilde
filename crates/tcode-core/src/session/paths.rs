//! Session directory layout and file naming.

use super::*;

/// Environment variable that overrides the sessions root.
pub const SESSION_DIR_ENV: &str = "TCODE_SESSION_DIR";

/// Subdirectory that holds blob and undo storage for `--no-session` runs.
pub const SESSIONLESS_DIR: &str = "sessionless";

/// Root for sessionless blob/undo directories.
pub fn sessionless_root() -> PathBuf {
    sessions_root().join(SESSIONLESS_DIR)
}

/// Creates a fresh 0700 sessionless run directory under [`sessionless_root`].
pub fn new_sessionless_dir() -> std::io::Result<PathBuf> {
    crate::storage::new_private_dir(&sessionless_root(), "run")
}

/// Resolves the directory that holds one bucket per project.
///
/// `$TCODE_SESSION_DIR` wins; otherwise XDG data (`$XDG_DATA_HOME/tcode/sessions`,
/// then `~/.local/share/tcode/sessions`). `LOCALAPPDATA` and `USERPROFILE`
/// cover Windows when the XDG variables are absent.
pub fn sessions_root() -> PathBuf {
    let override_dir = env_path(SESSION_DIR_ENV);
    let data_home = env_path("XDG_DATA_HOME").or_else(|| env_path("LOCALAPPDATA"));
    let home = env_path("HOME").or_else(|| env_path("USERPROFILE"));
    sessions_root_from(override_dir, data_home, home)
        .unwrap_or_else(|| std::env::temp_dir().join("tcode").join("sessions"))
}

fn env_path(name: &str) -> Option<PathBuf> {
    std::env::var_os(name)
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
}

pub(super) fn sessions_root_from(
    override_dir: Option<PathBuf>,
    data_home: Option<PathBuf>,
    home: Option<PathBuf>,
) -> Option<PathBuf> {
    if let Some(dir) = override_dir {
        return Some(dir);
    }
    let base = data_home.or_else(|| home.map(|home| home.join(".local").join("share")))?;
    Some(base.join("tcode").join("sessions"))
}

/// The project bucket for `cwd`: `<slug>-<8 hex of canonical cwd>`.
///
/// The hash keeps same-named projects apart; canonicalization makes symlinked
/// paths share one bucket.
pub fn project_session_dir(cwd: &Path) -> PathBuf {
    sessions_root().join(project_dir_name(cwd))
}

pub(super) fn project_dir_name(cwd: &Path) -> String {
    let canonical = std::fs::canonicalize(cwd).unwrap_or_else(|_| cwd.to_path_buf());
    let name = canonical
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("project");
    let mut slug = String::with_capacity(name.len());
    for ch in name.chars() {
        if ch.is_ascii_alphanumeric() || ch == '-' || ch == '_' {
            slug.push(ch.to_ascii_lowercase());
        } else if !slug.ends_with('-') {
            slug.push('-');
        }
        if slug.len() >= 40 {
            break;
        }
    }
    let slug = slug.trim_matches('-');
    let slug = if slug.is_empty() { "project" } else { slug };
    let hash = blake3::hash(canonical.as_os_str().as_encoded_bytes());
    format!("{slug}-{}", &hash.to_hex().as_str()[..8])
}

/// The most recently modified session in the project bucket for `cwd`.
///
/// Used by `--continue`; in-progress sessions of other processes are included
/// on purpose, `Session::open` refuses to attach to a locked one.
pub fn latest_session(cwd: &Path) -> Option<PathBuf> {
    let dir = project_session_dir(cwd);
    let mut newest: Option<(SystemTime, PathBuf)> = None;
    for entry in std::fs::read_dir(&dir).ok()?.flatten() {
        let path = entry.path();
        if path.extension().and_then(|ext| ext.to_str()) != Some("jsonl") {
            continue;
        }
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        if !meta.is_file() || meta.len() <= EMPTY_SESSION_MAX_BYTES {
            continue;
        }
        let Ok(modified) = meta.modified() else {
            continue;
        };
        if newest
            .as_ref()
            .map(|(stamp, _)| modified > *stamp)
            .unwrap_or(true)
        {
            newest = Some((modified, path));
        }
    }
    newest.map(|(_, path)| path)
}

/// A fresh auto-save path inside the project bucket.
pub fn new_session_path(cwd: &Path) -> PathBuf {
    new_session_path_in(&project_session_dir(cwd))
}

/// A fresh timestamped session path inside `dir`.
pub fn new_session_path_in(dir: &Path) -> PathBuf {
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis();
    dir.join(format!("session-{stamp}.jsonl"))
}
