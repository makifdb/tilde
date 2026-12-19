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
        "Write the implementation plan to .tcode/plans/plan.md. Use this in plan mode instead of editing workspace files."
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
                }
            },
            "required": ["content"],
            "additionalProperties": false
        })
    }

    fn lazy(&self) -> bool {
        true
    }

    fn tier(&self) -> ToolTier {
        ToolTier::Write
    }

    fn review(&self, args: &Value) -> Result<ToolReview, ToolError> {
        let args: PlanArgs = parse_args(args.clone())?;
        Ok(ToolReview::new(
            format!(
                "save plan to {DEFAULT_PLAN_FILE} ({} bytes)",
                args.content.len()
            ),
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
        let path = ctx.resolve(DEFAULT_PLAN_FILE, true)?;
        let plans_canonical = plans_dir
            .canonicalize()
            .map_err(|error| ToolError::PathDenied(format!("{}: {error}", plans_dir.display())))?;
        if !path.starts_with(&plans_canonical) {
            return Err(ToolError::PathDenied(format!(
                "plan files must stay under {PLAN_DIR}"
            )));
        }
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
