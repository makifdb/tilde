use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{json, Value};
use tcode_core::{
    diagnostics_for, format_diagnostics, Tool, ToolContext, ToolError, ToolOutput, ToolTier,
};
use tokio_util::sync::CancellationToken;

use crate::helpers::{display_relative, parse_args};

/// Best-effort post-edit diagnostics appended to write/edit tool output.
/// Returns `None` when no LSP server matches the file.
pub async fn post_edit_diagnostics(
    ctx: &ToolContext,
    path: &std::path::Path,
    text: &str,
    cancel: &CancellationToken,
) -> Option<String> {
    if ctx.lsp_servers().is_empty() {
        return None;
    }
    let result = tokio::select! {
        _ = cancel.cancelled() => return None,
        result = diagnostics_for(path, text, ctx.cwd(), ctx.lsp_servers()) => result,
    };
    match result {
        Ok(Some((server, diagnostics))) => Some(if diagnostics.is_empty() {
            format!("LSP diagnostics ({server}): no issues")
        } else {
            format_diagnostics(&server, &diagnostics, 20)
        }),
        Ok(None) => None,
        Err(error) => Some(format!("LSP diagnostics unavailable: {error}")),
    }
}

#[derive(Debug, Deserialize)]
struct DiagnosticsArgs {
    path: String,
}

/// Runs the configured LSP server for a workspace file and returns diagnostics.
pub struct DiagnosticsTool;

#[async_trait]
impl Tool for DiagnosticsTool {
    fn name(&self) -> &str {
        "diagnostics"
    }

    fn description(&self) -> &str {
        "Collect language-server diagnostics for a file after reading it. Use after edits when no automatic diagnostics were returned."
    }

    fn schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "path": { "type": "string" }
            },
            "required": ["path"],
            "additionalProperties": false
        })
    }

    fn lazy(&self) -> bool {
        true
    }

    fn tier(&self) -> ToolTier {
        ToolTier::Read
    }

    async fn execute(
        &self,
        ctx: &ToolContext,
        args: Value,
        cancel: CancellationToken,
    ) -> Result<ToolOutput, ToolError> {
        let args: DiagnosticsArgs = parse_args(args)?;
        let path = ctx.resolve_read(&args.path)?;
        if ctx.lsp_servers().is_empty() {
            return Ok(ToolOutput::new(
                "no LSP servers configured; add [lsp.<name>] entries to config.toml",
                "no LSP servers",
            ));
        }
        let text = std::fs::read_to_string(&path).map_err(ToolError::io)?;
        let display = display_relative(ctx, &path);
        let result = tokio::select! {
            _ = cancel.cancelled() => return Err(ToolError::Cancelled),
            result = diagnostics_for(&path, &text, ctx.cwd(), ctx.lsp_servers()) => result,
        };
        match result {
            Ok(Some((server, diagnostics))) => {
                if diagnostics.is_empty() {
                    Ok(ToolOutput::new(
                        format!("{display}: no diagnostics ({server})"),
                        format!("diagnostics {display}: 0"),
                    ))
                } else {
                    Ok(ToolOutput::new(
                        format!(
                            "{display}\n{}",
                            format_diagnostics(&server, &diagnostics, 40)
                        ),
                        format!("diagnostics {display}: {} issue(s)", diagnostics.len()),
                    ))
                }
            }
            Ok(None) => Ok(ToolOutput::new(
                format!("{display}: no LSP server matches this file extension"),
                "no matching LSP server",
            )),
            Err(error) => Ok(ToolOutput::error(
                format!("{display}: {error}"),
                "diagnostics failed",
            )),
        }
    }
}
