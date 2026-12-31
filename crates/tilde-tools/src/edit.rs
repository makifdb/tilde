use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{json, Value};
use tilde_core::{FileOp, Tool, ToolContext, ToolError, ToolOutput, ToolTier, ToolUi};
use tokio_util::sync::CancellationToken;

use crate::diagnostics::post_edit_diagnostics;
use crate::helpers::{
    display_relative, format_change_diff, lock_file, lossy, parse_args, read_bytes, utf8,
    write_atomic,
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
    #[serde(default)]
    replace_all: bool,
}

pub struct EditTool;

#[async_trait]
impl Tool for EditTool {
    fn name(&self) -> &str {
        "edit"
    }

    fn description(&self) -> &str {
        "Apply exact text replacements to a file. The file is read fresh at edit time, so a prior read or external formatter is not required. Each edit must match uniquely unless replaceAll is true; identical edits are ignored. Matching falls back to whole lines ignoring trailing whitespace, then indentation, then equivalent Unicode punctuation/whitespace; ambiguous or missing matches report line numbers and snippets."
    }

    fn prompt_guidelines(&self) -> &'static [&'static str] {
        &[
            "Use edit for targeted file changes; it reads the file fresh, so a prior read or external formatter does not block editing.",
            "Keep each oldText unique and minimal; batch disjoint edits to the same file in one call. If edit reports oldText not found, re-read the file and copy the current text instead of retrying the same anchor.",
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
                            "newText": { "type": "string" },
                            "replaceAll": {
                                "type": "boolean",
                                "description": "Replace every non-overlapping occurrence of oldText instead of requiring a unique match"
                            }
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
        let args: EditArgs = parse_args(normalize_edit_args(args))?;
        if args.edits.is_empty() {
            return Err(ToolError::Message("edits must not be empty".to_string()));
        }
        let path = ctx.resolve(&args.path, true)?;
        let _lock = lock_file(&path).await;
        let original_bytes = read_bytes(&path)?;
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
        let mut punctuation_loose = false;
        let mut applied = 0usize;
        let mut skipped = 0usize;
        for (index, edit) in args.edits.iter().enumerate() {
            if edit.old_text.is_empty() {
                return Err(ToolError::Message("oldText must not be empty".to_string()));
            }
            if edit.old_text == edit.new_text {
                skipped += 1;
                continue;
            }
            let matches = resolve_edit_matches(&normalized, &lines, edit, &display)
                .map_err(|error| with_peer_note(ctx, &path, &display, error))?;
            if !edit.replace_all && matches.len() > 1 {
                let ranges: Vec<(usize, usize)> = matches
                    .iter()
                    .map(|(start, end, _)| (*start, *end))
                    .collect();
                return Err(ambiguous(&normalized, &display, &ranges, &lines));
            }
            for (start, end, tier) in matches {
                match tier {
                    MatchTier::Whitespace => loose = true,
                    MatchTier::Indentation => indent_loose = true,
                    MatchTier::Punctuation => punctuation_loose = true,
                    MatchTier::Exact => {}
                }
                spans.push((start, end, edit.new_text.clone(), index));
                applied += 1;
            }
        }
        if applied == 0 {
            return Err(ToolError::Message(format!(
                "no changes to apply to {display}: oldText and newText are identical"
            )));
        }
        spans.sort_by_key(|(start, _, _, _)| *start);
        for pair in spans.windows(2) {
            if pair[0].1 > pair[1].0 {
                return Err(ToolError::Message(format!(
                    "edits[{}] and edits[{}] overlap in {display}. Merge them into one edit or target disjoint regions.",
                    pair[0].3, pair[1].3
                )));
            }
        }
        let wanted: Vec<(usize, usize)> = spans
            .iter()
            .map(|(start, end, _, _)| lines.span(*start, *end))
            .collect();

        // Splice replacements back into the original bytes so unchanged lines
        // keep their original line endings instead of being rewritten globally.
        let mut output = String::with_capacity(text.len());
        let mut cursor = 0usize;
        for (start, end, replacement, _) in &spans {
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
        ctx.record_workspace_write(&path, FileOp::Edit, changed_lines);

        let before = lossy(&original_bytes);
        let after = lossy(&bytes);
        let mut content = format!("applied {applied} edit(s) to {display}");
        if skipped > 0 {
            content.push_str(&format!(
                " (ignored {skipped} identical edit{})",
                if skipped == 1 { "" } else { "s" }
            ));
        }
        if loose {
            content.push_str(" (line matching ignored trailing whitespace)");
        }
        if indent_loose {
            content.push_str(" (line matching ignored indentation)");
        }
        if punctuation_loose {
            content.push_str(" (line matching normalized Unicode punctuation/whitespace)");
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
            format!(
                "edited {} ({} {})",
                display,
                applied,
                if applied == 1 { "edit" } else { "edits" }
            ),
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
    Punctuation,
}

/// Accepts the argument shapes models commonly emit for edits: legacy
/// top-level `oldText`/`newText`, snake_case keys, a JSON-string `edits`, or a
/// single edit object instead of an array.
fn normalize_edit_args(mut args: Value) -> Value {
    let Some(object) = args.as_object_mut() else {
        return args;
    };
    if !object.contains_key("path") {
        if let Some(path) = object
            .get("file_path")
            .or_else(|| object.get("filePath"))
            .cloned()
        {
            object.insert("path".to_string(), path);
        }
    }
    let mut edits: Vec<Value> = match object.get("edits") {
        Some(Value::String(raw)) => match serde_json::from_str::<Value>(raw) {
            Ok(parsed) => collect_edit_values(parsed),
            Err(_) => return args,
        },
        Some(value) => collect_edit_values(value.clone()),
        None => Vec::new(),
    };
    if let (Some(old), Some(new)) = (object.remove("oldText"), object.remove("newText")) {
        edits.push(json!({ "oldText": old, "newText": new }));
    }
    if let (Some(old), Some(new)) = (object.remove("old_text"), object.remove("new_text")) {
        edits.push(json!({ "oldText": old, "newText": new }));
    }
    if edits.is_empty() {
        return args;
    }
    let replace_all = object
        .remove("replaceAll")
        .or_else(|| object.remove("replace_all"));
    let mut edits = edits
        .into_iter()
        .map(normalize_edit_entry)
        .collect::<Vec<_>>();
    if let Some(replace_all) = replace_all {
        for edit in &mut edits {
            if let Some(entry) = edit.as_object_mut() {
                entry
                    .entry("replaceAll".to_string())
                    .or_insert_with(|| replace_all.clone());
            }
        }
    }
    if let Some(object) = args.as_object_mut() {
        object.insert("edits".to_string(), Value::Array(edits));
    }
    args
}

fn collect_edit_values(value: Value) -> Vec<Value> {
    match value {
        Value::Array(items) => items,
        Value::Object(_) => vec![value],
        _ => Vec::new(),
    }
}

fn normalize_edit_entry(mut entry: Value) -> Value {
    let Some(object) = entry.as_object_mut() else {
        return entry;
    };
    let old = object
        .remove("oldText")
        .or_else(|| object.remove("old_text"))
        .or_else(|| object.remove("old_string"))
        .or_else(|| object.remove("oldString"));
    let new = object
        .remove("newText")
        .or_else(|| object.remove("new_text"))
        .or_else(|| object.remove("new_string"))
        .or_else(|| object.remove("newString"));
    let replace_all = object
        .remove("replaceAll")
        .or_else(|| object.remove("replace_all"));
    let mut normalized = serde_json::Map::new();
    if let Some(old) = old {
        normalized.insert("oldText".to_string(), old);
    }
    if let Some(new) = new {
        normalized.insert("newText".to_string(), new);
    }
    if let Some(replace_all) = replace_all {
        normalized.insert("replaceAll".to_string(), replace_all);
    }
    Value::Object(normalized)
}

fn with_peer_note(
    ctx: &ToolContext,
    path: &std::path::Path,
    display: &str,
    error: ToolError,
) -> ToolError {
    let message = error.to_string();
    if !message.contains("oldText not found") {
        return ToolError::Message(message);
    }
    match ctx.last_peer_write(path) {
        Some(touch) => ToolError::Message(format!(
            "{message}\nnote: {display} was last {} by agent {}; the file changed since your copy",
            touch.op.verb(),
            touch.agent
        )),
        None => ToolError::Message(message),
    }
}

fn resolve_edit_matches(
    source: &str,
    lines: &LineIndex,
    edit: &Edit,
    path: &str,
) -> Result<Vec<(usize, usize, MatchTier)>, ToolError> {
    let exact: Vec<(usize, usize)> = source
        .match_indices(&edit.old_text)
        .map(|(start, found)| (start, start + found.len()))
        .collect();
    let matches: Vec<(usize, usize, MatchTier)> = if !exact.is_empty() {
        exact
            .into_iter()
            .map(|(start, end)| (start, end, MatchTier::Exact))
            .collect()
    } else {
        let loose = line_matches(source, lines, &edit.old_text);
        if !loose.is_empty() {
            loose
                .into_iter()
                .map(|(start, end)| (start, end, MatchTier::Whitespace))
                .collect()
        } else {
            let indent = line_matches_indent(source, lines, &edit.old_text);
            if !indent.is_empty() {
                indent
                    .into_iter()
                    .map(|(start, end)| (start, end, MatchTier::Indentation))
                    .collect()
            } else {
                let normalized = line_matches_normalized(source, lines, &edit.old_text);
                if normalized.is_empty() {
                    return Err(not_found(
                        source,
                        lines,
                        path,
                        &edit.old_text,
                        &edit.new_text,
                    ));
                }
                normalized
                    .into_iter()
                    .map(|(start, end)| (start, end, MatchTier::Punctuation))
                    .collect()
            }
        }
    };
    if edit.replace_all {
        let mut non_overlapping: Vec<(usize, usize, MatchTier)> = Vec::new();
        for candidate in matches {
            if non_overlapping
                .last()
                .is_some_and(|(_, end, _)| candidate.0 < *end)
            {
                continue;
            }
            non_overlapping.push(candidate);
        }
        return Ok(non_overlapping);
    }
    Ok(matches)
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

/// Whole-line matching after normalizing common Unicode punctuation (dashes,
/// curly quotes) and whitespace to ASCII, mirroring `git apply` tolerance.
fn line_matches_normalized(source: &str, lines: &LineIndex, old_text: &str) -> Vec<(usize, usize)> {
    let trailing_newline = old_text.ends_with('\n');
    let mut expected: Vec<String> = old_text.split('\n').map(normalize_punctuation).collect();
    if trailing_newline {
        expected.pop();
    }
    if expected.is_empty() || lines.len() < expected.len() {
        return Vec::new();
    }
    let mut found = Vec::new();
    for start in 0..=lines.len() - expected.len() {
        let matched = expected.iter().enumerate().all(|(offset, wanted)| {
            normalize_punctuation(lines.text(source, start + offset)) == *wanted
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

fn normalize_punctuation(line: &str) -> String {
    line.trim()
        .chars()
        .map(|ch| match ch {
            '\u{2010}'..='\u{2015}' | '\u{2212}' => '-',
            '\u{2018}'..='\u{201B}' => '\'',
            '\u{201C}'..='\u{201F}' => '"',
            '\u{00A0}' | '\u{2002}'..='\u{200A}' | '\u{202F}' | '\u{205F}' | '\u{3000}' => ' ',
            other => other,
        })
        .collect()
}

fn ambiguous(source: &str, path: &str, matches: &[(usize, usize)], lines: &LineIndex) -> ToolError {
    const SHOWN: usize = 5;
    const SNIPPET_CHARS: usize = 120;
    let total = matches.len();
    let mut at: Vec<String> = matches
        .iter()
        .take(SHOWN)
        .map(|(start, _)| (lines.line_of(*start) + 1).to_string())
        .collect();
    if total > SHOWN {
        at.push(format!("and {} more", total - SHOWN));
    }
    let snippets: Vec<String> = matches
        .iter()
        .take(SHOWN)
        .map(|(start, _)| {
            let line = lines.line_of(*start);
            let text = lines.text(source, line);
            let clipped: String = text.trim().chars().take(SNIPPET_CHARS).collect();
            format!("{}\t{}", line + 1, clipped)
        })
        .collect();
    ToolError::Message(format!(
        "oldText is not unique in {path} ({total} matches at lines {}); add surrounding context to pick one\nMatches:\n{}",
        at.join(", "),
        snippets.join("\n")
    ))
}

fn not_found(
    source: &str,
    lines: &LineIndex,
    path: &str,
    old_text: &str,
    new_text: &str,
) -> ToolError {
    let probe = old_text
        .lines()
        .map(str::trim_end)
        .find(|line| !line.trim().is_empty())
        .unwrap_or("")
        .trim();
    let replacement = new_text.trim();
    if replacement.chars().count() >= 20 && source.contains(replacement) {
        return ToolError::Message(format!(
            "oldText not found in {path}; newText is already in the file, so this edit may already be applied"
        ));
    }
    match closest_line(source, lines, probe) {
        Some(line) => ToolError::Message(format!(
            "oldText not found in {path}; closest region:\n{}\nre-read the file and copy oldText from the current contents",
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
