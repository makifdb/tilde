use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{json, Value};
use tcode_core::{FileOp, Tool, ToolContext, ToolError, ToolOutput, ToolTier, ToolUi};
use tokio_util::sync::CancellationToken;

use crate::diagnostics::post_edit_diagnostics;
use crate::helpers::{
    display_relative, format_change_diff, lock_file, lossy, parse_args, record_read, utf8,
    verify_fresh, write_atomic,
};

const EDIT_DIFF_MAX_LINES: usize = 120;
const EDIT_DIFF_MAX_BYTES: usize = 4096;

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct EditArgs {
    path: String,
    edits: Vec<Edit>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Edit {
    old_text: String,
    new_text: String,
}

pub struct EditTool;

#[async_trait]
impl Tool for EditTool {
    fn name(&self) -> &str {
        "edit"
    }

    fn description(&self) -> &str {
        "Apply exact unique text replacements to a file that has not changed since it was read. The file must have been read with the read tool. Matching falls back to whole lines ignoring trailing whitespace; ambiguous or missing matches report line numbers."
    }

    fn prompt_guidelines(&self) -> &'static [&'static str] {
        &[
            "Use edit for file changes; shell writes are not tracked as reads. Read the file before editing. If a file changed since it was read, re-read it and retry.",
            "Keep each oldText unique and minimal; batch disjoint edits to the same file in one call.",
        ]
    }

    fn schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "path": { "type": "string" },
                "edits": {
                    "type": "array",
                    "minItems": 1,
                    "items": {
                        "type": "object",
                        "properties": {
                            "oldText": { "type": "string" },
                            "newText": { "type": "string" }
                        },
                        "required": ["oldText", "newText"],
                        "additionalProperties": false
                    }
                }
            },
            "required": ["path", "edits"],
            "additionalProperties": false
        })
    }

    fn tier(&self) -> ToolTier {
        ToolTier::Write
    }

    async fn execute(
        &self,
        ctx: &ToolContext,
        args: Value,
        cancel: CancellationToken,
    ) -> Result<ToolOutput, ToolError> {
        let args: EditArgs = parse_args(args)?;
        if args.edits.is_empty() {
            return Err(ToolError::Message("edits must not be empty".to_string()));
        }
        let path = ctx.resolve(&args.path, true)?;
        let _lock = lock_file(&path).await;
        let original_bytes = verify_fresh(ctx, &path)?;
        ctx.snapshots().snapshot_before_write(&path)?;

        let has_bom = original_bytes.starts_with(b"\xEF\xBB\xBF");
        let raw = if has_bom {
            &original_bytes[3..]
        } else {
            &original_bytes[..]
        };
        let display = display_relative(ctx, &path);
        let text = utf8(raw, &display)?;
        let (normalized, original_offsets) = normalize_line_endings_with_map(text);
        let lines = LineIndex::new(&normalized);

        let mut spans = Vec::with_capacity(args.edits.len());
        let mut loose = false;
        let mut indent_loose = false;
        for edit in &args.edits {
            if edit.old_text.is_empty() {
                return Err(ToolError::Message("oldText must not be empty".to_string()));
            }
            let (start, end, tier) = resolve_edit(&normalized, &lines, edit, &display)?;
            match tier {
                MatchTier::Whitespace => loose = true,
                MatchTier::Indentation => indent_loose = true,
                MatchTier::Exact => {}
            }
            spans.push((start, end, edit.new_text.clone()));
        }
        spans.sort_by_key(|(start, _, _)| *start);
        for pair in spans.windows(2) {
            if pair[0].1 > pair[1].0 {
                return Err(ToolError::Message(
                    "edits overlap in the original file".to_string(),
                ));
            }
        }
        let wanted: Vec<(usize, usize)> = spans
            .iter()
            .map(|(start, end, _)| lines.span(*start, *end))
            .collect();

        // Splice replacements back into the original bytes so unchanged lines
        // keep their original line endings instead of being rewritten globally.
        let mut output = String::with_capacity(text.len());
        let mut cursor = 0usize;
        for (start, end, replacement) in &spans {
            let start = original_offsets[*start];
            let end = original_offsets[*end];
            output.push_str(&text[cursor..start]);
            output.push_str(replacement);
            cursor = end;
        }
        output.push_str(&text[cursor..]);
        let mut bytes = Vec::with_capacity(output.len() + 3);
        if has_bom {
            bytes.extend_from_slice(b"\xEF\xBB\xBF");
        }
        bytes.extend_from_slice(output.as_bytes());

        let changed_lines =
            wanted
                .iter()
                .copied()
                .reduce(|(left_start, left_end), (right_start, right_end)| {
                    (left_start.min(right_start), left_end.max(right_end))
                });
        write_atomic(&path, &bytes)?;
        record_read(ctx, &path, &bytes)?;
        ctx.record_workspace_write(&path, FileOp::Edit, changed_lines);

        let before = lossy(&original_bytes);
        let after = lossy(&bytes);
        let mut content = format!("applied {} edit(s) to {}", args.edits.len(), display);
        if loose {
            content.push_str(" (line matching ignored trailing whitespace)");
        }
        if indent_loose {
            content.push_str(" (line matching ignored indentation)");
        }
        if let Some(diff) =
            format_change_diff(&before, &after, EDIT_DIFF_MAX_LINES, EDIT_DIFF_MAX_BYTES)
        {
            content.push_str("\n\n");
            content.push_str(&diff);
        }
        if let Some(diagnostics) =
            post_edit_diagnostics(ctx, &path, &String::from_utf8_lossy(&bytes), &cancel).await
        {
            content.push_str("\n\n");
            content.push_str(&diagnostics);
        }
        Ok(ToolOutput::new(
            content,
            format!("edited {} ({} edits)", display, args.edits.len()),
        )
        .with_ui(ToolUi::Edit {
            path: display,
            edits: args.edits.len(),
        }))
    }
}

/// Byte offsets of line starts. A trailing newline does not start a new line,
/// so the count matches `str::lines`.
struct LineIndex {
    starts: Vec<usize>,
}

impl LineIndex {
    fn new(text: &str) -> Self {
        let mut starts = if text.is_empty() { Vec::new() } else { vec![0] };
        for (index, byte) in text.bytes().enumerate() {
            if byte == b'\n' && index + 1 < text.len() {
                starts.push(index + 1);
            }
        }
        Self { starts }
    }

    fn len(&self) -> usize {
        self.starts.len()
    }

    fn start(&self, line: usize) -> usize {
        self.starts[line]
    }

    /// Byte offset just past `line`, including its newline when it has one.
    fn end(&self, source: &str, line: usize) -> usize {
        self.starts.get(line + 1).copied().unwrap_or(source.len())
    }

    fn text<'a>(&self, source: &'a str, line: usize) -> &'a str {
        source[self.start(line)..self.end(source, line)].trim_end_matches('\n')
    }

    fn line_of(&self, offset: usize) -> usize {
        self.starts
            .partition_point(|start| *start <= offset)
            .saturating_sub(1)
    }

    /// Half-open line range covered by the byte span `start..end`.
    fn span(&self, start: usize, end: usize) -> (usize, usize) {
        (self.line_of(start), self.line_of(end.saturating_sub(1)) + 1)
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum MatchTier {
    Exact,
    Whitespace,
    Indentation,
}

fn resolve_edit(
    source: &str,
    lines: &LineIndex,
    edit: &Edit,
    path: &str,
) -> Result<(usize, usize, MatchTier), ToolError> {
    let exact: Vec<(usize, usize)> = source
        .match_indices(&edit.old_text)
        .map(|(start, found)| (start, start + found.len()))
        .collect();
    match exact.len() {
        1 => Ok((exact[0].0, exact[0].1, MatchTier::Exact)),
        0 => {
            let loose = line_matches(source, lines, &edit.old_text);
            match loose.len() {
                0 => {
                    let indent = line_matches_indent(source, lines, &edit.old_text);
                    match indent.len() {
                        0 => Err(not_found(source, lines, path, &edit.old_text)),
                        1 => Ok((indent[0].0, indent[0].1, MatchTier::Indentation)),
                        _ => Err(ambiguous(path, &indent, lines)),
                    }
                }
                1 => Ok((loose[0].0, loose[0].1, MatchTier::Whitespace)),
                _ => Err(ambiguous(path, &loose, lines)),
            }
        }
        _ => Err(ambiguous(path, &exact, lines)),
    }
}

/// Whole-line matching that ignores trailing whitespace on either side. The
/// returned span covers the text that matched, not the whitespace it ignored.
fn line_matches(source: &str, lines: &LineIndex, old_text: &str) -> Vec<(usize, usize)> {
    let trailing_newline = old_text.ends_with('\n');
    let mut expected: Vec<&str> = old_text.split('\n').collect();
    if trailing_newline {
        expected.pop();
    }
    if expected.is_empty() || lines.len() < expected.len() {
        return Vec::new();
    }
    let mut found = Vec::new();
    for start in 0..=lines.len() - expected.len() {
        let matched = expected.iter().enumerate().all(|(offset, wanted)| {
            lines.text(source, start + offset).trim_end() == wanted.trim_end()
        });
        if !matched {
            continue;
        }
        let last = start + expected.len() - 1;
        let end = if trailing_newline {
            lines.end(source, last)
        } else {
            lines.start(last) + lines.text(source, last).trim_end().len()
        };
        found.push((lines.start(start), end));
    }
    found
}

/// Whole-line matching that ignores leading and trailing whitespace on either
/// side. Used only when exact and trailing-whitespace matching both fail.
fn line_matches_indent(source: &str, lines: &LineIndex, old_text: &str) -> Vec<(usize, usize)> {
    let trailing_newline = old_text.ends_with('\n');
    let mut expected: Vec<&str> = old_text.split('\n').collect();
    if trailing_newline {
        expected.pop();
    }
    if expected.is_empty() || lines.len() < expected.len() {
        return Vec::new();
    }
    let mut found = Vec::new();
    for start in 0..=lines.len() - expected.len() {
        let matched = expected
            .iter()
            .enumerate()
            .all(|(offset, wanted)| lines.text(source, start + offset).trim() == wanted.trim());
        if !matched {
            continue;
        }
        let last = start + expected.len() - 1;
        let end = if trailing_newline {
            lines.end(source, last)
        } else {
            lines.start(last) + lines.text(source, last).trim_end().len()
        };
        found.push((lines.start(start), end));
    }
    found
}

fn ambiguous(path: &str, matches: &[(usize, usize)], lines: &LineIndex) -> ToolError {
    const SHOWN: usize = 5;
    let total = matches.len();
    let mut at: Vec<String> = matches
        .iter()
        .take(SHOWN)
        .map(|(start, _)| (lines.line_of(*start) + 1).to_string())
        .collect();
    if total > SHOWN {
        at.push(format!("and {} more", total - SHOWN));
    }
    ToolError::Message(format!(
        "oldText is not unique in {path} ({total} matches at lines {}); add surrounding context to pick one",
        at.join(", ")
    ))
}

fn not_found(source: &str, lines: &LineIndex, path: &str, old_text: &str) -> ToolError {
    let probe = old_text
        .lines()
        .map(str::trim_end)
        .find(|line| !line.trim().is_empty())
        .unwrap_or("")
        .trim();
    match closest_line(source, lines, probe) {
        Some(line) => ToolError::Message(format!(
            "oldText not found in {path}; closest region:\n{}\ncopy oldText from it after reading",
            context_block(source, lines, line, 2)
        )),
        None => ToolError::Message(format!(
            "oldText not found in {path}; no line resembles the start of it"
        )),
    }
}

fn normalize_line_endings_with_map(text: &str) -> (String, Vec<usize>) {
    let mut normalized = String::with_capacity(text.len());
    let mut offsets = Vec::with_capacity(text.len() + 1);
    let bytes = text.as_bytes();
    let mut index = 0usize;
    while index < text.len() {
        let ch = text[index..].chars().next().expect("valid char boundary");
        if ch == '\r' && bytes.get(index + 1) == Some(&b'\n') {
            normalized.push('\n');
            offsets.push(index);
            index += 2;
            continue;
        }
        normalized.push(ch);
        for offset in 0..ch.len_utf8() {
            offsets.push(index + offset);
        }
        index += ch.len_utf8();
    }
    offsets.push(text.len());
    (normalized, offsets)
}

/// The line that best resembles `probe`: an exact line wins, then containment,
/// then the longest common prefix. Weak matches are rejected rather than
/// pointing the model at an unrelated region.
fn closest_line(source: &str, lines: &LineIndex, probe: &str) -> Option<usize> {
    const MIN_PREFIX: usize = 4;
    if probe.is_empty() {
        return None;
    }
    let mut best: Option<(usize, usize)> = None;
    for line in 0..lines.len() {
        let text = lines.text(source, line).trim();
        if text.is_empty() {
            continue;
        }
        let score = if text == probe {
            probe.len() * 2
        } else if text.contains(probe) {
            probe.len()
        } else if probe.contains(text) && text.len() >= MIN_PREFIX {
            text.len()
        } else {
            common_prefix(text, probe)
        };
        if score < MIN_PREFIX {
            continue;
        }
        if best.is_none_or(|(current, _)| score > current) {
            best = Some((score, line));
        }
    }
    best.map(|(_, line)| line)
}

fn common_prefix(left: &str, right: &str) -> usize {
    let mut length = 0;
    for (a, b) in left.chars().zip(right.chars()) {
        if a != b {
            break;
        }
        length += a.len_utf8();
    }
    length
}

fn context_block(source: &str, lines: &LineIndex, line: usize, radius: usize) -> String {
    let first = line.saturating_sub(radius);
    let last = (line + radius).min(lines.len().saturating_sub(1));
    (first..=last)
        .map(|index| format!("{}\t{}", index + 1, lines.text(source, index)))
        .collect::<Vec<_>>()
        .join("\n")
}
