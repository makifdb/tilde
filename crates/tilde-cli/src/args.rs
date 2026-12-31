//! CLI argument definitions (clap) and subcommand arguments.

use super::*;

#[derive(Debug, Parser)]
#[command(
    name = "tilde",
    version,
    about = "Small, safe Rust coding agent with a fullscreen TUI"
)]
pub(crate) struct Args {
    /// Run one prompt in print mode.
    #[arg(
        short = 'p',
        long = "print",
        value_name = "PROMPT",
        help_heading = "Prompt & session"
    )]
    pub(crate) print: Option<String>,

    /// Work toward a session goal. In the TUI --goal alone starts the goal;
    /// with --print the goal runs until complete, blocked, budget-limited, or
    /// paused.
    #[arg(long, value_name = "OBJECTIVE", help_heading = "Prompt & session")]
    pub(crate) goal: Option<String>,

    /// Optional positive token budget for --goal.
    #[arg(
        long,
        value_name = "TOKENS",
        requires = "goal",
        help_heading = "Prompt & session"
    )]
    pub(crate) goal_budget: Option<u64>,

    /// Attach a file to the prompt (repeatable; PNG/JPEG/WebP/GIF or PDF).
    #[arg(
        long = "attach",
        value_name = "PATH",
        help_heading = "Prompt & session"
    )]
    pub(crate) attach: Vec<PathBuf>,

    /// Provider: mock | openai | deepseek | openrouter | opengateway | flyrouter
    /// | opencode | fireworks | anthropic | gemini | openai-responses
    /// (default: config or mock).
    #[arg(long, help_heading = "Model & provider")]
    pub(crate) provider: Option<String>,

    /// Model id sent to the provider (default: config or provider default).
    #[arg(long, help_heading = "Model & provider")]
    pub(crate) model: Option<String>,

    /// Thinking variant: off | low | high | max (DeepSeek thinking models).
    #[arg(long, value_name = "VARIANT", help_heading = "Model & provider")]
    pub(crate) variant: Option<String>,

    /// Enable or disable model thinking: on | off (default: config or model).
    #[arg(
        long,
        value_name = "BOOL",
        value_parser = clap::builder::BoolishValueParser::new(),
        help_heading = "Model & provider"
    )]
    pub(crate) thinking: Option<bool>,

    /// Emit agent events as JSON lines instead of text.
    #[arg(long, help_heading = "Prompt & session")]
    pub(crate) json: bool,

    /// Start the fullscreen TUI (the default in an interactive terminal).
    #[arg(long, help_heading = "Prompt & session")]
    pub(crate) tui: bool,

    /// Start in yolo mode: allow reads, writes and exec without prompting.
    #[arg(long, help_heading = "Approval & sandbox")]
    pub(crate) yes: bool,

    /// Auto mode: allow reads/writes and safe dev commands; risky actions are
    /// reviewed and denied without a prompt (the default for --tui when no
    /// mode is saved).
    #[arg(long, help_heading = "Approval & sandbox")]
    pub(crate) auto: bool,

    /// Start in manual mode: prompt before writes and exec.
    #[arg(long, help_heading = "Approval & sandbox")]
    pub(crate) manual: bool,

    /// Allow rule (repeatable), e.g. 'Bash(cargo test:*)' or 'Write(src/*)'.
    #[arg(
        long = "allow",
        value_name = "RULE",
        help_heading = "Approval & sandbox"
    )]
    pub(crate) allow: Vec<String>,

    /// Ask rule (repeatable).
    #[arg(long = "ask", value_name = "RULE", help_heading = "Approval & sandbox")]
    pub(crate) ask: Vec<String>,

    /// Deny rule (repeatable).
    #[arg(
        long = "deny",
        value_name = "RULE",
        help_heading = "Approval & sandbox"
    )]
    pub(crate) deny: Vec<String>,

    /// Disable the auto-mode reviewer and use the deterministic allowlist only.
    #[arg(long, help_heading = "Approval & sandbox")]
    pub(crate) no_auto_review: bool,

    /// Model used by auto-review (default: the session model).
    #[arg(long, value_name = "MODEL", help_heading = "Approval & sandbox")]
    pub(crate) auto_review_model: Option<String>,

    /// Auto-review timeout in milliseconds.
    #[arg(
        long,
        default_value_t = 5000,
        value_name = "MS",
        help_heading = "Approval & sandbox"
    )]
    pub(crate) auto_review_timeout_ms: u64,

    /// Maximum auto-review calls per session (0 = unlimited).
    #[arg(
        long,
        default_value_t = 0,
        value_name = "N",
        help_heading = "Approval & sandbox"
    )]
    pub(crate) auto_review_max_calls: u32,

    /// Run bash in the OS sandbox (Seatbelt/bubblewrap/Landlock/Windows Job Object).
    /// Network is denied by default. Opt-in.
    #[arg(long, help_heading = "Approval & sandbox")]
    pub(crate) sandbox: bool,

    /// Allow network access inside the bash sandbox (denied by default).
    #[arg(long, help_heading = "Approval & sandbox")]
    pub(crate) sandbox_network: bool,

    /// Trust `.tilde/config.toml` hooks for this run.
    #[arg(long, help_heading = "Approval & sandbox")]
    pub(crate) trust_project_hooks: bool,

    /// Pin/allow the MCP config on first use or after it changed.
    #[arg(long, help_heading = "Approval & sandbox")]
    pub(crate) trust_mcp: bool,

    /// Enable debug logging.
    #[arg(long, help_heading = "Limits & logging")]
    pub(crate) verbose: bool,

    /// Override the structured log file.
    #[arg(long, value_name = "FILE", help_heading = "Limits & logging")]
    pub(crate) log_file: Option<PathBuf>,

    /// Log level: off | error | warn | info | debug.
    #[arg(long, value_name = "LEVEL", help_heading = "Limits & logging")]
    pub(crate) log_level: Option<String>,

    /// Enable the default-off BM25 workspace search tool.
    #[arg(long, help_heading = "Tools & context")]
    pub(crate) retrieval: bool,

    /// Disable the default-on subagent tools (`task`, `worker`, `task_result`).
    #[arg(long, help_heading = "Tools & context")]
    pub(crate) no_subagent: bool,

    /// Start in runtime plan mode: read-only plus the plan tool writing
    /// .tilde/plans/plan.md for approval.
    #[arg(long, help_heading = "Approval & sandbox")]
    pub(crate) plan: bool,

    /// Extra writable root (repeatable).
    #[arg(
        long = "add-dir",
        value_name = "DIR",
        help_heading = "Approval & sandbox"
    )]
    pub(crate) add_dir: Vec<PathBuf>,
    /// Load stdio MCP servers from this JSON config.
    #[arg(long, value_name = "FILE", help_heading = "Tools & context")]
    pub(crate) mcp_config: Option<PathBuf>,

    /// Append this session to a JSONL file.
    #[arg(long, value_name = "FILE", help_heading = "Prompt & session")]
    pub(crate) session: Option<PathBuf>,

    /// Resume an existing JSONL session.
    #[arg(long, value_name = "FILE", help_heading = "Prompt & session")]
    pub(crate) resume: Option<PathBuf>,

    /// Continue the most recent session saved for this directory.
    #[arg(long = "continue", help_heading = "Prompt & session")]
    pub(crate) continue_session: bool,

    /// Fork a session into a new branch at an optional message index.
    #[arg(long, value_name = "FILE", help_heading = "Prompt & session")]
    pub(crate) fork: Option<PathBuf>,

    /// Keep the TUI session in memory instead of auto-saving under the user data directory.
    #[arg(long, conflicts_with_all = ["session", "resume", "fork"], help_heading = "Prompt & session")]
    pub(crate) no_session: bool,

    /// Message index for --fork (default: all messages).
    #[arg(
        long,
        value_name = "INDEX",
        conflicts_with = "entry",
        help_heading = "Prompt & session"
    )]
    pub(crate) at: Option<usize>,

    /// Entry ID for a root-to-entry branch fork.
    #[arg(
        long,
        value_name = "ENTRY",
        conflicts_with = "at",
        help_heading = "Prompt & session"
    )]
    pub(crate) entry: Option<u64>,

    /// Print the session id/parent/leaf tree and exit.
    #[arg(long, help_heading = "Prompt & session")]
    pub(crate) tree: bool,

    /// List the model catalog with context, tools, vision and pricing. Refreshes
    /// the online catalog unless --offline or catalog.offline is set.
    #[arg(long, help_heading = "Model & provider")]
    pub(crate) list_models: bool,

    /// Credential backend: auto | file | keyring | ephemeral.
    #[arg(long, value_name = "MODE", help_heading = "Model & provider")]
    pub(crate) auth_store: Option<String>,

    /// Disable model catalog network access (use cache, overrides and bundled).
    #[arg(long, help_heading = "Model & provider")]
    pub(crate) offline: bool,

    /// Base URL for the models.dev v2 catalog (default: https://models.dev/experimental/v2.0).
    #[arg(long, value_name = "URL", help_heading = "Model & provider")]
    pub(crate) model_catalog_url: Option<String>,

    /// Extra model override JSON file (repeatable).
    #[arg(
        long = "model-catalog-file",
        value_name = "FILE",
        help_heading = "Model & provider"
    )]
    pub(crate) model_catalog_file: Vec<PathBuf>,

    /// Switch the active leaf to this entry before continuing.
    #[arg(long, value_name = "ENTRY", help_heading = "Prompt & session")]
    pub(crate) leaf: Option<u64>,

    /// Maximum provider turns per run (0 = unlimited; default: unlimited in TUI, 100 in print).
    #[arg(long, value_name = "N", help_heading = "Prompt & session")]
    pub(crate) max_turns: Option<u32>,

    /// Session cost cap in USD: each request is priced from the provider's
    /// reported cost or, when absent, the catalog tier active for that call.
    #[arg(long, value_name = "USD", help_heading = "Limits & logging")]
    pub(crate) max_cost_usd: Option<f64>,

    /// Wall-clock cap for a single run, in seconds.
    #[arg(long, value_name = "SECONDS", help_heading = "Limits & logging")]
    pub(crate) max_wall_seconds: Option<u64>,

    /// Context window used for compaction estimates (model catalog default
    /// when omitted; 0 disables compaction).
    #[arg(long, value_name = "TOKENS", help_heading = "Tools & context")]
    pub(crate) context_window: Option<usize>,

    /// Minimum number of recent messages kept verbatim after compaction.
    #[arg(long, default_value_t = 2, help_heading = "Tools & context")]
    pub(crate) keep_recent: usize,

    /// Token budget for the verbatim tail kept beside a compaction summary
    /// (0 keeps only --keep-recent messages).
    #[arg(long, default_value_t = 20_000, help_heading = "Tools & context")]
    pub(crate) keep_recent_tokens: usize,

    /// Output token budget for compaction summaries (0 scales with discarded history).
    #[arg(long, default_value_t = 0, help_heading = "Tools & context")]
    pub(crate) compact_summary_tokens: usize,

    /// Approximate token budget for one model-visible tool result
    /// (4 bytes ≈ 1 token; minimum 256).
    #[arg(long, default_value_t = DEFAULT_TOOL_OUTPUT_TOKENS, value_name = "TOKENS", help_heading = "Tools & context")]
    pub(crate) tool_output_tokens: usize,

    /// OpenAI-compatible base URL (provider default when omitted).
    #[arg(long, help_heading = "Model & provider")]
    pub(crate) base_url: Option<String>,

    /// Environment variable containing the API key (provider default when omitted).
    #[arg(long, help_heading = "Model & provider")]
    pub(crate) api_key_env: Option<String>,

    /// Do not load AGENTS.md/CLAUDE.md project or user instructions.
    #[arg(long, help_heading = "Tools & context")]
    pub(crate) no_project_context: bool,

    /// Replace the base system prompt (overrides .tilde/SYSTEM.md and user SYSTEM.md); tool guidelines, APPEND_SYSTEM.md, context, skills and mode still append.
    #[arg(long, help_heading = "Tools & context")]
    pub(crate) system: Option<String>,

    /// Maximum output tokens per provider response (model catalog limit when
    /// omitted, capped to the remaining context; provider default for models
    /// outside the catalog).
    #[arg(long, help_heading = "Model & provider")]
    pub(crate) max_tokens: Option<u32>,

    /// Sampling temperature (provider default when omitted).
    #[arg(long, help_heading = "Model & provider")]
    pub(crate) temperature: Option<f32>,

    /// Replay a recorded provider event stream (JSONL).
    #[arg(long, value_name = "FILE", help_heading = "Debug & maintenance")]
    pub(crate) replay: Option<PathBuf>,

    /// Record provider events to a JSONL file.
    #[arg(long, value_name = "FILE", help_heading = "Debug & maintenance")]
    pub(crate) record: Option<PathBuf>,

    /// Garbage-collect blob files not referenced by the session.
    #[arg(long, help_heading = "Debug & maintenance")]
    pub(crate) gc: bool,

    #[command(subcommand)]
    pub(crate) command: Option<Command>,
}

#[derive(Debug, clap::Subcommand)]
pub(crate) enum Command {
    /// Connect and manage provider API keys
    Auth(auth_cmd::AuthArgs),
    /// Trust or list pinned MCP server configs
    Mcp(McpArgs),
    /// Inspect or prune saved session logs and blobs
    Sessions(SessionsArgs),
    /// Update the tilde binary from the latest GitHub release
    Update(UpdateArgs),
}

#[derive(Debug, clap::Args)]
pub(crate) struct UpdateArgs {
    /// Only report whether a newer release is available
    #[arg(long)]
    pub(crate) check: bool,
}

#[derive(Debug, clap::Args)]
pub(crate) struct SessionsArgs {
    #[command(subcommand)]
    pub(crate) action: SessionsAction,
}

#[derive(Debug, clap::Subcommand)]
pub(crate) enum SessionsAction {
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
pub(crate) struct McpArgs {
    #[command(subcommand)]
    pub(crate) action: McpAction,
}

#[derive(Debug, clap::Subcommand)]
pub(crate) enum McpAction {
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
