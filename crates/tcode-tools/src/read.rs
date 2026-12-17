use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{json, Value};
use std::io::{BufRead, Read, Seek};
use tcode_core::{
    Tool, ToolContext, ToolError, ToolOutput, ToolTier, ToolUi, MAX_TOOL_OUTPUT_LINES,
    PAGING_MARKER,
};
use tokio_util::sync::CancellationToken;

use crate::helpers::{cap_body, display_relative, is_binary, parse_args, record_read_range_hashed};

#[derive(Debug, Deserialize)]
struct ReadArgs {
    path: String,
    #[serde(default)]
    offset: Option<usize>,
    #[serde(default)]
    limit: Option<usize>,
}

pub struct ReadTool;

#[async_trait]
impl Tool for ReadTool {
    fn name(&self) -> &str {
        "read"
    }

    fn description(&self) -> &str {
        "Read a UTF-8 text file, a blob://<hash> handle, an image (PNG/JPEG/WebP/GIF) or a PDF document, returned as an attachment. Text supports optional 1-based line offset/limit; a full read unlocks write, while edit reads fresh file content itself."
    }

    fn prompt_guidelines(&self) -> &'static [&'static str] {
        &[
            "Use read to examine files instead of cat or sed.",
            "read accepts absolute paths outside the workspace; credential stores are denied. write and edit stay inside the workspace.",
            "When a result shows `[full output: blob://<hash> ...]`, read that blob path to inspect the raw output instead of re-running the command.",
        ]
    }

    fn schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "path": { "type": "string", "description": "File path" },
                "offset": { "type": "integer", "minimum": 1, "description": "1-based line number to start from; defaults to 1" },
                "limit": { "type": "integer", "minimum": 1, "maximum": MAX_TOOL_OUTPUT_LINES }
            },
            "required": ["path"],
            "additionalProperties": false
        })
    }

    fn tier(&self) -> ToolTier {
        ToolTier::Read
    }

    fn parallel_safe(&self) -> bool {
        true
    }

    async fn execute(
        &self,
        ctx: &ToolContext,
        args: Value,
        _cancel: CancellationToken,
    ) -> Result<ToolOutput, ToolError> {
        let args: ReadArgs = parse_args(args)?;
        let is_blob = args.path.starts_with("blob://");
        let path = if is_blob {
            ctx.blob_path(&args.path)
                .ok_or_else(|| ToolError::Message(format!("invalid blob handle: {}", args.path)))?
        } else {
            ctx.resolve_read(&args.path)?
        };
        if is_blob && !path.exists() {
            return Err(ToolError::Message(format!("blob not found: {}", args.path)));
        }
        if !is_blob {
            if let Ok(Some(mime)) = tcode_media::sniff_file_mime(&path) {
                if tcode_media::is_supported_attachment_mime(mime) {
                    if args.offset.is_some() || args.limit.is_some() {
                        return Err(ToolError::Message(format!(
                            "offset/limit only apply to text files; {} is not a text file",
                            ctx.display_path(&path)
                        )));
                    }
                    let normalized = tcode_media::load_attachment_file(&path).map_err(|error| {
                        ToolError::Message(format!("{}: {error}", ctx.display_path(&path)))
                    })?;
                    let display = display_relative(ctx, &path);
                    let block = normalized.block;
                    let is_document = mime == "application/pdf";
                    let dims = match (block.width, block.height) {
                        (Some(width), Some(height)) => format!("{width}×{height}"),
                        _ => "PDF".to_string(),
                    };
                    let mut body = if is_document {
                        format!(
                            "Read document [{}] at {display}: {}",
                            block.mime,
                            block.card_label()
                        )
                    } else {
                        format!(
                            "Read image file [{}] at {display}: {}",
                            block.mime,
                            block.card_label()
                        )
                    };
                    for hint in &normalized.hints {
                        body.push_str(&format!("\n[{hint}]"));
                    }
                    let summary = format!("read {display} ({dims})");
                    return Ok(ToolOutput::new(body, summary)
                        .with_attachments(vec![block])
                        .with_ui(ToolUi::Read {
                            path: display,
                            lines: 0,
                        }));
                }
            }
        }
        let display = if is_blob {
            args.path.clone()
        } else {
            display_relative(ctx, &path)
        };
        let budget = ctx.output_budget();
        let budget_bytes = budget.bytes();
        let first = args.offset.unwrap_or(1).max(1);
        let offset = first - 1;
        let max_lines = budget.lines.clamp(1, MAX_TOOL_OUTPUT_LINES);
        let limit = args.limit.unwrap_or(max_lines).clamp(1, max_lines);
        let scan = scan_text_file(&path, &display, offset, limit)?;
        if offset > scan.total_lines {
            return Err(ToolError::Message(format!(
                "offset {first} is past the end of {display} ({} lines)",
                scan.total_lines
            )));
        }
        let total = scan.total_lines;
        let end = offset.saturating_add(limit).min(total);
        let selected = scan.selected.join("\n");
        let (body, complete, truncated) = cap_body(&selected, budget_bytes);
        // A line wider than the byte cap can never be shown in full; keep it
        // counted as read so a pathological file stays editable.
        let shown = if truncated {
            complete.max(1).min(end - offset)
        } else {
            end - offset
        };
        let shown_end = offset + shown;
        let whole_file = offset == 0 && shown_end == total;
        // An empty file shows zero lines but still counts as read so write can
        // fill it without a second read.
        if (shown > 0 || total == 0) && !is_blob {
            record_read_range_hashed(
                ctx,
                &path,
                scan.total_bytes,
                scan.hash,
                total,
                offset,
                shown_end,
            )?;
            ctx.record_workspace_read(&path, Some((offset, shown_end)));
        }
        let trailer = if shown == 0 {
            format!("[end of file: {total} lines]")
        } else if truncated || !whole_file {
            let mut note = format!("{PAGING_MARKER}{}-{} of {total}", offset + 1, shown_end);
            if truncated && complete == 0 {
                note.push_str(&format!(
                    "; line {} is wider than {budget_bytes} bytes",
                    offset + 1
                ));
            }
            if shown_end < total {
                note.push_str(&format!("; continue with offset {}", shown_end + 1));
            }
            note.push(']');
            note
        } else {
            String::new()
        };

        let mut output = ToolOutput::new(body, format!("read {} ({} lines)", display, shown))
            .with_ui(ToolUi::Read {
                path: display,
                lines: shown,
            });
        if !trailer.is_empty() {
            output = output.with_trailer(trailer);
        }
        if truncated && !is_blob {
            output = output.with_full(selected);
        }
        Ok(output)
    }
}

struct TextScan {
    total_lines: usize,
    total_bytes: u64,
    hash: String,
    selected: Vec<String>,
}

/// Streams the file a line at a time: validates UTF-8, counts every line and
/// hashes the whole content while retaining only the requested line window.
fn scan_text_file(
    path: &std::path::Path,
    display: &str,
    offset: usize,
    limit: usize,
) -> Result<TextScan, ToolError> {
    let mut file = std::fs::File::open(path)
        .map_err(|error| ToolError::Message(format!("{}: {error}", path.display())))?;
    let mut prefix = [0u8; 8192];
    let prefix_len = file
        .read(&mut prefix)
        .map_err(|error| ToolError::Message(format!("{}: {error}", path.display())))?;
    if is_binary(&prefix[..prefix_len]) {
        return Err(ToolError::Message(format!(
            "{display} is a binary file (only PNG/JPEG/WebP/GIF images and PDF are readable as attachments)"
        )));
    }
    file.seek(std::io::SeekFrom::Start(0))
        .map_err(|error| ToolError::Message(format!("{}: {error}", path.display())))?;
    let mut reader = std::io::BufReader::with_capacity(64 * 1024, file);
    let mut hasher = blake3::Hasher::new();
    let mut line = Vec::new();
    let mut line_start: u64 = 0;
    let mut total_bytes: u64 = 0;
    let mut total_lines: usize = 0;
    let mut selected = Vec::new();
    loop {
        line.clear();
        let read = reader
            .read_until(b'\n', &mut line)
            .map_err(|error| ToolError::Message(format!("{}: {error}", path.display())))?;
        if read == 0 {
            break;
        }
        hasher.update(&line);
        let mut content = line.as_slice();
        if let Some(stripped) = content.strip_suffix(b"\n") {
            content = stripped.strip_suffix(b"\r").unwrap_or(stripped);
        }
        let text = std::str::from_utf8(content).map_err(|error| {
            ToolError::Message(format!(
                "{display} is not valid UTF-8 (byte {}); refusing to rewrite it",
                line_start + error.valid_up_to() as u64
            ))
        })?;
        if total_lines >= offset && total_lines < offset.saturating_add(limit) {
            selected.push(text.to_string());
        }
        total_lines += 1;
        total_bytes += read as u64;
        line_start = total_bytes;
    }
    Ok(TextScan {
        total_lines,
        total_bytes,
        hash: hasher.finalize().to_hex().to_string(),
        selected,
    })
}
