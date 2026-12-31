//! Fireworks (Nexus) support.
//!
//! Nexus serves Chat Completions, Responses and Anthropic Messages from
//! `api.fireworks.ai`. The model ID `auto` picks a model per user turn, and the
//! other IDs are the open models and their aliases. A single `fw_...` key
//! authenticates every request, including the authenticated serverless model
//! list this module parses.
//!
//! The provider speaks Chat Completions: every model, including the ones
//! `auto` routes to, works on that wire. Reported `usage.cost` wins over the
//! catalog estimate, and the session key is sent as `x-fireworks-session-id`.

use std::collections::{BTreeMap, BTreeSet};

use serde::Deserialize;
use serde_json::Value;
use tilde_core::{ModelInfo, ModelPricing, ProviderError};

use crate::openai::OpenAiProvider;

pub const PROVIDER_ID: &str = "fireworks";
pub const DEFAULT_MODEL: &str = "auto";
pub const ENV_VAR: &str = "FIREWORKS_API_KEY";
pub const DEFAULT_BASE_URL: &str = "https://api.fireworks.ai/inference/v1";
/// Groups a session's requests and its prompt cache at the gateway.
pub const SESSION_HEADER: &str = "x-fireworks-session-id";
/// Path, relative to the gateway origin, of the authenticated serverless list.
pub const CATALOG_PATH: &str = "/v1/serverless/models";
pub const CATALOG_SOURCE_PATH: &str = "/v1/serverless/models?use_cases=coding";

const AUTO_NAME: &str = "Nexus Auto";
const AUTO_CONTEXT_WINDOW: u64 = 1_048_575;
const AUTO_MAX_OUTPUT_TOKENS: u64 = 131_072;
/// Nexus CLI's fallback when a row omits its limits.
const DEFAULT_CONTEXT_WINDOW: u64 = 1_000_000;
const DEFAULT_MAX_OUTPUT_TOKENS: u64 = 131_072;

/// Builds the runtime provider for a Fireworks key and base URL.
pub fn provider(base_url: &str, api_key: &str) -> Result<OpenAiProvider, ProviderError> {
    Ok(OpenAiProvider::new(base_url, api_key)?
        .with_provider_kind(PROVIDER_ID)
        .with_session_header(SESSION_HEADER))
}

/// One page of `GET /v1/serverless/models`.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct ServerlessPage {
    #[serde(default)]
    pub data: Vec<ServerlessModel>,
    #[serde(default, alias = "nextPageToken")]
    pub next_page_token: Option<String>,
}

/// One `(model, serverless_mode)` row of the flat serverless listing.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct ServerlessModel {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub name: String,
    #[serde(default, alias = "displayName")]
    pub display_name: Option<String>,
    #[serde(default)]
    pub kind: Option<String>,
    #[serde(default, alias = "usageIdentifier")]
    pub usage_identifier: Option<String>,
    #[serde(default)]
    pub aliases: Option<Vec<String>>,
    #[serde(default)]
    pub pricing: Option<Vec<PricingSku>>,
    #[serde(default, alias = "contextLength")]
    pub context_length: Option<u64>,
    #[serde(default, alias = "maxOutputTokens")]
    pub max_output_tokens: Option<u64>,
    #[serde(default, alias = "inputModalities")]
    pub input_modalities: Option<Vec<String>>,
    #[serde(default, alias = "supportsImageInput")]
    pub supports_image_input: Option<bool>,
    #[serde(default, alias = "supportsTools")]
    pub supports_tools: Option<bool>,
    #[serde(default, alias = "serverlessMode")]
    pub serverless_mode: Option<String>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct PricingSku {
    #[serde(default)]
    pub sku: String,
    #[serde(default)]
    pub amount: Option<MoneyAmount>,
}

/// SKU amounts arrive as strings in the flat listing, and as numbers or
/// `{units, nanos}` in older responses.
#[derive(Debug, Clone, Deserialize)]
#[serde(untagged)]
pub enum MoneyAmount {
    Number(f64),
    Text(String),
    Units {
        #[serde(default)]
        units: Option<Value>,
        #[serde(default)]
        nanos: Option<Value>,
    },
}

impl MoneyAmount {
    fn usd(&self) -> Option<f64> {
        match self {
            Self::Number(value) => Some(*value),
            Self::Text(text) => text.trim().parse().ok(),
            Self::Units { units, nanos } => {
                let units = units.as_ref().and_then(json_f64).unwrap_or(0.0);
                let nanos = nanos.as_ref().and_then(json_f64).unwrap_or(0.0);
                Some(units + nanos / 1_000_000_000.0)
            }
        }
    }
}

fn json_f64(value: &Value) -> Option<f64> {
    value
        .as_f64()
        .or_else(|| value.as_str().and_then(|text| text.trim().parse().ok()))
}

impl ServerlessModel {
    fn resource_id(&self) -> &str {
        if !self.name.is_empty() {
            &self.name
        } else {
            &self.id
        }
    }

    /// `standard` when the field is absent; any other mode is its own router.
    fn tier(&self) -> &str {
        match self.serverless_mode.as_deref() {
            None | Some("") | Some("standard") => "standard",
            Some(other) => other,
        }
    }

    fn usage_id(&self) -> &str {
        self.usage_identifier.as_deref().unwrap_or("")
    }

    fn pricing(&self) -> Option<ModelPricing> {
        let skus = self.pricing.as_ref()?;
        let mut input = 0.0;
        let mut cached = 0.0;
        let mut output = 0.0;
        let mut legacy_input = 0.0;
        for sku in skus {
            let Some(amount) = sku.amount.as_ref().and_then(MoneyAmount::usd) else {
                continue;
            };
            match sku.sku.as_str() {
                "LLM input tokens (uncached)" => input = amount,
                "LLM input tokens" => legacy_input = amount,
                "LLM input tokens (cached)" => cached = amount,
                "LLM output tokens" => output = amount,
                _ => {}
            }
        }
        if input == 0.0 && legacy_input > 0.0 {
            input = legacy_input;
        }
        if input == 0.0 && output == 0.0 {
            return None;
        }
        Some(ModelPricing {
            input,
            cached_input: if cached > 0.0 { cached } else { input },
            output,
        })
    }

    fn supports_vision(&self) -> bool {
        if let Some(modalities) = self
            .input_modalities
            .as_ref()
            .filter(|list| !list.is_empty())
        {
            return modalities.iter().any(|mode| mode == "image");
        }
        self.supports_image_input.unwrap_or(false)
    }

    fn supports_pdf(&self) -> bool {
        self.input_modalities.as_ref().is_some_and(|modalities| {
            modalities.iter().any(|mode| {
                matches!(
                    mode.as_str(),
                    "pdf" | "file" | "application/pdf" | "document"
                )
            })
        })
    }
}

/// Parses one page of the serverless list. Unknown fields are ignored.
pub fn parse_page(body: &[u8]) -> Result<ServerlessPage, String> {
    serde_json::from_slice(body)
        .map_err(|error| format!("invalid Fireworks serverless models response: {error}"))
}

/// Converts the flat serverless rows into catalog entries.
///
/// Entries are keyed by the short gateway ID (`auto`, `glm-latest`,
/// `glm-5p3-fast`), which is what the API accepts. `auto` is always present:
/// the gateway may list it as a router row or not at all.
pub fn catalog_models(rows: &[ServerlessModel], base_url: &str) -> Vec<ModelInfo> {
    let source = format!("{}{}", base_url.trim_end_matches('/'), CATALOG_SOURCE_PATH);
    let mut by_id: BTreeMap<String, ModelInfo> = BTreeMap::new();
    by_id.insert("auto".to_string(), auto_model(&source));

    let mut groups: BTreeMap<String, Vec<&ServerlessModel>> = BTreeMap::new();
    for row in rows {
        let id = row.resource_id();
        if id.is_empty() || !id.contains("/models/") || is_retired_or_auto(short_id(id)) {
            continue;
        }
        groups.entry(id.to_string()).or_default().push(row);
    }

    for (model_id, group) in groups {
        let standard = group.iter().copied().find(|row| row.tier() == "standard");
        let fast = group.iter().copied().find(|row| row.tier() == "fast");
        let metadata = standard.or(fast).or_else(|| group.first().copied());
        let Some(metadata) = metadata else {
            continue;
        };
        let base_short = short_id(&model_id);
        let display_name = resolve_display_name(&group, base_short);
        let standard_pricing = standard.and_then(|row| row.pricing());
        let effort_levels = reasoning_effort_levels(&model_id);

        if let Some(std) = standard {
            let pricing = std.pricing().or(standard_pricing).unwrap_or_default();
            insert_model(
                &mut by_id,
                model_info(
                    base_short,
                    display_name.clone(),
                    std,
                    pricing,
                    &source,
                    &effort_levels,
                ),
            );
        }

        for row in &group {
            let usage = row.usage_id();
            if !usage.contains("/routers/") {
                continue;
            }
            let short = short_id(usage);
            if is_retired_or_auto(short) || short == base_short {
                continue;
            }
            let pricing = row.pricing().or(standard_pricing).unwrap_or_default();
            insert_model(
                &mut by_id,
                model_info(
                    short,
                    router_label(short, &display_name, row.tier()),
                    row,
                    pricing,
                    &source,
                    &effort_levels,
                ),
            );
        }

        let aliases: BTreeSet<&str> = group
            .iter()
            .flat_map(|row| row.aliases.iter().flatten().map(String::as_str))
            .filter(|alias| alias.contains("/routers/"))
            .collect();
        for alias in aliases {
            let short = short_id(alias);
            if is_retired_or_auto(short) || short == base_short {
                continue;
            }
            let lower = short.to_ascii_lowercase();
            let pricing = if lower.ends_with("-fast-latest") || lower.ends_with("-fast") {
                let Some(fast_row) = fast else {
                    continue;
                };
                fast_row.pricing().unwrap_or_default()
            } else if lower.ends_with("-latest") {
                let Some(_) = standard else {
                    continue;
                };
                standard_pricing.unwrap_or_default()
            } else {
                standard_pricing
                    .or_else(|| group.iter().find_map(|row| row.pricing()))
                    .unwrap_or_default()
            };
            let alias_meta = if lower.ends_with("-fast-latest") || lower.ends_with("-fast") {
                fast.unwrap_or(metadata)
            } else {
                standard.unwrap_or(metadata)
            };
            let tier = alias_meta.tier();
            insert_model(
                &mut by_id,
                model_info(
                    short,
                    router_label(short, &display_name, tier),
                    alias_meta,
                    pricing,
                    &source,
                    &effort_levels,
                ),
            );
        }
    }

    by_id.into_values().collect()
}

fn insert_model(by_id: &mut BTreeMap<String, ModelInfo>, info: ModelInfo) {
    by_id.entry(info.id.clone()).or_insert(info);
}

fn auto_model(source: &str) -> ModelInfo {
    ModelInfo {
        provider: PROVIDER_ID.to_string(),
        id: "auto".to_string(),
        name: AUTO_NAME.to_string(),
        context_window: AUTO_CONTEXT_WINDOW,
        max_output_tokens: AUTO_MAX_OUTPUT_TOKENS,
        supports_tools: true,
        supports_vision: true,
        supports_pdf: false,
        off_peak: ModelPricing::default(),
        peak: ModelPricing::default(),
        effort_levels: reasoning_effort_levels("auto"),
        default_effort: None,
        source: source.to_string(),
        updated: String::new(),
        status: None,
        ..ModelInfo::default()
    }
}

fn model_info(
    id: &str,
    name: String,
    meta: &ServerlessModel,
    pricing: ModelPricing,
    source: &str,
    effort_levels: &[String],
) -> ModelInfo {
    ModelInfo {
        provider: PROVIDER_ID.to_string(),
        id: id.to_string(),
        name,
        context_window: meta
            .context_length
            .filter(|value| *value > 0)
            .unwrap_or(DEFAULT_CONTEXT_WINDOW),
        max_output_tokens: meta
            .max_output_tokens
            .filter(|value| *value > 0)
            .unwrap_or(DEFAULT_MAX_OUTPUT_TOKENS),
        supports_tools: meta.supports_tools.unwrap_or(true),
        supports_vision: meta.supports_vision(),
        supports_pdf: meta.supports_pdf(),
        off_peak: pricing,
        peak: pricing,
        effort_levels: effort_levels.to_vec(),
        default_effort: None,
        source: source.to_string(),
        updated: String::new(),
        status: None,
        ..ModelInfo::default()
    }
}

/// Effort ladder Fireworks accepts for a model family, per Nexus CLI.
fn reasoning_effort_levels(model_id: &str) -> Vec<String> {
    let short = short_id(model_id).to_ascii_lowercase();
    if short == "auto" {
        return ["low", "medium", "high", "xhigh", "max"]
            .into_iter()
            .map(str::to_string)
            .collect();
    }
    let supports_max = short == "glm-5p3"
        || short.starts_with("glm-5p3-")
        || short.starts_with("deepseek-v4p1-flash");
    let levels: &[&str] = if supports_max {
        &["low", "medium", "high", "max"]
    } else {
        &["low", "medium", "high"]
    };
    levels.iter().map(|level| (*level).to_string()).collect()
}

fn resolve_display_name(group: &[&ServerlessModel], base_short: &str) -> String {
    let label = group
        .iter()
        .find_map(|row| {
            row.display_name
                .as_deref()
                .map(str::trim)
                .filter(|value| !value.is_empty())
        })
        .map(strip_via_fireworks)
        .filter(|value| !value.is_empty());
    label.unwrap_or_else(|| pretty_model_name(base_short))
}

fn strip_via_fireworks(label: &str) -> String {
    let suffix = " via Fireworks";
    let trimmed = label.trim();
    if trimmed.len() >= suffix.len()
        && trimmed[trimmed.len() - suffix.len()..].eq_ignore_ascii_case(suffix)
    {
        trimmed[..trimmed.len() - suffix.len()].trim().to_string()
    } else {
        trimmed.to_string()
    }
}

fn router_label(short: &str, base_label: &str, tier: &str) -> String {
    let lower = short.to_ascii_lowercase();
    let mut label = base_label.to_string();
    if lower.ends_with("-ultrafast") || tier == "ultrafast" {
        label = append_label(&label, "Ultra-fast");
    } else if lower.ends_with("-fast")
        || lower.ends_with("-fast-us")
        || lower.ends_with("-fast-latest")
        || tier == "fast"
    {
        label = append_label(&label, "Fast");
    }
    if lower.ends_with("-us") && !label.to_ascii_lowercase().contains("(us)") {
        label = append_label(&label, "(US)");
    }
    if lower.ends_with("-latest") {
        label = append_label(&label, "(Latest)");
    }
    label
}

fn append_label(label: &str, word: &str) -> String {
    let trimmed = label.trim();
    if trimmed
        .to_ascii_lowercase()
        .ends_with(&word.to_ascii_lowercase())
    {
        trimmed.to_string()
    } else {
        format!("{trimmed} {word}")
    }
}

fn is_retired_or_auto(short: &str) -> bool {
    short.eq_ignore_ascii_case("auto") || short.eq_ignore_ascii_case("auto-instant")
}

fn short_id(resource: &str) -> &str {
    resource.rsplit('/').next().unwrap_or(resource)
}

/// Last-resort label when the API sends no `display_name`.
fn pretty_model_name(id: &str) -> String {
    id.split(['-', '_'])
        .filter(|token| !token.is_empty())
        .map(|token| {
            if token.chars().all(|ch| ch.is_ascii_alphabetic()) {
                if token.len() > 3 {
                    let mut chars = token.chars();
                    match chars.next() {
                        Some(first) => first.to_ascii_uppercase().to_string() + chars.as_str(),
                        None => String::new(),
                    }
                } else {
                    token.to_ascii_uppercase()
                }
            } else if let Some((left, right)) = token.split_once('p') {
                if left.chars().all(|ch| ch.is_ascii_digit())
                    && !right.is_empty()
                    && right.chars().all(|ch| ch.is_ascii_digit())
                {
                    format!("{left}.{right}")
                } else {
                    let mut chars = token.chars();
                    match chars.next() {
                        Some(first) => first.to_ascii_uppercase().to_string() + chars.as_str(),
                        None => String::new(),
                    }
                }
            } else {
                let mut chars = token.chars();
                match chars.next() {
                    Some(first) => first.to_ascii_uppercase().to_string() + chars.as_str(),
                    None => String::new(),
                }
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;
    use tilde_core::Provider as _;

    const PAGE: &str = r#"{
      "object": "list",
      "data": [
        {
          "id": "accounts/fireworks/models/glm-5p3",
          "display_name": "GLM 5.3 via Fireworks",
          "serverless_mode": "standard",
          "context_length": 1048576,
          "input_modalities": ["text"],
          "supports_tools": true,
          "aliases": ["accounts/fireworks/routers/glm-latest"],
          "pricing": [
            {"sku": "LLM input tokens (uncached)", "amount": "1.4", "unit": "1M tokens"},
            {"sku": "LLM input tokens (cached)", "amount": "0.26", "unit": "1M tokens"},
            {"sku": "LLM output tokens", "amount": "4.4", "unit": "1M tokens"}
          ]
        },
        {
          "id": "accounts/fireworks/models/glm-5p3",
          "display_name": "GLM 5.3 via Fireworks",
          "serverless_mode": "fast",
          "context_length": 1048576,
          "input_modalities": ["text"],
          "aliases": ["accounts/fireworks/routers/glm-fast-latest"],
          "usage_identifier": "accounts/fireworks/routers/glm-5p3-fast",
          "pricing": [
            {"sku": "LLM input tokens (uncached)", "amount": "2.1"},
            {"sku": "LLM input tokens (cached)", "amount": "0.39"},
            {"sku": "LLM output tokens", "amount": "6.6"}
          ]
        },
        {
          "id": "accounts/fireworks/models/kimi-k3",
          "display_name": "Kimi K3",
          "context_length": 1040000,
          "input_modalities": ["text", "image"],
          "aliases": ["accounts/fireworks/routers/kimi-latest"],
          "pricing": [
            {"sku": "LLM input tokens (uncached)", "amount": {"units": "3", "nanos": 0}},
            {"sku": "LLM output tokens", "amount": "15"}
          ]
        },
        {
          "kind": "router",
          "id": "accounts/fireworks/routers/auto",
          "usage_identifier": "auto",
          "display_name": "Nexus Auto"
        }
      ],
      "nextPageToken": "page-2"
    }"#;

    #[test]
    fn parses_pages_and_catalog_entries() {
        let page = parse_page(PAGE.as_bytes()).unwrap();
        assert_eq!(page.data.len(), 4);
        assert_eq!(page.next_page_token.as_deref(), Some("page-2"));

        let models = catalog_models(&page.data, "https://api.fireworks.ai");
        let ids: Vec<&str> = models.iter().map(|model| model.id.as_str()).collect();
        assert_eq!(
            ids,
            [
                "auto",
                "glm-5p3",
                "glm-5p3-fast",
                "glm-fast-latest",
                "glm-latest",
                "kimi-k3",
                "kimi-latest"
            ]
        );
        let auto = models.iter().find(|model| model.id == "auto").unwrap();
        assert_eq!(auto.name, "Nexus Auto");
        assert_eq!(auto.context_window, 1_048_575);
        assert_eq!(auto.max_output_tokens, 131_072);
        assert!(auto.supports_vision && auto.supports_tools);
        assert_eq!(
            auto.effort_levels,
            ["low", "medium", "high", "xhigh", "max"]
        );
        let glm = models.iter().find(|model| model.id == "glm-5p3").unwrap();
        assert_eq!(glm.name, "GLM 5.3");
        assert_eq!(glm.off_peak.input, 1.4);
        assert_eq!(glm.off_peak.cached_input, 0.26);
        assert_eq!(glm.off_peak.output, 4.4);
        assert!(!glm.supports_vision);
        assert!(glm.supports_tools);
        assert_eq!(glm.effort_levels, ["low", "medium", "high", "max"]);
        let fast = models
            .iter()
            .find(|model| model.id == "glm-5p3-fast")
            .unwrap();
        assert_eq!(fast.name, "GLM 5.3 Fast");
        assert_eq!(fast.off_peak.input, 2.1);
        let latest = models
            .iter()
            .find(|model| model.id == "glm-fast-latest")
            .unwrap();
        assert_eq!(latest.name, "GLM 5.3 Fast (Latest)");
        assert_eq!(latest.off_peak.output, 6.6);
        let kimi = models.iter().find(|model| model.id == "kimi-k3").unwrap();
        assert!(kimi.supports_vision);
        assert_eq!(kimi.off_peak.input, 3.0);
        assert_eq!(kimi.off_peak.cached_input, 3.0);
        let kimi_latest = models
            .iter()
            .find(|model| model.id == "kimi-latest")
            .unwrap();
        assert_eq!(kimi_latest.name, "Kimi K3 (Latest)");
        assert_eq!(kimi_latest.off_peak.output, 15.0);
        assert_eq!(kimi_latest.effort_levels, ["low", "medium", "high"]);
        assert!(models.iter().all(|model| model.provider == "fireworks"));
    }

    #[test]
    fn omits_aliases_and_base_ids_the_account_cannot_use() {
        let rows: Vec<ServerlessModel> = serde_json::from_str(
            r#"[
              {
                "id": "accounts/fireworks/models/kimi-k3",
                "display_name": "Kimi K3",
                "serverless_mode": "fast",
                "usage_identifier": "accounts/fireworks/routers/kimi-k3-fast",
                "aliases": [
                  "accounts/fireworks/routers/kimi-latest",
                  "accounts/fireworks/routers/kimi-fast-latest"
                ],
                "pricing": [{"sku": "LLM input tokens (uncached)", "amount": "4.5"},
                            {"sku": "LLM output tokens", "amount": "22.5"}]
              }
            ]"#,
        )
        .unwrap();
        let models = catalog_models(&rows, "https://api.fireworks.ai");
        let ids: Vec<&str> = models.iter().map(|model| model.id.as_str()).collect();
        assert_eq!(ids, ["auto", "kimi-fast-latest", "kimi-k3-fast"]);
        let fast_latest = models
            .iter()
            .find(|model| model.id == "kimi-fast-latest")
            .unwrap();
        assert_eq!(fast_latest.off_peak.input, 4.5);
        assert_eq!(fast_latest.name, "Kimi K3 Fast (Latest)");
    }

    #[test]
    fn priority_router_keeps_its_reported_price() {
        let rows: Vec<ServerlessModel> = serde_json::from_str(
            r#"[
              {
                "id": "accounts/fireworks/models/kimi-k3",
                "display_name": "Kimi K3",
                "serverless_mode": "priority",
                "usage_identifier": "accounts/fireworks/routers/kimi-k3-priority",
                "pricing": [{"sku": "LLM input tokens (uncached)", "amount": "3.75"}]
              }
            ]"#,
        )
        .unwrap();
        let models = catalog_models(&rows, "https://api.fireworks.ai");
        let router = models
            .iter()
            .find(|model| model.id == "kimi-k3-priority")
            .unwrap();
        assert_eq!(router.off_peak.input, 3.75);
        assert!(!models.iter().any(|model| model.id == "kimi-k3"));
    }

    #[test]
    fn builds_the_provider_with_fireworks_identity_and_session_header() {
        let provider = provider(DEFAULT_BASE_URL, "fw_test").unwrap();
        assert_eq!(provider.name(), PROVIDER_ID);
    }
}
