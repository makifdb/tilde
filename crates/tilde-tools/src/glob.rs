use async_trait::async_trait;
use globset::Glob;
use ignore::WalkBuilder;
use serde::Deserialize;
use serde_json::{json, Value};
use std::path::Path;
use tilde_core::{Tool, ToolContext, ToolError, ToolOutput, ToolTier, ToolUi};
use tokio_util::sync::CancellationToken;

use crate::helpers::{display_relative, parse_args};

#[derive(Debug, Deserialize)]
struct GlobArgs {
    pattern: String,
    #[serde(default)]
    path: Option<String>,
}

pub struct GlobTool;

#[async_trait]
impl Tool for GlobTool {
    fn name(&self) -> &str {
        "glob"
    }

    fn description(&self) -> &str {
        "Find files by glob pattern. Respects ignore files; returns at most 1000 paths."
    }

    fn prompt_guidelines(&self) -> &'static [&'static str] {
        &[
            "Use glob to find files by path pattern instead of shell find/ls. Patterns are relative to path (default: the workspace root); absolute path roots outside the workspace are allowed, credential stores are denied.",
        ]
    }

    fn schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "pattern": {
                    "type": "string",
                    "description": "Relative glob pattern; \"..\" and absolute patterns are rejected"
                },
                "path": {
                    "type": "string",
                    "description": "Directory to start from; defaults to the workspace root. Absolute paths outside the workspace are allowed; credential stores are denied"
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
        let args: GlobArgs = parse_args(args)?;
        let pattern_path = Path::new(&args.pattern);
        // `has_root` also catches rooted paths like `/etc/*.conf` on Windows,
        // where they are rooted but not drive-absolute.
        if pattern_path.is_absolute() || pattern_path.has_root() {
            return Err(ToolError::Message(
                "glob: absolute pattern not permitted; pass a relative pattern and optionally path"
                    .to_string(),
            ));
        }
        if args.pattern.split(['/', '\\']).any(|part| part == "..") {
            return Err(ToolError::Message(
                "glob: \"..\" is not permitted in the pattern".to_string(),
            ));
        }
        let matcher = Glob::new(&args.pattern)
            .map_err(|error| ToolError::Message(format!("invalid glob: {error}")))?
            .compile_matcher();
        let start = match &args.path {
            Some(path) => ctx.resolve_read(path)?,
            None => ctx.cwd().to_path_buf(),
        };

        let mut builder = WalkBuilder::new(&start);
        builder
            .hidden(false)
            .git_ignore(true)
            .git_global(true)
            .git_exclude(true)
            .filter_entry(|entry| entry.file_name() != ".git");

        let mut results = Vec::new();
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
            let relative = path.strip_prefix(ctx.cwd()).unwrap_or(path);
            if matcher.is_match(relative) || matcher.is_match(path.file_name().unwrap_or_default())
            {
                results.push(display_relative(ctx, path));
                if results.len() >= 1000 {
                    break;
                }
            }
        }
        results.sort();

        let content = if results.is_empty() {
            format!("no files match {}", args.pattern)
        } else {
            results.join("\n")
        };
        let trailer = if results.len() >= 1000 {
            "[1000 result limit reached]"
        } else {
            ""
        };
        Ok(ToolOutput::new(
            content,
            format!(
                "glob: {} file{}",
                results.len(),
                if results.len() == 1 { "" } else { "s" }
            ),
        )
        .with_trailer(trailer)
        .with_ui(ToolUi::Glob {
            pattern: args.pattern.clone(),
            files: results.len(),
        }))
    }
}
