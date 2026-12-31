//! Blob reference tracking and copying between sessions.

use super::*;
use crate::message::{AttachmentBlock, ContentBlock};
use base64::Engine;
use std::sync::Arc;

const ATTACHMENT_BLOB_PREFIX: &str = "blob://";
/// Base64 attachments at or above this length are stored as content-addressed
/// blobs so transcript logs stay small and repeated images share one file.
const ATTACHMENT_BLOB_THRESHOLD: usize = 1024;

fn attachment_blob_hash(data: &str) -> Option<&str> {
    let hash = data.strip_prefix(ATTACHMENT_BLOB_PREFIX)?;
    is_blob_hash(hash).then_some(hash)
}

fn store_blob_bytes(dir: &Path, hash: &str, bytes: &[u8]) -> std::io::Result<()> {
    crate::storage::private_dir(dir)?;
    let path = dir.join(hash);
    match crate::storage::write_private_new_file(&path, bytes) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
            let meta = std::fs::symlink_metadata(&path)?;
            if meta.file_type().is_file() {
                crate::storage::tighten_file(&path)
            } else {
                Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    format!("blob path is not a regular file: {}", path.display()),
                ))
            }
        }
        Err(error) => Err(error),
    }
}

fn externalize_attachment(attachment: &mut AttachmentBlock, blob_dir: &Path) {
    if attachment.data.len() < ATTACHMENT_BLOB_THRESHOLD
        || attachment_blob_hash(&attachment.data).is_some()
    {
        return;
    }
    let Ok(bytes) = base64::engine::general_purpose::STANDARD.decode(attachment.data.as_bytes())
    else {
        return;
    };
    let hash = blake3::hash(&bytes).to_hex().to_string();
    if store_blob_bytes(blob_dir, &hash, &bytes).is_err() {
        // Keep the inline payload when the blob store is unavailable rather
        // than failing the transcript append.
        return;
    }
    attachment.data = Arc::from(format!("{ATTACHMENT_BLOB_PREFIX}{hash}"));
}

fn hydrate_attachment(attachment: &mut AttachmentBlock, blob_dir: &Path) -> std::io::Result<()> {
    let Some(hash) = attachment_blob_hash(&attachment.data).map(str::to_string) else {
        return Ok(());
    };
    let bytes = std::fs::read(blob_dir.join(&hash)).map_err(|error| {
        std::io::Error::new(
            error.kind(),
            format!("attachment blob {hash} missing: {error}"),
        )
    })?;
    attachment.data = Arc::from(base64::engine::general_purpose::STANDARD.encode(bytes));
    Ok(())
}

/// Returns a copy of `message` with large attachment payloads replaced by
/// `blob://<hash>` references. Callers keep the in-memory message hydrated.
pub(super) fn externalize_message_attachments(message: &Message, blob_dir: &Path) -> Message {
    let mut stored = message.clone();
    for block in &mut stored.blocks {
        match block {
            ContentBlock::Attachment(attachment) => externalize_attachment(attachment, blob_dir),
            ContentBlock::ToolResult(result) => {
                for attachment in &mut result.attachments {
                    externalize_attachment(attachment, blob_dir);
                }
            }
            _ => {}
        }
    }
    stored
}

/// Resolves `blob://<hash>` attachment references back into base64 payloads.
pub(super) fn hydrate_message_attachments(
    message: &mut Message,
    blob_dir: &Path,
) -> std::io::Result<()> {
    for block in &mut message.blocks {
        match block {
            ContentBlock::Attachment(attachment) => hydrate_attachment(attachment, blob_dir)?,
            ContentBlock::ToolResult(result) => {
                for attachment in &mut result.attachments {
                    hydrate_attachment(attachment, blob_dir)?;
                }
            }
            _ => {}
        }
    }
    Ok(())
}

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
        for attachment in message.attachments() {
            collect_attachment_ref(attachment, out);
        }
        for call in message.tool_calls() {
            collect_blob_refs(&call.arguments, out);
        }
        for result in message.tool_results() {
            collect_blob_refs(&result.content, out);
            for attachment in &result.attachments {
                collect_attachment_ref(attachment, out);
            }
        }
    }
}

fn collect_attachment_ref(attachment: &AttachmentBlock, out: &mut HashSet<String>) {
    if let Some(hash) = attachment_blob_hash(&attachment.data) {
        out.insert(hash.to_string());
        return;
    }
    if let Ok(bytes) = base64::engine::general_purpose::STANDARD.decode(attachment.data.as_bytes())
    {
        out.insert(blake3::hash(&bytes).to_hex().to_string());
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
