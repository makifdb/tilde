//! Log scanning, the rebuildable `.idx` sidecar and torn-tail repair.

use super::*;

pub(super) const SIDECAR_VERSION: u32 = 10;

const SIDECAR_FINGERPRINT_BYTES: usize = 256;

/// Upper bound on remembered skipped-line ranges for the recovery backup.
const MAX_SKIPPED_RANGES: usize = 256;

#[derive(Debug, Serialize, Deserialize)]
pub(super) struct SidecarIndex {
    pub(super) version: u32,
    pub(super) file_len: u64,
    pub(super) head_len: u64,
    pub(super) head_hash: String,
    pub(super) tail_len: u64,
    pub(super) tail_hash: String,
    pub(super) leaf: Option<u64>,
    #[serde(default)]
    pub(super) leaf_set: bool,
    pub(super) max_id: u64,
    pub(super) title: Option<String>,
    #[serde(default)]
    pub(super) first_user: Option<String>,
    #[serde(default)]
    pub(super) message_count: usize,
    #[serde(default)]
    pub(super) updated_at: u64,
    pub(super) tools: Vec<String>,
    pub(super) model: Option<String>,
    pub(super) variant: Option<String>,
    #[serde(default)]
    pub(super) prompt_baseline: Option<PromptSections>,
    #[serde(default)]
    pub(super) prompt_sent: Option<PromptSections>,
    pub(super) subagent_usage: Usage,
    #[serde(default)]
    pub(super) total_usage: Usage,
    #[serde(default)]
    pub(super) usage_recorded: bool,
    #[serde(default)]
    pub(super) checkpoints: Vec<CheckpointMeta>,
    #[serde(default)]
    pub(super) goals: Vec<GoalMeta>,
    #[serde(default)]
    pub(super) todos: Vec<TodoMeta>,
    pub(super) entries: Vec<SidecarEntry>,
}

#[derive(Debug, Serialize, Deserialize)]
pub(super) struct SidecarEntry {
    pub(super) id: u64,
    pub(super) parent: Option<u64>,
    pub(super) offset: u64,
    pub(super) line_len: u64,
}

/// Path of the rebuildable sidecar index for a session log.
pub fn sidecar_path(path: &Path) -> PathBuf {
    path.with_extension("idx")
}

pub(super) fn fingerprint_range(
    file: &mut File,
    offset: u64,
    len: usize,
) -> std::io::Result<String> {
    if len == 0 {
        return Ok(blake3::hash(&[]).to_hex().to_string());
    }
    file.seek(SeekFrom::Start(offset))?;
    let mut buffer = vec![0u8; len];
    file.read_exact(&mut buffer)?;
    Ok(blake3::hash(&buffer).to_hex().to_string())
}

pub(super) fn head_range(file_len: u64) -> (u64, usize) {
    let len = file_len.min(SIDECAR_FINGERPRINT_BYTES as u64) as usize;
    (0, len)
}

pub(super) fn tail_range(file_len: u64) -> (u64, usize) {
    let len = file_len.min(SIDECAR_FINGERPRINT_BYTES as u64) as usize;
    (file_len.saturating_sub(len as u64), len)
}

fn apply_index_record(
    scan: &mut SessionScan,
    ids: &mut HashSet<u64>,
    record: IndexRecord,
    offset: u64,
    line_len: u64,
) -> std::io::Result<()> {
    match record {
        IndexRecord::Meta { .. } => {}
        IndexRecord::Message { id, parent } => {
            if id == 0 {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "session entry id must be greater than 0",
                ));
            }
            if !ids.insert(id) {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    format!("duplicate session entry id {id}"),
                ));
            }
            scan.max_id = scan.max_id.max(id);
            scan.index.insert(id, parent, offset, line_len);
        }
        IndexRecord::Leaf { id } => {
            scan.leaf = id;
            scan.leaf_set = true;
        }
        IndexRecord::Title { title } => scan.title = Some(title),
        IndexRecord::ToolSet { added, removed } => {
            for name in removed {
                scan.tools.remove(&name);
            }
            for name in added {
                scan.tools.insert(name);
            }
        }
        IndexRecord::Model { model } => scan.model = Some(model),
        IndexRecord::Variant { variant } => scan.variant = variant,
        IndexRecord::PromptBaseline { sections } => scan.prompt_baseline = sections,
        IndexRecord::PromptSent { sections } => scan.prompt_sent = sections,
        IndexRecord::SubagentUsage { usage } => {
            scan.subagent_usage.merge(usage);
            scan.total_usage.merge(usage);
        }
        IndexRecord::Usage { usage } => {
            scan.total_usage.merge(usage);
            scan.usage_recorded = true;
        }
        IndexRecord::FirstUser { text } => scan.first_user = Some(text),
        IndexRecord::Compaction { .. } => {}
        IndexRecord::Checkpoint {
            summary_id,
            kept_from,
            retained_ids,
            compacted_len,
        } => scan.checkpoints.push(CheckpointMeta {
            summary_id,
            kept_from,
            retained_ids,
            compacted_len,
        }),
        IndexRecord::Goal { anchor, goal } => scan.goals.push(GoalMeta { anchor, goal }),
        IndexRecord::Todo { anchor, todos } => scan.todos.push(TodoMeta { anchor, todos }),
        IndexRecord::Unknown => {}
    }
    Ok(())
}

fn scan_from_sidecar(sidecar: SidecarIndex) -> Option<SessionScan> {
    let mut ids = HashSet::with_capacity(sidecar.entries.len());
    let mut index = SessionIndex {
        by_id: HashMap::with_capacity(sidecar.entries.len()),
    };
    let mut max_id = 0u64;
    for entry in sidecar.entries {
        if entry.id == 0 || !ids.insert(entry.id) {
            return None;
        }
        max_id = max_id.max(entry.id);
        index.by_id.insert(
            entry.id,
            EntryMeta {
                parent: entry.parent,
                offset: entry.offset,
                line_len: entry.line_len,
            },
        );
    }
    if max_id != sidecar.max_id {
        return None;
    }
    if let Some(leaf) = sidecar.leaf {
        if !index.by_id.contains_key(&leaf) {
            return None;
        }
    }
    Some(SessionScan {
        index,
        leaf_set: sidecar.leaf_set || sidecar.leaf.is_some(),
        leaf: sidecar.leaf,
        max_id,
        title: sidecar.title,
        tools: sidecar.tools.into_iter().collect(),
        model: sidecar.model,
        variant: sidecar.variant,
        prompt_baseline: sidecar.prompt_baseline,
        prompt_sent: sidecar.prompt_sent,
        subagent_usage: sidecar.subagent_usage,
        total_usage: sidecar.total_usage,
        usage_recorded: sidecar.usage_recorded,
        first_user: sidecar.first_user,
        checkpoints: sidecar.checkpoints,
        goals: sidecar.goals,
        todos: sidecar.todos,
        torn_tail: None,
        skipped_lines: 0,
        skipped_ranges: Vec::new(),
        sidecar_current: true,
    })
}

fn try_load_sidecar(path: &Path, file_len: u64) -> std::io::Result<Option<SessionScan>> {
    let bytes = match std::fs::read(sidecar_path(path)) {
        Ok(bytes) => bytes,
        Err(_) => return Ok(None),
    };
    let sidecar: SidecarIndex = match serde_json::from_slice(&bytes) {
        Ok(sidecar) => sidecar,
        Err(_) => return Ok(None),
    };
    if sidecar.version != SIDECAR_VERSION || sidecar.file_len > file_len {
        return Ok(None);
    }
    let expected_head_len = head_range(sidecar.file_len).1 as u64;
    if sidecar.head_len != expected_head_len {
        return Ok(None);
    }
    let mut file = match File::open(path) {
        Ok(file) => file,
        Err(_) => return Ok(None),
    };
    let head_hash = match fingerprint_range(&mut file, 0, sidecar.head_len as usize) {
        Ok(hash) => hash,
        Err(_) => return Ok(None),
    };
    if head_hash != sidecar.head_hash {
        return Ok(None);
    }
    let expected_tail_len = tail_range(sidecar.file_len).1 as u64;
    if sidecar.tail_len != expected_tail_len {
        return Ok(None);
    }
    let tail_offset = sidecar.file_len.saturating_sub(sidecar.tail_len);
    let tail_hash = match fingerprint_range(&mut file, tail_offset, sidecar.tail_len as usize) {
        Ok(hash) => hash,
        Err(_) => return Ok(None),
    };
    if tail_hash != sidecar.tail_hash {
        return Ok(None);
    }
    if file_len == sidecar.file_len {
        return Ok(scan_from_sidecar(sidecar));
    }
    let base_len = sidecar.file_len;
    let mut scan = match scan_from_sidecar(sidecar) {
        Some(scan) => scan,
        None => return Ok(None),
    };
    let mut ids: HashSet<u64> = scan.index.by_id.keys().copied().collect();
    let mut reader = BufReader::new(file);
    reader.seek(SeekFrom::Start(base_len))?;
    let mut line = String::new();
    let mut line_offset = base_len;
    loop {
        line.clear();
        let bytes = match reader.read_line(&mut line) {
            Ok(0) => break,
            Ok(bytes) => bytes,
            Err(_) => return Ok(None),
        };
        if !line.ends_with('\n') {
            return Ok(None);
        }
        if line.trim().is_empty() {
            line_offset = line_offset.saturating_add(bytes as u64);
            continue;
        }
        let record: IndexRecord = match serde_json::from_str(&line) {
            Ok(record) => record,
            Err(_) => return Ok(None),
        };
        if apply_index_record(&mut scan, &mut ids, record, line_offset, bytes as u64).is_err() {
            return Ok(None);
        }
        line_offset = line_offset.saturating_add(bytes as u64);
    }
    scan.sidecar_current = false;
    Ok(Some(scan))
}

pub(super) fn load_scan(path: &Path) -> std::io::Result<SessionScan> {
    let file_len = std::fs::metadata(path)?.len();
    if let Some(scan) = try_load_sidecar(path, file_len)? {
        return Ok(scan);
    }
    let mut scan = scan_session_index(path)?;
    scan.sidecar_current = false;
    Ok(scan)
}

pub(super) fn file_mtime_secs(meta: &std::fs::Metadata) -> u64 {
    meta.modified()
        .ok()
        .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
        .map(|duration| duration.as_secs())
        .unwrap_or(0)
}

/// Fast listing path: trusts a version-current sidecar whose recorded log
/// length matches the file. Append-only logs only change by growing, so an
/// equal length means the sidecar still describes the full log.
pub(super) fn cached_session_metadata(path: &Path, file_len: u64) -> Option<SessionMetadata> {
    let bytes = std::fs::read(sidecar_path(path)).ok()?;
    let sidecar: SidecarIndex = serde_json::from_slice(&bytes).ok()?;
    if sidecar.version != SIDECAR_VERSION || sidecar.file_len != file_len {
        return None;
    }
    Some(SessionMetadata {
        title: sidecar.title,
        first_user: sidecar.first_user,
        message_count: sidecar.message_count,
        updated_at: sidecar.updated_at,
    })
}

fn torn_backup_path(path: &Path) -> PathBuf {
    let candidate = path.with_extension("jsonl.bak");
    if !candidate.exists() {
        return candidate;
    }
    path.with_extension(format!(
        "jsonl.bak.{}-{}",
        now_ms(),
        crate::storage::random_token()
    ))
}

fn repair_torn_tail(path: &Path, file: &mut File, torn: TornTail) -> std::io::Result<PathBuf> {
    let mut source = File::open(path)?;
    source.seek(SeekFrom::Start(torn.offset))?;
    let mut tail = Vec::new();
    source.read_to_end(&mut tail)?;
    let backup = torn_backup_path(path);
    crate::storage::write_private_file(&backup, &tail)?;
    truncate_torn_tail(path, file, torn.offset)?;
    file.flush()?;
    Ok(backup)
}

/// The append handle carries FILE_APPEND_DATA but not GENERIC_WRITE, so
/// SetEndOfFile is denied on Windows; truncate through a write handle there.
#[cfg(unix)]
fn truncate_torn_tail(_path: &Path, file: &mut File, offset: u64) -> std::io::Result<()> {
    file.set_len(offset)
}

/// See the Unix variant.
#[cfg(windows)]
fn truncate_torn_tail(path: &Path, _file: &mut File, offset: u64) -> std::io::Result<()> {
    std::fs::OpenOptions::new()
        .write(true)
        .open(path)?
        .set_len(offset)
}

fn corrupt_backup_path(path: &Path) -> PathBuf {
    path.with_extension("corrupt.jsonl")
}

/// Copies the unparseable lines of a log into `<session>.corrupt.jsonl` so the
/// raw bytes are preserved for inspection after they are skipped on load.
fn backup_skipped_lines(path: &Path, ranges: &[(u64, u64)]) -> std::io::Result<PathBuf> {
    let mut source = File::open(path)?;
    let mut saved = Vec::new();
    for &(offset, len) in ranges {
        source.seek(SeekFrom::Start(offset))?;
        let mut line = vec![0u8; len as usize];
        source.read_exact(&mut line)?;
        saved.extend_from_slice(&line);
    }
    let backup = corrupt_backup_path(path);
    crate::storage::write_private_file(&backup, &saved)?;
    Ok(backup)
}

/// Scans a session log, repairing a torn tail by saving it to a `.bak` file
/// and truncating the log at the last complete record. Complete lines that
/// fail to parse are skipped instead of truncating the log, and their raw
/// bytes are saved to `.corrupt.jsonl`.
pub(super) fn load_or_repair_scan(
    path: &Path,
    file: &mut File,
) -> std::io::Result<(SessionScan, Option<String>)> {
    let mut scan = load_scan(path)?;
    let torn = scan.torn_tail.take();
    let skipped = scan.skipped_lines;
    let skipped_ranges = std::mem::take(&mut scan.skipped_ranges);
    if torn.is_none() && skipped == 0 {
        return Ok((scan, None));
    }
    let mut notices = Vec::new();
    if let Some(torn) = torn {
        let backup = repair_torn_tail(path, file, torn)?;
        scan.sidecar_current = false;
        notices.push(format!(
            "truncated {} bytes of torn tail, backup saved to {}",
            torn.bytes,
            backup.display()
        ));
    }
    if skipped > 0 {
        scan.sidecar_current = false;
        let backup = backup_skipped_lines(path, &skipped_ranges)?;
        notices.push(format!(
            "skipped {skipped} corrupt record(s), raw lines saved to {}",
            backup.display()
        ));
    }
    let notice = format!(
        "recovered session {}: {}",
        path.display(),
        notices.join("; ")
    );
    Ok((scan, Some(notice)))
}

fn scan_session_index(path: &Path) -> std::io::Result<SessionScan> {
    let file = File::open(path)?;
    let file_len = file.metadata()?.len();
    let mut reader = BufReader::new(file);
    let mut scan = SessionScan::default();
    let mut ids = HashSet::new();
    let mut line = Vec::new();
    let mut offset = 0u64;
    loop {
        line.clear();
        let bytes = match reader.read_until(b'\n', &mut line) {
            Ok(0) => break,
            Ok(bytes) => bytes,
            Err(error) => return Err(error),
        };
        let line_offset = offset;
        offset = offset.saturating_add(bytes as u64);
        let complete = line.last() == Some(&b'\n');
        let text = match std::str::from_utf8(&line) {
            Ok(text) if complete => text,
            Ok(_) => {
                // Only an unterminated final line is a torn write.
                scan.torn_tail = Some(TornTail {
                    offset: line_offset,
                    bytes: file_len.saturating_sub(line_offset),
                });
                break;
            }
            Err(_) if complete => {
                // A complete but non-UTF-8 line is corrupt data, not a torn
                // write; skip it and keep scanning.
                scan.skipped_lines += 1;
                if scan.skipped_ranges.len() < MAX_SKIPPED_RANGES {
                    scan.skipped_ranges.push((line_offset, bytes as u64));
                }
                continue;
            }
            Err(_) => {
                scan.torn_tail = Some(TornTail {
                    offset: line_offset,
                    bytes: file_len.saturating_sub(line_offset),
                });
                break;
            }
        };
        if text.trim().is_empty() {
            continue;
        }
        let record: IndexRecord = match serde_json::from_str(text) {
            Ok(record) => record,
            Err(_) => {
                // A complete but unparseable line in the middle of the log is
                // corrupt data, not a torn write. Skip it and keep scanning so
                // one bad record never hides the rest of the transcript.
                scan.skipped_lines += 1;
                if scan.skipped_ranges.len() < MAX_SKIPPED_RANGES {
                    scan.skipped_ranges.push((line_offset, bytes as u64));
                }
                continue;
            }
        };
        if matches!(record, IndexRecord::Unknown) {
            continue;
        }
        if apply_index_record(&mut scan, &mut ids, record, line_offset, bytes as u64).is_err() {
            // Duplicate or zero ids are corrupt records; skip them rather than
            // refusing to open the whole session.
            scan.skipped_lines += 1;
            if scan.skipped_ranges.len() < MAX_SKIPPED_RANGES {
                scan.skipped_ranges.push((line_offset, bytes as u64));
            }
        }
    }
    Ok(scan)
}
