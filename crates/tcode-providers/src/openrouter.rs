//! OpenRouter support.
//!
//! OpenRouter speaks the OpenAI Chat Completions wire, so it reuses
//! [`crate::OpenAiProvider`]. Two things are provider-specific:
//!
//! * the model catalog is remote (`GET /models`) and prices are not embedded
//!   in the binary;
//! * every response reports the actual credit cost in `usage.cost`, which is
//!   more accurate than any local price table.
//!
//! This module fetches and flattens the catalog and parses a model list into a
//! printable report. It never runs as part of an agent turn.

use serde::{Deserialize, Serialize};
use serde_json::Value;
use tcode_core::{ModelInfo, ModelPricing};

/// One model as reported by `GET /models`.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct RemoteModel {
    pub id: String,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub context_length: Option<u64>,
    #[serde(default)]
    pub pricing: Option<RemotePricing>,
    #[serde(default)]
    pub architecture: Option<RemoteArchitecture>,
    #[serde(default)]
    pub top_provider: Option<RemoteTopProvider>,
    #[serde(default)]
    pub supported_parameters: Vec<String>,
}

#[derive(Debug, Clone, Deserialize, Serialize, Default)]
pub struct RemotePricing {
    #[serde(default)]
    pub prompt: Option<String>,
    #[serde(default)]
    pub completion: Option<String>,
    #[serde(default)]
    pub request: Option<String>,
    #[serde(default)]
    pub input_cache_read: Option<String>,
    #[serde(default)]
    pub input_cache_write: Option<String>,
}

#[derive(Debug, Clone, Deserialize, Serialize, Default)]
pub struct RemoteArchitecture {
    #[serde(default)]
    pub input_modalities: Vec<String>,
}

#[derive(Debug, Clone, Deserialize, Serialize, Default)]
pub struct RemoteTopProvider {
    #[serde(default)]
    pub context_length: Option<u64>,
    #[serde(default)]
    pub max_completion_tokens: Option<u64>,
}

impl RemoteModel {
    pub fn supports_tools(&self) -> bool {
        self.supported_parameters
            .iter()
            .any(|param| param == "tools" || param == "tool_choice")
    }

    pub fn supports_vision(&self) -> bool {
        self.architecture
            .as_ref()
            .is_some_and(|arch| arch.input_modalities.iter().any(|mode| mode == "image"))
    }

    pub fn supports_pdf(&self) -> bool {
        self.architecture.as_ref().is_some_and(|arch| {
            arch.input_modalities.iter().any(|mode| {
                matches!(
                    mode.as_str(),
                    "pdf" | "file" | "application/pdf" | "document"
                )
            })
        })
    }

    /// `$ per 1M tokens` from the per-token string price, when parseable.
    pub fn price_per_million(value: Option<&String>) -> Option<f64> {
        let price: f64 = value?.parse().ok()?;
        Some(price * 1_000_000.0)
    }

    pub fn max_output_tokens(&self) -> u64 {
        self.top_provider
            .as_ref()
            .and_then(|provider| provider.max_completion_tokens)
            .unwrap_or(0)
    }

    pub fn context_window(&self) -> u64 {
        self.context_length
            .or_else(|| {
                self.top_provider
                    .as_ref()
                    .and_then(|provider| provider.context_length)
            })
            .unwrap_or(0)
    }

    /// Converts an OpenRouter entry into the shared catalog model shape.
    pub fn to_model_info(&self, base_url: &str) -> ModelInfo {
        let input = Self::price_per_million(
            self.pricing
                .as_ref()
                .and_then(|pricing| pricing.prompt.as_ref()),
        )
        .unwrap_or(0.0);
        let output = Self::price_per_million(
            self.pricing
                .as_ref()
                .and_then(|pricing| pricing.completion.as_ref()),
        )
        .unwrap_or(0.0);
        let cached_input = Self::price_per_million(
            self.pricing
                .as_ref()
                .and_then(|pricing| pricing.input_cache_read.as_ref()),
        )
        .unwrap_or(input);
        let pricing = ModelPricing {
            input,
            cached_input,
            output,
        };
        ModelInfo {
            provider: "openrouter".to_string(),
            id: self.id.clone(),
            name: self.name.clone().unwrap_or_else(|| self.id.clone()),
            context_window: self.context_window(),
            max_output_tokens: self.max_output_tokens(),
            supports_tools: self.supports_tools(),
            supports_vision: self.supports_vision(),
            supports_pdf: self.supports_pdf(),
            off_peak: pricing,
            peak: pricing,
            effort_levels: Vec::new(),
            default_effort: None,
            source: format!("{}/models", base_url.trim_end_matches('/')),
            updated: String::new(),
            status: None,
            endpoints: Vec::new(),
        }
    }
}

/// Converts an OpenRouter `/models` list into catalog entries. Models without
/// tool support are omitted because the agent cannot drive them.
pub fn catalog_models(models: &[RemoteModel], base_url: &str) -> Vec<ModelInfo> {
    let mut out: Vec<ModelInfo> = models
        .iter()
        .filter(|model| model.supports_tools())
        .map(|model| model.to_model_info(base_url))
        .collect();
    out.sort_by(|a, b| a.id.cmp(&b.id));
    out
}

/// Parses a `GET /models` body. Missing or extra fields are tolerated.
pub fn parse_models(body: &str) -> Result<Vec<RemoteModel>, String> {
    let value: Value = serde_json::from_str(body).map_err(|error| error.to_string())?;
    let list = value
        .get("data")
        .and_then(Value::as_array)
        .ok_or_else(|| "response has no data array".to_string())?;
    let mut models = Vec::with_capacity(list.len());
    for entry in list {
        match serde_json::from_value::<RemoteModel>(entry.clone()) {
            Ok(model) => models.push(model),
            Err(_) => continue,
        }
    }
    Ok(models)
}

/// Fetches the catalog from an OpenRouter-compatible base URL.
pub async fn fetch_models(
    base_url: &str,
    api_key: Option<&str>,
) -> Result<Vec<RemoteModel>, String> {
    let url = format!("{}/models", base_url.trim_end_matches('/'));
    let client = reqwest::Client::builder()
        .user_agent(concat!("tcode/", env!("CARGO_PKG_VERSION")))
        .build()
        .map_err(|error| error.to_string())?;
    let mut request = client.get(&url);
    if let Some(key) = api_key {
        request = request.bearer_auth(key);
    }
    let response = request.send().await.map_err(|error| error.to_string())?;
    if !response.status().is_success() {
        return Err(format!(
            "{}: model catalog request failed",
            response.status()
        ));
    }
    let body = response.text().await.map_err(|error| error.to_string())?;
    parse_models(&body)
}

/// Renders the catalog grouped by vendor prefix (`vendor/model`).
pub fn render_catalog(models: &[RemoteModel]) -> String {
    if models.is_empty() {
        return "no models returned by the catalog\n".to_string();
    }
    let mut out = String::new();
    out.push_str(&format!("openrouter models: {}\n", models.len()));
    for model in models {
        let context = model
            .context_length
            .map(|tokens| {
                if tokens >= 1_000 {
                    format!("{}K", tokens / 1_000)
                } else {
                    tokens.to_string()
                }
            })
            .unwrap_or_else(|| "?".to_string());
        let input =
            RemoteModel::price_per_million(model.pricing.as_ref().and_then(|p| p.prompt.as_ref()));
        let output = RemoteModel::price_per_million(
            model.pricing.as_ref().and_then(|p| p.completion.as_ref()),
        );
        let price = match (input, output) {
            (Some(input), Some(output)) => format!("in ${input:.2} / out ${output:.2} per 1M"),
            _ => "price not reported".to_string(),
        };
        out.push_str(&format!(
            "{}  ({})\n",
            model.id,
            model.name.clone().unwrap_or_default()
        ));
        out.push_str(&format!(
            "  context {context} · tools {} · vision {} · {price}\n",
            if model.supports_tools() { "yes" } else { "no" },
            if model.supports_vision() { "yes" } else { "no" }
        ));
    }
    out.push_str("Source: GET /models. Actual per-turn cost comes from usage.cost.\n");
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const BODY: &str = r#"{
      "data": [
        {
          "id": "anthropic/claude-sonnet-4.5",
          "name": "Claude Sonnet 4.5",
          "context_length": 200000,
          "pricing": {"prompt": "0.000003", "completion": "0.000015", "request": "0"},
          "architecture": {"input_modalities": ["text", "image"]},
          "supported_parameters": ["tools", "tool_choice", "temperature"]
        },
        {"id": "meta-llama/llama-4-70b", "supported_parameters": ["temperature"]},
        {"broken": true}
      ]
    }"#;

    #[test]
    fn parses_models_and_skips_invalid_entries() {
        let models = parse_models(BODY).unwrap();
        assert_eq!(models.len(), 2);
        assert_eq!(models[0].id, "anthropic/claude-sonnet-4.5");
        assert!(models[0].supports_tools());
        assert!(models[0].supports_vision());
        assert!(!models[1].supports_tools());
        assert!(!models[1].supports_vision());
    }

    #[test]
    fn renders_context_and_price() {
        let models = parse_models(BODY).unwrap();
        let text = render_catalog(&models);
        assert!(text.contains("anthropic/claude-sonnet-4.5"));
        assert!(text.contains("context 200K"));
        assert!(text.contains("in $3.00 / out $15.00 per 1M"));
    }

    #[test]
    fn rejects_body_without_data() {
        assert!(parse_models("{}").is_err());
    }

    #[test]
    fn converts_remote_models_into_catalog_entries() {
        let body = r#"{
          "data": [
            {
              "id": "deepseek/deepseek-v4.1-flash-1214",
              "name": "DeepSeek V4.1 Flash",
              "context_length": 1048576,
              "pricing": {
                "prompt": "0.000000018",
                "completion": "0.0000003",
                "input_cache_read": "0.0000000045"
              },
              "top_provider": {"max_completion_tokens": 943718},
              "architecture": {"input_modalities": ["text", "image", "file"]},
              "supported_parameters": ["tools", "tool_choice"]
            },
            {
              "id": "vendor/no-tools",
              "supported_parameters": ["temperature"]
            }
          ]
        }"#;
        let remote = parse_models(body).unwrap();
        let models = catalog_models(&remote, "https://openrouter.ai/api/v1");
        assert_eq!(models.len(), 1);
        let model = &models[0];
        assert_eq!(model.provider, "openrouter");
        assert_eq!(model.id, "deepseek/deepseek-v4.1-flash-1214");
        assert_eq!(model.context_window, 1_048_576);
        assert_eq!(model.max_output_tokens, 943_718);
        assert!(model.supports_tools);
        assert!(model.supports_vision);
        assert!(model.supports_pdf);
        assert!((model.off_peak.input - 0.018).abs() < 1e-9);
        assert!((model.off_peak.cached_input - 0.0045).abs() < 1e-9);
        assert!((model.off_peak.output - 0.3).abs() < 1e-9);
        assert_eq!(model.source, "https://openrouter.ai/api/v1/models");
    }
}
