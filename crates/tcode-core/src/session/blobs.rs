//! Blob reference tracking and copying between sessions.

use super::*;

/// Copies content-addressed blob files referenced by `messages` from one
/// session blob directory to another. Missing source blobs are skipped so
/// older sessions with dangling handles can still be forked.
pub fn copy_referenced_blobs(
    messages: &[Message],
    source_blob_dir: &Path,
    target_blob_dir: &Path,
) -> std::io::Result<usize> {
    if source_blob_dir == target_blob_dir {
        return Ok(0);
    }
    let mut referenced = HashSet::new();
    collect_message_refs(messages, &mut referenced);
    let mut copied = 0;
    for hash in referenced {
        let source = source_blob_dir.join(&hash);
        if !source.is_file() {
            continue;
        }
        if !target_blob_dir.exists() {
            crate::storage::private_dir(target_blob_dir)?;
        }
        let target = target_blob_dir.join(&hash);
        if target.is_file() {
            crate::storage::tighten_file(&target)?;
            continue;
        }
        match crate::storage::copy_private_new_file(&source, &target) {
            Ok(()) => copied += 1,
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error),
        }
    }
    Ok(copied)
}

pub(super) fn collect_message_refs(messages: &[Message], out: &mut HashSet<String>) {
    for message in messages {
        collect_blob_refs(&message.text(), out);
        for call in message.tool_calls() {
            collect_blob_refs(&call.arguments, out);
        }
        for result in message.tool_results() {
            collect_blob_refs(&result.content, out);
        }
    }
}

fn collect_blob_refs(text: &str, out: &mut HashSet<String>) {
    let mut rest = text;
    while let Some(position) = rest.find("blob://") {
        let tail = &rest[position + "blob://".len()..];
        let hash: String = tail.chars().take(64).collect();
        let hash_len = hash.len();
        if is_blob_hash(&hash) {
            out.insert(hash);
        }
        rest = &tail[hash_len..];
    }
}

pub(super) fn is_blob_hash(value: &str) -> bool {
    value.len() == 64 && value.chars().all(|ch| ch.is_ascii_hexdigit())
}
