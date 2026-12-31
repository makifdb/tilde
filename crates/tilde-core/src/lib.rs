pub mod agent;
pub mod approval;
pub mod auth;
pub mod catalog;
pub mod config;
pub mod context;
pub mod diagnostics;
pub mod event;
pub mod extensions;
pub mod goal;
pub mod history;
pub mod hooks;
pub mod logging;
pub mod message;
pub mod models;
pub mod output;
pub mod prompt;
pub mod provider;
pub mod review;
pub mod rules;
pub mod session;
pub mod shell;
pub mod storage;
pub mod tool;
pub mod util;
pub mod workspace;

pub use agent::{Agent, PendingModelChange};
pub use approval::{
    ApprovalDecision, ApprovalOutcome, ApprovalPolicy, ApprovalRequest, Approver,
    AUTO_MODE_INSTRUCTION, PLAN_MODE_INSTRUCTION, YOLO_MODE_INSTRUCTION,
};
pub use auth::{
    auth_file_path, auth_store_mode_from_env, config_dir, mask_key, resolve_api_key,
    resolve_api_key_at, resolve_api_key_configured, AuthStoreMode, CredentialStore, KeySource,
    ProviderAccounts, ResolvedKey, StoredAuth, AUTH_STORE_ENV, DEFAULT_ACCOUNT,
};
pub use catalog::{
    apply_override_files, apply_overrides, cache_is_stale, catalog_age_label, catalog_status_line,
    default_catalog_cache_path, default_override_paths, load_catalog_cache, load_catalog_snapshot,
    load_override_file, merge_provider_models, now_secs, save_catalog_cache, CatalogCache,
    CatalogOptions, FireworksCatalogConfig, ModelOverride, ModelOverrideFile, CATALOG_CACHE_ENV,
    CATALOG_CACHE_VERSION, CATALOG_TTL_ENV, CATALOG_URL_ENV, FIREWORKS_CATALOG_URL, OFFLINE_ENV,
};
pub use config::{
    compact_reserve_tokens, compact_threshold_tokens, critical_compact_threshold_tokens,
    save_user_selection, save_user_theme, AgentConfig, CatalogConfig, EditDiffStyle, FileConfig,
    LoadedConfig, SelectionUpdate, ToggleUpdate, VariantUpdate, WebConfig, WebFetchConfig,
    WebSearchConfig, CATALOG_DEFAULT_TTL_SECS, CATALOG_DEFAULT_URL, RECENT_MODELS_MAX,
};
pub use context::ProjectContext;
pub use diagnostics::{diagnostics_for, format_diagnostics, Diagnostic, LspServerConfig};
pub use event::{AgentEvent, RunEnd, UserPromptKind};
pub use extensions::{
    available_agents, discover_agents, discover_commands, discover_skills, expand_command,
    find_command, find_skill, reviewer_agent, skill_prompt, skills_index, AgentProfile,
    CustomCommand, Skill, REVIEWER_AGENT, REVIEWER_PROMPT,
};
pub use goal::{
    validate_goal_budget, validate_goal_objective, validate_goal_reason, Goal, GoalCommand,
    GoalStatus, GOAL_EXECUTION_FAILURE_TURNS, GOAL_NO_PROGRESS_TURNS, MAX_GOAL_OBJECTIVE_BYTES,
    MAX_GOAL_REASON_BYTES,
};
pub use hooks::{run_hooks, HookEvent, HookOutcome, HooksConfig};
pub use logging::{LogLevel, LogStatus};
pub use message::{
    conversation_usage, AttachmentBlock, ContentBlock, Message, MessageKind, Modality, Role,
    StopReason, ToolCall, ToolResult, Usage, UserPrompt,
};
pub use models::{
    bundled_models, bundled_snapshot, catalog_hint, catalog_provider, catalog_snapshot,
    context_window_tokens, effective_variant, estimate_cost, estimate_cost_at, find_model,
    is_peak_at, lookup_model, lookup_model_in, next_variant, pricing_at, pricing_note,
    pricing_tier, request_max_tokens, set_catalog_snapshot, supports_modality, thinking_variant,
    token_label, variant_levels, with_estimated_cost, with_estimated_cost_at, CatalogMeta,
    CatalogSnapshot, ModelInfo, ModelLookup, ModelPricing, DEFAULT_CONTEXT_WINDOW_TOKENS,
    VARIANT_OFF,
};
pub use output::{
    bytes_to_tokens, fit_tool_body, tool_output_usage, FittedBody, OutputBudget, ToolUsageStat,
    DEFAULT_TOOL_OUTPUT_TOKENS, FULL_OUTPUT_MARKER, LIMIT_MARKERS, MAX_TOOL_OUTPUT_LINES,
    PAGING_MARKER, TOOL_OUTPUT_BYTES_PER_TOKEN, TRUNCATION_MARKER,
};
pub use prompt::{
    base_system_prompt, environment_section, load_prompt_files, model_section,
    tool_guidelines_section, PromptFiles, PromptSections, APPEND_SYSTEM_PROMPT_FILE,
    DEFAULT_SYSTEM_PROMPT, SYSTEM_PROMPT_FILE,
};
pub use provider::{
    collect_text, CompletionRequest, Provider, ProviderError, ProviderEvent, ProviderSlot,
    RetryAfter,
};
pub use review::{
    parse_review, ActionReviewer, ModelReviewer, ReviewContext, ReviewOutcome, ReviewVerdict,
};
pub use rules::{ApprovalRule, RuleEffect, RuleSet, RuleStore};
pub use session::{
    cleanup_sessions, cleanup_sessions_at, history_page_from_messages, history_page_start,
    new_sessionless_dir, sessionless_root, HistoryPage, Session, SessionCatalogEntry,
    SessionCleanupOptions, SessionCleanupReport, SessionMetadata, HISTORY_PAGE_MESSAGES,
    HISTORY_SNAPSHOT_REQUEST_ID, INITIAL_HISTORY_MESSAGES,
};
pub use shell::{sed_script_writes, split_shell_segments, ShellWord};
pub use tool::{
    coerce_tool_arguments, is_protected_path, is_protected_resolved_write, is_protected_write,
    is_sensitive_path, parse_arguments, RiskLevel, TodoItem, TodoStatus, Tool, ToolContext,
    ToolError, ToolOutput, ToolProgress, ToolRegistry, ToolReview, ToolSpec, ToolTier, ToolUi,
    SENSITIVE_PATH_FRAGMENTS,
};
pub use workspace::{FileOp, FileTouch, WorkspaceActivity, WriteScope};
