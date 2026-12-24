//! Per-directory session catalog used to list sessions without rescanning logs.

use super::*;

pub(super) const SESSION_CATALOG_FILE: &str = ".tcode-session-catalog";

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
    let mut file = crate::storage::open_private_append(&dir.join(SESSION_CATALOG_FILE))?;
    file.write_all(&encoded)?;
    file.flush()
}

pub(super) fn append_catalog_removal(path: &Path) {
    let _ = append_catalog_record(path, u64::MAX, None, None, 0, 0);
}
