//! Resolves the active branch: messages, checkpoints, goal and todo state.

use super::*;

pub(super) fn read_branch_messages(
    path: &Path,
    index: &SessionIndex,
    ids: &[u64],
) -> std::io::Result<Vec<Message>> {
    let blob_dir = path.with_extension("blobs");
    let mut file = File::open(path)?;
    let mut messages = Vec::with_capacity(ids.len());
    for &id in ids {
        let meta = index.get(id).ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "session index is missing an entry",
            )
        })?;
        messages.push(read_entry_message_hydrated(&mut file, meta, &blob_dir)?);
    }
    Ok(messages)
}

/// Reads one message record and resolves any externalized attachment blobs.
pub(super) fn read_entry_message_hydrated(
    file: &mut File,
    meta: &EntryMeta,
    blob_dir: &Path,
) -> std::io::Result<Message> {
    let mut message = read_entry_message(file, meta)?;
    hydrate_message_attachments(&mut message, blob_dir)?;
    Ok(message)
}

fn apply_checkpoints(
    physical: &[u64],
    checkpoints: &[CheckpointMeta],
) -> (Vec<u64>, Option<usize>) {
    for checkpoint in checkpoints.iter().rev() {
        if let Some(kept_from) = checkpoint.kept_from {
            if let Some(position) = physical.iter().position(|id| *id == kept_from) {
                let mut ids = Vec::with_capacity(
                    physical.len() - position + 1 + checkpoint.retained_ids.len(),
                );
                ids.push(checkpoint.summary_id);
                ids.extend(checkpoint.retained_ids.iter().copied());
                ids.extend_from_slice(&physical[position..]);
                return (ids, Some(checkpoint.compacted_len));
            }
        }
    }
    for checkpoint in checkpoints.iter().rev() {
        if checkpoint.kept_from.is_none() && physical.first() == Some(&checkpoint.summary_id) {
            let mut ids = Vec::with_capacity(physical.len() + checkpoint.retained_ids.len());
            ids.push(checkpoint.summary_id);
            ids.extend(checkpoint.retained_ids.iter().copied());
            ids.extend_from_slice(&physical[1..]);
            return (ids, Some(checkpoint.compacted_len));
        }
    }
    (physical.to_vec(), None)
}

pub(super) fn resolve_branch(
    leaf: u64,
    index: &SessionIndex,
    checkpoints: &[CheckpointMeta],
) -> Option<(Vec<u64>, Option<usize>)> {
    let physical = index.path_ids(leaf)?;
    Some(apply_checkpoints(&physical, checkpoints))
}

/// Resolves the latest goal record that applies to the active branch. Records
/// anchored before any message apply everywhere; later records must sit on the
/// leaf's ancestor chain.
pub(super) fn goal_at_leaf(
    goals: &[GoalMeta],
    leaf: Option<u64>,
    index: &SessionIndex,
) -> Option<Goal> {
    let ancestors: HashSet<u64> = match leaf {
        Some(leaf) => index
            .path_ids(leaf)
            .map(|ids| ids.into_iter().collect())
            .unwrap_or_default(),
        None => HashSet::new(),
    };
    goals
        .iter()
        .rev()
        .find(|record| match record.anchor {
            None => true,
            Some(id) => ancestors.contains(&id),
        })
        .and_then(|record| record.goal.clone())
}

pub(super) fn todos_at_leaf(
    todos: &[TodoMeta],
    leaf: Option<u64>,
    index: &SessionIndex,
) -> Vec<TodoItem> {
    let ancestors: HashSet<u64> = match leaf {
        Some(leaf) => index
            .path_ids(leaf)
            .map(|ids| ids.into_iter().collect())
            .unwrap_or_default(),
        None => HashSet::new(),
    };
    todos
        .iter()
        .rev()
        .find(|record| match record.anchor {
            None => true,
            Some(id) => ancestors.contains(&id),
        })
        .map(|record| record.todos.clone())
        .unwrap_or_default()
}

fn active_path_state(scan: &SessionScan) -> std::io::Result<(Vec<u64>, Option<usize>)> {
    match scan.leaf {
        None if scan.index.is_empty() || scan.leaf_set => Ok((Vec::new(), None)),
        None => Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "session has messages but no active leaf",
        )),
        Some(leaf) => resolve_branch(leaf, &scan.index, &scan.checkpoints).ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("active leaf {leaf} has a broken parent chain"),
            )
        }),
    }
}

pub(super) fn active_path_ids(scan: &SessionScan) -> std::io::Result<Vec<u64>> {
    Ok(active_path_state(scan)?.0)
}

pub(super) fn scan_active_state(
    path: &Path,
    scan: &SessionScan,
) -> std::io::Result<(Vec<Message>, Option<usize>)> {
    let (ids, boundary) = active_path_state(scan)?;
    if ids.is_empty() {
        return Ok((Vec::new(), boundary));
    }
    let messages = read_branch_messages(path, &scan.index, &ids)?;
    Ok((messages, boundary))
}

pub(super) fn scan_active_messages(
    path: &Path,
    scan: &SessionScan,
) -> std::io::Result<Vec<Message>> {
    let ids = active_path_ids(scan)?;
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    read_branch_messages(path, &scan.index, &ids)
}

/// First genuine user prompt on a branch, skipping the compaction summary.
pub(super) fn first_user_text(messages: &[Message]) -> Option<String> {
    messages
        .iter()
        .filter(|message| message.role == Role::User && !message.is_synthetic())
        .map(Message::text)
        .next()
}

/// Usage contributed by one committed message: the assistant turn plus any
/// child-agent usage embedded in tool results.
pub(super) fn message_usage(message: &Message) -> Usage {
    let mut usage = Usage::default();
    if message.role == Role::Assistant {
        usage.merge(message.usage);
    }
    for result in message.tool_results() {
        if let Some(tool_usage) = result.usage {
            usage.merge(tool_usage);
        }
    }
    usage
}

/// Recovers the original user prompt from the log when a compacted branch has
/// no copy of it (sessions created before `FirstUser` records existed).
pub(super) fn first_user_from_log(path: &Path, scan: &SessionScan) -> Option<String> {
    let mut ids: Vec<u64> = scan.index.by_id.keys().copied().collect();
    ids.sort_unstable();
    let mut file = File::open(path).ok()?;
    let mut fallback = None;
    for id in ids {
        let Some(meta) = scan.index.get(id) else {
            continue;
        };
        let Ok(message) = read_entry_message(&mut file, meta) else {
            continue;
        };
        if message.role != Role::User {
            continue;
        }
        let text = message.text();
        if message.is_synthetic() {
            fallback.get_or_insert(text);
        } else {
            return Some(text);
        }
    }
    fallback
}

pub(super) fn read_entry_message(file: &mut File, meta: &EntryMeta) -> std::io::Result<Message> {
    file.seek(SeekFrom::Start(meta.offset))?;
    let mut buffer = vec![0u8; meta.line_len as usize];
    file.read_exact(&mut buffer)?;
    let record: SessionRecord = serde_json::from_slice(&buffer)?;
    match record {
        SessionRecord::Message { message, .. } => Ok(message),
        _ => Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "session index entry does not point to a message record",
        )),
    }
}
