use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{json, Value};
use tcode_core::{FileOp, Tool, ToolContext, ToolError, ToolOutput, ToolReview, ToolUi};
use tcode_core::{RiskLevel, ToolTier};
use tokio_util::sync::CancellationToken;

use crate::helpers::{display_relative, parse_args, write_atomic};

pub const PLAN_DIR: &str = ".tcode/plans";
pub const DEFAULT_PLAN_FILE: &str = ".tcode/plans/plan.md";

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PlanArgs {
    content: String,
    #[serde(default)]
    path: Option<String>,
}

/// Writes an implementation plan under `.tcode/plans/`. Plan mode allows
/// this tool while denying all other writes and shell commands.
pub struct PlanTool;

#[async_trait]
impl Tool for PlanTool {
    fn name(&self) -> &str {
        "plan"
    }

    fn description(&self) -> &str {
        "Write the implementation plan to .tcode/plans/plan.md (or a .md file under .tcode/plans/; a bare filename like plan.md is placed there). Use this in plan mode instead of editing workspace files."
    }

    fn prompt_guidelines(&self) -> &'static [&'static str] {
        &["Use plan in plan mode to write .tcode/plans/plan.md with context, files and symbols to change, ordered steps, risks, and verification commands."]
    }

    fn schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "content": {
                    "type": "string",
                    "description": "Complete Markdown implementation plan"
                },
                "path": {
                    "type": "string",
                    "description": "Optional .md path under .tcode/plans/; a bare filename is placed there; defaults to .tcode/plans/plan.md"
                }
            },
            "required": ["content"],
            "additionalProperties": false
        })
    }

    fn tier(&self) -> ToolTier {
        ToolTier::Write
    }

    fn review(&self, args: &Value) -> Result<ToolReview, ToolError> {
        let args: PlanArgs = parse_args(args.clone())?;
        let path = normalize_plan_path(args.path.as_deref());
        Ok(ToolReview::new(
            format!("save plan to {path} ({} bytes)", args.content.len()),
            RiskLevel::Low,
        ))
    }

    async fn execute(
        &self,
        ctx: &ToolContext,
        args: Value,
        _cancel: CancellationToken,
    ) -> Result<ToolOutput, ToolError> {
        let args: PlanArgs = parse_args(args)?;
        if args.content.trim().is_empty() {
            return Err(ToolError::Message(
                "plan content must not be empty".to_string(),
            ));
        }
        let plans_dir = ctx.cwd().join(PLAN_DIR);
        std::fs::create_dir_all(&plans_dir).map_err(ToolError::io)?;
        let requested = normalize_plan_path(args.path.as_deref());
        if !requested.ends_with(".md") {
            return Err(ToolError::Message(
                "plan path must end with .md".to_string(),
            ));
        }
        let requested_path = std::path::Path::new(&requested);
        let candidate = if requested_path.is_absolute() {
            requested_path.to_path_buf()
        } else {
            ctx.cwd().join(requested_path)
        };
        if candidate
            .components()
            .any(|component| matches!(component, std::path::Component::ParentDir))
            || !candidate.starts_with(&plans_dir)
        {
            return Err(ToolError::PathDenied(format!(
                "plan files must stay under {PLAN_DIR}; use {PLAN_DIR}/<name>.md"
            )));
        }
        let path = ctx.resolve(&requested, true)?;
        let plans_canonical = plans_dir
            .canonicalize()
            .map_err(|error| ToolError::PathDenied(format!("{}: {error}", plans_dir.display())))?;
        if !path.starts_with(&plans_canonical) {
            return Err(ToolError::PathDenied(format!(
                "plan files must stay under {}",
                PLAN_DIR
            )));
        }
        let parent = path
            .parent()
            .ok_or_else(|| ToolError::PathDenied("plan path has no parent".to_string()))?;
        std::fs::create_dir_all(parent).map_err(ToolError::io)?;
        ctx.snapshots().snapshot_before_write(&path)?;
        let bytes = args.content.as_bytes();
        write_atomic(&path, bytes)?;
        let display = display_relative(ctx, &path);
        ctx.record_workspace_write(&path, FileOp::Write, None);
        Ok(ToolOutput::new(
            format!(
                "plan saved to {display} ({} bytes)\nThe user can approve it with /plan approve or discard it with /plan discard.",
                bytes.len()
            ),
            format!("plan saved: {display}"),
        )
        .with_ui(ToolUi::Write {
            path: display,
            bytes: bytes.len(),
        }))
    }
}

/// Maps a bare relative filename (`plan.md`) to `.tcode/plans/plan.md`, the
/// same way the default path lands there, while still rejecting paths that
/// escape the plans directory.
fn normalize_plan_path(path: Option<&str>) -> String {
    let requested = path
        .map(str::trim)
        .filter(|path| !path.is_empty())
        .unwrap_or(DEFAULT_PLAN_FILE);
    let parsed = std::path::Path::new(requested);
    let mut components = parsed.components();
    if !parsed.is_absolute()
        && matches!(components.next(), Some(std::path::Component::Normal(_)))
        && components.next().is_none()
    {
        return format!("{PLAN_DIR}/{requested}");
    }
    requested.to_string()
}
