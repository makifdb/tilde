//! Per-directory session catalog used to list sessions without rescanning logs.

use super::*;

pub(super) const SESSION_CATALOG_FILE: &str = ".tilde-session-catalog";

/// Catalogs at least this large are candidates for compaction.
const CATALOG_COMPACT_MIN_BYTES: u64 = 64 * 1024;
/// Compact only when records outnumber live sessions by this factor (+ slack),
/// so a healthy catalog is left untouched.
const CATALOG_COMPACT_STALE_FACTOR: usize = 2;
const CATALOG_COMPACT_SLACK: usize = 16;

#[derive(Debug, Serialize, Deserialize)]
struct CatalogRecord {
    pub(super) name: String,
    pub(super) file_len: u64,
    #[serde(default)]
    pub(super) title: Option<String>,
    #[serde(default)]
    pub(super) first_user: Option<String>,
    #[serde(default)]
    pub(super) message_count: usize,
    #[serde(default)]
    pub(super) updated_at: u64,
}

/// Latest catalog metadata for one session file name in a directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionCatalogEntry {
    pub file_len: u64,
    pub metadata: SessionMetadata,
}

/// Reads the append-only per-directory metadata catalog written alongside
/// session logs. Later records replace earlier ones; missing or malformed logs
/// simply produce an empty/partial map so callers can fall back to sidecars.
pub fn read_session_catalog(dir: &Path) -> HashMap<String, SessionCatalogEntry> {
    let mut entries = HashMap::new();
    read_catalog_file(&dir.join(SESSION_CATALOG_FILE), &mut entries);
    entries
}

fn read_catalog_file(path: &Path, entries: &mut HashMap<String, SessionCatalogEntry>) {
    let Ok(file) = File::open(path) else {
        return;
    };
    let mut reader = BufReader::new(file);
    let mut line = String::new();
    loop {
        line.clear();
        match reader.read_line(&mut line) {
            Ok(0) | Err(_) => break,
            Ok(_) => {}
        }
        if line.trim().is_empty() {
            continue;
        }
        let Ok(record) = serde_json::from_str::<CatalogRecord>(&line) else {
            continue;
        };
        entries.insert(
            record.name,
            SessionCatalogEntry {
                file_len: record.file_len,
                metadata: SessionMetadata {
                    title: record.title,
                    first_user: record.first_user,
                    message_count: record.message_count,
                    updated_at: record.updated_at,
                },
            },
        );
    }
}

pub(super) fn append_catalog_record(
    path: &Path,
    file_len: u64,
    title: Option<&str>,
    first_user: Option<&str>,
    message_count: usize,
    updated_at: u64,
) -> std::io::Result<()> {
    let (Some(dir), Some(name)) = (
        path.parent(),
        path.file_name().and_then(|name| name.to_str()),
    ) else {
        return Ok(());
    };
    let record = CatalogRecord {
        name: name.to_string(),
        file_len,
        title: title.map(str::to_string),
        first_user: first_user.map(str::to_string),
        message_count,
        updated_at,
    };
    let mut encoded = serde_json::to_vec(&record)?;
    encoded.push(b'\n');
    let path = dir.join(SESSION_CATALOG_FILE);
    let mut file = crate::storage::open_private_append(&path)?;
    file.write_all(&encoded)?;
    file.flush()?;
    let size = file.metadata()?.len();
    drop(file);
    if size >= CATALOG_COMPACT_MIN_BYTES {
        compact_catalog_if_stale(&path)?;
    }
    Ok(())
}

/// Rewrites an append-only catalog down to the latest record per session when
/// stale or tombstoned records dominate, mirroring the prompt-history
/// compaction pattern (threshold, dedupe, temp file + atomic rename).
fn compact_catalog_if_stale(path: &Path) -> std::io::Result<()> {
    let Ok(file) = File::open(path) else {
        return Ok(());
    };
    let mut latest: HashMap<String, CatalogRecord> = HashMap::new();
    let mut records = 0usize;
    for line in BufReader::new(file).lines() {
        let line = line?;
        if line.trim().is_empty() {
            continue;
        }
        let Ok(record) = serde_json::from_str::<CatalogRecord>(&line) else {
            continue;
        };
        records += 1;
        latest.insert(record.name.clone(), record);
    }
    latest.retain(|_, record| record.file_len != u64::MAX);
    if records <= latest.len() * CATALOG_COMPACT_STALE_FACTOR + CATALOG_COMPACT_SLACK {
        return Ok(());
    }
    let mut rows: Vec<&CatalogRecord> = latest.values().collect();
    rows.sort_by(|left, right| left.name.cmp(&right.name));
    let mut encoded = Vec::new();
    for record in rows {
        serde_json::to_writer(&mut encoded, record)?;
        encoded.push(b'\n');
    }
    let temp = path.with_extension(format!(
        "catalog.tmp-{}-{}",
        std::process::id(),
        crate::storage::random_token()
    ));
    crate::storage::write_private_new_file(&temp, &encoded)?;
    if let Err(error) = std::fs::rename(&temp, path) {
        let _ = std::fs::remove_file(&temp);
        return Err(error);
    }
    Ok(())
}

pub(super) fn append_catalog_removal(path: &Path) {
    let _ = append_catalog_record(path, u64::MAX, None, None, 0, 0);
}
