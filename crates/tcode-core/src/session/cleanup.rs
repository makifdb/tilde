//! Session removal and garbage collection across project buckets.

use super::*;

/// Removes a session log and its rebuildable sidecar index.
///
/// Missing files are ignored; the first removal error, if any, is returned.
pub fn remove_session_files(path: &Path) -> std::io::Result<()> {
    let mut first_error = None;
    #[cfg(not(windows))]
    let targets = [path.to_path_buf(), sidecar_path(path)];
    #[cfg(windows)]
    let targets = [
        path.to_path_buf(),
        sidecar_path(path),
        path.with_extension("lock"),
    ];
    for file in targets {
        match std::fs::remove_file(&file) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                first_error.get_or_insert(error);
            }
        }
    }
    match first_error {
        Some(error) => Err(error),
        None => Ok(()),
    }
}

/// Deletes a session log plus its derived sidecar, blob store, and undo snapshots.
///
/// Refuses to remove a session currently held open by another process.
pub fn remove_session(path: impl AsRef<Path>) -> std::io::Result<()> {
    let path = path.as_ref();
    if !path.exists() {
        return Ok(());
    }
    let lock = acquire_session_lock(path)?;
    drop(lock);
    remove_session_files(path)?;
    append_catalog_removal(path);
    let _ = std::fs::remove_dir_all(path.with_extension("blobs"));
    if let (Some(parent), Some(stem)) = (
        path.parent(),
        path.file_stem().and_then(|stem| stem.to_str()),
    ) {
        let prefix = format!("{stem}.undo-");
        if let Ok(entries) = std::fs::read_dir(parent) {
            for entry in entries.flatten() {
                if entry
                    .file_name()
                    .to_string_lossy()
                    .starts_with(prefix.as_str())
                {
                    let _ = std::fs::remove_dir_all(entry.path());
                }
            }
        }
    }
    Ok(())
}

/// Options for pruning saved session logs and unreferenced blobs.
#[derive(Debug, Clone, Copy)]
pub struct SessionCleanupOptions {
    /// Delete candidates; false is a dry run that only counts them.
    pub apply: bool,
    /// Delete any session whose log has not changed for this many days.
    pub max_age_days: u64,
    /// Delete message-less session logs older than this many hours.
    pub empty_age_hours: u64,
    /// Shorter retention for project buckets named `tmp-*` (test/smoke runs).
    pub tmp_age_hours: u64,
}

impl Default for SessionCleanupOptions {
    fn default() -> Self {
        Self {
            apply: false,
            max_age_days: 30,
            empty_age_hours: 24,
            tmp_age_hours: 24,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SessionCleanupReport {
    pub scanned_sessions: usize,
    pub sessions_removed: usize,
    pub empty_sessions_removed: usize,
    pub expired_sessions_removed: usize,
    pub skipped_active: usize,
    pub blobs_removed: usize,
    pub derived_removed: usize,
    pub project_dirs_removed: usize,
    pub bytes_reclaimed: u64,
}

/// Prunes old and message-less sessions across every project bucket under the
/// user's sessions root. Kept sessions get unreferenced blobs swept when
/// `apply` is true. Active locked sessions are always left alone. Legacy
/// `blobs.undo-*` stores left in the data root by older releases are swept
/// too: current undo snapshots live beside each session file.
pub fn cleanup_sessions(options: SessionCleanupOptions) -> std::io::Result<SessionCleanupReport> {
    let mut report = cleanup_sessions_at(&sessions_root(), options)?;
    sweep_legacy_undo_stores(&crate::storage::data_root(), &options, &mut report)?;
    Ok(report)
}

pub(super) fn sweep_legacy_undo_stores(
    dir: &Path,
    options: &SessionCleanupOptions,
    report: &mut SessionCleanupReport,
) -> std::io::Result<()> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Ok(());
    };
    for entry in entries.flatten() {
        let Some(name) = entry.file_name().to_str().map(str::to_string) else {
            continue;
        };
        if !name.starts_with("blobs.undo-")
            || !entry.file_type().map(|kind| kind.is_dir()).unwrap_or(false)
        {
            continue;
        }
        let path = entry.path();
        let bytes = path_bytes(&path);
        if options.apply && std::fs::remove_dir_all(&path).is_err() {
            continue;
        }
        report.derived_removed += 1;
        report.bytes_reclaimed += bytes;
    }
    Ok(())
}

/// Same as [`cleanup_sessions`] against an explicit sessions root.
pub fn cleanup_sessions_at(
    root: &Path,
    options: SessionCleanupOptions,
) -> std::io::Result<SessionCleanupReport> {
    let mut report = SessionCleanupReport::default();
    if !root.exists() {
        return Ok(report);
    }
    let now = SystemTime::now();
    let mut buckets: Vec<PathBuf> = std::fs::read_dir(root)?
        .filter_map(Result::ok)
        .filter(|entry| entry.file_type().map(|kind| kind.is_dir()).unwrap_or(false))
        .map(|entry| entry.path())
        .filter(|path| path.file_name().and_then(|name| name.to_str()) != Some(SESSIONLESS_DIR))
        .collect();
    buckets.sort();
    for bucket in buckets {
        let bucket_name = bucket
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("")
            .to_string();
        let tmp_bucket = bucket_name.starts_with("tmp-");
        let entries: Vec<PathBuf> = std::fs::read_dir(&bucket)?
            .filter_map(Result::ok)
            .map(|entry| entry.path())
            .collect();
        let mut session_paths: Vec<PathBuf> = entries
            .iter()
            .filter(|path| path.extension().and_then(|ext| ext.to_str()) == Some("jsonl"))
            .cloned()
            .collect();
        session_paths.sort();
        for path in session_paths {
            report.scanned_sessions += 1;
            let meta = match std::fs::metadata(&path) {
                Ok(meta) => meta,
                Err(_) => continue,
            };
            let modified = meta.modified().unwrap_or(now);
            let age = now.duration_since(modified).unwrap_or_default().as_secs();
            let empty = meta.len() <= EMPTY_SESSION_MAX_BYTES && !log_has_message_record(&path)?;
            let stale_empty = empty && age >= options.empty_age_hours.saturating_mul(3_600);
            let expired = age >= options.max_age_days.saturating_mul(86_400)
                || (tmp_bucket && age >= options.tmp_age_hours.saturating_mul(3_600));
            if !stale_empty && !expired {
                if options.apply {
                    let _ = sweep_kept_session_blobs(&path, &mut report);
                }
                continue;
            }
            if !session_lock_available(&path)? {
                report.skipped_active += 1;
                continue;
            }
            let bytes = session_storage_bytes(&path);
            if stale_empty {
                report.empty_sessions_removed += 1;
            } else {
                report.expired_sessions_removed += 1;
            }
            report.sessions_removed += 1;
            report.bytes_reclaimed += bytes;
            if !options.apply {
                continue;
            }
            match remove_session(&path) {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    report.sessions_removed -= 1;
                    if stale_empty {
                        report.empty_sessions_removed -= 1;
                    } else {
                        report.expired_sessions_removed -= 1;
                    }
                    report.bytes_reclaimed -= bytes;
                    report.skipped_active += 1;
                }
                Err(error) => return Err(error),
            }
        }
        // Remove derived files whose session log is gone.
        if let Ok(entries) = std::fs::read_dir(&bucket) {
            for entry in entries.flatten() {
                let path = entry.path();
                let file_name = path
                    .file_name()
                    .and_then(|name| name.to_str())
                    .unwrap_or("")
                    .to_string();
                let orphan = if file_name.ends_with(".idx")
                    || file_name.ends_with(".blobs")
                    || file_name.ends_with(".lock")
                {
                    let log = path.with_extension("jsonl");
                    !log.exists()
                } else if let Some(position) = file_name.find(".undo-") {
                    let log = bucket.join(format!("{}.jsonl", &file_name[..position]));
                    !log.exists()
                } else {
                    false
                };
                if !orphan {
                    continue;
                }
                let bytes = path_bytes(&path);
                if options.apply {
                    let removed = if path.is_dir() {
                        std::fs::remove_dir_all(&path).is_ok()
                    } else {
                        std::fs::remove_file(&path).is_ok()
                    };
                    if removed {
                        report.derived_removed += 1;
                        report.bytes_reclaimed += bytes;
                    }
                }
            }
        }
        if options.apply && prune_empty_bucket(&bucket)? {
            report.project_dirs_removed += 1;
        }
    }
    cleanup_sessionless_at(&root.join(SESSIONLESS_DIR), options, &mut report)?;
    Ok(report)
}

/// Sessionless runs keep blobs/undo under `<sessions>/sessionless/<run>/` and
/// remove that directory on exit. Directories left behind by a killed process
/// age out through the same preview/apply cleanup path.
fn cleanup_sessionless_at(
    dir: &Path,
    options: SessionCleanupOptions,
    report: &mut SessionCleanupReport,
) -> std::io::Result<()> {
    if !dir.is_dir() {
        return Ok(());
    }
    let now = SystemTime::now();
    for entry in std::fs::read_dir(dir)?.flatten() {
        let path = entry.path();
        if !entry.file_type().map(|kind| kind.is_dir()).unwrap_or(false) {
            continue;
        }
        let modified = entry
            .metadata()
            .ok()
            .and_then(|meta| meta.modified().ok())
            .unwrap_or(now);
        let age = now.duration_since(modified).unwrap_or_default().as_secs();
        let stale = age >= options.empty_age_hours.saturating_mul(3_600)
            || age >= options.max_age_days.saturating_mul(86_400);
        if !stale {
            continue;
        }
        let bytes = path_bytes(&path);
        report.derived_removed += 1;
        report.bytes_reclaimed += bytes;
        if options.apply && std::fs::remove_dir_all(&path).is_err() {
            report.derived_removed -= 1;
            report.bytes_reclaimed -= bytes;
        }
    }
    if options.apply && dir.is_dir() && std::fs::read_dir(dir)?.next().is_none() {
        let _ = std::fs::remove_dir(dir);
    }
    Ok(())
}

fn log_has_message_record(path: &Path) -> std::io::Result<bool> {
    let file = File::open(path)?;
    let reader = BufReader::new(file);
    for line in reader.lines() {
        let line = line?;
        if line.trim().is_empty() {
            continue;
        }
        if matches!(
            serde_json::from_str::<IndexRecord>(&line),
            Ok(IndexRecord::Message { .. })
        ) {
            return Ok(true);
        }
    }
    Ok(false)
}

fn session_lock_available(path: &Path) -> std::io::Result<bool> {
    // A missing sidecar cannot be locked, and probing must not create it:
    // the lock file appears when a session is opened.
    #[cfg(windows)]
    if !path.with_extension("lock").exists() {
        return Ok(true);
    }
    match acquire_session_lock(path) {
        Ok(lock) => {
            drop(lock);
            Ok(true)
        }
        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => Ok(false),
        Err(error) => Err(error),
    }
}

fn sweep_kept_session_blobs(path: &Path, report: &mut SessionCleanupReport) -> std::io::Result<()> {
    let (session, _) = Session::open(path)?;
    report.blobs_removed += session.gc_blobs_all()?;
    Ok(())
}

fn path_bytes(path: &Path) -> u64 {
    let Ok(meta) = std::fs::symlink_metadata(path) else {
        return 0;
    };
    if meta.is_file() {
        return meta.len();
    }
    if !meta.is_dir() {
        return 0;
    }
    std::fs::read_dir(path)
        .map(|entries| {
            entries
                .flatten()
                .map(|entry| path_bytes(&entry.path()))
                .sum()
        })
        .unwrap_or(0)
}

fn session_storage_bytes(path: &Path) -> u64 {
    let mut total = path_bytes(path)
        + path_bytes(&sidecar_path(path))
        + path_bytes(&path.with_extension("blobs"));
    if let (Some(parent), Some(stem)) = (
        path.parent(),
        path.file_stem().and_then(|stem| stem.to_str()),
    ) {
        let prefix = format!("{stem}.undo-");
        if let Ok(entries) = std::fs::read_dir(parent) {
            for entry in entries.flatten() {
                if entry.file_name().to_string_lossy().starts_with(&prefix) {
                    total += path_bytes(&entry.path());
                }
            }
        }
    }
    total
}

fn prune_empty_bucket(bucket: &Path) -> std::io::Result<bool> {
    let catalog = bucket.join(SESSION_CATALOG_FILE);
    let mut leftover = 0usize;
    for entry in std::fs::read_dir(bucket)? {
        let entry = entry?;
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name == SESSION_CATALOG_FILE {
            continue;
        }
        leftover += 1;
    }
    if leftover > 0 {
        return Ok(false);
    }
    if catalog.exists() {
        std::fs::remove_file(catalog)?;
    }
    std::fs::remove_dir(bucket)?;
    Ok(true)
}

/// Upper bound for the compact JSONL size of a session file with no messages
/// (meta plus optional short model/variant/title records). Session pickers use
/// this to skip empty auto-created logs without scanning the directory.
pub const EMPTY_SESSION_MAX_BYTES: u64 = 128;
