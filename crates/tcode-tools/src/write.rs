use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{json, Value};
use tcode_core::{FileOp, Tool, ToolContext, ToolError, ToolOutput, ToolTier, ToolUi};
use tokio_util::sync::CancellationToken;

use crate::diagnostics::post_edit_diagnostics;
use crate::helpers::{
    display_relative, format_change_diff, lock_file, lossy, parse_args, record_read,
    verify_full_read, write_atomic,
};

const WRITE_DIFF_MAX_LINES: usize = 60;
const WRITE_DIFF_MAX_BYTES: usize = 4096;

#[derive(Debug, Deserialize)]
struct WriteArgs {
    path: String,
    content: String,
}

pub struct WriteTool;

#[async_trait]
impl Tool for WriteTool {
    fn name(&self) -> &str {
        "write"
    }

    fn description(&self) -> &str {
        "Create or replace a file, creating missing parent directories. Existing files must be read in full first and must not have changed."
    }

    fn prompt_guidelines(&self) -> &'static [&'static str] {
        &["Use write only for new files or complete rewrites of files you have read in full; prefer edit for targeted changes. Missing parent directories are created automatically."]
    }

    fn schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "path": { "type": "string" },
                "content": { "type": "string" }
            },
            "required": ["path", "content"],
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
        let args: WriteArgs = parse_args(args)?;
        let path = ctx.resolve(&args.path, true)?;
        let _lock = lock_file(&path).await;
        let previous = if path.exists() {
            Some(verify_full_read(ctx, &path)?)
        } else {
            None
        };
        ctx.snapshots().snapshot_before_write(&path)?;
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|error| ToolError::Message(format!("{}: {error}", parent.display())))?;
        }
        write_atomic(&path, args.content.as_bytes())?;
        record_read(ctx, &path, args.content.as_bytes())?;
        ctx.record_workspace_write(&path, FileOp::Write, None);

        let mut content = format!(
            "wrote {} bytes to {}",
            args.content.len(),
            display_relative(ctx, &path)
        );
        if let Some(previous) = previous {
            let before = lossy(&previous);
            if let Some(diff) = format_change_diff(
                &before,
                &args.content,
                WRITE_DIFF_MAX_LINES,
                WRITE_DIFF_MAX_BYTES,
            ) {
                content.push_str("\n\n");
                content.push_str(&diff);
            }
        }

        if let Some(diagnostics) = post_edit_diagnostics(ctx, &path, &args.content, &cancel).await {
            content.push_str("\n\n");
            content.push_str(&diagnostics);
        }
        let display = display_relative(ctx, &path);
        Ok(
            ToolOutput::new(content, format!("wrote {display}")).with_ui(ToolUi::Write {
                path: display,
                bytes: args.content.len(),
            }),
        )
    }
}
