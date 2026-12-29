use crate::message::{Modality, Usage};
use serde::{Deserialize, Serialize};
use std::sync::{Arc, LazyLock, RwLock};

/// Fallback compaction window when the catalog has no window for a model.
pub const DEFAULT_CONTEXT_WINDOW_TOKENS: usize = 200_000;

/// Headroom kept when clamping `max_tokens` to the remaining context window.
const OUTPUT_CONTEXT_RESERVE_TOKENS: usize = 1_024;
/// Smallest positive output budget returned when the context is nearly full.
const MIN_REQUEST_MAX_TOKENS: u32 = 256;

#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
pub struct ModelPricing {
    /// USD per 1M cache-miss input tokens.
    #[serde(default)]
    pub input: f64,
    /// USD per 1M cache-hit input tokens.
    #[serde(default)]
    pub cached_input: f64,
    /// USD per 1M output tokens.
    #[serde(default)]
    pub output: f64,
}

impl ModelPricing {
    pub fn scaled(self, factor: f64) -> Self {
        Self {
            input: self.input * factor,
            cached_input: self.cached_input * factor,
            output: self.output * factor,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ModelInfo {
    pub provider: String,
    pub id: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub context_window: u64,
    #[serde(default)]
    pub max_output_tokens: u64,
    #[serde(default)]
    pub supports_tools: bool,
    #[serde(default)]
    pub supports_vision: bool,
    #[serde(default)]
    pub supports_pdf: bool,
    #[serde(default)]
    pub off_peak: ModelPricing,
    #[serde(default)]
    pub peak: ModelPricing,
    #[serde(default)]
    pub effort_levels: Vec<String>,
    #[serde(default)]
    pub default_effort: Option<String>,
    #[serde(default)]
    pub source: String,
    #[serde(default)]
    pub updated: String,
    /// Catalog lifecycle status (`alpha`, `beta`, `deprecated`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
    /// API endpoints a gateway serves this model on; empty when not reported.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub endpoints: Vec<String>,
    /// The model rejects sampling parameters such as `temperature`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub fixed_sampling: bool,
    /// Chat history has to carry the model's `reasoning_content`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub replays_reasoning: bool,
    /// Thinking is on by default and has a switch to turn it off.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub thinking_toggle: bool,
}

impl ModelInfo {
    pub fn context_label(&self) -> String {
        token_label(self.context_window)
    }

    pub fn max_output_label(&self) -> String {
        token_label(self.max_output_tokens)
    }

    pub fn off_peak_label(&self) -> String {
        pricing_label(&self.off_peak)
    }

    pub fn peak_label(&self) -> String {
        pricing_label(&self.peak)
    }

    pub fn deprecated(&self) -> bool {
        self.status.as_deref() == Some("deprecated")
    }
}

/// Metadata about how the active model catalog was assembled.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CatalogMeta {
    /// `bundled`, `cache`, `models.dev`, `models.dev+openrouter`, ...
    pub source: String,
    /// Unix seconds when the cached catalog was last refreshed.
    pub fetched_at: Option<u64>,
    pub offline: bool,
    pub stale: bool,
    pub cache_path: Option<String>,
    pub override_files: Vec<String>,
    pub overridden_models: usize,
    pub errors: Vec<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct CatalogSnapshot {
    pub models: Vec<ModelInfo>,
    pub meta: CatalogMeta,
}

pub fn bundled_models() -> Vec<ModelInfo> {
    vec![
        ModelInfo {
            provider: "deepseek".to_string(),
            id: "deepseek-flash".to_string(),
            name: "DeepSeek-V4.1-Flash".to_string(),
            context_window: 1_048_576,
            max_output_tokens: 393_216,
            supports_tools: true,
            supports_vision: true,
            supports_pdf: false,
            off_peak: ModelPricing {
                input: 0.15,
                cached_input: 0.003,
                output: 0.60,
            },
            peak: ModelPricing {
                input: 0.30,
                cached_input: 0.006,
                output: 1.20,
            },
            effort_levels: vec!["low".to_string(), "high".to_string(), "max".to_string()],
            default_effort: Some("high".to_string()),
            source: "https://api-docs.deepseek.com/quick_start/pricing/".to_string(),
            updated: "2026-12-11".to_string(),
            status: None,
            ..ModelInfo::default()
        },
        ModelInfo {
            provider: "deepseek".to_string(),
            id: "deepseek-v4-pro".to_string(),
            name: "DeepSeek-V4-Pro".to_string(),
            context_window: 1_048_576,
            max_output_tokens: 393_216,
            supports_tools: true,
            supports_vision: false,
            supports_pdf: false,
            off_peak: ModelPricing {
                input: 0.66,
                cached_input: 0.022,
                output: 1.98,
            },
            peak: ModelPricing {
                input: 1.32,
                cached_input: 0.044,
                output: 3.96,
            },
            effort_levels: vec!["low".to_string(), "high".to_string(), "max".to_string()],
            default_effort: Some("high".to_string()),
            source: "https://api-docs.deepseek.com/quick_start/pricing/".to_string(),
            updated: "2026-12-11".to_string(),
            status: None,
            ..ModelInfo::default()
        },
    ]
}

pub fn bundled_snapshot() -> CatalogSnapshot {
    CatalogSnapshot {
        models: bundled_models(),
        meta: CatalogMeta {
            source: "bundled".to_string(),
            fetched_at: None,
            offline: false,
            stale: true,
            ..CatalogMeta::default()
        },
    }
}

static CATALOG: LazyLock<RwLock<Arc<CatalogSnapshot>>> =
    LazyLock::new(|| RwLock::new(Arc::new(bundled_snapshot())));

fn catalog_cell() -> &'static RwLock<Arc<CatalogSnapshot>> {
    &CATALOG
}

/// Active process-wide catalog snapshot used by core capability/pricing lookups.
pub fn catalog_snapshot() -> Arc<CatalogSnapshot> {
    catalog_cell()
        .read()
        .unwrap_or_else(|poison| poison.into_inner())
        .clone()
}

/// Installs a newly built catalog snapshot for subsequent lookups.
pub fn set_catalog_snapshot(snapshot: CatalogSnapshot) {
    *catalog_cell()
        .write()
        .unwrap_or_else(|poison| poison.into_inner()) = Arc::new(snapshot);
}

/// Maps a runtime provider kind to the catalog provider id when they differ
/// (the Responses API uses the OpenAI catalog).
pub fn catalog_provider(provider: &str) -> &str {
    match provider {
        "openai-responses" => "openai",
        other => other,
    }
}

/// A thinking variant that disables reasoning.
pub const VARIANT_OFF: &str = "off";

/// Selectable variants for a model: `off` plus the model's effort levels.
pub fn variant_levels(model: &ModelInfo) -> Vec<&str> {
    if model.effort_levels.is_empty() {
        return Vec::new();
    }
    let mut levels = Vec::with_capacity(model.effort_levels.len() + 1);
    levels.push(VARIANT_OFF);
    levels.extend(model.effort_levels.iter().map(String::as_str));
    levels
}

/// The selected variant when valid, otherwise the model's provider default.
pub fn effective_variant<'a>(model: &'a ModelInfo, selected: Option<&str>) -> Option<&'a str> {
    if selected == Some(VARIANT_OFF) {
        return Some(VARIANT_OFF);
    }
    if let Some(selected) = selected {
        if let Some(level) = model
            .effort_levels
            .iter()
            .map(String::as_str)
            .find(|level| *level == selected)
        {
            return Some(level);
        }
    }
    model.default_effort.as_deref()
}

/// Applies a thinking on/off toggle to a selected variant. `false` disables
/// thinking with `off`; `true` keeps a selected level and falls back to the
/// model's default effort when thinking was off.
pub fn thinking_variant(
    provider: &str,
    model: &str,
    selected: Option<&str>,
    thinking: bool,
) -> Option<String> {
    if !thinking {
        return Some(VARIANT_OFF.to_string());
    }
    if let Some(selected) = selected {
        if selected != VARIANT_OFF {
            return Some(selected.to_string());
        }
    }
    match lookup_model(provider, model) {
        ModelLookup::Found(info) => info
            .default_effort
            .clone()
            .or_else(|| info.effort_levels.first().cloned()),
        ModelLookup::Missing | ModelLookup::UnknownProvider => None,
    }
}

/// Next variant in `off -> levels -> off` order.
pub fn next_variant<'a>(model: &'a ModelInfo, selected: Option<&str>) -> Option<&'a str> {
    let levels = variant_levels(model);
    if levels.is_empty() {
        return None;
    }
    let current = effective_variant(model, selected);
    let index = current
        .and_then(|value| levels.iter().position(|level| *level == value))
        .unwrap_or(levels.len() - 1);
    Some(levels[(index + 1) % levels.len()])
}

/// Returns true inside DeepSeek's peak pricing window: 01:00-04:00 and
/// 06:00-10:00 UTC, Monday-Friday. Chinese public holidays are not modeled.
pub fn is_peak_at(unix_secs: u64) -> bool {
    let day = unix_secs / 86_400;
    // 1970-01-01 was a Thursday; shift so Monday is 0.
    let weekday = (day + 3) % 7;
    if weekday >= 5 {
        return false;
    }
    let hour = (unix_secs % 86_400) / 3_600;
    (1..4).contains(&hour) || (6..10).contains(&hour)
}

/// Selects peak or off-peak pricing for the given UTC timestamp. Models
/// without a peak multiplier carry the same prices in both tiers.
pub fn pricing_at(model: &ModelInfo, unix_secs: u64) -> ModelPricing {
    if is_peak_at(unix_secs) {
        model.peak
    } else {
        model.off_peak
    }
}

/// Human-readable name of the price tier active at the given UTC timestamp.
pub fn pricing_tier(unix_secs: u64) -> &'static str {
    if is_peak_at(unix_secs) {
        "peak"
    } else {
        "off-peak"
    }
}

pub fn estimate_cost_at(model: &ModelInfo, usage: Usage, unix_secs: u64) -> f64 {
    let pricing = pricing_at(model, unix_secs);
    let cached = usage.cache_read.min(usage.input);
    let uncached = usage.input.saturating_sub(cached);
    (uncached as f64 * pricing.input
        + cached as f64 * pricing.cached_input
        + usage.output as f64 * pricing.output)
        / 1_000_000.0
}

/// Estimates the cost at the price tier active right now.
pub fn estimate_cost(model: &ModelInfo, usage: Usage) -> f64 {
    estimate_cost_at(model, usage, crate::catalog::now_secs())
}

/// Fills `usage.cost_usd` with a catalog estimate at `unix_secs` when the
/// provider did not report a cost itself. Empty usage stays unpriced.
pub fn with_estimated_cost_at(
    provider: &str,
    model: &str,
    mut usage: Usage,
    unix_secs: u64,
) -> Usage {
    let has_tokens =
        usage.input > 0 || usage.output > 0 || usage.cache_read > 0 || usage.cache_write > 0;
    if usage.cost_usd.is_some() || !has_tokens {
        return usage;
    }
    if let Some(info) = find_model(provider, model) {
        usage.cost_usd = Some(estimate_cost_at(&info, usage, unix_secs));
    }
    usage
}

/// Fills `usage.cost_usd` at the price tier active right now.
pub fn with_estimated_cost(provider: &str, model: &str, usage: Usage) -> Usage {
    with_estimated_cost_at(provider, model, usage, crate::catalog::now_secs())
}

/// Result of a catalog lookup. `Missing` and `UnknownProvider` are the same
/// `None` for metadata-only lookups, but callers that warn or validate need to
/// tell a retired model from a provider the catalog does not cover at all.
#[derive(Debug, Clone, PartialEq)]
pub enum ModelLookup {
    Found(Box<ModelInfo>),
    /// The catalog lists models for this provider, but not this id.
    Missing,
    /// The catalog carries no models for this provider (mock, custom, unknown).
    UnknownProvider,
}

pub fn lookup_model(provider: &str, id: &str) -> ModelLookup {
    lookup_model_in(&catalog_snapshot(), provider, id)
}

pub fn lookup_model_in(snapshot: &CatalogSnapshot, provider: &str, id: &str) -> ModelLookup {
    let provider = catalog_provider(provider);
    let mut covered = false;
    for model in snapshot.models.iter() {
        if model.provider != provider {
            continue;
        }
        covered = true;
        if model.id == id {
            return ModelLookup::Found(Box::new(model.clone()));
        }
    }
    // FlyRouter serves promotional `<id>-free` models without listing them.
    if let Some(base) = id
        .strip_suffix("-free")
        .filter(|_| covered && provider == "flyrouter")
    {
        if let ModelLookup::Found(mut model) = lookup_model_in(snapshot, provider, base) {
            model.id = id.to_string();
            model.name.push_str(" (free)");
            model.off_peak = ModelPricing::default();
            model.peak = ModelPricing::default();
            return ModelLookup::Found(model);
        }
    }
    if covered {
        ModelLookup::Missing
    } else {
        ModelLookup::UnknownProvider
    }
}

/// Catalog metadata for `provider`/`id`; `None` collapses [`ModelLookup`]
/// cases, so use [`lookup_model`] when the policy differs between them.
pub fn find_model(provider: &str, id: &str) -> Option<ModelInfo> {
    match lookup_model(provider, id) {
        ModelLookup::Found(model) => Some(*model),
        ModelLookup::Missing | ModelLookup::UnknownProvider => None,
    }
}

/// Resolves the context window used for compaction estimates: an explicit
/// override wins, otherwise the model's catalog window, then 200k.
pub fn context_window_tokens(provider: &str, model: &str, override_tokens: Option<usize>) -> usize {
    override_tokens.unwrap_or_else(|| {
        find_model(provider, model)
            .map(|info| info.context_window as usize)
            .filter(|tokens| *tokens > 0)
            .unwrap_or(DEFAULT_CONTEXT_WINDOW_TOKENS)
    })
}

/// Default per-request output limit when the user did not pass `--max-tokens`:
/// the catalog's output limit clipped to the context remaining after the
/// estimated prompt and a small safety reserve. Returns `None` for models the
/// catalog does not cover so providers keep their own default.
pub fn request_max_tokens(
    provider: &str,
    model: &str,
    context_window_tokens: usize,
    estimated_input_tokens: usize,
) -> Option<u32> {
    let info = find_model(provider, model)?;
    let catalog_max = info.max_output_tokens.min(u64::from(u32::MAX)) as u32;
    if catalog_max == 0 {
        return None;
    }
    let context = if context_window_tokens > 0 {
        context_window_tokens
    } else {
        info.context_window as usize
    };
    if context == 0 {
        return Some(catalog_max);
    }
    let remaining = context
        .saturating_sub(estimated_input_tokens)
        .saturating_sub(OUTPUT_CONTEXT_RESERVE_TOKENS);
    let budget = remaining.min(catalog_max as usize) as u32;
    Some(budget.max(MIN_REQUEST_MAX_TOKENS.min(catalog_max)))
}

/// Whether known catalog metadata allows `modality` for this model.
/// `None` means the catalog has no opinion (remote or custom provider), so the
/// caller allows the request and lets the provider validate it.
pub fn supports_modality(provider: &str, model: &str, modality: Modality) -> Option<bool> {
    match modality {
        Modality::Image => find_model(provider, model).map(|info| info.supports_vision),
        Modality::Document => find_model(provider, model).map(|info| info.supports_pdf),
        _ => None,
    }
}

pub fn pricing_note() -> &'static str {
    "Peak: 01:00-04:00 and 06:00-10:00 UTC, Mon-Fri, excluding Chinese public holidays; all other hours are off-peak. USD per 1M tokens."
}

/// Catalog hint for providers whose models are remote and not embedded.
pub fn catalog_hint(provider: &str) -> Option<&'static str> {
    match provider {
        "fireworks" => Some(
            "set FIREWORKS_API_KEY or run `tcode auth login fireworks`, then `tcode --list-models` or `/models refresh` to fetch the online catalog",
        ),
        "openrouter" | "opengateway" | "flyrouter" | "opencode" | "openai"
        | "openai-responses" | "anthropic" | "gemini" => {
            Some("run `tcode --list-models` or `/models refresh` to fetch the online catalog")
        }
        _ => None,
    }
}

pub fn token_label(tokens: u64) -> String {
    if tokens >= 1_000_000 {
        let value = tokens as f64 / 1_000_000.0;
        if (value.fract() - 0.0).abs() < f64::EPSILON {
            format!("{value:.0}M")
        } else {
            format!("{value:.1}M")
        }
    } else if tokens >= 1_000 {
        format!("{}K", tokens / 1_000)
    } else {
        tokens.to_string()
    }
}

pub fn pricing_label(pricing: &ModelPricing) -> String {
    format!(
        "in ${} / out ${} / cache ${}",
        price(pricing.input),
        price(pricing.output),
        price(pricing.cached_input)
    )
}

fn price(value: f64) -> String {
    let mut text = format!("{value:.3}");
    text = text.trim_end_matches('0').trim_end_matches('.').to_string();
    if let Some(dot) = text.find('.') {
        let decimals = text.len() - dot - 1;
        if decimals < 2 {
            text.push_str(&"0".repeat(2 - decimals));
        }
    } else {
        text.push_str(".00");
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deepseek_catalog_has_current_models_and_prices() {
        let flash = find_model("deepseek", "deepseek-flash").unwrap();
        assert_eq!(flash.context_label(), "1.0M");
        assert_eq!(flash.max_output_label(), "393K");
        assert!(flash.supports_tools);
        assert_eq!(flash.off_peak.input, 0.15);
        assert_eq!(flash.peak.output, 1.20);
        assert_eq!(flash.default_effort.as_deref(), Some("high"));
        let pro = find_model("deepseek", "deepseek-v4-pro").unwrap();
        assert_eq!(pro.off_peak.output, 1.98);
        assert!(find_model("deepseek", "deepseek-chat").is_none());
    }

    #[test]
    fn lookup_model_separates_retired_models_from_uncovered_providers() {
        assert!(matches!(
            lookup_model("deepseek", "deepseek-flash"),
            ModelLookup::Found(_)
        ));
        assert_eq!(
            lookup_model("deepseek", "deepseek-chat"),
            ModelLookup::Missing
        );
        assert_eq!(
            lookup_model("mock", "mock-model"),
            ModelLookup::UnknownProvider
        );
        assert_eq!(find_model("deepseek", "deepseek-chat"), None);
        assert_eq!(find_model("mock", "mock-model"), None);
    }

    #[test]
    fn max_tokens_follows_catalog_and_remaining_context() {
        assert_eq!(
            request_max_tokens("deepseek", "deepseek-flash", 1_048_576, 1_000),
            Some(393_216)
        );
        assert_eq!(
            request_max_tokens("deepseek", "deepseek-flash", 1_048_576, 1_040_000),
            Some(7_552)
        );
        assert_eq!(
            request_max_tokens("deepseek", "deepseek-flash", 128_000, 100_000),
            Some(26_976)
        );
        assert_eq!(
            request_max_tokens("deepseek", "deepseek-flash", 0, 1_000_000),
            Some(47_552)
        );
        assert_eq!(
            request_max_tokens("deepseek", "deepseek-flash", 1_048_576, 1_048_576),
            Some(256)
        );
        assert_eq!(request_max_tokens("mock", "mock-model", 200_000, 0), None);
    }

    #[test]
    fn context_window_uses_model_catalog_and_explicit_override() {
        assert_eq!(
            context_window_tokens("deepseek", "deepseek-flash", None),
            1_048_576
        );
        assert_eq!(
            context_window_tokens("deepseek", "deepseek-flash", Some(128_000)),
            128_000
        );
        assert_eq!(
            context_window_tokens("mock", "mock-model", None),
            DEFAULT_CONTEXT_WINDOW_TOKENS
        );
    }

    #[test]
    fn price_fills_missing_cost_at_the_active_tier() {
        let usage = Usage {
            input: 1_000_000,
            output: 0,
            cache_read: 0,
            cache_write: 0,
            cost_usd: None,
        };
        let peak_at = 1_796_610_600;
        let priced = with_estimated_cost_at("deepseek", "deepseek-flash", usage, peak_at);
        assert_eq!(priced.cost_usd, Some(0.30));
        let reported = Usage {
            cost_usd: Some(0.42),
            ..usage
        };
        assert_eq!(
            with_estimated_cost_at("deepseek", "deepseek-flash", reported, peak_at).cost_usd,
            Some(0.42)
        );
        assert_eq!(
            with_estimated_cost_at("mock", "mock-model", usage, peak_at).cost_usd,
            None
        );
        assert_eq!(
            with_estimated_cost_at("deepseek", "deepseek-flash", Usage::default(), peak_at)
                .cost_usd,
            None
        );
    }

    #[test]
    fn cost_estimate_accounts_for_cached_input() {
        let model = find_model("deepseek", "deepseek-flash").unwrap();
        let usage = Usage {
            input: 1_000_000,
            output: 1_000_000,
            cache_read: 500_000,
            cache_write: 0,
            cost_usd: None,
        };
        // 2026-12-07 00:30 UTC, a Monday inside the off-peak window.
        let off_peak_at = 1_796_603_400;
        let expected =
            0.5 * model.off_peak.input + 0.5 * model.off_peak.cached_input + model.off_peak.output;
        assert!((estimate_cost_at(&model, usage, off_peak_at) - expected).abs() < 1e-9);
        // 2026-12-07 02:30 UTC, a Monday inside the peak window.
        let peak_at = 1_796_610_600;
        let expected_peak =
            0.5 * model.peak.input + 0.5 * model.peak.cached_input + model.peak.output;
        assert!((estimate_cost_at(&model, usage, peak_at) - expected_peak).abs() < 1e-9);
        assert_eq!(pricing_tier(off_peak_at), "off-peak");
        assert_eq!(pricing_tier(peak_at), "peak");
    }

    #[test]
    fn peak_window_matches_deepseek_schedule() {
        // 2026-12-07 00:00 UTC, Monday.
        let monday = 1_796_601_600_u64;
        let at = |hours: u64, minutes: u64| monday + hours * 3_600 + minutes * 60;
        assert!(!is_peak_at(at(0, 59)));
        assert!(is_peak_at(at(1, 0)));
        assert!(is_peak_at(at(3, 59)));
        assert!(!is_peak_at(at(4, 0)));
        assert!(!is_peak_at(at(5, 59)));
        assert!(is_peak_at(at(6, 0)));
        assert!(is_peak_at(at(9, 59)));
        assert!(!is_peak_at(at(10, 0)));
        // Saturday 02:00 UTC stays off-peak.
        assert!(!is_peak_at(monday + 5 * 86_400 + 2 * 3_600));
        let model = find_model("deepseek", "deepseek-flash").unwrap();
        assert_eq!(pricing_at(&model, at(2, 0)), model.peak);
        assert_eq!(pricing_at(&model, at(5, 0)), model.off_peak);
    }

    #[test]
    fn variants_start_with_off_and_cycle_through_efforts() {
        let model = find_model("deepseek", "deepseek-flash").unwrap();
        assert_eq!(variant_levels(&model), ["off", "low", "high", "max"]);
        assert_eq!(effective_variant(&model, None), Some("high"));
        assert_eq!(effective_variant(&model, Some("bogus")), Some("high"));
        assert_eq!(effective_variant(&model, Some("max")), Some("max"));
        assert_eq!(next_variant(&model, None), Some("max"));
        assert_eq!(next_variant(&model, Some("max")), Some("off"));
        assert_eq!(next_variant(&model, Some("off")), Some("low"));
    }

    #[test]
    fn thinking_toggle_maps_to_variant() {
        assert_eq!(
            thinking_variant("deepseek", "deepseek-flash", Some("low"), false).as_deref(),
            Some("off")
        );
        assert_eq!(
            thinking_variant("deepseek", "deepseek-flash", Some("low"), true).as_deref(),
            Some("low")
        );
        assert_eq!(
            thinking_variant("deepseek", "deepseek-flash", Some("off"), true).as_deref(),
            Some("high")
        );
        assert_eq!(
            thinking_variant("deepseek", "deepseek-flash", None, true).as_deref(),
            Some("high")
        );
        assert_eq!(
            thinking_variant("mock", "mock-model", Some("off"), true),
            None
        );
    }

    #[test]
    fn unknown_models_have_no_variants() {
        let model = ModelInfo {
            provider: "test".to_string(),
            id: "plain".to_string(),
            name: "Plain".to_string(),
            context_window: 1_000,
            max_output_tokens: 100,
            supports_tools: true,
            supports_vision: false,
            supports_pdf: false,
            off_peak: ModelPricing::default(),
            peak: ModelPricing::default(),
            effort_levels: Vec::new(),
            default_effort: None,
            source: String::new(),
            updated: String::new(),
            status: None,
            ..ModelInfo::default()
        };
        assert!(variant_levels(&model).is_empty());
        assert_eq!(effective_variant(&model, Some("high")), None);
        assert_eq!(next_variant(&model, None), None);
    }

    #[test]
    fn modality_support_uses_catalog_flags() {
        assert_eq!(
            supports_modality("deepseek", "deepseek-flash", Modality::Image),
            Some(true)
        );
        assert_eq!(
            supports_modality("deepseek", "deepseek-v4-pro", Modality::Image),
            Some(false)
        );
        assert_eq!(
            supports_modality("deepseek", "deepseek-flash", Modality::Document),
            Some(false)
        );
        assert_eq!(
            supports_modality("openai", "gpt-4o-mini", Modality::Image),
            None
        );
        assert_eq!(
            supports_modality("openai", "gpt-4o-mini", Modality::Document),
            None
        );
        assert_eq!(
            supports_modality("deepseek", "deepseek-flash", Modality::Audio),
            None
        );
    }

    #[test]
    fn labels_are_readable() {
        assert_eq!(token_label(1_048_576), "1.0M");
        assert_eq!(token_label(393_216), "393K");
        assert_eq!(
            pricing_label(&ModelPricing {
                input: 0.15,
                cached_input: 0.003,
                output: 0.60
            }),
            "in $0.15 / out $0.60 / cache $0.003"
        );
    }

    #[test]
    fn flyrouter_free_ids_borrow_the_listed_model_at_no_cost() {
        let mut listed = bundled_models().remove(0);
        listed.provider = "flyrouter".to_string();
        listed.id = "flash".to_string();
        let mut snapshot = bundled_snapshot();
        snapshot.models.push(listed.clone());
        let ModelLookup::Found(free) = lookup_model_in(&snapshot, "flyrouter", "flash-free") else {
            panic!("free id must resolve");
        };
        assert_eq!(free.id, "flash-free");
        assert_eq!(free.context_window, listed.context_window);
        assert_eq!(free.off_peak, ModelPricing::default());
        assert_eq!(free.peak, ModelPricing::default());
        for (provider, id) in [
            ("flyrouter", "gone-free"),
            ("deepseek", "deepseek-flash-free"),
        ] {
            assert!(matches!(
                lookup_model_in(&snapshot, provider, id),
                ModelLookup::Missing
            ));
        }
    }

    #[test]
    fn bundled_snapshot_metadata_marks_refresh_needed() {
        let snapshot = bundled_snapshot();
        assert_eq!(snapshot.meta.source, "bundled");
        assert!(snapshot.meta.stale);
        assert_eq!(snapshot.models.len(), 2);
    }
}
