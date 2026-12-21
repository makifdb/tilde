//! `mcp` and `sessions` subcommand handlers.

use super::*;

pub(crate) fn mcp_command(args: McpArgs) -> Result<ExitCode, String> {
    match args.action {
        McpAction::Trust { config } => {
            let record = trust_mcp_config(&config, None)?;
            println!(
                "trusted MCP config {} (sha256 {})",
                record.path,
                &record.sha256[..16.min(record.sha256.len())]
            );
            Ok(ExitCode::SUCCESS)
        }
        McpAction::List { json } => {
            let records = list_mcp_trust(None)?;
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&records).map_err(|error| error.to_string())?
                );
            } else if records.is_empty() {
                println!("no trusted MCP configs");
            } else {
                for record in records {
                    println!(
                        "{}  {}  (approved {}s)",
                        &record.sha256[..16.min(record.sha256.len())],
                        record.path,
                        record.approved_at
                    );
                }
            }
            Ok(ExitCode::SUCCESS)
        }
    }
}

pub(crate) fn sessions_command(args: SessionsArgs) -> Result<ExitCode, String> {
    match args.action {
        SessionsAction::Gc {
            apply,
            max_age_days,
            empty_age_hours,
            tmp_age_hours,
        } => {
            let options = SessionCleanupOptions {
                apply,
                max_age_days,
                empty_age_hours,
                tmp_age_hours,
            };
            let report = cleanup_sessions(options)
                .map_err(|error| format!("session cleanup failed: {error}"))?;
            let mode = if apply {
                ""
            } else {
                " (dry run; pass --apply to delete)"
            };
            println!(
                "sessions: scanned {}, {} {}, empty {}, expired {}, active skipped {}, blobs removed {}, derived removed {}, project dirs removed {}, {} bytes reclaimed{}",
                report.scanned_sessions,
                report.sessions_removed,
                if apply { "deleted" } else { "to delete" },
                report.empty_sessions_removed,
                report.expired_sessions_removed,
                report.skipped_active,
                report.blobs_removed,
                report.derived_removed,
                report.project_dirs_removed,
                report.bytes_reclaimed,
                mode
            );
            Ok(ExitCode::SUCCESS)
        }
    }
}
