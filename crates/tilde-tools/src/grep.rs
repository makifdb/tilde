use async_trait::async_trait;
use globset::Glob;
use ignore::WalkBuilder;
use regex::Regex;
use serde::Deserialize;
use serde_json::{json, Value};
use tilde_core::{Tool, ToolContext, ToolError, ToolOutput, ToolTier, ToolUi};
use tokio_util::sync::CancellationToken;

use crate::helpers::{display_relative, is_binary, lossy, parse_args};
use tilde_core::util::truncate_bytes;

const MAX_CONTEXT_LINES: usize = 20;
const MAX_MATCHES: usize = 100;

#[derive(Debug, Deserialize)]
struct GrepArgs {
    pattern: String,
    #[serde(default)]
    path: Option<String>,
    #[serde(default)]
    glob: Option<String>,
    #[serde(default)]
    before: usize,
    #[serde(default)]
    after: usize,
    #[serde(default)]
    max_results: Option<usize>,
    #[serde(default)]
    start_line: Option<usize>,
    #[serde(default)]
    end_line: Option<usize>,
}

pub struct GrepTool;

#[async_trait]
impl Tool for GrepTool {
    fn name(&self) -> &str {
        "grep"
    }

    fn description(&self) -> &str {
        "Search file contents with a regex. Respects ignore files; returns at most 100 matches with optional context lines."
    }

    fn prompt_guidelines(&self) -> &'static [&'static str] {
        &[
            "Use grep for exact text or regex search with line numbers; set before/after to include context lines instead of shell grep -A/-B or sed.",
            "Use read with offset/limit to inspect a specific line range; shell cat/sed/grep output is not tracked as a read and does not satisfy the edit guard.",
        ]
    }

    fn schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "pattern": { "type": "string" },
                "path": {
                    "type": "string",
                    "description": "File or directory to search; defaults to the workspace root. Absolute paths outside the workspace are allowed; credential stores are denied"
                },
                "glob": { "type": "string", "description": "Optional file glob filter" },
                "before": {
                    "type": "integer",
                    "minimum": 0,
                    "maximum": MAX_CONTEXT_LINES,
                    "description": "Context lines before each match (like grep -B)"
                },
                "after": {
                    "type": "integer",
                    "minimum": 0,
                    "maximum": MAX_CONTEXT_LINES,
                    "description": "Context lines after each match (like grep -A)"
                },
                "max_results": {
                    "type": "integer",
                    "minimum": 1,
                    "maximum": MAX_MATCHES,
                    "description": "Maximum number of matches to return (default 100)"
                },
                "start_line": {
                    "type": "integer",
                    "minimum": 1,
                    "description": "Only search lines at or after this 1-based line number"
                },
                "end_line": {
                    "type": "integer",
                    "minimum": 1,
                    "description": "Only search lines at or before this 1-based line number"
                }
            },
            "required": ["pattern"],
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
        let args: GrepArgs = parse_args(args)?;
        let regex = Regex::new(&args.pattern)
            .map_err(|error| ToolError::Message(format!("invalid regex: {error}")))?;
        let start = match &args.path {
            Some(path) => ctx.resolve_read(path)?,
            None => ctx.cwd().to_path_buf(),
        };
        let glob = match &args.glob {
            Some(glob) => Some(
                Glob::new(glob)
                    .map_err(|error| ToolError::Message(format!("invalid glob: {error}")))?
                    .compile_matcher(),
            ),
            None => None,
        };
        let before = args.before.min(MAX_CONTEXT_LINES);
        let after = args.after.min(MAX_CONTEXT_LINES);
        let limit = args
            .max_results
            .unwrap_or(MAX_MATCHES)
            .clamp(1, MAX_MATCHES);

        let mut matches = Vec::new();
        let mut hit_total = 0usize;
        let mut builder = WalkBuilder::new(&start);
        builder
            .hidden(false)
            .git_ignore(true)
            .git_global(true)
            .git_exclude(true)
            .filter_entry(|entry| entry.file_name() != ".git");

        for entry in builder.build() {
            let entry = match entry {
                Ok(entry) => entry,
                Err(_) => continue,
            };
            if !entry
                .file_type()
                .map(|file_type| file_type.is_file())
                .unwrap_or(false)
            {
                continue;
            }
            let path = entry.path();
            if let Some(glob) = &glob {
                let relative = path.strip_prefix(ctx.cwd()).unwrap_or(path);
                if !glob.is_match(relative) && !glob.is_match(path.file_name().unwrap_or_default())
                {
                    continue;
                }
            }
            let bytes = match std::fs::read(path) {
                Ok(bytes) => bytes,
                Err(_) => continue,
            };
            if is_binary(&bytes) || bytes.len() > 2 * 1024 * 1024 {
                continue;
            }
            let text = lossy(&bytes);
            let lines: Vec<&str> = text.lines().collect();
            let remaining = limit.saturating_sub(hit_total);
            let hits: Vec<usize> = lines
                .iter()
                .enumerate()
                .filter(|(index, line)| {
                    let line_number = index + 1;
                    args.start_line.is_none_or(|start| line_number >= start)
                        && args.end_line.is_none_or(|end| line_number <= end)
                        && regex.is_match(line)
                })
                .map(|(index, _)| index)
                .take(remaining)
                .collect();
            if hits.is_empty() {
                continue;
            }
            hit_total += hits.len();
            let relative = display_relative(ctx, path);
            if before == 0 && after == 0 {
                for hit in hits {
                    matches.push(format!(
                        "{}:{}:{}",
                        relative,
                        hit + 1,
                        truncate_bytes(lines[hit], 500)
                    ));
                }
                continue;
            }
            let mut windows: Vec<(usize, usize)> = Vec::new();
            for &hit in &hits {
                let start = hit.saturating_sub(before);
                let end = (hit + after + 1).min(lines.len());
                match windows.last_mut() {
                    Some((_, last_end)) if start <= *last_end => {
                        *last_end = (*last_end).max(end);
                    }
                    _ => windows.push((start, end)),
                }
            }
            for (window_index, (start, end)) in windows.iter().enumerate() {
                if window_index > 0 {
                    matches.push("--".to_string());
                }
                for (index, line) in lines.iter().enumerate().take(*end).skip(*start) {
                    let separator = if hits.contains(&index) { ':' } else { '-' };
                    matches.push(format!(
                        "{}{}{}{}{}",
                        relative,
                        separator,
                        index + 1,
                        separator,
                        truncate_bytes(line, 500)
                    ));
                }
            }
            if hit_total >= limit {
                break;
            }
        }

        if matches.is_empty() {
            return Ok(ToolOutput::new(
                format!("no matches for {}", args.pattern),
                "grep: 0 matches".to_string(),
            )
            .with_ui(ToolUi::Search {
                pattern: args.pattern.clone(),
                matches: 0,
            }));
        }
        let trailer = if hit_total >= limit {
            format!("[{limit} match limit reached]")
        } else {
            String::new()
        };
        Ok(
            ToolOutput::new(matches.join("\n"), format!("grep: {hit_total} matches"))
                .with_trailer(trailer.as_str())
                .with_ui(ToolUi::Search {
                    pattern: args.pattern.clone(),
                    matches: hit_total,
                }),
        )
    }
}
