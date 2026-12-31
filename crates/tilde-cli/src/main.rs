use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

use clap::Parser;
use tilde_core::{
    auth_store_mode_from_env, catalog_status_line, default_catalog_cache_path,
    default_override_paths, load_catalog_snapshot, resolve_api_key_configured,
    set_catalog_snapshot, AuthStoreMode, CatalogOptions, LoadedConfig, ModelInfo, CATALOG_TTL_ENV,
    CATALOG_URL_ENV, OFFLINE_ENV,
};
use tilde_core::{
    cleanup_sessions, ActionReviewer, AgentConfig, AgentEvent, ApprovalOutcome, ApprovalPolicy,
    ApprovalRequest, Approver, AttachmentBlock, Goal, GoalCommand, GoalStatus, Message,
    ModelReviewer, Provider, ProviderSlot, ReviewVerdict, RuleEffect, RuleStore, RunEnd, Session,
    SessionCleanupOptions, ToolContext, ToolRegistry, ToolTier, UserPrompt, AUTO_MODE_INSTRUCTION,
    DEFAULT_TOOL_OUTPUT_TOKENS,
};
use tilde_host::LocalHost;
use tilde_providers::{
    build_api_key_provider, unconfigured_provider, MockProvider, RecordedProvider,
    RecordingProvider,
};
use tilde_tools::{
    jobs::JobManager,
    mcp::{list_mcp_trust, trust_mcp_config},
    sandbox,
    subagent::{ShellConfig, TaskTool, DEFAULT_MAX_CONCURRENT_SUBAGENTS},
    subagents::{SubagentManager, TaskResultTool},
};
use tilde_tui::{ApprovalMode, BlockedActions, ModeState, TuiAuthConfig, TuiConfig};

mod approvers;
mod args;
mod auth_cmd;
mod print_mode;
mod provider_setup;
mod run;
mod setup;
mod subcommands;
mod tui_mode;
mod update;
mod update_cmd;
use approvers::*;
use args::*;
use print_mode::*;
use provider_setup::*;
use run::*;
use setup::*;
use subcommands::*;
use tui_mode::*;

const MOCK_RESPONSE: &str = "Hello from the mock provider. Phase 0 loop is alive.";

fn main() -> ExitCode {
    if let Some(result) = sandbox::landlock_helper().or_else(sandbox::windows_job_helper) {
        return match result {
            Ok(()) => ExitCode::SUCCESS,
            Err(error) => {
                eprintln!("tilde sandbox: {error}");
                ExitCode::FAILURE
            }
        };
    }
    let args = Args::parse();
    let log_status = tilde_core::logging::init(
        args.verbose,
        args.log_file.clone(),
        args.log_level.as_deref(),
    );
    if log_status.enabled {
        tilde_core::logging::info(
            "cli",
            "tilde starting",
            serde_json::json!({
                "version": env!("CARGO_PKG_VERSION"),
                "log_level": log_status.level.map(|level| level.label()),
                "log_file": log_status.path.as_ref().map(|path| path.display().to_string()),
            }),
        );
    }

    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(error) => {
            eprintln!("tilde: cannot start runtime: {error}");
            return ExitCode::FAILURE;
        }
    };

    match runtime.block_on(run(args)) {
        Ok(code) => code,
        Err(error) => {
            eprintln!("tilde: {error}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests;
