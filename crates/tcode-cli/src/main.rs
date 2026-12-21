use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

use clap::Parser;
use tcode_core::{
    auth_store_mode_from_env, catalog_status_line, default_catalog_cache_path,
    default_override_paths, load_catalog_snapshot, resolve_api_key_configured,
    set_catalog_snapshot, AuthStoreMode, CatalogOptions, LoadedConfig, ModelInfo, CATALOG_TTL_ENV,
    CATALOG_URL_ENV, OFFLINE_ENV,
};
use tcode_core::{
    cleanup_sessions, ActionReviewer, AgentConfig, AgentEvent, ApprovalOutcome, ApprovalPolicy,
    ApprovalRequest, Approver, AttachmentBlock, Goal, GoalCommand, GoalStatus, Message,
    ModelReviewer, Provider, ProviderSlot, ReviewVerdict, RuleEffect, RuleStore, RunEnd, Session,
    SessionCleanupOptions, ToolContext, ToolRegistry, ToolTier, UserPrompt, AUTO_MODE_INSTRUCTION,
    DEFAULT_TOOL_OUTPUT_TOKENS,
};
use tcode_host::LocalHost;
use tcode_providers::{
    build_api_key_provider, unconfigured_provider, MockProvider, RecordedProvider,
    RecordingProvider,
};
use tcode_tools::{
    default_registry_with_sandbox_search_jobs,
    jobs::JobManager,
    mcp::{list_mcp_trust, trust_mcp_config},
    sandbox,
    subagent::{ShellConfig, TaskTool, DEFAULT_MAX_CONCURRENT_SUBAGENTS},
    subagents::{SubagentManager, TaskResultTool},
};
use tcode_tui::{ApprovalMode, BlockedActions, ModeState, TuiAuthConfig, TuiConfig};

mod auth_cmd;

const MOCK_RESPONSE: &str = "Hello from the mock provider. Phase 0 loop is alive.";

#[derive(Debug, Parser)]
#[command(
    name = "tcode",
    version,
    about = "Small, safe Rust coding agent with a fullscreen TUI"
)]
struct Args {
    /// Run one prompt in print mode.
    #[arg(
        short = 'p',
        long = "print",
        value_name = "PROMPT",
        help_heading = "Prompt & session"
    )]
    print: Option<String>,

    /// Work toward a session goal. In the TUI --goal alone starts the goal;
    /// with --print the goal runs until complete, blocked, budget-limited, or
    /// paused.
    #[arg(long, value_name = "OBJECTIVE", help_heading = "Prompt & session")]
    goal: Option<String>,

    /// Optional positive token budget for --goal.
    #[arg(
        long,
        value_name = "TOKENS",
        requires = "goal",
        help_heading = "Prompt & session"
    )]
    goal_budget: Option<u64>,

    /// Attach a file to the prompt (repeatable; PNG/JPEG/WebP/GIF or PDF).
    #[arg(
        long = "attach",
        value_name = "PATH",
        help_heading = "Prompt & session"
    )]
    attach: Vec<PathBuf>,

    /// Provider: mock | openai | deepseek | openrouter | anthropic | gemini | openai-responses
    /// (default: config or mock).
    #[arg(long, help_heading = "Model & provider")]
    provider: Option<String>,

    /// Model id sent to the provider (default: config or provider default).
    #[arg(long, help_heading = "Model & provider")]
    model: Option<String>,

    /// Thinking variant: off | low | high | max (DeepSeek thinking models).
    #[arg(long, value_name = "VARIANT", help_heading = "Model & provider")]
    variant: Option<String>,

    /// Enable or disable model thinking: on | off (default: config or model).
    #[arg(
        long,
        value_name = "BOOL",
        value_parser = clap::builder::BoolishValueParser::new(),
        help_heading = "Model & provider"
    )]
    thinking: Option<bool>,

    /// Emit agent events as JSON lines instead of text.
    #[arg(long, help_heading = "Prompt & session")]
    json: bool,

    /// Start the fullscreen TUI.
    #[arg(long, help_heading = "Prompt & session")]
    tui: bool,

    /// Start in yolo mode: allow reads, writes and exec without prompting.
    #[arg(long, help_heading = "Approval & sandbox")]
    yes: bool,

    /// Auto mode: allow reads/writes and safe dev commands; risky actions are
    /// reviewed and denied without a prompt (the default for --tui when no
    /// mode is saved).
    #[arg(long, help_heading = "Approval & sandbox")]
    auto: bool,

    /// Start in manual mode: prompt before writes and exec.
    #[arg(long, help_heading = "Approval & sandbox")]
    manual: bool,

    /// Allow rule (repeatable), e.g. 'Bash(cargo test:*)' or 'Write(src/*)'.
    #[arg(
        long = "allow",
        value_name = "RULE",
        help_heading = "Approval & sandbox"
    )]
    allow: Vec<String>,

    /// Ask rule (repeatable).
    #[arg(long = "ask", value_name = "RULE", help_heading = "Approval & sandbox")]
    ask: Vec<String>,

    /// Deny rule (repeatable).
    #[arg(
        long = "deny",
        value_name = "RULE",
        help_heading = "Approval & sandbox"
    )]
    deny: Vec<String>,

    /// Disable the auto-mode reviewer and use the deterministic allowlist only.
    #[arg(long, help_heading = "Approval & sandbox")]
    no_auto_review: bool,

    /// Model used by auto-review (default: the session model).
    #[arg(long, value_name = "MODEL", help_heading = "Approval & sandbox")]
    auto_review_model: Option<String>,

    /// Auto-review timeout in milliseconds.
    #[arg(
        long,
        default_value_t = 5000,
        value_name = "MS",
        help_heading = "Approval & sandbox"
    )]
    auto_review_timeout_ms: u64,

    /// Maximum auto-review calls per session (0 = unlimited).
    #[arg(
        long,
        default_value_t = 0,
        value_name = "N",
        help_heading = "Approval & sandbox"
    )]
    auto_review_max_calls: u32,

    /// Run bash in the OS sandbox (Seatbelt/bubblewrap/Landlock/Windows Job Object).
    /// Network is denied by default. Opt-in.
    #[arg(long, help_heading = "Approval & sandbox")]
    sandbox: bool,

    /// Allow network access inside the bash sandbox (denied by default).
    #[arg(long, help_heading = "Approval & sandbox")]
    sandbox_network: bool,

    /// Trust `.tcode/config.toml` hooks for this run.
    #[arg(long, help_heading = "Approval & sandbox")]
    trust_project_hooks: bool,

    /// Pin/allow the MCP config on first use or after it changed.
    #[arg(long, help_heading = "Approval & sandbox")]
    trust_mcp: bool,

    /// Enable debug logging.
    #[arg(long, help_heading = "Limits & logging")]
    verbose: bool,

    /// Override the structured log file.
    #[arg(long, value_name = "FILE", help_heading = "Limits & logging")]
    log_file: Option<PathBuf>,

    /// Log level: off | error | warn | info | debug.
    #[arg(long, value_name = "LEVEL", help_heading = "Limits & logging")]
    log_level: Option<String>,

    /// Enable the default-off BM25 workspace search tool.
    #[arg(long, help_heading = "Tools & context")]
    retrieval: bool,

    /// Disable the default-on subagent tools (`task`, `worker`, `task_result`).
    #[arg(long, help_heading = "Tools & context")]
    no_subagent: bool,

    /// Start in runtime plan mode: read-only plus the plan tool writing
    /// .tcode/plans/plan.md for approval.
    #[arg(long, help_heading = "Approval & sandbox")]
    plan: bool,

    /// Extra writable root (repeatable).
    #[arg(
        long = "add-dir",
        value_name = "DIR",
        help_heading = "Approval & sandbox"
    )]
    add_dir: Vec<PathBuf>,
    /// Load stdio MCP servers from this JSON config.
    #[arg(long, value_name = "FILE", help_heading = "Tools & context")]
    mcp_config: Option<PathBuf>,

    /// Append this session to a JSONL file.
    #[arg(long, value_name = "FILE", help_heading = "Prompt & session")]
    session: Option<PathBuf>,

    /// Resume an existing JSONL session.
    #[arg(long, value_name = "FILE", help_heading = "Prompt & session")]
    resume: Option<PathBuf>,

    /// Continue the most recent session saved for this directory.
    #[arg(long = "continue", help_heading = "Prompt & session")]
    continue_session: bool,

    /// Fork a session into a new branch at an optional message index.
    #[arg(long, value_name = "FILE", help_heading = "Prompt & session")]
    fork: Option<PathBuf>,

    /// Keep the TUI session in memory instead of auto-saving under the user data directory.
    #[arg(long, conflicts_with_all = ["session", "resume", "fork"], help_heading = "Prompt & session")]
    no_session: bool,

    /// Message index for --fork (default: all messages).
    #[arg(
        long,
        value_name = "INDEX",
        conflicts_with = "entry",
        help_heading = "Prompt & session"
    )]
    at: Option<usize>,

    /// Entry ID for a root-to-entry branch fork.
    #[arg(
        long,
        value_name = "ENTRY",
        conflicts_with = "at",
        help_heading = "Prompt & session"
    )]
    entry: Option<u64>,

    /// Print the session id/parent/leaf tree and exit.
    #[arg(long, help_heading = "Prompt & session")]
    tree: bool,

    /// List the model catalog with context, tools, vision and pricing. Refreshes
    /// the online catalog unless --offline or catalog.offline is set.
    #[arg(long, help_heading = "Model & provider")]
    list_models: bool,

    /// Credential backend: auto | file | keyring | ephemeral.
    #[arg(long, value_name = "MODE", help_heading = "Model & provider")]
    auth_store: Option<String>,

    /// Disable model catalog network access (use cache, overrides and bundled).
    #[arg(long, help_heading = "Model & provider")]
    offline: bool,

    /// Base URL for the models.dev v2 catalog (default: https://models.dev/experimental/v2.0).
    #[arg(long, value_name = "URL", help_heading = "Model & provider")]
    model_catalog_url: Option<String>,

    /// Extra model override JSON file (repeatable).
    #[arg(
        long = "model-catalog-file",
        value_name = "FILE",
        help_heading = "Model & provider"
    )]
    model_catalog_file: Vec<PathBuf>,

    /// Switch the active leaf to this entry before continuing.
    #[arg(long, value_name = "ENTRY", help_heading = "Prompt & session")]
    leaf: Option<u64>,

    /// Maximum provider turns per run (0 = unlimited; default: unlimited in TUI, 100 in print).
    #[arg(long, value_name = "N", help_heading = "Prompt & session")]
    max_turns: Option<u32>,

    /// Session cost cap in USD: each request is priced from the provider's
    /// reported cost or, when absent, the catalog tier active for that call.
    #[arg(long, value_name = "USD", help_heading = "Limits & logging")]
    max_cost_usd: Option<f64>,

    /// Wall-clock cap for a single run, in seconds.
    #[arg(long, value_name = "SECONDS", help_heading = "Limits & logging")]
    max_wall_seconds: Option<u64>,

    /// Context window used for compaction estimates (model catalog default
    /// when omitted; 0 disables compaction).
    #[arg(long, value_name = "TOKENS", help_heading = "Tools & context")]
    context_window: Option<usize>,

    /// Minimum number of recent messages kept verbatim after compaction.
    #[arg(long, default_value_t = 2, help_heading = "Tools & context")]
    keep_recent: usize,

    /// Token budget for the verbatim tail kept beside a compaction summary
    /// (0 keeps only --keep-recent messages).
    #[arg(long, default_value_t = 20_000, help_heading = "Tools & context")]
    keep_recent_tokens: usize,

    /// Output token budget for compaction summaries (0 scales with discarded history).
    #[arg(long, default_value_t = 0, help_heading = "Tools & context")]
    compact_summary_tokens: usize,

    /// Approximate token budget for one model-visible tool result
    /// (4 bytes ≈ 1 token; minimum 256).
    #[arg(long, default_value_t = DEFAULT_TOOL_OUTPUT_TOKENS, value_name = "TOKENS", help_heading = "Tools & context")]
    tool_output_tokens: usize,

    /// OpenAI-compatible base URL (provider default when omitted).
    #[arg(long, help_heading = "Model & provider")]
    base_url: Option<String>,

    /// Environment variable containing the API key (provider default when omitted).
    #[arg(long, help_heading = "Model & provider")]
    api_key_env: Option<String>,

    /// Do not load AGENTS.md/CLAUDE.md project or user instructions.
    #[arg(long, help_heading = "Tools & context")]
    no_project_context: bool,

    /// Replace the base system prompt (overrides .tcode/SYSTEM.md and user SYSTEM.md); tool guidelines, APPEND_SYSTEM.md, context, skills and mode still append.
    #[arg(long, help_heading = "Tools & context")]
    system: Option<String>,

    /// Maximum output tokens per provider response (model catalog limit when
    /// omitted, capped to the remaining context; provider default for models
    /// outside the catalog).
    #[arg(long, help_heading = "Model & provider")]
    max_tokens: Option<u32>,

    /// Sampling temperature (provider default when omitted).
    #[arg(long, help_heading = "Model & provider")]
    temperature: Option<f32>,

    /// Replay a recorded provider event stream (JSONL).
    #[arg(long, value_name = "FILE", help_heading = "Debug & maintenance")]
    replay: Option<PathBuf>,

    /// Record provider events to a JSONL file.
    #[arg(long, value_name = "FILE", help_heading = "Debug & maintenance")]
    record: Option<PathBuf>,

    /// Garbage-collect blob files not referenced by the session.
    #[arg(long, help_heading = "Debug & maintenance")]
    gc: bool,

    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Debug, clap::Subcommand)]
enum Command {
    /// Connect and manage provider API keys
    Auth(auth_cmd::AuthArgs),
    /// Trust or list pinned MCP server configs
    Mcp(McpArgs),
    /// Inspect or prune saved session logs and blobs
    Sessions(SessionsArgs),
}

#[derive(Debug, clap::Args)]
struct SessionsArgs {
    #[command(subcommand)]
    action: SessionsAction,
}

#[derive(Debug, clap::Subcommand)]
enum SessionsAction {
    /// Delete old/empty session logs and unreferenced blobs
    Gc {
        /// Actually delete files (default is a dry run)
        #[arg(long)]
        apply: bool,
        /// Delete sessions unchanged for this many days
        #[arg(long, default_value_t = 30)]
        max_age_days: u64,
        /// Delete message-less logs older than this many hours
        #[arg(long, default_value_t = 24)]
        empty_age_hours: u64,
        /// Shorter retention for tmp-* project buckets (test/smoke runs)
        #[arg(long, default_value_t = 24)]
        tmp_age_hours: u64,
    },
}

#[derive(Debug, clap::Args)]
struct McpArgs {
    #[command(subcommand)]
    action: McpAction,
}

#[derive(Debug, clap::Subcommand)]
enum McpAction {
    /// Pin (or re-pin) an MCP config file's current hash
    Trust {
        #[arg(value_name = "FILE")]
        config: PathBuf,
    },
    /// List trusted MCP config files
    List {
        #[arg(long)]
        json: bool,
    },
}

struct RunSetup {
    provider: Arc<dyn Provider>,
    provider_kind: String,
    config: AgentConfig,
    tools: Arc<ToolRegistry>,
    approver: Arc<dyn Approver>,
    tool_context: ToolContext,
    session: Option<Session>,
    messages: Vec<Message>,
    sandbox_label: String,
    job_manager: std::sync::Arc<JobManager>,
    subagent_manager: std::sync::Arc<SubagentManager>,
    sessionless_root: Option<PathBuf>,
    /// Last non-off variant level, used by the TUI to re-enable thinking.
    last_thinking_variant: Option<String>,
}

/// Removes a sessionless run's blob/undo directory when the process exits.
/// Disarmed when ownership moves into `RunSetup`, then re-armed in `main` so
/// it outlives every consumer of the tool context.
struct SessionlessStorage {
    root: Option<PathBuf>,
}

impl SessionlessStorage {
    fn new(root: Option<PathBuf>) -> Self {
        Self { root }
    }

    fn disarm(&mut self) -> Option<PathBuf> {
        self.root.take()
    }
}

impl Drop for SessionlessStorage {
    fn drop(&mut self) {
        if let Some(root) = self.root.take() {
            let _ = std::fs::remove_dir_all(root);
        }
    }
}

/// Enforces `restricted_folders` in front of a headless approver that has no
/// prompt channel: every call touching a restricted folder is denied.
struct RestrictedApprover {
    inner: Arc<dyn Approver>,
    rules: RuleStore,
    cwd: std::path::PathBuf,
}

#[async_trait::async_trait]
impl Approver for RestrictedApprover {
    async fn approve(
        &self,
        request: ApprovalRequest,
        cancel: tokio_util::sync::CancellationToken,
    ) -> ApprovalOutcome {
        if cancel.is_cancelled() {
            return ApprovalOutcome::deny("approval cancelled");
        }
        if let Some(folder) = self.rules.restricted_hit(&request, &self.cwd) {
            return ApprovalOutcome::deny(format!(
                "restricted folder requires explicit approval: {folder}"
            ));
        }
        self.inner.approve(request, cancel).await
    }

    fn needs_context(&self) -> bool {
        self.inner.needs_context()
    }

    fn system_instruction(&self) -> Option<&'static str> {
        self.inner.system_instruction()
    }
}

/// Headless auto mode has no UI to prompt, so actions outside the deterministic
/// allowlist or reviewer allow are denied.
struct AutoApprover {
    rules: RuleStore,
    reviewer: Option<Arc<dyn ActionReviewer>>,
    cwd: std::path::PathBuf,
}

impl AutoApprover {
    async fn review_action(
        &self,
        request: ApprovalRequest,
        cancel: tokio_util::sync::CancellationToken,
    ) -> ApprovalOutcome {
        let Some(reviewer) = &self.reviewer else {
            return ApprovalOutcome::deny(
                "auto mode reviewer unavailable; action not auto-approved",
            );
        };
        if request.context.is_none() {
            return ApprovalOutcome::deny("auto mode reviewer context unavailable");
        }
        let outcome = reviewer.review(&request, cancel).await;
        let mut result = match outcome.verdict {
            ReviewVerdict::Allow => ApprovalOutcome::allow(),
            ReviewVerdict::Deny => ApprovalOutcome::deny(
                outcome
                    .reason
                    .unwrap_or_else(|| "auto-review denied".to_string()),
            ),
            ReviewVerdict::Ask => ApprovalOutcome::deny(format!(
                "auto mode could not get a verdict and this run cannot prompt; action denied: {}",
                outcome
                    .reason
                    .unwrap_or_else(|| "auto-review undecided".to_string())
            )),
        };
        result.usage = outcome.usage;
        result
    }
}

#[async_trait::async_trait]
impl Approver for AutoApprover {
    async fn approve(
        &self,
        request: ApprovalRequest,
        cancel: tokio_util::sync::CancellationToken,
    ) -> ApprovalOutcome {
        if cancel.is_cancelled() {
            return ApprovalOutcome::deny("approval cancelled");
        }
        let effect = self.rules.evaluate(&request);
        match effect {
            Some(RuleEffect::Deny) => {
                return ApprovalOutcome::deny("denied by approval rule");
            }
            Some(RuleEffect::Ask) => {
                return ApprovalOutcome::deny("auto mode has no prompt; action requires approval");
            }
            _ => {}
        }
        if let Some(folder) = self.rules.restricted_hit(&request, &self.cwd) {
            return ApprovalOutcome::deny(format!(
                "restricted folder requires explicit approval: {folder}"
            ));
        }
        let allow_by_rule = effect == Some(RuleEffect::Allow);
        match request.tier {
            ToolTier::Read => ApprovalOutcome::allow(),
            ToolTier::Write if !request.protected => ApprovalOutcome::allow(),
            ToolTier::Write => self.review_action(request, cancel).await,
            ToolTier::Exec if request.tool == "bash" => {
                let command_allowed = request
                    .args
                    .get("command")
                    .and_then(|value| value.as_str())
                    .is_some_and(|command| {
                        tcode_tools::bash_review::auto_exec_allowed_in(command, Some(&self.cwd))
                    });
                if allow_by_rule || command_allowed {
                    return ApprovalOutcome::allow();
                }
                self.review_action(request, cancel).await
            }
            ToolTier::Exec if allow_by_rule => ApprovalOutcome::allow(),
            ToolTier::Exec => self.review_action(request, cancel).await,
        }
    }

    fn needs_context(&self) -> bool {
        self.reviewer.is_some()
    }

    fn system_instruction(&self) -> Option<&'static str> {
        Some(AUTO_MODE_INSTRUCTION)
    }
}

#[derive(Debug, Clone)]
struct ProviderSettings {
    kind: String,
    model: String,
    variant: Option<String>,
    base_url: String,
    api_key_env: String,
}

fn variant_supported(provider: &str, model: &str, variant: &str) -> bool {
    match tcode_core::lookup_model(provider, model) {
        tcode_core::ModelLookup::Found(info) => {
            tcode_core::variant_levels(&info).contains(&variant)
        }
        // A retired model has no variant list; a provider outside the catalog
        // gets no validation from us, so let the request through.
        tcode_core::ModelLookup::Missing => false,
        tcode_core::ModelLookup::UnknownProvider => true,
    }
}

fn validate_variant(provider: &str, model: &str, variant: &str) -> Result<(), String> {
    let tcode_core::ModelLookup::Found(info) = tcode_core::lookup_model(provider, model) else {
        return Ok(());
    };
    let levels = tcode_core::variant_levels(&info);
    if levels.contains(&variant) {
        return Ok(());
    }
    Err(format!(
        "unknown variant {variant:?} for {model}; use {}",
        levels.join(", ")
    ))
}

fn configured_thinking(args: &Args, config: &LoadedConfig, provider: &str) -> Option<bool> {
    if args.thinking.is_none() && args.variant.is_some() {
        return None;
    }
    config.thinking(args.thinking, provider)
}

fn resolve_initial_mode(args: &Args, config: &LoadedConfig) -> (&'static str, ApprovalMode) {
    if args.plan {
        return ("plan", ApprovalMode::Plan);
    }
    if args.yes {
        return ("yolo", ApprovalMode::Yolo);
    }
    if args.auto {
        return ("auto", ApprovalMode::Auto);
    }
    if args.manual {
        return ("manual", ApprovalMode::Manual);
    }
    if !args.tui {
        return ("manual", ApprovalMode::Manual);
    }
    match config.mode() {
        Some("plan") => ("plan", ApprovalMode::Plan),
        Some("yolo") => ("yolo", ApprovalMode::Yolo),
        Some("manual") => ("manual", ApprovalMode::Manual),
        _ => ("auto", ApprovalMode::Auto),
    }
}

struct ReasoningSelection {
    effort: Option<String>,
    /// Last non-off level so the TUI can restore it when thinking is re-enabled.
    last_level: Option<String>,
}

fn resolve_reasoning(
    provider: &str,
    model: &str,
    configured: Option<String>,
    cli_variant: bool,
    session_variant: Option<String>,
    thinking: Option<bool>,
) -> Result<ReasoningSelection, String> {
    let session_variant =
        session_variant.filter(|variant| variant_supported(provider, model, variant));
    let mut last_level = None;
    let variant = match configured {
        Some(variant) => match validate_variant(provider, model, &variant) {
            Ok(()) => {
                if variant != tcode_core::VARIANT_OFF {
                    last_level = Some(variant.clone());
                }
                Some(variant)
            }
            Err(error) if cli_variant => return Err(error),
            Err(error) => {
                eprintln!("tcode: config: {error}; ignoring configured variant");
                session_variant.clone()
            }
        },
        None => session_variant.clone(),
    };
    if last_level.is_none() {
        last_level = variant
            .as_deref()
            .filter(|variant| *variant != tcode_core::VARIANT_OFF)
            .map(str::to_string);
    }
    let effort = match thinking {
        Some(false) => Some(tcode_core::VARIANT_OFF.to_string()),
        Some(true) if variant.as_deref() == Some(tcode_core::VARIANT_OFF) => session_variant
            .clone()
            .filter(|variant| variant != tcode_core::VARIANT_OFF)
            .or_else(|| match tcode_core::lookup_model(provider, model) {
                tcode_core::ModelLookup::Found(info) => info
                    .default_effort
                    .clone()
                    .or_else(|| info.effort_levels.first().cloned()),
                tcode_core::ModelLookup::Missing | tcode_core::ModelLookup::UnknownProvider => None,
            }),
        _ => variant,
    };
    if last_level.is_none() {
        last_level = effort
            .as_deref()
            .filter(|variant| *variant != tcode_core::VARIANT_OFF)
            .map(str::to_string)
            .or_else(|| session_variant.filter(|variant| variant != tcode_core::VARIANT_OFF));
    }
    Ok(ReasoningSelection { effort, last_level })
}

fn mcp_command(args: McpArgs) -> Result<ExitCode, String> {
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

fn sessions_command(args: SessionsArgs) -> Result<ExitCode, String> {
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

fn env_flag(name: &str) -> bool {
    std::env::var(name).is_ok_and(|value| {
        matches!(
            value.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "yes" | "on"
        )
    })
}

fn resolve_auth_mode(args: &Args, config: &LoadedConfig) -> Result<AuthStoreMode, String> {
    if let Some(value) = &args.auth_store {
        return AuthStoreMode::parse(value);
    }
    if let Some(mode) = auth_store_mode_from_env()? {
        return Ok(mode);
    }
    Ok(config.auth_store().unwrap_or(AuthStoreMode::Auto))
}

fn resolve_api_key_helper(config: &LoadedConfig) -> Option<String> {
    if let Ok(value) = std::env::var("TCODE_API_KEY_HELPER") {
        if !value.trim().is_empty() {
            return Some(value);
        }
    }
    config.api_key_helper().map(str::to_string)
}

fn openrouter_configured(
    settings: &ProviderSettings,
    auth_mode: AuthStoreMode,
    helper: Option<&str>,
) -> bool {
    tcode_providers::auth::provider_statuses_configured(
        Some(&settings.kind),
        Some(&settings.api_key_env),
        auth_mode,
        helper,
    )
    .map(|statuses| {
        statuses
            .iter()
            .any(|status| status.spec.id == "openrouter" && status.is_authenticated())
    })
    .unwrap_or(false)
}

fn resolve_catalog_options(
    args: &Args,
    config: &LoadedConfig,
    settings: &ProviderSettings,
    cwd: &std::path::Path,
    auth_mode: AuthStoreMode,
    api_key_helper: Option<&str>,
) -> Result<CatalogOptions, String> {
    let models_dev_url = args
        .model_catalog_url
        .clone()
        .or_else(|| {
            std::env::var(CATALOG_URL_ENV)
                .ok()
                .filter(|value| !value.trim().is_empty())
        })
        .unwrap_or_else(|| config.catalog_url().to_string());
    let ttl_secs = match std::env::var(CATALOG_TTL_ENV) {
        Ok(value) if !value.trim().is_empty() => value
            .trim()
            .parse::<u64>()
            .map_err(|_| format!("invalid {CATALOG_TTL_ENV}: {value:?}"))?,
        _ => config.catalog_ttl_secs(),
    };
    let deterministic = !args.list_models
        && (settings.kind == "mock" || args.replay.is_some() || args.record.is_some());
    let offline =
        args.offline || env_flag(OFFLINE_ENV) || config.catalog_offline() || deterministic;
    let mut override_files = default_override_paths(cwd);
    override_files.extend(args.model_catalog_file.iter().cloned());
    let openrouter_base_url = if settings.kind == "openrouter" {
        Some(settings.base_url.clone())
    } else if openrouter_configured(settings, auth_mode, api_key_helper) {
        tcode_providers::auth::auth_spec("openrouter").map(|spec| spec.default_base_url.to_string())
    } else {
        None
    };
    Ok(CatalogOptions {
        models_dev_url,
        openrouter_base_url,
        ttl_secs,
        offline,
        cache_path: default_catalog_cache_path(),
        override_files,
    })
}

fn provider_defaults(args: &Args, kind: &str) -> (String, String) {
    let spec = tcode_providers::auth::auth_spec(kind).expect("known provider auth spec");
    (
        args.base_url
            .clone()
            .unwrap_or_else(|| spec.default_base_url.to_string()),
        args.api_key_env
            .clone()
            .unwrap_or_else(|| spec.env_var.to_string()),
    )
}

fn provider_settings(
    args: &Args,
    config: &LoadedConfig,
    provider: &str,
    model: Option<&str>,
) -> Result<ProviderSettings, String> {
    let variant = config.variant(args.variant.as_deref(), provider);
    match provider {
        "mock" => Ok(ProviderSettings {
            kind: "mock".to_string(),
            model: model.unwrap_or("mock-model").to_string(),
            variant,
            base_url: String::new(),
            api_key_env: String::new(),
        }),
        "openai" | "openai-responses" | "anthropic" | "gemini" => {
            let Some(model) = model else {
                if args.list_models {
                    let (base_url, api_key_env) = provider_defaults(args, provider);
                    return Ok(ProviderSettings {
                        kind: provider.to_string(),
                        model: "mock-model".to_string(),
                        variant,
                        base_url,
                        api_key_env,
                    });
                }
                return Err(format!("--model is required with --provider {provider}"));
            };
            let (base_url, api_key_env) = provider_defaults(args, provider);
            Ok(ProviderSettings {
                kind: provider.to_string(),
                model: model.to_string(),
                variant,
                base_url,
                api_key_env,
            })
        }
        "openrouter" => {
            let Some(model) = model else {
                if args.list_models {
                    let (base_url, api_key_env) = provider_defaults(args, "openrouter");
                    return Ok(ProviderSettings {
                        kind: "openrouter".to_string(),
                        model: "mock-model".to_string(),
                        variant,
                        base_url,
                        api_key_env,
                    });
                }
                return Err(
                    "--model is required with --provider openrouter (see --list-models)"
                        .to_string(),
                );
            };
            let (base_url, api_key_env) = provider_defaults(args, "openrouter");
            Ok(ProviderSettings {
                kind: "openrouter".to_string(),
                model: model.to_string(),
                variant,
                base_url,
                api_key_env,
            })
        }
        "deepseek" => {
            let (base_url, api_key_env) = provider_defaults(args, "deepseek");
            Ok(ProviderSettings {
                kind: "deepseek".to_string(),
                model: model.unwrap_or("deepseek-flash").to_string(),
                variant,
                base_url,
                api_key_env,
            })
        }
        other => Err(format!("unknown provider: {other}")),
    }
}

fn main() -> ExitCode {
    if let Some(result) = sandbox::landlock_helper().or_else(sandbox::windows_job_helper) {
        return match result {
            Ok(()) => ExitCode::SUCCESS,
            Err(error) => {
                eprintln!("tcode sandbox: {error}");
                ExitCode::FAILURE
            }
        };
    }
    let args = Args::parse();
    let log_status = tcode_core::logging::init(
        args.verbose,
        args.log_file.clone(),
        args.log_level.as_deref(),
    );
    if log_status.enabled {
        tcode_core::logging::info(
            "cli",
            "tcode starting",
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
            eprintln!("tcode: cannot start runtime: {error}");
            return ExitCode::FAILURE;
        }
    };

    match runtime.block_on(run(args)) {
        Ok(code) => code,
        Err(error) => {
            eprintln!("tcode: {error}");
            ExitCode::FAILURE
        }
    }
}

async fn run(mut args: Args) -> Result<ExitCode, String> {
    let cwd = std::env::current_dir().map_err(|error| error.to_string())?;
    let loaded_config = LoadedConfig::load_with(&cwd, args.trust_project_hooks)?;
    if args.goal.is_some()
        && args.print.is_none()
        && !args.tui
        && !args.gc
        && !args.tree
        && !args.list_models
        && args.command.is_none()
    {
        args.tui = true;
    }
    for warning in &loaded_config.warnings {
        eprintln!("tcode: config: {warning}");
        tcode_core::logging::warn(
            "config",
            warning,
            serde_json::json!({"cwd": cwd.display().to_string()}),
        );
    }
    let auth_mode = resolve_auth_mode(&args, &loaded_config)?;
    let api_key_helper = resolve_api_key_helper(&loaded_config);
    if let Some(command) = args.command {
        match command {
            Command::Auth(auth) => {
                return auth_cmd::run(auth, auth_mode, api_key_helper.as_deref()).await;
            }
            Command::Mcp(mcp) => return mcp_command(mcp),
            Command::Sessions(sessions) => return sessions_command(sessions),
        }
    }
    if args.tui && args.print.is_some() {
        return Err("--tui and --print cannot be used together".to_string());
    }
    if args.goal.is_some() && args.print.is_none() && !args.tui {
        return Err("--goal requires --tui or -p/--print".to_string());
    }
    if args.goal.is_some() && args.plan {
        return Err("--goal cannot be used with --plan".to_string());
    }
    if let Some(objective) = args.goal.as_deref() {
        if objective.trim().is_empty() {
            return Err("--goal objective must not be empty".to_string());
        }
    }
    if args.goal_budget == Some(0) {
        return Err("--goal-budget must be greater than 0".to_string());
    }
    if let (Some(budget), Some(max)) = (args.goal_budget, loaded_config.max_goal_token_budget()) {
        if budget > max {
            return Err(format!(
                "--goal-budget {budget} exceeds max_goal_token_budget {max} in config"
            ));
        }
    }
    if args.tui && args.json {
        return Err("--json is not available with --tui".to_string());
    }
    if args.print.is_none() && !args.tui && !args.gc && !args.tree && !args.list_models {
        return Err(
            "nothing to do: pass -p/--print PROMPT, --tui, --gc, --tree or --list-models"
                .to_string(),
        );
    }
    if args.session.is_some() && args.resume.is_some() {
        return Err("--session and --resume cannot be used together".to_string());
    }
    if args.continue_session
        && (args.session.is_some() || args.resume.is_some() || args.fork.is_some())
    {
        return Err("--continue cannot be combined with --session, --resume or --fork".to_string());
    }
    if args.continue_session && args.no_session {
        return Err("--continue cannot be combined with --no-session".to_string());
    }
    if args.fork.is_some() && args.resume.is_some() {
        return Err("--fork and --resume cannot be used together".to_string());
    }
    if args.at.is_some() && args.fork.is_none() {
        return Err("--at requires --fork".to_string());
    }
    if args.entry.is_some() && args.fork.is_none() {
        return Err("--entry requires --fork".to_string());
    }
    if args.tree {
        if args.fork.is_some() {
            return Err("--tree cannot be used with --fork".to_string());
        }
        if args.session.is_none() && args.resume.is_none() {
            return Err("--tree requires --session or --resume".to_string());
        }
    }
    if args.leaf.is_some() {
        if args.fork.is_some() {
            return Err("--leaf cannot be used with --fork".to_string());
        }
        if args.tree {
            return Err("--leaf cannot be used with --tree".to_string());
        }
        if args.session.is_none() && args.resume.is_none() {
            return Err("--leaf requires --session or --resume".to_string());
        }
    }
    if args.max_turns.is_some_and(|turns| turns > 1000) {
        return Err("--max-turns must be 0 (unlimited) or at most 1000".to_string());
    }
    if args
        .max_cost_usd
        .is_some_and(|cost| !cost.is_finite() || cost <= 0.0)
    {
        return Err("--max-cost-usd must be a positive finite number".to_string());
    }
    if args.max_wall_seconds == Some(0) {
        return Err("--max-wall-seconds must be greater than 0".to_string());
    }
    let policy_flags = [args.yes, args.auto, args.plan]
        .into_iter()
        .filter(|flag| *flag)
        .count();
    if policy_flags > 1 {
        return Err("choose at most one of --yes, --auto, --plan".to_string());
    }
    if args.auto_review_timeout_ms == 0 {
        return Err("--auto-review-timeout-ms must be greater than 0".to_string());
    }
    if args.tool_output_tokens < 256 {
        return Err("--tool-output-tokens must be at least 256".to_string());
    }
    if !args.attach.is_empty() {
        if args.tui {
            return Err(
                "--attach is only available with -p/--print; use Ctrl+V or paste a file path in the TUI"
                    .to_string(),
            );
        }
        if args.print.is_none() {
            return Err("--attach requires -p/--print PROMPT".to_string());
        }
    }

    if args.tree {
        let path = args
            .session
            .as_ref()
            .or(args.resume.as_ref())
            .expect("validated --tree path");
        print!(
            "{}",
            Session::tree(path).map_err(|error| format!("{}: {error}", path.display()))?
        );
        return Ok(ExitCode::SUCCESS);
    }

    let provider_name = loaded_config.provider(args.provider.as_deref());
    let model = loaded_config.model(args.model.as_deref(), &provider_name);
    let settings = provider_settings(&args, &loaded_config, &provider_name, model.as_deref())?;
    let catalog_options = resolve_catalog_options(
        &args,
        &loaded_config,
        &settings,
        &cwd,
        auth_mode,
        api_key_helper.as_deref(),
    )?;
    let snapshot = load_catalog_snapshot(&catalog_options);
    set_catalog_snapshot(snapshot);
    if args.list_models {
        print!(
            "{}",
            model_catalog(&args, &settings, &catalog_options).await?
        );
        return Ok(ExitCode::SUCCESS);
    }

    let sandbox_status = resolve_sandbox(&args)?;
    if args.yes && !sandbox_status.available() {
        eprintln!("tcode: yolo without an OS sandbox; bash can modify anything");
    }

    // Interactive sessions restore the saved mode (auto by default); headless
    // -p runs stay manual unless the caller opts in.
    let (mode, initial_mode) = resolve_initial_mode(&args, &loaded_config);
    let attachments = load_attachments(&args.attach)?;
    for attachment in &attachments {
        let modality = attachment.modality();
        if tcode_core::supports_modality(&settings.kind, &settings.model, modality) == Some(false) {
            return Err(format!(
                "model {} does not accept {} input; choose a capable model (see /models or --list-models)",
                settings.model,
                modality.label()
            ));
        }
    }
    let provider = build_provider(&args, &settings, auth_mode, api_key_helper.as_deref())?;
    let provider_slot = ProviderSlot::new(provider);
    let provider: Arc<dyn Provider> = Arc::new(provider_slot.clone());
    let rules = RuleStore::load_default(&cwd);
    for raw in &args.allow {
        rules
            .add_user(RuleEffect::Allow, raw.clone())
            .map_err(|error| format!("--allow: {error}"))?;
    }
    for raw in &args.ask {
        rules
            .add_user(RuleEffect::Ask, raw.clone())
            .map_err(|error| format!("--ask: {error}"))?;
    }
    for raw in &args.deny {
        rules
            .add_user(RuleEffect::Deny, raw.clone())
            .map_err(|error| format!("--deny: {error}"))?;
    }
    for warning in rules.warnings() {
        eprintln!("tcode: permissions: {warning}");
    }
    let offline = settings.kind == "mock" || args.replay.is_some() || args.record.is_some();
    let reviewer_enabled = args.auto || (args.tui && !args.yes && !args.plan);
    let reviewer: Option<Arc<dyn ActionReviewer>> =
        if reviewer_enabled && !args.no_auto_review && !offline {
            let model = args
                .auto_review_model
                .clone()
                .unwrap_or_else(|| settings.model.clone());
            Some(Arc::new(ModelReviewer::new(
                provider.clone(),
                model,
                Duration::from_millis(args.auto_review_timeout_ms),
                args.auto_review_max_calls,
            )))
        } else {
            None
        };
    let mode_state = ModeState::new(initial_mode);
    let grants = tcode_tui::SessionGrants::default();
    let blocked = BlockedActions::default();
    let (approver_override, approvals) = if args.tui {
        let (approver, receiver) = tcode_tui::approval_channel_with_cwd(
            mode_state.clone(),
            grants.clone(),
            rules.clone(),
            blocked.clone(),
            reviewer.clone(),
            cwd.clone(),
        );
        let approver: Arc<dyn Approver> = approver;
        (Some(approver), Some(receiver))
    } else if args.auto {
        (
            Some(Arc::new(AutoApprover {
                rules: rules.clone(),
                reviewer: reviewer.clone(),
                cwd: cwd.clone(),
            }) as Arc<dyn Approver>),
            None,
        )
    } else {
        (None, None)
    };

    let wrap_restricted = approver_override.is_none() && rules.has_restricted_folders();
    let mut setup = build_setup(
        &args,
        &settings,
        provider,
        approver_override,
        &sandbox_status,
        &cwd,
        &loaded_config,
    )
    .await?;
    if wrap_restricted {
        setup.approver = Arc::new(RestrictedApprover {
            inner: setup.approver.clone(),
            rules: rules.clone(),
            cwd: cwd.clone(),
        });
    }
    let _sessionless_guard = SessionlessStorage::new(setup.sessionless_root.clone());

    if args.gc {
        let session = setup
            .session
            .as_ref()
            .ok_or_else(|| "--gc requires --session, --resume or --fork".to_string())?;
        let removed = session
            .gc_blobs_all()
            .map_err(|error| format!("blob gc failed: {error}"))?;
        eprintln!("blob gc: removed {removed} orphan file(s)");
        if args.print.is_none() && !args.tui {
            return Ok(ExitCode::SUCCESS);
        }
    }

    if args.tui {
        let tui_model = setup.config.model.clone();
        let tui_variant = setup.config.reasoning_effort.clone();
        let tui_thinking_variant = setup.last_thinking_variant.clone();
        let tui_provider = setup.provider_kind.clone();
        let tui_sandbox = setup.sandbox_label.clone();
        let tui_session = setup
            .session
            .as_ref()
            .map(|session| session.path().display().to_string());
        let tui_context_window = setup.config.context_window_tokens;
        let tui_context_window_pinned = setup.config.context_window_pinned;
        let tui_compact_threshold = setup.config.compact_threshold;
        let tui_hot_swap = matches!(
            settings.kind.as_str(),
            "openai" | "deepseek" | "openrouter" | "anthropic" | "gemini" | "openai-responses"
        ) && args.replay.is_none()
            && args.record.is_none();
        let tui_auth = TuiAuthConfig {
            slot: provider_slot.clone(),
            provider: settings.kind.clone(),
            base_url: settings.base_url.clone(),
            env_var: settings.api_key_env.clone(),
            hot_swap: tui_hot_swap,
            store_mode: auth_mode,
            helper: api_key_helper.clone(),
        };
        let delivery_manager = setup.subagent_manager.clone();
        let (handle, events) = if args.no_session {
            LocalHost::spawn_with(
                setup.provider,
                setup.config,
                setup.tools,
                setup.approver,
                setup.tool_context,
                setup.session,
                setup.messages,
            )
        } else {
            LocalHost::spawn_with_lazy_session(
                setup.provider,
                setup.config,
                setup.tools,
                setup.approver,
                setup.tool_context,
                setup.session,
                setup.messages,
            )
        };
        let delivery_handle = handle.clone();
        delivery_manager.set_delivery_listener(Arc::new(move |delivery| {
            let (prompt, notice) = delivery.prompt_parts();
            delivery_handle.synthetic(UserPrompt::text(prompt), notice, Some(delivery.usage));
        }));
        let job_handle = handle.clone();
        setup.job_manager.set_listener(Arc::new(move |notice| {
            let prompt = notice.prompt_text();
            let text = notice.notice();
            job_handle.synthetic(UserPrompt::text(prompt), text, None);
        }));
        let hook_manager = delivery_manager.clone();
        handle.set_session_switch_hook(Arc::new(move |path, context| {
            if path.is_some() {
                hook_manager.switch_session(context);
            } else {
                hook_manager.clear_session();
            }
        }));
        if let Some(objective) = args.goal.clone() {
            handle.goal(GoalCommand::Set {
                objective,
                token_budget: args.goal_budget,
            });
        }
        tcode_tui::run_tui(
            handle,
            events,
            approvals,
            TuiConfig {
                model: tui_model,
                variant: tui_variant,
                thinking_variant: tui_thinking_variant,
                provider: tui_provider,
                mode: mode.to_string(),
                show_reasoning: loaded_config.show_reasoning().unwrap_or(true),
                notify: loaded_config.notify().unwrap_or(true),
                interrupt_on_steer: loaded_config.interrupt_on_steer().unwrap_or(false),
                edit_diff_style: loaded_config.edit_diff_style(),
                mode_state: mode_state.clone(),
                mode_editable: !args.yes,
                sandbox: tui_sandbox,
                tool_output_tokens: args.tool_output_tokens,
                tasks: setup.subagent_manager.clone(),
                subagents: !args.no_subagent,
                grants,
                rules: rules.clone(),
                blocked: blocked.clone(),
                auto_review: reviewer.is_some(),
                session: tui_session,
                config_path: loaded_config.user_path.clone(),
                context_window: tui_context_window,
                context_window_pinned: tui_context_window_pinned,
                compact_threshold: tui_compact_threshold,
                max_cost_usd: args.max_cost_usd,
                max_wall_seconds: args.max_wall_seconds,
                jobs: setup.job_manager.clone(),
                auth: Some(tui_auth),
                catalog: Some(catalog_options.clone()),
            },
        )
        .await?;
        return Ok(ExitCode::SUCCESS);
    }

    let prompt = args.print.expect("validated above");
    let goal = args
        .goal
        .clone()
        .map(|objective| (objective, args.goal_budget));
    print_mode(setup, prompt, args.json, attachments, goal).await
}

fn load_attachments(paths: &[PathBuf]) -> Result<Vec<AttachmentBlock>, String> {
    let mut attachments = Vec::with_capacity(paths.len());
    let mut base64_total = 0usize;
    for path in paths {
        if attachments.len() >= tcode_media::MAX_ATTACHMENTS_PER_MESSAGE {
            return Err(format!(
                "--attach: too many attachments (max {} per prompt)",
                tcode_media::MAX_ATTACHMENTS_PER_MESSAGE
            ));
        }
        let normalized = tcode_media::load_attachment_file(path)
            .map_err(|error| format!("--attach {}: {error}", path.display()))?;
        tcode_media::check_attachment_budget(
            attachments.len(),
            base64_total,
            normalized.block.data.len(),
        )
        .map_err(|error| format!("--attach: {error}"))?;
        base64_total += normalized.block.data.len();
        for hint in normalized.hints {
            eprintln!("tcode: {}: {hint}", path.display());
        }
        attachments.push(normalized.block);
    }
    Ok(attachments)
}

fn resolve_sandbox(args: &Args) -> Result<sandbox::SandboxStatus, String> {
    if !args.sandbox {
        return Ok(sandbox::SandboxStatus {
            kind: sandbox::SandboxKind::None,
            detail: "disabled (opt-in with --sandbox)".to_string(),
        });
    }
    let status = sandbox::probe();
    if !status.available() {
        return Err(format!(
            "sandbox requested but unavailable: {}",
            status.detail
        ));
    }
    Ok(status)
}

async fn build_setup(
    args: &Args,
    settings: &ProviderSettings,
    provider: Arc<dyn Provider>,
    approver_override: Option<Arc<dyn Approver>>,
    sandbox_status: &sandbox::SandboxStatus,
    cwd: &std::path::Path,
    loaded_config: &LoadedConfig,
) -> Result<RunSetup, String> {
    let policy = if args.yes {
        ApprovalPolicy::AllowAll
    } else if args.plan {
        ApprovalPolicy::Plan
    } else {
        ApprovalPolicy::DenyAll
    };

    let (session, messages) = if let Some(source) = &args.fork {
        let target = args
            .session
            .clone()
            .unwrap_or_else(|| default_fork_path(source));
        let (session, messages) = if let Some(entry) = args.entry {
            Session::fork_entry(source, &target, entry)
        } else {
            Session::fork(source, &target, args.at)
        }
        .map_err(|error| format!("{}: {error}", source.display()))?;
        eprintln!("forked session: {}", target.display());
        (Some(session), messages)
    } else {
        match (&args.session, &args.resume) {
            _ if args.continue_session => {
                let path = tcode_core::session::latest_session(cwd)
                    .ok_or_else(|| format!("no saved session to continue in {}", cwd.display()))?;
                let (session, messages) = open_session(&path, args.leaf)
                    .map_err(|error| format!("{}: {error}", path.display()))?;
                eprintln!("continuing session: {}", path.display());
                (Some(session), messages)
            }
            (Some(path), _) => {
                let (session, messages) = open_session(path, args.leaf)
                    .map_err(|error| format!("{}: {error}", path.display()))?;
                (Some(session), messages)
            }
            (_, Some(path)) => {
                if !path.exists() {
                    return Err(format!(
                        "cannot resume {}: file does not exist",
                        path.display()
                    ));
                }
                let (session, messages) = open_session(path, args.leaf)
                    .map_err(|error| format!("{}: {error}", path.display()))?;
                (Some(session), messages)
            }
            _ => (None, Vec::new()),
        }
    };
    let (blob_dir, sessionless_root) = match session.as_ref() {
        Some(session) => (session.blob_dir(), None),
        None => {
            let root = tcode_core::session::new_sessionless_dir()
                .map_err(|error| format!("cannot create sessionless storage: {error}"))?;
            (root.join("blobs"), Some(root))
        }
    };
    let mut sessionless_storage = SessionlessStorage::new(sessionless_root);
    let lsp_servers = loaded_config.lsp_servers();
    let has_lsp = !lsp_servers.is_empty();
    let tool_context = ToolContext::new_with_blob_dir(cwd, &args.add_dir, blob_dir)
        .map_err(|error| error.to_string())?
        .with_tool_output_tokens(args.tool_output_tokens)
        .with_lsp_servers(lsp_servers);
    let sandbox = if sandbox_status.available() {
        Some(
            sandbox::Sandbox::new(
                sandbox_status.kind,
                tool_context.cwd(),
                tool_context.roots(),
            )
            .with_network(args.sandbox_network),
        )
    } else {
        None
    };
    let sandbox_label = if sandbox_status.available() {
        format!(
            "{} (bash, network {})",
            sandbox_status.label(),
            if args.sandbox_network {
                "allowed"
            } else {
                "denied"
            }
        )
    } else {
        "none".to_string()
    };
    let job_manager = std::sync::Arc::new(JobManager::new(sandbox.clone()));

    let session_variant = session
        .as_ref()
        .and_then(|session| session.recorded_variant().map(str::to_string));
    let thinking = configured_thinking(args, loaded_config, &settings.kind);
    let selection = resolve_reasoning(
        &settings.kind,
        &settings.model,
        settings.variant.clone(),
        args.variant.is_some(),
        session_variant,
        thinking,
    )?;
    let reasoning_effort = selection.effort;
    let last_thinking_variant = selection.last_level;
    let (base_system, system_append) = resolve_system_prompt(cwd, args.system.as_deref());
    let config = AgentConfig {
        model: settings.model.clone(),
        system: plan_system_prompt(base_system.as_deref(), args.plan && !args.tui),
        system_append,
        project_context: if args.no_project_context {
            None
        } else {
            Some(tcode_core::ProjectContext::discover(cwd))
        },
        max_tokens: args.max_tokens,
        temperature: args.temperature,
        reasoning_effort,
        max_turns: args.max_turns.unwrap_or(if args.tui { 0 } else { 100 }),
        context_window_tokens: tcode_core::context_window_tokens(
            &settings.kind,
            &settings.model,
            args.context_window,
        ),
        context_window_pinned: args.context_window.is_some(),
        compact_threshold: 0.8,
        keep_recent: args.keep_recent,
        keep_recent_tokens: args.keep_recent_tokens,
        compact_summary_tokens: args.compact_summary_tokens,
        auto_title: args.tui,
        max_cost_usd: args.max_cost_usd,
        max_wall_seconds: args.max_wall_seconds,
        max_goal_token_budget: loaded_config.max_goal_token_budget(),
        hooks: loaded_config.hooks(),
        interrupt_on_steer: loaded_config.interrupt_on_steer().unwrap_or(false),
    };
    let sandbox_for_children = sandbox.clone();
    let mut tools = default_registry_with_sandbox_search_jobs(
        sandbox,
        args.retrieval,
        Some(job_manager.clone()),
    );
    if has_lsp {
        tools.register(tcode_tools::diagnostics::DiagnosticsTool);
    }
    let subagent_manager = std::sync::Arc::new(SubagentManager::new());
    tools.register(tcode_tools::goal::GoalTool::with_tasks(
        subagent_manager.clone(),
    ));
    subagent_manager.restore(&tool_context);
    if !args.no_subagent {
        let permits = Arc::new(tokio::sync::Semaphore::new(
            DEFAULT_MAX_CONCURRENT_SUBAGENTS,
        ));
        let shell = ShellConfig {
            sandbox: sandbox_for_children.clone(),
            jobs: Some(job_manager.clone()),
        };
        tools.register(
            TaskTool::new(provider.clone(), config.clone(), args.retrieval)
                .with_permits(permits.clone())
                .with_manager(subagent_manager.clone()),
        );
        tools.register(
            TaskTool::worker(provider.clone(), config.clone(), args.retrieval)
                .with_permits(permits.clone())
                .with_manager(subagent_manager.clone())
                .with_shell(shell.clone()),
        );
        for profile in tcode_core::discover_agents(cwd) {
            tools.register(
                TaskTool::custom(profile, provider.clone(), config.clone(), args.retrieval)
                    .with_permits(permits.clone())
                    .with_manager(subagent_manager.clone())
                    .with_shell(shell.clone()),
            );
        }
        tools.register(TaskResultTool::new(subagent_manager.clone()));
    }
    if let Some(path) = &args.mcp_config {
        let count = tcode_tools::mcp::register_mcp_servers_trusted(
            &mut tools,
            path,
            args.trust_mcp,
            None,
            sandbox_for_children.as_ref(),
        )
        .await?;
        eprintln!("mcp: registered {count} tool(s) from {}", path.display());
    }
    if !tools.lazy_tool_names().is_empty() {
        tcode_tools::tool_search::register_tool_search(&mut tools);
    }

    Ok(RunSetup {
        provider,
        provider_kind: settings.kind.clone(),
        config,
        tools: Arc::new(tools),
        approver: approver_override.unwrap_or_else(|| Arc::new(policy)),
        tool_context,
        session,
        messages,
        sandbox_label,
        job_manager,
        subagent_manager,
        sessionless_root: sessionless_storage.disarm(),
        last_thinking_variant,
    })
}

fn open_session(
    path: &PathBuf,
    leaf: Option<u64>,
) -> std::io::Result<(Session, Vec<tcode_core::Message>)> {
    let (mut session, messages) = match leaf {
        Some(entry) => Session::open_at(path, entry),
        None => Session::open(path),
    }?;
    if let Some(notice) = session.take_recovery_notice() {
        eprintln!("tcode: {notice}");
    }
    Ok((session, messages))
}

fn default_fork_path(source: &std::path::Path) -> PathBuf {
    let stem = source
        .file_stem()
        .and_then(|stem| stem.to_str())
        .unwrap_or("session");
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    source.with_file_name(format!("{stem}.fork-{stamp}.jsonl"))
}

async fn model_catalog(
    args: &Args,
    settings: &ProviderSettings,
    options: &CatalogOptions,
) -> Result<String, String> {
    if !options.offline {
        let report = tcode_providers::refresh_catalog(options).await;
        for error in &report.errors {
            eprintln!("tcode: catalog: {error}");
        }
    }
    let snapshot = tcode_core::catalog_snapshot();
    let models: Vec<ModelInfo> = if settings.kind == "mock" {
        snapshot.models.clone()
    } else {
        let catalog_provider = tcode_core::catalog_provider(&settings.kind);
        snapshot
            .models
            .iter()
            .filter(|model| model.provider == catalog_provider)
            .cloned()
            .collect()
    };
    if args.json {
        return serde_json::to_string_pretty(&models).map_err(|error| error.to_string());
    }
    let mut out = format!("catalog: {}\n", catalog_status_line(&snapshot));
    if models.is_empty() {
        let hint = tcode_core::catalog_hint(&settings.kind)
            .map(|hint| format!("{hint}\n"))
            .unwrap_or_default();
        out.push_str(&format!(
            "no model catalog for provider {:?}\n{hint}",
            settings.kind
        ));
        return Ok(out);
    }
    for model in &models {
        out.push_str(&format!("{}  ({})\n", model.id, model.name));
        out.push_str(&format!(
            "  context {} · output {} · tools {} · vision {} · pdf {} · effort {}\n",
            model.context_label(),
            model.max_output_label(),
            if model.supports_tools { "yes" } else { "no" },
            if model.supports_vision { "yes" } else { "no" },
            if model.supports_pdf { "yes" } else { "no" },
            model.effort_levels.join("/")
        ));
        if let Some(default_effort) = model.default_effort.as_deref() {
            out.push_str(&format!("  default effort {default_effort}\n"));
        }
        if let Some(status) = model.status.as_deref() {
            out.push_str(&format!("  status {status}\n"));
        }
        out.push_str(&format!("  off-peak  {}\n", model.off_peak_label()));
        out.push_str(&format!("  peak      {}\n", model.peak_label()));
    }
    out.push_str(tcode_core::pricing_note());
    out.push('\n');
    Ok(out)
}

fn resolve_system_prompt(cwd: &Path, cli_system: Option<&str>) -> (Option<String>, Option<String>) {
    resolve_system_prompt_with(cli_system, tcode_core::load_prompt_files(cwd))
}

fn resolve_system_prompt_with(
    cli_system: Option<&str>,
    files: tcode_core::PromptFiles,
) -> (Option<String>, Option<String>) {
    let base = cli_system
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(str::to_string)
        .or(files.system);
    (base, files.append)
}

fn plan_system_prompt(system: Option<&str>, plan: bool) -> Option<String> {
    if !plan {
        return system.map(ToString::to_string);
    }
    Some(format!(
        "{}\n\n{}",
        tcode_core::base_system_prompt(system),
        tcode_core::PLAN_MODE_INSTRUCTION
    ))
}

fn build_provider(
    args: &Args,
    settings: &ProviderSettings,
    auth_mode: AuthStoreMode,
    helper: Option<&str>,
) -> Result<Arc<dyn Provider>, String> {
    let provider: Arc<dyn Provider> = if let Some(path) = &args.replay {
        Arc::new(RecordedProvider::from_path(path).map_err(|error| error.to_string())?)
    } else {
        match settings.kind.as_str() {
            "mock" => Arc::new(MockProvider::new(MOCK_RESPONSE)),
            "openai" | "deepseek" | "openrouter" | "anthropic" | "gemini" | "openai-responses" => {
                match resolve_api_key_configured(
                    &settings.kind,
                    &settings.api_key_env,
                    auth_mode,
                    helper,
                )
                .map_err(|error| format!("auth store: {error}"))?
                {
                    Some(resolved) => {
                        build_api_key_provider(&settings.kind, &settings.base_url, &resolved.key)?
                    }
                    None if args.tui => unconfigured_provider(&settings.kind),
                    None => {
                        return Err(format!(
                        "no API key for {}: run `tcode auth login {}` or set {} in the environment",
                        settings.kind, settings.kind, settings.api_key_env
                    ))
                    }
                }
            }
            other => return Err(format!("unknown provider: {other}")),
        }
    };

    if let Some(path) = &args.record {
        let recording =
            RecordingProvider::new(provider, path).map_err(|error| error.to_string())?;
        Ok(Arc::new(recording))
    } else {
        Ok(provider)
    }
}

/// Strips terminal escape sequences and control characters from model and
/// tool text before it reaches a terminal. CSI, OSC, DCS/APC/PM/SOS and other
/// escape sequences are dropped, C0/C1 controls other than "\n", "\r" and
/// "\t" are removed, tabs expand to 8-column stops, and "\r" discards text
/// emitted since the last newline in the current chunk. Escape sequences split
/// across streaming deltas are carried over by [`TerminalSanitizer`].
#[derive(Default)]
struct TerminalSanitizer {
    pending: String,
    column: usize,
}

impl TerminalSanitizer {
    fn push_str(&mut self, delta: &str) -> String {
        let mut input = std::mem::take(&mut self.pending);
        input.push_str(delta);
        let mut out = String::with_capacity(input.len());
        let mut chars = input.chars().peekable();
        while let Some(ch) = chars.next() {
            match ch {
                '\x1b' => {
                    let mut seq = String::new();
                    if !consume_escape(&mut chars, &mut seq) {
                        self.pending.push('\x1b');
                        self.pending.push_str(&seq);
                        return out;
                    }
                }
                '\n' => {
                    out.push('\n');
                    self.column = 0;
                }
                '\r' => {
                    match out.rfind('\n') {
                        Some(index) => out.truncate(index + 1),
                        None => out.clear(),
                    }
                    self.column = 0;
                }
                '\t' => {
                    let spaces = 8 - (self.column % 8);
                    for _ in 0..spaces {
                        out.push(' ');
                    }
                    self.column += spaces;
                }
                control if control.is_control() => {}
                other => {
                    out.push(other);
                    self.column += 1;
                }
            }
        }
        out
    }
}

/// Consumes one escape sequence after `ESC`. Returns false when the input ends
/// mid-sequence; the consumed bytes are left in `seq` so they can be retried
/// with the next chunk.
fn consume_escape(chars: &mut std::iter::Peekable<std::str::Chars<'_>>, seq: &mut String) -> bool {
    let Some(next) = chars.next() else {
        return false;
    };
    seq.push(next);
    match next {
        '[' => {
            for ch in chars.by_ref() {
                seq.push(ch);
                if ('\x40'..='\x7e').contains(&ch) {
                    return true;
                }
            }
            false
        }
        ']' | 'P' | 'X' | '^' | '_' => {
            while let Some(ch) = chars.next() {
                seq.push(ch);
                if ch == '\x07' {
                    return true;
                }
                if ch == '\x1b' {
                    match chars.peek().copied() {
                        Some('\\') => {
                            if let Some(end) = chars.next() {
                                seq.push(end);
                            }
                            return true;
                        }
                        Some(_) => return true,
                        None => return false,
                    }
                }
            }
            false
        }
        '\x20'..='\x2f' => {
            for ch in chars.by_ref() {
                seq.push(ch);
                if ('\x30'..='\x7e').contains(&ch) {
                    return true;
                }
            }
            false
        }
        _ => true,
    }
}

fn sanitize_terminal_text(text: &str) -> String {
    TerminalSanitizer::default().push_str(text)
}

async fn print_mode(
    setup: RunSetup,
    prompt: String,
    json: bool,
    attachments: Vec<AttachmentBlock>,
    goal: Option<(String, Option<u64>)>,
) -> Result<ExitCode, String> {
    let delivery_manager = setup.subagent_manager.clone();
    let (handle, mut events) = LocalHost::spawn_with(
        setup.provider,
        setup.config,
        setup.tools,
        setup.approver,
        setup.tool_context,
        setup.session,
        setup.messages,
    );
    let delivery_handle = handle.clone();
    delivery_manager.set_delivery_listener(Arc::new(move |delivery| {
        let (prompt, notice) = delivery.prompt_parts();
        delivery_handle.synthetic(UserPrompt::text(prompt), notice, Some(delivery.usage));
    }));
    let job_handle = handle.clone();
    setup.job_manager.set_listener(Arc::new(move |notice| {
        let prompt = notice.prompt_text();
        let text = notice.notice();
        job_handle.synthetic(UserPrompt::text(prompt), text, None);
    }));
    let hook_manager = delivery_manager.clone();
    handle.set_session_switch_hook(Arc::new(move |path, context| {
        if path.is_some() {
            hook_manager.switch_session(context);
        } else {
            hook_manager.clear_session();
        }
    }));
    if let Some((objective, token_budget)) = goal {
        handle.goal(GoalCommand::Set {
            objective,
            token_budget,
        });
    }
    handle.prompt(UserPrompt::with_attachments(prompt, attachments));

    let mut wrote_text = false;
    let mut last_exit: Option<ExitCode> = None;
    let mut goal: Option<Goal> = None;
    let mut saw_idle = false;
    let mut sanitizer = TerminalSanitizer::default();
    while let Some(event) = events.recv().await {
        if matches!(event, AgentEvent::Idle) {
            if json {
                println!(
                    "{}",
                    serde_json::to_string(&event).map_err(|error| error.to_string())?
                );
                saw_idle = true;
            }
            if let Some(code) = last_exit.take() {
                if wrote_text {
                    println!();
                }
                let _ = handle.shutdown_and_wait(Duration::from_millis(500)).await;
                return Ok(code);
            }
            continue;
        }
        if let AgentEvent::GoalUpdated { goal: next } = &event {
            goal = next.clone();
        }
        if json {
            println!(
                "{}",
                serde_json::to_string(&event).map_err(|error| error.to_string())?
            );
        }

        match &event {
            AgentEvent::MessageDelta { delta } if !json => {
                let cleaned = sanitizer.push_str(delta);
                if !cleaned.is_empty() {
                    print!("{cleaned}");
                    io::stdout().flush().map_err(|error| error.to_string())?;
                }
                wrote_text = true;
            }
            AgentEvent::ToolStarted { name, preview, .. } if !json => {
                eprintln!(
                    "tool: {} {}",
                    sanitize_terminal_text(name),
                    sanitize_terminal_text(preview)
                );
            }
            AgentEvent::ToolFinished { ok, summary, .. } if !json => {
                eprintln!(
                    "tool {}: {}",
                    if *ok { "ok" } else { "error" },
                    sanitize_terminal_text(summary)
                );
            }
            AgentEvent::CompactionStarted { reason } if !json => {
                eprintln!("compacting context ({})…", sanitize_terminal_text(reason));
            }
            AgentEvent::CompactionFinished { before, after } if !json => {
                eprintln!("context compacted: {before} → {after} messages");
            }
            AgentEvent::BudgetExceeded { message } if !json => {
                eprintln!("budget: {}", sanitize_terminal_text(message));
            }
            AgentEvent::Notice { message } if !json => {
                eprintln!("notice: {}", sanitize_terminal_text(message));
            }
            AgentEvent::Error { message, .. } if !json => {
                eprintln!("error: {}", sanitize_terminal_text(message));
            }
            AgentEvent::RunFinished { reason } => {
                if wrote_text {
                    println!();
                    wrote_text = false;
                }
                let goal_active = goal.as_ref().is_some_and(|goal| {
                    goal.status == GoalStatus::Active && !goal.budget_exhausted()
                });
                if *reason == RunEnd::Completed && goal_active {
                    // The host will automatically start the next goal turn;
                    // wait for its events instead of requesting idle now.
                    continue;
                }
                last_exit = Some(match reason {
                    RunEnd::Error => ExitCode::FAILURE,
                    RunEnd::Budget => ExitCode::FAILURE,
                    RunEnd::MaxTurns => ExitCode::FAILURE,
                    RunEnd::Aborted => ExitCode::from(130),
                    RunEnd::Completed => match goal.as_ref().map(|goal| goal.status) {
                        Some(
                            GoalStatus::Paused | GoalStatus::Blocked | GoalStatus::BudgetLimited,
                        ) => ExitCode::FAILURE,
                        _ => ExitCode::SUCCESS,
                    },
                });
                if delivery_manager.running_count() == 0 {
                    handle.request_idle();
                }
            }
            _ => {}
        }
    }

    let finished = last_exit.is_some();
    let code = last_exit.unwrap_or(ExitCode::FAILURE);
    if json && !saw_idle {
        let terminal = if finished {
            AgentEvent::Idle
        } else {
            AgentEvent::Error {
                message: "event stream closed before the run finished".to_string(),
                retryable: false,
            }
        };
        println!(
            "{}",
            serde_json::to_string(&terminal).map_err(|error| error.to_string())?
        );
    }
    let _ = handle.shutdown_and_wait(Duration::from_millis(500)).await;
    Ok(code)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use tcode_core::{
        ApprovalDecision, ProviderEvent, ReviewContext, ReviewOutcome, StopReason, Usage,
    };
    use tokio_util::sync::CancellationToken;

    #[test]
    fn help_groups_options_by_heading() {
        use clap::CommandFactory;
        let help = Args::command().render_help().to_string();
        for heading in [
            "Prompt & session:",
            "Model & provider:",
            "Approval & sandbox:",
            "Tools & context:",
            "Limits & logging:",
            "Debug & maintenance:",
        ] {
            assert!(help.contains(heading), "missing {heading} in:\n{help}");
        }
    }

    #[test]
    fn prompt_files_resolve_with_cli_override_and_append() {
        let files = tcode_core::PromptFiles {
            system: Some("file base".to_string()),
            append: Some("file append".to_string()),
        };
        assert_eq!(
            resolve_system_prompt_with(Some("cli base"), files.clone()),
            (
                Some("cli base".to_string()),
                Some("file append".to_string())
            )
        );
        assert_eq!(
            resolve_system_prompt_with(None, files),
            (
                Some("file base".to_string()),
                Some("file append".to_string())
            )
        );
    }

    #[test]
    fn plan_prompt_is_appended_to_base_system() {
        assert_eq!(
            plan_system_prompt(Some("base"), false),
            Some("base".to_string())
        );
        let planned = plan_system_prompt(Some("base"), true).expect("plan prompt");
        assert!(planned.starts_with("base"));
        assert!(planned.contains("PLAN MODE"));
        let default_planned = plan_system_prompt(None, true).expect("default plan prompt");
        assert!(default_planned.starts_with(tcode_core::base_system_prompt(None)));
        assert!(default_planned.contains("PLAN MODE"));
        assert_eq!(plan_system_prompt(None, false), None);
    }

    #[test]
    fn stale_configured_variant_falls_back_but_cli_variant_errors() {
        let effort = |selection: ReasoningSelection| selection.effort;
        assert_eq!(
            effort(
                resolve_reasoning(
                    "deepseek",
                    "deepseek-flash",
                    Some("bogus".to_string()),
                    false,
                    Some("high".to_string()),
                    None,
                )
                .unwrap()
            ),
            Some("high".to_string())
        );
        assert_eq!(
            effort(
                resolve_reasoning(
                    "deepseek",
                    "deepseek-flash",
                    Some("bogus".to_string()),
                    false,
                    None,
                    None,
                )
                .unwrap()
            ),
            None
        );
        assert!(resolve_reasoning(
            "deepseek",
            "deepseek-flash",
            Some("bogus".to_string()),
            true,
            None,
            None,
        )
        .is_err());
        assert_eq!(
            effort(
                resolve_reasoning(
                    "deepseek",
                    "deepseek-flash",
                    Some("max".to_string()),
                    false,
                    Some("low".to_string()),
                    None,
                )
                .unwrap()
            ),
            Some("max".to_string())
        );
        assert_eq!(
            effort(
                resolve_reasoning(
                    "deepseek",
                    "deepseek-flash",
                    None,
                    false,
                    Some("bogus".to_string()),
                    None,
                )
                .unwrap()
            ),
            None
        );
    }

    #[test]
    fn thinking_toggle_applies_over_variant_selection() {
        let selection = resolve_reasoning(
            "deepseek",
            "deepseek-flash",
            Some("high".to_string()),
            false,
            None,
            Some(false),
        )
        .unwrap();
        assert_eq!(selection.effort.as_deref(), Some("off"));
        assert_eq!(selection.last_level.as_deref(), Some("high"));

        let selection = resolve_reasoning(
            "deepseek",
            "deepseek-flash",
            Some("off".to_string()),
            false,
            Some("low".to_string()),
            Some(true),
        )
        .unwrap();
        assert_eq!(selection.effort.as_deref(), Some("low"));
        assert_eq!(selection.last_level.as_deref(), Some("low"));

        let selection = resolve_reasoning(
            "deepseek",
            "deepseek-flash",
            Some("off".to_string()),
            false,
            None,
            Some(true),
        )
        .unwrap();
        assert_eq!(selection.effort.as_deref(), Some("high"));

        let selection = resolve_reasoning(
            "mock",
            "mock-model",
            None,
            false,
            Some("high".to_string()),
            Some(false),
        )
        .unwrap();
        assert_eq!(selection.effort.as_deref(), Some("off"));
    }

    #[test]
    fn cli_flags_outrank_config_thinking() {
        let config = LoadedConfig {
            user: tcode_core::FileConfig {
                provider: Some("deepseek".to_string()),
                variant: Some("high".to_string()),
                thinking: Some(false),
                ..Default::default()
            },
            ..Default::default()
        };
        let args = Args::parse_from(["tcode", "--variant", "max"]);
        assert_eq!(configured_thinking(&args, &config, "deepseek"), None);
        let args = Args::parse_from(["tcode", "--thinking", "off"]);
        assert_eq!(configured_thinking(&args, &config, "deepseek"), Some(false));
        let args = Args::parse_from(["tcode", "--thinking", "off", "--variant", "max"]);
        assert_eq!(configured_thinking(&args, &config, "deepseek"), Some(false));
        let args = Args::parse_from(["tcode", "--tui"]);
        assert_eq!(configured_thinking(&args, &config, "deepseek"), Some(false));
    }

    #[test]
    fn project_variant_keeps_saved_thinking_disabled() {
        let config = LoadedConfig {
            user: tcode_core::FileConfig {
                provider: Some("deepseek".to_string()),
                thinking: Some(false),
                ..Default::default()
            },
            project: tcode_core::FileConfig {
                variant: Some("max".to_string()),
                ..Default::default()
            },
            ..Default::default()
        };
        let args = Args::parse_from(["tcode", "--tui"]);
        assert_eq!(configured_thinking(&args, &config, "deepseek"), Some(false));
    }

    #[test]
    fn saved_mode_restores_only_for_tui_and_cli_flags_win() {
        let mut config = LoadedConfig {
            user: tcode_core::FileConfig {
                mode: Some("manual".to_string()),
                ..Default::default()
            },
            ..Default::default()
        };
        let args = Args::parse_from(["tcode", "--tui"]);
        assert_eq!(
            resolve_initial_mode(&args, &config),
            ("manual", ApprovalMode::Manual)
        );
        let args = Args::parse_from(["tcode", "-p", "hi"]);
        assert_eq!(
            resolve_initial_mode(&args, &config),
            ("manual", ApprovalMode::Manual)
        );

        config.user.mode = Some("yolo".to_string());
        let args = Args::parse_from(["tcode", "--tui"]);
        assert_eq!(
            resolve_initial_mode(&args, &config),
            ("yolo", ApprovalMode::Yolo)
        );
        let args = Args::parse_from(["tcode", "-p", "hi"]);
        assert_eq!(
            resolve_initial_mode(&args, &config),
            ("manual", ApprovalMode::Manual)
        );
        let args = Args::parse_from(["tcode", "--tui", "--auto"]);
        assert_eq!(
            resolve_initial_mode(&args, &config),
            ("auto", ApprovalMode::Auto)
        );
        let args = Args::parse_from(["tcode", "--tui", "--manual"]);
        assert_eq!(
            resolve_initial_mode(&args, &config),
            ("manual", ApprovalMode::Manual)
        );

        config.user.mode = Some("plan".to_string());
        let args = Args::parse_from(["tcode", "--tui"]);
        assert_eq!(
            resolve_initial_mode(&args, &config),
            ("plan", ApprovalMode::Plan)
        );
    }

    fn exec(command: &str) -> ApprovalRequest {
        ApprovalRequest {
            tool: "bash".to_string(),
            tier: ToolTier::Exec,
            args: json!({"command": command}),
            summary: format!("bash: {command}"),
            risk: tcode_core::RiskLevel::Confirm,
            protected: false,
            context: Some(Arc::new(ReviewContext {
                user_messages: vec!["run it".to_string()],
                recent_actions: Vec::new(),
                project: None,
                cwd: PathBuf::from("/tmp"),
            })),
        }
    }

    struct FixedReviewer(ReviewOutcome);

    #[async_trait::async_trait]
    impl ActionReviewer for FixedReviewer {
        async fn review(
            &self,
            _request: &ApprovalRequest,
            _cancel: tokio_util::sync::CancellationToken,
        ) -> ReviewOutcome {
            self.0.clone()
        }
    }

    fn approver(rules: RuleStore, outcome: Option<ReviewOutcome>) -> AutoApprover {
        AutoApprover {
            rules,
            reviewer: outcome
                .map(|outcome| Arc::new(FixedReviewer(outcome)) as Arc<dyn ActionReviewer>),
            cwd: std::path::PathBuf::from("/tmp"),
        }
    }

    #[tokio::test]
    async fn allow_rule_permits_a_risky_command() {
        let rules = RuleStore::default();
        rules
            .add_user(RuleEffect::Allow, "Bash(git push:*)")
            .unwrap();
        let outcome = approver(rules, None)
            .approve(exec("git push origin main"), CancellationToken::new())
            .await;
        assert_eq!(outcome.decision, ApprovalDecision::Allow);
    }

    #[tokio::test]
    async fn ask_rule_denies_in_headless_mode() {
        let rules = RuleStore::default();
        rules.add_user(RuleEffect::Ask, "Bash(*:*)").unwrap();
        let outcome = approver(rules, None)
            .approve(exec("python3 -c 'print(1)'"), CancellationToken::new())
            .await;
        assert_eq!(outcome.decision, ApprovalDecision::Deny);
    }

    #[tokio::test]
    async fn reviewer_allow_is_used_and_usage_is_returned() {
        let mut review = ReviewOutcome::allow("safe");
        review.usage = Some(Usage {
            input: 7,
            output: 2,
            ..Usage::default()
        });
        let outcome = approver(RuleStore::default(), Some(review))
            .approve(exec("python3 -c 'print(1)'"), CancellationToken::new())
            .await;
        assert_eq!(outcome.decision, ApprovalDecision::Allow);
        assert_eq!(outcome.usage.unwrap().input, 7);
    }

    #[tokio::test]
    async fn reviewer_ask_or_deny_fails_closed() {
        let outcome = approver(
            RuleStore::default(),
            Some(ReviewOutcome::ask("needs a human")),
        )
        .approve(exec("python3 -c 'print(1)'"), CancellationToken::new())
        .await;
        assert_eq!(outcome.decision, ApprovalDecision::Deny);
        assert!(outcome.reason.unwrap().contains("needs a human"));
    }

    #[tokio::test]
    async fn workspace_cd_chain_is_allowed_without_reviewer() {
        let outcome = approver(RuleStore::default(), None)
            .approve(
                exec("cd /tmp && ls -la && cat README.md"),
                CancellationToken::new(),
            )
            .await;
        assert_eq!(outcome.decision, ApprovalDecision::Allow);
        let outcome = approver(RuleStore::default(), None)
            .approve(exec("cd /tmp && ls -la"), CancellationToken::new())
            .await;
        assert_eq!(outcome.decision, ApprovalDecision::Allow);
        let outcome = approver(RuleStore::default(), None)
            .approve(exec("cd /etc && ls -la"), CancellationToken::new())
            .await;
        assert_eq!(outcome.decision, ApprovalDecision::Deny);
        let outcome = approver(RuleStore::default(), None)
            .approve(exec("cd /etc && touch proof"), CancellationToken::new())
            .await;
        assert_eq!(outcome.decision, ApprovalDecision::Deny);
    }

    #[tokio::test]
    async fn protected_write_is_not_approved_by_an_allow_rule() {
        let rules = RuleStore::default();
        rules
            .add_user(RuleEffect::Allow, "Write(AGENTS.md)")
            .unwrap();
        let mut request = exec("true");
        request.tool = "write".to_string();
        request.tier = ToolTier::Write;
        request.args = json!({"path": "AGENTS.md"});
        request.protected = true;
        let outcome = approver(rules, None)
            .approve(request, CancellationToken::new())
            .await;
        assert_eq!(outcome.decision, ApprovalDecision::Deny);

        let mut request = exec("true");
        request.tool = "write".to_string();
        request.tier = ToolTier::Write;
        request.args = json!({"path": "AGENTS.md"});
        request.protected = true;
        let outcome = approver(
            RuleStore::default(),
            Some(ReviewOutcome::allow("requested instruction update")),
        )
        .approve(request, CancellationToken::new())
        .await;
        assert_eq!(outcome.decision, ApprovalDecision::Allow);
    }

    #[test]
    fn print_output_strips_escape_sequences_and_controls() {
        assert_eq!(
            sanitize_terminal_text("hello\x1b[31mred\x1b[0m\nnext"),
            "hellored\nnext"
        );
        // OSC 52 clipboard write and OSC 8 hyperlink are dropped entirely.
        assert_eq!(sanitize_terminal_text("a\x1b]52;c;c2VjcmV0\x07b"), "ab");
        assert_eq!(
            sanitize_terminal_text("\x1b]8;;https://evil.example\x1b\\link\x1b]8;;\x1b\\"),
            "link"
        );
        // DCS, APC and PM strings are terminated by ST and dropped.
        assert_eq!(sanitize_terminal_text("x\x1bP1;2payload\x1b\\y"), "xy");
        assert_eq!(sanitize_terminal_text("x\x1b_payload\x1b\\y"), "xy");
        // Bare control bytes vanish; CR overwrites the buffered line.
        assert_eq!(sanitize_terminal_text("a\x07\x08\x7fb"), "ab");
        assert_eq!(sanitize_terminal_text("progress 10%\rfinal"), "final");
        assert_eq!(sanitize_terminal_text("keep\nold\rnew"), "keep\nnew");
        assert_eq!(sanitize_terminal_text("a\tb"), "a       b");
        assert_eq!(sanitize_terminal_text("\u{9b}31mred"), "31mred");
    }

    fn goal_test_setup(provider: Arc<dyn Provider>, dir: &Path) -> RunSetup {
        RunSetup {
            provider,
            provider_kind: "mock".to_string(),
            config: AgentConfig::default(),
            tools: Arc::new(default_registry_with_sandbox_search_jobs(None, false, None)),
            approver: Arc::new(ApprovalPolicy::AllowAll),
            tool_context: ToolContext::new(dir, &[]).unwrap(),
            session: None,
            messages: Vec::new(),
            sandbox_label: "none".to_string(),
            job_manager: Arc::new(JobManager::new(None)),
            subagent_manager: Arc::new(SubagentManager::new()),
            sessionless_root: None,
            last_thinking_variant: None,
        }
    }

    fn cli_text_script(text: &str) -> Vec<ProviderEvent> {
        vec![
            ProviderEvent::Text(text.into()),
            ProviderEvent::Done {
                stop: StopReason::Stop,
            },
        ]
    }

    #[test]
    fn goal_cli_flags_parse_and_validate_requires() {
        let args = Args::parse_from(["tcode", "--goal", "ship it", "--goal-budget", "100"]);
        assert_eq!(args.goal.as_deref(), Some("ship it"));
        assert_eq!(args.goal_budget, Some(100));
        assert!(Args::try_parse_from(["tcode", "--goal-budget", "10"]).is_err());
    }

    #[tokio::test]
    async fn print_mode_waits_for_goal_completion_and_returns_success() {
        let provider = Arc::new(tcode_providers::ScriptedProvider::new(vec![
            cli_text_script("starting"),
            vec![
                ProviderEvent::ToolCallDelta {
                    index: 0,
                    id: Some(Arc::from("goal-1")),
                    name: Some(Arc::from("goal")),
                    arguments: Arc::from(r#"{"op":"complete","evidence":"tests passed"}"#),
                },
                ProviderEvent::Done {
                    stop: StopReason::Stop,
                },
            ],
            cli_text_script("verified done"),
        ]));
        let dir = std::env::temp_dir().join(format!(
            "tcode-cli-goal-success-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let setup = goal_test_setup(provider.clone(), &dir);
        let code = print_mode(
            setup,
            "go".to_string(),
            false,
            Vec::new(),
            Some(("ship it".to_string(), Some(1_000))),
        )
        .await
        .unwrap();
        assert_eq!(code, ExitCode::SUCCESS);
        assert_eq!(provider.requests().len(), 3);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn print_mode_returns_failure_for_budget_limited_goal() {
        let provider = Arc::new(tcode_providers::ScriptedProvider::new(vec![
            vec![
                ProviderEvent::Usage(Usage {
                    input: 50,
                    output: 1,
                    ..Usage::default()
                }),
                ProviderEvent::Text("working".into()),
                ProviderEvent::Done {
                    stop: StopReason::Stop,
                },
            ],
            cli_text_script("wrapped up"),
            cli_text_script("user prompt done"),
        ]));
        let dir = std::env::temp_dir().join(format!(
            "tcode-cli-goal-budget-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let setup = goal_test_setup(provider.clone(), &dir);
        let code = print_mode(
            setup,
            "go".to_string(),
            false,
            Vec::new(),
            Some(("stay within budget".to_string(), Some(20))),
        )
        .await
        .unwrap();
        assert_eq!(code, ExitCode::FAILURE);
        assert_eq!(provider.requests().len(), 3);
        assert!(provider.requests()[1]
            .messages
            .iter()
            .any(|message| { message.kind == Some(tcode_core::MessageKind::GoalBudgetLimit) }));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn print_sanitizer_carries_escape_sequences_across_deltas() {
        let mut sanitizer = TerminalSanitizer::default();
        assert_eq!(sanitizer.push_str("start\x1b"), "start");
        assert_eq!(sanitizer.push_str("[31m"), "");
        assert_eq!(sanitizer.push_str("red\x1b]52;c;"), "red");
        assert_eq!(sanitizer.push_str("c2VjcmV0\x07 end"), " end");
        assert_eq!(sanitizer.push_str("x\x1b]8;;url"), "x");
        assert_eq!(sanitizer.push_str("\x1b\\"), "");
        assert_eq!(sanitizer.push_str("y"), "y");
        // An unterminated trailing escape sequence emits nothing.
        assert_eq!(sanitizer.push_str("z\x1b["), "z");
    }
}
