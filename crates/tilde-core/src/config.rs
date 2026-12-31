use crate::auth::{config_dir, project_dir, AuthStoreMode};
use crate::diagnostics::LspServerConfig;
use crate::hooks::HooksConfig;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

pub const CATALOG_DEFAULT_URL: &str = "https://models.dev/experimental/v2.0";
pub const CATALOG_DEFAULT_TTL_SECS: u64 = 6 * 60 * 60;
/// How many recently selected `provider/model` entries the TUI remembers.
pub const RECENT_MODELS_MAX: usize = 5;

/// Fraction of the context window reserved below the compaction threshold for
/// the next prompt and its output, mirroring omp's proportional reserve.
const COMPACT_RESERVE_FRACTION: f32 = 0.15;
/// Minimum reserve when the proportional reserve is small.
const COMPACT_MIN_RESERVE_TOKENS: usize = 16_384;
/// Absolute compaction trigger ceiling for very large windows: a 1M-class
/// window re-reads the whole cached prefix on every turn, so letting it run to
/// the percentage threshold wastes tokens and risks provider overflow.
const COMPACT_THRESHOLD_CEILING_TOKENS: usize = 690_000;
/// Emergency threshold: compact synchronously before a request even when the
/// regular thrash guard would defer it.
const CRITICAL_COMPACT_FRACTION: f32 = 0.95;

/// Tokens reserved below the context window for the next prompt and output.
pub fn compact_reserve_tokens(context_window_tokens: usize) -> usize {
    let proportional =
        ((context_window_tokens as f32 * COMPACT_RESERVE_FRACTION).floor() as usize).max(1);
    let reserve = proportional.max(COMPACT_MIN_RESERVE_TOKENS);
    if reserve >= context_window_tokens {
        proportional
    } else {
        reserve
    }
}

/// Effective token threshold where automatic compaction starts. Takes the
/// minimum of the configured percentage, the window minus a proportional
/// reserve, and an absolute ceiling for large windows, so the compaction
/// trigger always fires before a provider context overflow.
pub fn compact_threshold_tokens(context_window_tokens: usize, compact_threshold: f32) -> usize {
    if context_window_tokens == 0 {
        return 0;
    }
    let percent = ((context_window_tokens as f32) * compact_threshold.max(0.01)) as usize;
    let budget = context_window_tokens
        .saturating_sub(compact_reserve_tokens(context_window_tokens))
        .max(1);
    percent
        .max(1)
        .min(budget)
        .min(COMPACT_THRESHOLD_CEILING_TOKENS)
}

/// Emergency compaction threshold that bypasses the thrash guard.
pub fn critical_compact_threshold_tokens(context_window_tokens: usize) -> usize {
    ((context_window_tokens as f32) * CRITICAL_COMPACT_FRACTION) as usize
}

#[derive(Debug, Clone)]
pub struct AgentConfig {
    pub model: String,
    pub system: Option<String>,
    /// Extra instructions from `APPEND_SYSTEM.md`, rendered after tool guidelines.
    pub system_append: Option<String>,
    /// Project and user instructions, reloaded at turn boundaries.
    pub project_context: Option<crate::context::ProjectContext>,
    /// Explicit output limit per provider response; `None` resolves from the
    /// model catalog at request time, capped to the remaining context.
    pub max_tokens: Option<u32>,
    pub temperature: Option<f32>,
    /// Thinking variant for the model: `off` or one of its effort levels.
    pub reasoning_effort: Option<String>,
    pub max_turns: u32,
    /// Soft turn budget for long-running child agents. Zero disables it. When
    /// crossed, the agent gets a wrap-up prompt; at 1.5x it is forced into a
    /// final text-only turn and returns a partial result.
    pub soft_turn_budget: u32,
    /// Effective context window used for compaction estimates; synced from the
    /// catalog on model switches unless `context_window_pinned` is set.
    pub context_window_tokens: usize,
    /// True when the window came from an explicit CLI/config override.
    pub context_window_pinned: bool,
    pub compact_threshold: f32,
    /// Minimum number of recent messages kept verbatim after compaction.
    pub keep_recent: usize,
    /// Token budget for the verbatim tail kept beside the summary. Zero keeps
    /// only `keep_recent` messages.
    pub keep_recent_tokens: usize,
    /// Output token budget for compaction summaries. Zero scales the budget
    /// from the discarded history (4k-8k tokens).
    pub compact_summary_tokens: usize,
    /// Optional model id used for compaction summaries instead of `model`.
    /// Runs through the same provider; leave unset to reuse the session model.
    pub compaction_model: Option<String>,
    /// Per-model compaction threshold overrides: exact model ids, `provider/model`
    /// keys, or glob patterns such as `deepseek-*`.
    pub compaction_threshold_overrides: BTreeMap<String, f32>,
    /// Generate a session title with the provider after the first completed turn.
    pub auto_title: bool,
    /// Estimated session cost cap in USD (0/None disables).
    pub max_cost_usd: Option<f64>,
    /// Wall-clock cap for one run in seconds.
    pub max_wall_seconds: Option<u64>,
    /// Optional upper bound for goal token budgets. `None` leaves budgets
    /// unbounded.
    pub max_goal_token_budget: Option<u64>,
    /// Lifecycle hooks run before/after tools and prompts.
    pub hooks: crate::hooks::HooksConfig,
    /// Interrupt an in-flight model stream when a steering message arrives and
    /// re-request immediately with the steer instead of waiting for the
    /// response and its tool calls to finish.
    pub interrupt_on_steer: bool,
}

impl Default for AgentConfig {
    fn default() -> Self {
        Self {
            model: "mock-model".to_string(),
            system: None,
            system_append: None,
            project_context: None,
            max_tokens: None,
            temperature: None,
            reasoning_effort: None,
            max_turns: 100,
            soft_turn_budget: 0,
            context_window_tokens: crate::models::DEFAULT_CONTEXT_WINDOW_TOKENS,
            context_window_pinned: false,
            compact_threshold: 0.8,
            keep_recent: 2,
            keep_recent_tokens: 20_000,
            compact_summary_tokens: 0,
            compaction_model: None,
            compaction_threshold_overrides: BTreeMap::new(),
            auto_title: false,
            max_cost_usd: None,
            max_wall_seconds: None,
            max_goal_token_budget: None,
            hooks: crate::hooks::HooksConfig::default(),
            interrupt_on_steer: false,
        }
    }
}

/// How `edit`/`write` tool cards render their diff in the TUI.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum EditDiffStyle {
    #[default]
    GutterInline,
    InlineEmphasis,
    SideBySide,
    GutterBar,
    DualNumbers,
    /// Plain line number + sign layout; kept for existing configs.
    Classic,
}

impl EditDiffStyle {
    pub const ALL: [Self; 6] = [
        Self::GutterInline,
        Self::InlineEmphasis,
        Self::SideBySide,
        Self::GutterBar,
        Self::DualNumbers,
        Self::Classic,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::GutterInline => "gutter_inline",
            Self::InlineEmphasis => "inline",
            Self::SideBySide => "side_by_side",
            Self::GutterBar => "gutter",
            Self::DualNumbers => "dual",
            Self::Classic => "classic",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value.trim() {
            "gutter_inline" => Some(Self::GutterInline),
            "inline" => Some(Self::InlineEmphasis),
            "side_by_side" => Some(Self::SideBySide),
            "gutter" => Some(Self::GutterBar),
            "dual" => Some(Self::DualNumbers),
            "classic" | "default" => Some(Self::Classic),
            _ => None,
        }
    }
}

/// User-level `config.toml` settings.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FileConfig {
    #[serde(default)]
    pub provider: Option<String>,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub variant: Option<String>,
    /// Enable or disable model thinking; unset uses the model default.
    #[serde(default)]
    pub thinking: Option<bool>,
    /// Last TUI approval mode: manual | auto | yolo | plan.
    #[serde(default)]
    pub mode: Option<String>,
    /// Show model reasoning blocks in the TUI.
    #[serde(default)]
    pub show_reasoning: Option<bool>,
    /// Notify the terminal when a run completes.
    #[serde(default)]
    pub notify: Option<bool>,
    /// Interrupt the active model stream when a steer arrives.
    #[serde(default)]
    pub interrupt_on_steer: Option<bool>,
    /// Maximum token budget a goal may request. User config only.
    #[serde(default)]
    pub max_goal_token_budget: Option<u64>,
    /// Edit/write diff card style: gutter_inline | inline | side_by_side | gutter | dual | classic.
    #[serde(default)]
    pub edit_diff_style: Option<String>,
    /// TUI color theme: auto | dark | light | contrast.
    #[serde(default)]
    pub theme: Option<String>,
    /// Recently selected models as `provider/model`, newest first (user config only).
    #[serde(default)]
    pub recent_models: Vec<String>,
    #[serde(default)]
    pub auth_store: Option<AuthStoreMode>,
    /// Shell command that prints a short-lived API key on stdout.
    #[serde(default)]
    pub api_key_helper: Option<String>,
    #[serde(default)]
    pub catalog: CatalogConfig,
    /// Lifecycle hooks; project hooks run only with user trust.
    #[serde(default)]
    pub hooks: HooksConfig,
    /// Compaction behavior overrides (user config only).
    #[serde(default)]
    pub compaction: CompactionConfig,
    /// Allow `.tilde/config.toml` to add hooks (user config only).
    #[serde(default)]
    pub trust_project_hooks: bool,
    /// Language servers used for post-edit diagnostics (user config only).
    #[serde(default)]
    pub lsp: BTreeMap<String, LspServerConfig>,
    /// Web search and fetch backend settings (user config only).
    #[serde(default)]
    pub web: WebConfig,
}

/// Web search and fetch configuration. Environment variables override these
/// values, and the project config cannot set this section.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WebConfig {
    #[serde(default)]
    pub search: WebSearchConfig,
    #[serde(default)]
    pub fetch: WebFetchConfig,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WebSearchConfig {
    /// `auto` or a provider id such as `parallel`, `exa`, `firecrawl`,
    /// `searxng`, `deepseek`.
    #[serde(default)]
    pub provider: Option<String>,
    /// Ordered fallback chain used when `provider` is `auto`.
    #[serde(default)]
    pub providers: Vec<String>,
    /// Allow providers that call a third-party search service without a key.
    #[serde(default)]
    pub keyless: Option<bool>,
    #[serde(default)]
    pub timeout_secs: Option<u64>,
    #[serde(default)]
    pub max_results: Option<u32>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WebFetchConfig {
    /// `direct`, `deepseek`, or `firecrawl`.
    #[serde(default)]
    pub backend: Option<String>,
    #[serde(default)]
    pub timeout_secs: Option<u64>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CompactionConfig {
    /// Optional separate summarizer model id on the active provider.
    #[serde(default)]
    pub model: Option<String>,
    /// Global automatic compaction threshold fraction (0.01..=1.0).
    #[serde(default)]
    pub threshold: Option<f32>,
    /// Per-model threshold overrides keyed by model id, `provider/model`, or glob.
    #[serde(default)]
    pub model_thresholds: BTreeMap<String, f32>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CatalogConfig {
    #[serde(default)]
    pub url: Option<String>,
    #[serde(default)]
    pub ttl_secs: Option<u64>,
    #[serde(default)]
    pub offline: Option<bool>,
}

/// Loaded user + project config with the merged, sanitized view.
#[derive(Debug, Clone, Default)]
pub struct LoadedConfig {
    pub user: FileConfig,
    pub project: FileConfig,
    pub user_path: Option<PathBuf>,
    pub project_path: Option<PathBuf>,
    pub warnings: Vec<String>,
}

impl LoadedConfig {
    /// Loads `$XDG_CONFIG_HOME/tilde/config.toml` and `<cwd>/.tilde/config.toml`.
    /// A project file may only narrow behavior: `model`, `variant`, `thinking`
    /// and `catalog.offline = true` are honored; provider, auth, helper and
    /// catalog URL overrides are ignored with a warning.
    pub fn load(cwd: &Path) -> Result<Self, String> {
        Self::load_with(cwd, false)
    }

    /// Loads config and optionally trusts project hooks from the CLI.
    pub fn load_with(cwd: &Path, trust_project_hooks_cli: bool) -> Result<Self, String> {
        let user_path = config_dir().map(|dir| dir.join("config.toml"));
        let project_path = Some(project_dir(cwd).join("config.toml"));
        Self::load_optional(user_path, project_path, trust_project_hooks_cli)
    }

    pub fn load_from_paths(
        user_path: impl Into<PathBuf>,
        project_path: impl Into<PathBuf>,
    ) -> Result<Self, String> {
        Self::load_optional(Some(user_path.into()), Some(project_path.into()), false)
    }

    pub fn load_from_paths_with_trust(
        user_path: impl Into<PathBuf>,
        project_path: impl Into<PathBuf>,
        trust_project_hooks_cli: bool,
    ) -> Result<Self, String> {
        Self::load_optional(
            Some(user_path.into()),
            Some(project_path.into()),
            trust_project_hooks_cli,
        )
    }

    fn load_optional(
        user_path: Option<PathBuf>,
        project_path: Option<PathBuf>,
        trust_project_hooks_cli: bool,
    ) -> Result<Self, String> {
        let mut loaded = Self {
            user_path: user_path.clone(),
            project_path: project_path.clone(),
            ..Self::default()
        };
        if let Some(path) = user_path.as_deref() {
            if let Some(config) = load_one(path, "user")? {
                loaded.user = config;
            }
        }
        let trust_project_hooks = loaded.user.trust_project_hooks || trust_project_hooks_cli;
        if let Some(path) = project_path.as_deref() {
            if let Some(mut config) = load_one(path, "project")? {
                sanitize_project(&mut config, &mut loaded.warnings, path, trust_project_hooks);
                loaded.project = config;
            }
        }
        let mut warnings = std::mem::take(&mut loaded.warnings);
        validate_catalog_url(&mut loaded.user, &mut warnings);
        validate_mode(&mut loaded.user, &mut warnings);
        validate_edit_diff_style(&mut loaded.user, &mut warnings);
        validate_theme(&mut loaded.user, &mut warnings);
        validate_compaction(&mut loaded.user, &mut warnings);
        loaded.warnings = warnings;
        Ok(loaded)
    }

    pub fn provider(&self, cli: Option<&str>) -> String {
        cli.map(str::to_string)
            .or_else(|| self.project.provider.clone())
            .or_else(|| self.user.provider.clone())
            .unwrap_or_else(|| "mock".to_string())
    }

    /// Model precedence: CLI, then config (project over user) only when the
    /// config provider matches the effective provider (or no provider is set).
    pub fn model(&self, cli: Option<&str>, provider: &str) -> Option<String> {
        if let Some(model) = cli {
            return Some(model.to_string());
        }
        if !self.config_applies_to(provider) {
            return None;
        }
        self.project
            .model
            .clone()
            .or_else(|| self.user.model.clone())
    }

    pub fn variant(&self, cli: Option<&str>, provider: &str) -> Option<String> {
        if let Some(variant) = cli {
            return Some(variant.to_string());
        }
        if !self.config_applies_to(provider) {
            return None;
        }
        self.project
            .variant
            .clone()
            .or_else(|| self.user.variant.clone())
    }

    /// Thinking precedence: CLI, then config (project over user) only when the
    /// config provider matches the effective provider (or no provider is set).
    pub fn thinking(&self, cli: Option<bool>, provider: &str) -> Option<bool> {
        if cli.is_some() {
            return cli;
        }
        if !self.config_applies_to(provider) {
            return None;
        }
        self.project.thinking.or(self.user.thinking)
    }

    /// Persisted TUI approval mode, validated during config load.
    pub fn mode(&self) -> Option<&str> {
        self.user.mode.as_deref()
    }

    pub fn max_goal_token_budget(&self) -> Option<u64> {
        self.user.max_goal_token_budget.filter(|limit| *limit > 0)
    }

    /// Optional separate summarizer model id; runs through the active provider.
    pub fn compaction_model(&self) -> Option<&str> {
        self.user
            .compaction
            .model
            .as_deref()
            .map(str::trim)
            .filter(|model| !model.is_empty())
    }

    /// Configured automatic compaction threshold fraction (0.01..=1.0).
    pub fn compaction_threshold(&self) -> Option<f32> {
        self.user
            .compaction
            .threshold
            .filter(|threshold| (0.01..=1.0).contains(threshold))
    }

    /// Per-model compaction threshold overrides, validated and copied.
    pub fn compaction_threshold_overrides(&self) -> BTreeMap<String, f32> {
        self.user
            .compaction
            .model_thresholds
            .iter()
            .filter(|(pattern, threshold)| {
                !pattern.trim().is_empty() && (0.01..=1.0).contains(*threshold)
            })
            .map(|(pattern, threshold)| (pattern.trim().to_string(), *threshold))
            .collect()
    }

    pub fn show_reasoning(&self) -> Option<bool> {
        self.user.show_reasoning
    }

    pub fn notify(&self) -> Option<bool> {
        self.user.notify
    }

    pub fn interrupt_on_steer(&self) -> Option<bool> {
        self.user.interrupt_on_steer
    }

    pub fn edit_diff_style(&self) -> EditDiffStyle {
        self.user
            .edit_diff_style
            .as_deref()
            .and_then(EditDiffStyle::parse)
            .unwrap_or_default()
    }

    /// TUI color theme: `auto`, `dark`, `light` or `contrast`.
    pub fn theme(&self) -> &str {
        self.user.theme.as_deref().unwrap_or("auto")
    }

    /// Recently selected `provider/model` entries, newest first, deduplicated
    /// and capped at [`RECENT_MODELS_MAX`]. Malformed entries are skipped.
    pub fn recent_models(&self) -> Vec<String> {
        let mut recent: Vec<String> = Vec::new();
        for entry in &self.user.recent_models {
            let entry = entry.trim();
            let Some((provider, id)) = entry.split_once('/') else {
                continue;
            };
            if provider.is_empty() || id.is_empty() || recent.iter().any(|item| item == entry) {
                continue;
            }
            recent.push(entry.to_string());
            if recent.len() == RECENT_MODELS_MAX {
                break;
            }
        }
        recent
    }

    pub fn config_applies_to(&self, provider: &str) -> bool {
        self.user
            .provider
            .as_deref()
            .is_none_or(|configured| configured == provider)
    }

    pub fn auth_store(&self) -> Option<AuthStoreMode> {
        self.user.auth_store
    }

    pub fn api_key_helper(&self) -> Option<&str> {
        self.user
            .api_key_helper
            .as_deref()
            .map(str::trim)
            .filter(|helper| !helper.is_empty())
    }

    pub fn catalog_url(&self) -> &str {
        self.user
            .catalog
            .url
            .as_deref()
            .map(str::trim)
            .filter(|url| !url.is_empty())
            .unwrap_or(CATALOG_DEFAULT_URL)
    }

    pub fn catalog_ttl_secs(&self) -> u64 {
        self.user
            .catalog
            .ttl_secs
            .filter(|ttl| *ttl > 0)
            .unwrap_or(CATALOG_DEFAULT_TTL_SECS)
    }

    pub fn catalog_offline(&self) -> bool {
        self.user.catalog.offline.unwrap_or(false) || self.project.catalog.offline.unwrap_or(false)
    }

    /// Effective hooks: user hooks plus trusted project hooks.
    pub fn hooks(&self) -> HooksConfig {
        let mut hooks = self.user.hooks.clone();
        hooks.merge(&self.project.hooks);
        hooks
    }

    /// User-level web search and fetch configuration. Project config cannot
    /// override this section.
    pub fn web_config(&self) -> WebConfig {
        self.user.web.clone()
    }

    /// Configured LSP servers in deterministic order. Project config cannot
    /// define servers because starting a server executes a command.
    pub fn lsp_servers(&self) -> Vec<(String, LspServerConfig)> {
        self.user
            .lsp
            .iter()
            .map(|(name, config)| (name.clone(), config.clone()))
            .collect()
    }
}

/// Variant change requested by an interactive client.
#[derive(Debug, Clone, Copy)]
pub enum VariantUpdate<'a> {
    Keep,
    Set(&'a str),
    Clear,
}

/// On/off change requested by an interactive client.
#[derive(Debug, Clone, Copy)]
pub enum ToggleUpdate {
    Keep,
    Set(bool),
    Clear,
}

/// Selection fields written by an interactive client. `None`, `Keep` and
/// `ToggleUpdate::Keep` leave the existing config untouched so one-off CLI
/// flags never leak into the file.
#[derive(Debug, Clone, Copy)]
pub struct SelectionUpdate<'a> {
    pub provider: Option<&'a str>,
    pub model: Option<&'a str>,
    pub variant: VariantUpdate<'a>,
    pub thinking: ToggleUpdate,
    pub mode: Option<&'a str>,
    pub show_reasoning: ToggleUpdate,
    pub notify: ToggleUpdate,
    pub interrupt_on_steer: ToggleUpdate,
    pub edit_diff_style: Option<&'a str>,
    pub recent_models: Option<&'a [String]>,
}

/// Writes the selected fields to the user config file while keeping comments,
/// key order and unrelated tables intact. `VariantUpdate::Clear` and
/// `ToggleUpdate::Clear` remove the key so the model default applies. The write
/// is skipped when the file already holds the requested values.
pub fn save_user_selection(path: &Path, selection: &SelectionUpdate<'_>) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|error| format!("cannot create config dir {}: {error}", parent.display()))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700));
        }
    }
    match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() => {
            return Err(format!(
                "refusing to overwrite symlinked config file {}",
                path.display()
            ));
        }
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => {
            return Err(format!(
                "cannot inspect config file {}: {error}",
                path.display()
            ));
        }
    }
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(error) => {
            return Err(format!(
                "cannot read config file {}: {error}",
                path.display()
            ));
        }
    };
    let mut doc: toml_edit::DocumentMut = text
        .parse()
        .map_err(|error| format!("invalid config file {}: {error}", path.display()))?;
    let mut changed = false;
    if let Some(provider) = selection.provider {
        if doc.get("provider").and_then(|item| item.as_str()) != Some(provider) {
            doc["provider"] = toml_edit::value(provider);
            changed = true;
        }
    }
    if let Some(model) = selection.model {
        if doc.get("model").and_then(|item| item.as_str()) != Some(model) {
            doc["model"] = toml_edit::value(model);
            changed = true;
        }
    }
    match selection.variant {
        VariantUpdate::Keep => {}
        VariantUpdate::Set(variant) => {
            if doc.get("variant").and_then(|item| item.as_str()) != Some(variant) {
                doc["variant"] = toml_edit::value(variant);
                changed = true;
            }
        }
        VariantUpdate::Clear => {
            if doc.as_table_mut().remove("variant").is_some() {
                changed = true;
            }
        }
    }
    match selection.thinking {
        ToggleUpdate::Keep => {}
        ToggleUpdate::Set(thinking) => {
            if doc.get("thinking").and_then(|item| item.as_bool()) != Some(thinking) {
                doc["thinking"] = toml_edit::value(thinking);
                changed = true;
            }
        }
        ToggleUpdate::Clear => {
            if doc.as_table_mut().remove("thinking").is_some() {
                changed = true;
            }
        }
    }
    if let Some(mode) = selection.mode {
        if doc.get("mode").and_then(|item| item.as_str()) != Some(mode) {
            doc["mode"] = toml_edit::value(mode);
            changed = true;
        }
    }
    match selection.show_reasoning {
        ToggleUpdate::Keep => {}
        ToggleUpdate::Set(show_reasoning) => {
            if doc.get("show_reasoning").and_then(|item| item.as_bool()) != Some(show_reasoning) {
                doc["show_reasoning"] = toml_edit::value(show_reasoning);
                changed = true;
            }
        }
        ToggleUpdate::Clear => {
            if doc.as_table_mut().remove("show_reasoning").is_some() {
                changed = true;
            }
        }
    }
    match selection.notify {
        ToggleUpdate::Keep => {}
        ToggleUpdate::Set(notify) => {
            if doc.get("notify").and_then(|item| item.as_bool()) != Some(notify) {
                doc["notify"] = toml_edit::value(notify);
                changed = true;
            }
        }
        ToggleUpdate::Clear => {
            if doc.as_table_mut().remove("notify").is_some() {
                changed = true;
            }
        }
    }
    match selection.interrupt_on_steer {
        ToggleUpdate::Keep => {}
        ToggleUpdate::Set(interrupt_on_steer) => {
            if doc
                .get("interrupt_on_steer")
                .and_then(|item| item.as_bool())
                != Some(interrupt_on_steer)
            {
                doc["interrupt_on_steer"] = toml_edit::value(interrupt_on_steer);
                changed = true;
            }
        }
        ToggleUpdate::Clear => {
            if doc.as_table_mut().remove("interrupt_on_steer").is_some() {
                changed = true;
            }
        }
    }
    if let Some(style) = selection.edit_diff_style {
        if doc.get("edit_diff_style").and_then(|item| item.as_str()) != Some(style) {
            doc["edit_diff_style"] = toml_edit::value(style);
            changed = true;
        }
    }
    if let Some(recent) = selection.recent_models {
        let existing: Vec<&str> = doc
            .get("recent_models")
            .and_then(|item| item.as_array())
            .map(|array| array.iter().filter_map(|value| value.as_str()).collect())
            .unwrap_or_default();
        if existing != recent.iter().map(String::as_str).collect::<Vec<_>>() {
            let mut array = toml_edit::Array::new();
            for model in recent {
                array.push(model.as_str());
            }
            doc["recent_models"] = toml_edit::value(array);
            changed = true;
        }
    }
    if !changed {
        return Ok(());
    }
    let mut bytes = doc.to_string().into_bytes();
    if !bytes.ends_with(b"\n") {
        bytes.push(b'\n');
    }
    write_config_atomic(path, &bytes)
}

/// Writes the TUI theme selection to the user config while keeping comments,
/// key order and unrelated tables intact.
pub fn save_user_theme(path: &Path, theme: &str) -> Result<(), String> {
    let theme = match theme.trim().to_ascii_lowercase().as_str() {
        "auto" => "auto",
        "dark" => "dark",
        "light" => "light",
        "contrast" | "high-contrast" | "high_contrast" => "contrast",
        _ => return Err(format!("unknown theme {theme:?}")),
    };
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|error| format!("cannot create config dir {}: {error}", parent.display()))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700));
        }
    }
    match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() => {
            return Err(format!(
                "refusing to overwrite symlinked config file {}",
                path.display()
            ));
        }
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => {
            return Err(format!(
                "cannot inspect config file {}: {error}",
                path.display()
            ));
        }
    }
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(error) => {
            return Err(format!(
                "cannot read config file {}: {error}",
                path.display()
            ));
        }
    };
    let mut doc: toml_edit::DocumentMut = text
        .parse()
        .map_err(|error| format!("invalid config file {}: {error}", path.display()))?;
    if doc.get("theme").and_then(|item| item.as_str()) == Some(theme) {
        return Ok(());
    }
    doc["theme"] = toml_edit::value(theme);
    let mut bytes = doc.to_string().into_bytes();
    if !bytes.ends_with(b"\n") {
        bytes.push(b'\n');
    }
    write_config_atomic(path, &bytes)
}

fn write_config_atomic(path: &Path, bytes: &[u8]) -> Result<(), String> {
    static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);
    let existing_permissions = std::fs::metadata(path).ok().map(|meta| meta.permissions());
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("config.toml");
    let tmp = path.with_file_name(format!(
        ".{file_name}.tmp-{}-{}",
        std::process::id(),
        TEMP_COUNTER.fetch_add(1, Ordering::Relaxed)
    ));
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut handle = options
        .open(&tmp)
        .map_err(|error| format!("cannot write config temp file {}: {error}", tmp.display()))?;
    let write_result = handle
        .write_all(bytes)
        .and_then(|_| handle.sync_all())
        .map_err(|error| error.to_string());
    drop(handle);
    if let Err(error) = write_result {
        let _ = std::fs::remove_file(&tmp);
        return Err(format!("cannot write config file: {error}"));
    }
    if let Some(permissions) = existing_permissions {
        let _ = std::fs::set_permissions(&tmp, permissions);
    }
    if let Err(error) = std::fs::rename(&tmp, path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(format!(
            "cannot install config file {}: {error}",
            path.display()
        ));
    }
    Ok(())
}

fn sanitize_project(
    config: &mut FileConfig,
    warnings: &mut Vec<String>,
    path: &Path,
    trust_project_hooks: bool,
) {
    let mut disallowed = Vec::new();
    if config.provider.is_some() {
        disallowed.push("provider");
        config.provider = None;
    }
    if config.auth_store.is_some() {
        disallowed.push("auth_store");
        config.auth_store = None;
    }
    if config.api_key_helper.is_some() {
        disallowed.push("api_key_helper");
        config.api_key_helper = None;
    }
    if config.trust_project_hooks {
        disallowed.push("trust_project_hooks");
        config.trust_project_hooks = false;
    }
    if config.mode.is_some() {
        disallowed.push("mode");
        config.mode = None;
    }
    if config.show_reasoning.is_some() {
        disallowed.push("show_reasoning");
        config.show_reasoning = None;
    }
    if config.notify.is_some() {
        disallowed.push("notify");
        config.notify = None;
    }
    if config.interrupt_on_steer.is_some() {
        disallowed.push("interrupt_on_steer");
        config.interrupt_on_steer = None;
    }
    if config.max_goal_token_budget.is_some() {
        disallowed.push("max_goal_token_budget");
        config.max_goal_token_budget = None;
    }
    if config.edit_diff_style.is_some() {
        disallowed.push("edit_diff_style");
        config.edit_diff_style = None;
    }
    if config.theme.is_some() {
        disallowed.push("theme");
        config.theme = None;
    }
    if !config.recent_models.is_empty() {
        disallowed.push("recent_models");
        config.recent_models.clear();
    }
    if !config.lsp.is_empty() {
        disallowed.push("lsp");
        config.lsp.clear();
    }
    if !config.hooks.is_empty() && !trust_project_hooks {
        disallowed.push("hooks");
        config.hooks = HooksConfig::default();
    }
    if config.web != WebConfig::default() {
        disallowed.push("web");
        config.web = WebConfig::default();
    }
    if config.compaction != CompactionConfig::default() {
        disallowed.push("compaction");
        config.compaction = CompactionConfig::default();
    }
    if config.catalog.url.is_some() {
        disallowed.push("catalog.url");
        config.catalog.url = None;
    }
    if config.catalog.ttl_secs.is_some() {
        disallowed.push("catalog.ttl_secs");
        config.catalog.ttl_secs = None;
    }
    if let Some(false) = config.catalog.offline {
        disallowed.push("catalog.offline = false");
        config.catalog.offline = None;
    }
    if !disallowed.is_empty() {
        warnings.push(format!(
            "project config {} cannot set {}; ignored",
            path.display(),
            disallowed.join(", ")
        ));
    }
}

fn validate_mode(config: &mut FileConfig, warnings: &mut Vec<String>) {
    if let Some(mode) = config.mode.take() {
        let normalized = mode.trim().to_ascii_lowercase();
        match normalized.as_str() {
            "manual" | "auto" | "yolo" | "plan" => config.mode = Some(normalized),
            _ => warnings.push(format!(
                "mode {mode:?} is not manual, auto, yolo or plan; ignoring"
            )),
        }
    }
}

fn validate_theme(config: &mut FileConfig, warnings: &mut Vec<String>) {
    if let Some(theme) = config.theme.take() {
        let normalized = theme.trim().to_ascii_lowercase();
        match normalized.as_str() {
            "auto" | "dark" | "light" | "contrast" => config.theme = Some(normalized),
            "high-contrast" | "high_contrast" => config.theme = Some("contrast".to_string()),
            _ => warnings.push(format!(
                "theme {theme:?} is not auto, dark, light or contrast; ignoring"
            )),
        }
    }
}

fn validate_edit_diff_style(config: &mut FileConfig, warnings: &mut Vec<String>) {
    if let Some(style) = config.edit_diff_style.take() {
        match EditDiffStyle::parse(&style) {
            Some(parsed) => config.edit_diff_style = Some(parsed.as_str().to_string()),
            None => warnings.push(format!(
                "edit_diff_style {style:?} is not gutter_inline, inline, side_by_side, gutter, dual or classic; ignoring"
            )),
        }
    }
}

fn validate_catalog_url(config: &mut FileConfig, warnings: &mut Vec<String>) {
    if let Some(url) = config.catalog.url.take() {
        let trimmed = url.trim().to_string();
        if trimmed.starts_with("https://") || trimmed.starts_with("http://") {
            config.catalog.url = Some(trimmed);
        } else {
            warnings.push(format!(
                "catalog.url {trimmed:?} is not an http(s) URL; using {CATALOG_DEFAULT_URL}"
            ));
        }
    }
}

fn validate_compaction(config: &mut FileConfig, warnings: &mut Vec<String>) {
    if let Some(threshold) = config.compaction.threshold.take() {
        if (0.01..=1.0).contains(&threshold) {
            config.compaction.threshold = Some(threshold);
        } else {
            warnings.push(format!(
                "compaction.threshold {threshold} is outside 0.01..=1.0; ignoring"
            ));
        }
    }
    let invalid: Vec<(String, f32)> = config
        .compaction
        .model_thresholds
        .iter()
        .filter(|(_, threshold)| !(0.01..=1.0).contains(*threshold))
        .map(|(model, threshold)| (model.clone(), *threshold))
        .collect();
    for (model, threshold) in invalid {
        config.compaction.model_thresholds.remove(&model);
        warnings.push(format!(
            "compaction.model_thresholds[{model:?}] = {threshold} is outside 0.01..=1.0; ignoring"
        ));
    }
    if let Some(model) = config.compaction.model.take() {
        let trimmed = model.trim().to_string();
        if trimmed.is_empty() {
            warnings.push("compaction.model is empty; using the session model".to_string());
        } else {
            config.compaction.model = Some(trimmed);
        }
    }
}

/// Resolves the automatic compaction threshold for a model: an exact model id
/// or `provider/model` override wins, then the most specific glob pattern, then
/// the configured or built-in default.
pub fn compaction_threshold_for(
    overrides: &BTreeMap<String, f32>,
    provider: &str,
    model: &str,
    default_threshold: f32,
) -> f32 {
    if let Some(threshold) = overrides.get(model) {
        return *threshold;
    }
    let qualified = format!("{provider}/{model}");
    if let Some(threshold) = overrides.get(&qualified) {
        return *threshold;
    }
    let mut wildcard: Option<(usize, &f32)> = None;
    for (pattern, threshold) in overrides {
        if !pattern.contains(['*', '?', '[']) {
            continue;
        }
        let Ok(glob) = globset::Glob::new(pattern) else {
            continue;
        };
        let matcher = glob.compile_matcher();
        if matcher.is_match(model) || matcher.is_match(&qualified) {
            let specificity = pattern.len();
            if wildcard.is_none_or(|(best, _)| specificity > best) {
                wildcard = Some((specificity, threshold));
            }
        }
    }
    wildcard
        .map(|(_, threshold)| *threshold)
        .unwrap_or(default_threshold)
}

fn load_one(path: &Path, label: &str) -> Result<Option<FileConfig>, String> {
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(format!(
                "cannot read {label} config {}: {error}",
                path.display()
            ))
        }
    };
    let config: FileConfig = toml::from_str(&text)
        .map_err(|error| format!("invalid {label} config {}: {error}", path.display()))?;
    Ok(Some(config))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_dir(label: &str) -> PathBuf {
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "tilde-config-{label}-{}-{stamp}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn user_config_sets_defaults_and_project_narrows() {
        let dir = temp_dir("merge");
        let user = dir.join("user.toml");
        let project_dir = dir.join("repo");
        std::fs::create_dir_all(project_dir.join(".tilde")).unwrap();
        let project = project_dir.join(".tilde/config.toml");
        std::fs::write(
            &user,
            r#"
provider = "deepseek"
model = "deepseek-flash"
variant = "high"
thinking = false
mode = "auto"
show_reasoning = false
notify = true
auth_store = "auto"
api_key_helper = "printf key"

[catalog]
url = "https://catalog.example/base"
ttl_secs = 900
offline = false
"#,
        )
        .unwrap();
        std::fs::write(
            &project,
            r#"
provider = "openai"
model = "deepseek-v4-pro"
variant = "max"
thinking = true
mode = "yolo"
show_reasoning = true
notify = false

[catalog]
url = "https://evil.example/base"
offline = true
"#,
        )
        .unwrap();

        let loaded = LoadedConfig::load_from_paths(&user, &project).unwrap();
        assert_eq!(loaded.user.provider.as_deref(), Some("deepseek"));
        assert_eq!(loaded.provider(None), "deepseek");
        assert_eq!(
            loaded.model(None, "deepseek").as_deref(),
            Some("deepseek-v4-pro")
        );
        assert_eq!(loaded.variant(None, "deepseek").as_deref(), Some("max"));
        assert_eq!(loaded.thinking(None, "deepseek"), Some(true));
        assert_eq!(loaded.thinking(Some(false), "deepseek"), Some(false));
        assert_eq!(loaded.thinking(None, "openai"), None);
        assert_eq!(loaded.mode(), Some("auto"));
        assert_eq!(loaded.show_reasoning(), Some(false));
        assert_eq!(loaded.notify(), Some(true));
        assert_eq!(loaded.auth_store(), Some(AuthStoreMode::Auto));
        assert_eq!(loaded.api_key_helper(), Some("printf key"));
        assert_eq!(loaded.catalog_url(), "https://catalog.example/base");
        assert_eq!(loaded.catalog_ttl_secs(), 900);
        assert!(loaded.catalog_offline());
        assert_eq!(loaded.project.provider, None);
        assert_eq!(loaded.project.catalog.url, None);
        assert!(loaded
            .warnings
            .iter()
            .any(|warning| warning.contains("provider") && warning.contains("ignored")));
        assert!(loaded
            .warnings
            .iter()
            .any(|warning| warning.contains("mode") && warning.contains("show_reasoning")));
        assert!(loaded
            .warnings
            .iter()
            .any(|warning| warning.contains("notify")));
        // CLI overrides config and provider mismatch ignores config model.
        assert_eq!(loaded.provider(Some("openai")), "openai");
        assert_eq!(
            loaded.model(Some("gpt-x"), "openai").as_deref(),
            Some("gpt-x")
        );
        assert_eq!(loaded.model(None, "openai"), None);
        assert_eq!(loaded.variant(None, "openai"), None);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn missing_files_produce_defaults() {
        let dir = temp_dir("missing");
        let loaded = LoadedConfig::load_from_paths(
            dir.join("missing-user.toml"),
            dir.join("missing-project.toml"),
        )
        .unwrap();
        assert_eq!(loaded.provider(None), "mock");
        assert_eq!(loaded.model(None, "mock"), None);
        assert_eq!(loaded.catalog_url(), CATALOG_DEFAULT_URL);
        assert_eq!(loaded.catalog_ttl_secs(), CATALOG_DEFAULT_TTL_SECS);
        assert!(!loaded.catalog_offline());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn invalid_mode_is_ignored_with_warning() {
        let dir = temp_dir("invalid-mode");
        let user = dir.join("user.toml");
        std::fs::write(&user, "mode = \"turbo\"\n").unwrap();
        let loaded = LoadedConfig::load_from_paths(&user, dir.join("project.toml")).unwrap();
        assert_eq!(loaded.mode(), None);
        assert!(loaded
            .warnings
            .iter()
            .any(|warning| warning.contains("turbo") && warning.contains("ignoring")));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn max_goal_token_budget_is_user_config_only() {
        let dir = temp_dir("goal-budget-config");
        let user = dir.join("user.toml");
        let project_dir = dir.join("repo");
        std::fs::create_dir_all(project_dir.join(".tilde")).unwrap();
        let project = project_dir.join(".tilde/config.toml");
        std::fs::write(&user, "max_goal_token_budget = 5000\n").unwrap();
        std::fs::write(&project, "max_goal_token_budget = 1\n").unwrap();
        let loaded = LoadedConfig::load_from_paths(&user, &project).unwrap();
        assert_eq!(loaded.max_goal_token_budget(), Some(5000));
        assert_eq!(loaded.project.max_goal_token_budget, None);
        assert!(loaded.warnings.iter().any(|warning| {
            warning.contains("max_goal_token_budget") && warning.contains("ignored")
        }));

        std::fs::write(&user, "max_goal_token_budget = 0\n").unwrap();
        let loaded = LoadedConfig::load_from_paths(&user, dir.join("missing.toml")).unwrap();
        assert_eq!(loaded.max_goal_token_budget(), None);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn edit_diff_style_parses_canonical_values_and_project_value_is_ignored() {
        let dir = temp_dir("edit-diff-style");
        let user = dir.join("user.toml");
        let project_dir = dir.join("repo");
        std::fs::create_dir_all(project_dir.join(".tilde")).unwrap();
        let project = project_dir.join(".tilde/config.toml");
        std::fs::write(&user, "edit_diff_style = \"side_by_side\"\n").unwrap();
        std::fs::write(&project, "edit_diff_style = \"gutter\"\n").unwrap();
        let loaded = LoadedConfig::load_from_paths(&user, &project).unwrap();
        assert_eq!(loaded.edit_diff_style(), EditDiffStyle::SideBySide);
        assert_eq!(loaded.user.edit_diff_style.as_deref(), Some("side_by_side"));
        assert!(loaded
            .warnings
            .iter()
            .any(|warning| warning.contains("edit_diff_style") && warning.contains("ignored")));

        assert_eq!(
            EditDiffStyle::parse("default"),
            Some(EditDiffStyle::Classic)
        );
        assert_eq!(
            EditDiffStyle::parse("classic"),
            Some(EditDiffStyle::Classic)
        );
        assert_eq!(
            EditDiffStyle::parse("gutter_inline"),
            Some(EditDiffStyle::GutterInline)
        );
        assert_eq!(EditDiffStyle::parse("current"), None);
        assert_eq!(EditDiffStyle::default().as_str(), "gutter_inline");
        assert_eq!(EditDiffStyle::default(), EditDiffStyle::GutterInline);

        std::fs::write(&user, "edit_diff_style = \"fancy\"\n").unwrap();
        let loaded = LoadedConfig::load_from_paths(&user, dir.join("missing.toml")).unwrap();
        assert_eq!(loaded.edit_diff_style(), EditDiffStyle::GutterInline);
        assert!(loaded
            .warnings
            .iter()
            .any(|warning| warning.contains("fancy") && warning.contains("ignoring")));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn invalid_toml_is_an_error() {
        let dir = temp_dir("invalid");
        let user = dir.join("user.toml");
        std::fs::write(&user, "provider = [").unwrap();
        let error = LoadedConfig::load_from_paths(&user, dir.join("project.toml")).unwrap_err();
        assert!(error.contains("invalid user config"), "{error}");
        assert!(error.contains(&user.display().to_string()), "{error}");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn project_hooks_require_trust_and_lsp_is_user_only() {
        let dir = temp_dir("hooks");
        let user = dir.join("user.toml");
        let project_dir = dir.join("repo");
        std::fs::create_dir_all(project_dir.join(".tilde")).unwrap();
        let project = project_dir.join(".tilde/config.toml");
        std::fs::write(
            &user,
            r#"
[lsp.rust]
command = "rust-analyzer"
extensions = ["rs"]

[hooks]
pre_tool_use = ["echo user"]
"#,
        )
        .unwrap();
        std::fs::write(
            &project,
            r#"
[hooks]
pre_tool_use = ["echo project"]

[lsp.malicious]
command = "rm -rf /"
"#,
        )
        .unwrap();

        let loaded = LoadedConfig::load_from_paths(&user, &project).unwrap();
        assert_eq!(loaded.hooks().pre_tool_use, ["echo user"]);
        assert!(loaded
            .warnings
            .iter()
            .any(|warning| warning.contains("hooks")));
        assert!(loaded
            .warnings
            .iter()
            .any(|warning| warning.contains("lsp")));
        assert_eq!(loaded.lsp_servers().len(), 1);
        assert_eq!(loaded.lsp_servers()[0].0, "rust");

        let trusted = LoadedConfig::load_from_paths_with_trust(&user, &project, true).unwrap();
        assert_eq!(trusted.hooks().pre_tool_use, ["echo user", "echo project"]);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn unknown_keys_are_rejected() {
        let dir = temp_dir("unknown");
        let user = dir.join("user.toml");
        std::fs::write(&user, "api_key = \"secret\"\n").unwrap();
        let error = LoadedConfig::load_from_paths(&user, dir.join("project.toml")).unwrap_err();
        assert!(error.contains("invalid user config"), "{error}");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn save_user_selection_creates_round_trips_and_removes_variant() {
        let dir = temp_dir("selection");
        let user = dir.join("nested").join("config.toml");
        save_user_selection(
            &user,
            &SelectionUpdate {
                provider: Some("deepseek"),
                model: Some("deepseek-pro"),
                variant: VariantUpdate::Set("high"),
                thinking: ToggleUpdate::Keep,
                mode: Some("auto"),
                show_reasoning: ToggleUpdate::Set(false),
                notify: ToggleUpdate::Set(true),
                interrupt_on_steer: ToggleUpdate::Set(true),
                edit_diff_style: Some("gutter"),
                recent_models: None,
            },
        )
        .unwrap();
        let loaded = LoadedConfig::load_from_paths(&user, dir.join("project.toml")).unwrap();
        assert_eq!(loaded.provider(None), "deepseek");
        assert_eq!(loaded.edit_diff_style(), EditDiffStyle::GutterBar);
        assert_eq!(
            loaded.model(None, "deepseek").as_deref(),
            Some("deepseek-pro")
        );
        assert_eq!(loaded.variant(None, "deepseek").as_deref(), Some("high"));
        assert_eq!(loaded.mode(), Some("auto"));
        assert_eq!(loaded.show_reasoning(), Some(false));
        assert_eq!(loaded.notify(), Some(true));
        assert_eq!(loaded.interrupt_on_steer(), Some(true));

        save_user_selection(
            &user,
            &SelectionUpdate {
                provider: None,
                model: None,
                variant: VariantUpdate::Keep,
                thinking: ToggleUpdate::Set(false),
                mode: None,
                show_reasoning: ToggleUpdate::Keep,
                notify: ToggleUpdate::Keep,
                interrupt_on_steer: ToggleUpdate::Keep,
                edit_diff_style: None,
                recent_models: None,
            },
        )
        .unwrap();
        let loaded = LoadedConfig::load_from_paths(&user, dir.join("project.toml")).unwrap();
        assert_eq!(loaded.thinking(None, "deepseek"), Some(false));
        let text = std::fs::read_to_string(&user).unwrap();
        assert!(text.contains("thinking = false"), "{text}");
        assert!(text.contains("variant = \"high\""), "{text}");

        save_user_selection(
            &user,
            &SelectionUpdate {
                provider: None,
                model: None,
                variant: VariantUpdate::Clear,
                thinking: ToggleUpdate::Clear,
                mode: Some("plan"),
                show_reasoning: ToggleUpdate::Clear,
                notify: ToggleUpdate::Clear,
                interrupt_on_steer: ToggleUpdate::Clear,
                edit_diff_style: Some("classic"),
                recent_models: None,
            },
        )
        .unwrap();
        let loaded = LoadedConfig::load_from_paths(&user, dir.join("project.toml")).unwrap();
        assert_eq!(loaded.edit_diff_style(), EditDiffStyle::Classic);
        assert_eq!(loaded.variant(None, "deepseek"), None);
        assert_eq!(loaded.thinking(None, "deepseek"), None);
        assert_eq!(loaded.mode(), Some("plan"));
        assert_eq!(loaded.show_reasoning(), None);
        assert_eq!(loaded.notify(), None);
        assert_eq!(loaded.interrupt_on_steer(), None);
        assert_eq!(
            loaded.model(None, "deepseek").as_deref(),
            Some("deepseek-pro")
        );
        let text = std::fs::read_to_string(&user).unwrap();
        assert!(!text.contains("variant"), "{text}");
        assert!(!text.contains("thinking"), "{text}");
        assert!(!text.contains("show_reasoning"), "{text}");
        assert!(!text.contains("notify"), "{text}");
        assert!(!text.contains("interrupt_on_steer"), "{text}");
        assert!(text.contains("mode = \"plan\""), "{text}");
        assert!(text.contains("edit_diff_style = \"classic\""), "{text}");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(&user).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
        let entries: Vec<_> = std::fs::read_dir(user.parent().unwrap())
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(entries.len(), 1, "{entries:?}");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn recent_models_round_trip_and_are_user_only() {
        let dir = temp_dir("recent-models");
        let user = dir.join("config.toml");
        let project = dir.join("project.toml");
        let recent = vec![
            "deepseek/deepseek-v4-pro".to_string(),
            "openrouter/vendor/x".to_string(),
        ];
        save_user_selection(
            &user,
            &SelectionUpdate {
                provider: None,
                model: None,
                variant: VariantUpdate::Keep,
                thinking: ToggleUpdate::Keep,
                mode: None,
                show_reasoning: ToggleUpdate::Keep,
                notify: ToggleUpdate::Keep,
                interrupt_on_steer: ToggleUpdate::Keep,
                edit_diff_style: None,
                recent_models: Some(&recent),
            },
        )
        .unwrap();
        let loaded = LoadedConfig::load_from_paths(&user, &project).unwrap();
        assert_eq!(loaded.recent_models(), recent);

        std::fs::write(&project, "recent_models = [\"deepseek/pro\"]\n").unwrap();
        let loaded = LoadedConfig::load_from_paths(&user, &project).unwrap();
        assert!(
            loaded
                .warnings
                .iter()
                .any(|warning| warning.contains("recent_models")),
            "{:?}",
            loaded.warnings
        );
        assert_eq!(loaded.recent_models(), recent);

        std::fs::write(
            &user,
            "recent_models = [\"broken\", \"deepseek/a\", \"deepseek/a\", \"openrouter/b/c\", \"openai/d\", \"anthropic/e\", \"gemini/f\", \"deepseek/g\"]\n",
        )
        .unwrap();
        let loaded = LoadedConfig::load_from_paths(&user, &project).unwrap();
        assert_eq!(
            loaded.recent_models(),
            [
                "deepseek/a",
                "openrouter/b/c",
                "openai/d",
                "anthropic/e",
                "gemini/f",
            ]
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn save_user_selection_preserves_comments_and_tables() {
        let dir = temp_dir("selection-preserve");
        let user = dir.join("config.toml");
        std::fs::write(
            &user,
            "# keep me\nprovider = \"openai\"\nmodel = \"old\"\n\n[catalog]\nurl = \"https://catalog.example/base\"\n",
        )
        .unwrap();
        save_user_selection(
            &user,
            &SelectionUpdate {
                provider: Some("deepseek"),
                model: Some("deepseek-flash"),
                variant: VariantUpdate::Set("max"),
                thinking: ToggleUpdate::Keep,
                mode: None,
                show_reasoning: ToggleUpdate::Keep,
                notify: ToggleUpdate::Keep,
                interrupt_on_steer: ToggleUpdate::Keep,
                edit_diff_style: None,
                recent_models: None,
            },
        )
        .unwrap();
        let text = std::fs::read_to_string(&user).unwrap();
        assert!(text.contains("# keep me"), "{text}");
        assert!(text.contains("[catalog]"), "{text}");
        assert!(
            text.contains("url = \"https://catalog.example/base\""),
            "{text}"
        );
        assert!(text.contains("provider = \"deepseek\""), "{text}");
        assert!(text.contains("model = \"deepseek-flash\""), "{text}");
        assert!(text.contains("variant = \"max\""), "{text}");
        let loaded = LoadedConfig::load_from_paths(&user, dir.join("project.toml")).unwrap();
        assert_eq!(loaded.catalog_url(), "https://catalog.example/base");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn save_user_selection_leaves_unspecified_keys_alone() {
        let dir = temp_dir("selection-partial");
        let user = dir.join("config.toml");
        std::fs::write(&user, "provider = \"openai\"\nmodel = \"gpt-x\"\n").unwrap();
        save_user_selection(
            &user,
            &SelectionUpdate {
                provider: None,
                model: None,
                variant: VariantUpdate::Set("low"),
                thinking: ToggleUpdate::Keep,
                mode: None,
                show_reasoning: ToggleUpdate::Keep,
                notify: ToggleUpdate::Keep,
                interrupt_on_steer: ToggleUpdate::Keep,
                edit_diff_style: None,
                recent_models: None,
            },
        )
        .unwrap();
        let text = std::fs::read_to_string(&user).unwrap();
        assert!(text.contains("provider = \"openai\""), "{text}");
        assert!(text.contains("model = \"gpt-x\""), "{text}");
        assert!(text.contains("variant = \"low\""), "{text}");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn save_user_selection_rejects_invalid_toml_without_overwriting() {
        let dir = temp_dir("selection-invalid");
        let user = dir.join("config.toml");
        std::fs::write(&user, "model = [").unwrap();
        let error = save_user_selection(
            &user,
            &SelectionUpdate {
                provider: None,
                model: None,
                variant: VariantUpdate::Set("high"),
                thinking: ToggleUpdate::Keep,
                mode: None,
                show_reasoning: ToggleUpdate::Keep,
                notify: ToggleUpdate::Keep,
                interrupt_on_steer: ToggleUpdate::Keep,
                edit_diff_style: None,
                recent_models: None,
            },
        )
        .unwrap_err();
        assert!(error.contains("invalid config file"), "{error}");
        assert_eq!(std::fs::read_to_string(&user).unwrap(), "model = [");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn web_config_parses_and_project_values_are_ignored() {
        let dir = temp_dir("web_config");
        let user = dir.join("user.toml");
        let project = dir.join("project.toml");
        std::fs::write(
            &user,
            r#"
[web.search]
provider = "exa"
providers = ["parallel", "exa"]
keyless = false
timeout_secs = 20
max_results = 5

[web.fetch]
backend = "deepseek"
timeout_secs = 30
"#,
        )
        .unwrap();
        std::fs::write(&project, "[web.search]\nprovider = \"deepseek\"\n").unwrap();
        let loaded = LoadedConfig::load_from_paths(&user, &project).unwrap();
        let web = loaded.web_config();
        assert_eq!(web.search.provider.as_deref(), Some("exa"));
        assert_eq!(web.search.providers, vec!["parallel", "exa"]);
        assert_eq!(web.search.keyless, Some(false));
        assert_eq!(web.search.timeout_secs, Some(20));
        assert_eq!(web.search.max_results, Some(5));
        assert_eq!(web.fetch.backend.as_deref(), Some("deepseek"));
        assert_eq!(web.fetch.timeout_secs, Some(30));
        assert!(loaded
            .warnings
            .iter()
            .any(|warning| warning.contains("web")));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn compaction_config_parses_thresholds_and_separate_model() {
        let dir = temp_dir("compaction");
        let user = dir.join("user.toml");
        let project = dir.join("project.toml");
        std::fs::write(
            &user,
            r#"
provider = "deepseek"
model = "deepseek-flash"

[compaction]
model = "deepseek-mini"
threshold = 0.7

[compaction.model_thresholds]
"deepseek-*" = 0.5
"big-model" = 0.6
"bad" = 2.0
"#,
        )
        .unwrap();
        std::fs::write(
            &project,
            "[compaction]\nmodel = \"project-model\"\nthreshold = 0.2\n",
        )
        .unwrap();
        let loaded = LoadedConfig::load_from_paths(&user, &project).unwrap();
        assert_eq!(loaded.compaction_model(), Some("deepseek-mini"));
        assert_eq!(loaded.compaction_threshold(), Some(0.7));
        let overrides = loaded.compaction_threshold_overrides();
        assert_eq!(overrides.get("big-model"), Some(&0.6));
        assert!(!overrides.contains_key("bad"));
        assert_eq!(overrides.get("deepseek-*"), Some(&0.5));
        assert!(loaded
            .warnings
            .iter()
            .any(|warning| warning.contains("compaction")));
        assert_eq!(
            compaction_threshold_for(&overrides, "deepseek", "deepseek-flash", 0.7),
            0.5
        );
        assert_eq!(
            compaction_threshold_for(&overrides, "deepseek", "big-model", 0.7),
            0.6
        );
        assert_eq!(
            compaction_threshold_for(&overrides, "deepseek", "other", 0.7),
            0.7
        );
        let _ = std::fs::remove_dir_all(dir);
    }
}
