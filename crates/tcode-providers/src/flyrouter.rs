//! FlyRouter support.
//!
//! One key and base URL serve Chat Completions, Responses and Anthropic
//! Messages. The gateway documents Messages for Claude (the only wire with
//! `cache_control`), Responses for GPT models only, and Chat Completions for
//! everything else. The endpoint types its lists report are informational, so
//! the wire follows the model family instead.

use std::collections::BTreeMap;

use async_trait::async_trait;
use futures_util::stream::BoxStream;
use serde::Deserialize;
use serde_json::Value;
use tcode_core::{
    find_model, CompletionRequest, ModelInfo, ModelPricing, Provider, ProviderError, ProviderEvent,
};
use tokio_util::sync::CancellationToken;

use crate::gateway::{prepare_request, Wire};
use crate::{AnthropicProvider, OpenAiProvider, OpenAiResponsesProvider};

pub const PROVIDER_ID: &str = "flyrouter";
/// Billing group of a key created without choosing one.
const DEFAULT_GROUP: &str = "default";
/// USD per 1M tokens for a `model_ratio` of 1.
const RATIO_UNIT_USD: f64 = 2.0;
const DEEPSEEK_PREFIX: &str = "deepseek-";
/// Other families whose native Chat API carries `reasoning_content` in history.
const REASONING_REPLAY_PREFIXES: [&str; 4] = ["glm-", "kimi-", "minimax-", "qwen"];

fn select_wire(model: &str) -> Wire {
    if model.starts_with("claude-") {
        Wire::Messages
    } else if model.starts_with("gpt-") {
        Wire::Responses
    } else {
        Wire::Chat
    }
}

pub struct FlyRouterProvider {
    chat: OpenAiProvider,
    responses: OpenAiResponsesProvider,
    messages: AnthropicProvider,
}

impl FlyRouterProvider {
    pub fn new(base_url: &str, api_key: &str) -> Result<Self, ProviderError> {
        Ok(Self {
            chat: OpenAiProvider::new(base_url, api_key)?.with_provider_kind(PROVIDER_ID),
            responses: OpenAiResponsesProvider::new(base_url, api_key)?
                .with_native_effort(true)
                .with_catalog_replay(PROVIDER_ID),
            messages: AnthropicProvider::new(base_url, api_key)?.with_bearer_auth(true),
        })
    }

    fn chat_for(&self, model: &str) -> OpenAiProvider {
        self.chat
            .clone()
            .with_thinking_controls(model.starts_with(DEEPSEEK_PREFIX))
            .with_reasoning_replay(
                REASONING_REPLAY_PREFIXES
                    .iter()
                    .any(|prefix| model.starts_with(prefix)),
            )
    }
}

#[async_trait]
impl Provider for FlyRouterProvider {
    fn name(&self) -> &str {
        PROVIDER_ID
    }

    async fn stream(
        &self,
        mut request: CompletionRequest,
        cancel: CancellationToken,
    ) -> Result<BoxStream<'static, Result<ProviderEvent, ProviderError>>, ProviderError> {
        match select_wire(&request.model) {
            Wire::Chat => self.chat_for(&request.model).stream(request, cancel).await,
            Wire::Responses => {
                let info = find_model(PROVIDER_ID, &request.model);
                prepare_request(&mut request, Wire::Responses, info.as_ref());
                self.responses.stream(request, cancel).await
            }
            Wire::Messages => self.messages.stream(request, cancel).await,
        }
    }
}

/// `GET /api/pricing`: every public model with its billing rule. The same ids
/// are in `/v1/models`, which carries neither prices nor a media marker.
#[derive(Debug, Deserialize)]
struct PricingBody {
    data: Vec<Value>,
    #[serde(default)]
    group_ratio: BTreeMap<String, f64>,
}

#[derive(Debug, Deserialize)]
struct PricedModel {
    model_name: String,
    #[serde(default)]
    model_ratio: f64,
    #[serde(default)]
    completion_ratio: f64,
    #[serde(default)]
    cache_ratio: Option<f64>,
    #[serde(default)]
    billing_expr: Option<String>,
    #[serde(default)]
    billing_group_expr: BTreeMap<String, String>,
    /// Present on image and video models only.
    #[serde(default)]
    billing_usage_schema: Option<Value>,
    #[serde(default)]
    supported_endpoint_types: Vec<String>,
}

impl PricedModel {
    fn is_text_model(&self) -> bool {
        self.billing_usage_schema.is_none()
            && !self
                .supported_endpoint_types
                .iter()
                .any(|kind| kind == "image-generation")
    }

    fn pricing(&self, group_ratio: f64) -> ModelPricing {
        let expression = self
            .billing_group_expr
            .get(DEFAULT_GROUP)
            .or(self.billing_expr.as_ref());
        // Ratios are placeholders for some expression-billed models.
        if let Some(pricing) = expression.and_then(|text| first_tier_pricing(text)) {
            return pricing.scaled(group_ratio);
        }
        let input = self.model_ratio * RATIO_UNIT_USD;
        ModelPricing {
            input,
            cached_input: input * self.cache_ratio.unwrap_or(1.0),
            output: input * self.completion_ratio,
        }
        .scaled(group_ratio)
    }

    fn into_model_info(
        self,
        base_url: &str,
        group_ratio: f64,
        upstream: Option<&ModelInfo>,
    ) -> ModelInfo {
        let pricing = self.pricing(group_ratio);
        let native_wire = select_wire(&self.model_name) != Wire::Chat;
        ModelInfo {
            provider: PROVIDER_ID.to_string(),
            name: upstream.map_or_else(|| self.model_name.clone(), |info| info.name.clone()),
            context_window: upstream.map_or(0, |info| info.context_window),
            max_output_tokens: upstream.map_or(0, |info| info.max_output_tokens),
            supports_tools: upstream.is_none_or(|info| info.supports_tools),
            supports_vision: upstream.is_some_and(|info| info.supports_vision),
            // Document input is not documented for the Chat wire.
            supports_pdf: native_wire && upstream.is_some_and(|info| info.supports_pdf),
            off_peak: pricing,
            peak: pricing,
            effort_levels: upstream.map_or_else(Vec::new, |info| info.effort_levels.clone()),
            default_effort: upstream.and_then(|info| info.default_effort.clone()),
            source: pricing_url(base_url),
            updated: String::new(),
            status: None,
            id: self.model_name,
            ..ModelInfo::default()
        }
    }
}

/// Reads the first tier of a billing expression such as
/// `len <= 272000 ? tier("standard", p * 0.288 + c * 1.44 + cr * 0.0144) : ...`.
/// `p`, `c` and `cr` are USD per 1M input, output and cache-read tokens.
fn first_tier_pricing(expression: &str) -> Option<ModelPricing> {
    let (_, tier) = expression.split_once("tier(")?;
    let (_, terms) = tier.split_once(',')?;
    let (terms, _) = terms.split_once(')')?;
    let rate = |name: &str| {
        terms.split('+').find_map(|term| {
            let (variable, rate) = term.split_once('*')?;
            (variable.trim() == name).then(|| rate.trim().parse::<f64>().ok())?
        })
    };
    let input = rate("p")?;
    Some(ModelPricing {
        input,
        cached_input: rate("cr").unwrap_or(input),
        output: rate("c")?,
    })
}

/// The pricing API sits next to the versioned model API, not under it.
pub(crate) fn pricing_url(base_url: &str) -> String {
    let base = base_url.trim_end_matches('/');
    format!("{}/api/pricing", base.strip_suffix("/v1").unwrap_or(base))
}

/// Parses `GET /api/pricing` into catalog entries for text models. The gateway
/// keeps vendor model ids, so limits and capabilities come from the first
/// `reference` entry with the same id.
pub(crate) fn catalog_models(
    body: &[u8],
    base_url: &str,
    reference: &[ModelInfo],
) -> Result<Vec<ModelInfo>, String> {
    let body: PricingBody =
        serde_json::from_slice(body).map_err(|error| format!("invalid JSON: {error}"))?;
    let group_ratio = body.group_ratio.get(DEFAULT_GROUP).copied().unwrap_or(1.0);
    let mut models: Vec<ModelInfo> = body
        .data
        .iter()
        .filter_map(|entry| PricedModel::deserialize(entry).ok())
        .filter(PricedModel::is_text_model)
        .map(|model| {
            let upstream = reference
                .iter()
                .find(|info| info.id.eq_ignore_ascii_case(&model.model_name));
            model.into_model_info(base_url, group_ratio, upstream)
        })
        .filter(|model| model.supports_tools)
        .collect();
    models.sort_by(|a, b| a.id.cmp(&b.id));
    Ok(models)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gateway::tests::{request, serve_once};
    use serde_json::json;
    use std::sync::Arc;
    use tcode_core::{ContentBlock, Message, StopReason, Usage, VARIANT_OFF};

    const CHAT_SSE: &str = "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"ok\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n";

    async fn round_trip(request: CompletionRequest, sse: &'static str) -> (String, Value) {
        let build = |base_url: &str| FlyRouterProvider::new(base_url, "sk-fly").unwrap();
        let (head, body, _) = serve_once(build, request, sse).await;
        assert!(head.contains("authorization: bearer sk-fly"), "{head}");
        assert!(!head.contains("x-api-key"), "{head}");
        (head, body)
    }

    #[tokio::test]
    async fn wire_follows_the_model_family() {
        let (head, body) = round_trip(
            request("claude-opus-5-6"),
            "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"}}\n\ndata: {\"type\":\"message_stop\"}\n\n",
        )
        .await;
        assert!(head.starts_with("post /v1/messages "), "{head}");
        assert_eq!(body["system"][0]["cache_control"]["type"], "ephemeral");
        assert_eq!(body["thinking"]["type"], "adaptive");

        let (head, body) = round_trip(
            request("gpt-6.2-sol"),
            "data: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\"}}\n\n",
        )
        .await;
        assert!(head.starts_with("post /v1/responses "), "{head}");
        assert_eq!(body["prompt_cache_key"], "tcode-session");
        assert_eq!(body["reasoning"]["effort"], "max");

        let (head, body) = round_trip(request("grok-4.7"), CHAT_SSE).await;
        assert!(head.starts_with("post /v1/chat/completions "), "{head}");
        assert_eq!(body["max_tokens"], 64);
        assert_eq!(body["stream_options"]["include_usage"], true);
        assert!(body.get("thinking").is_none());
    }

    #[tokio::test]
    async fn chat_history_keeps_reasoning_for_families_that_expect_it() {
        let send = |model: &str, effort: &str| {
            let mut request = request(model);
            request.reasoning_effort = Some(effort.to_string());
            request.messages = vec![
                Message::user("hi"),
                Message::assistant_blocks(
                    vec![
                        ContentBlock::Reasoning(Arc::from("plan")),
                        ContentBlock::Text(Arc::from("done")),
                    ],
                    Usage::default(),
                    StopReason::Stop,
                ),
                Message::user("next"),
            ];
            round_trip(request, CHAT_SSE)
        };
        let (_, body) = send("deepseek-v4.1-flash-1214-free", "high").await;
        assert_eq!(body["thinking"]["type"], "enabled");
        assert_eq!(body["messages"][2]["reasoning_content"], "plan");
        let (_, body) = send("deepseek-v4.1-flash-1214", VARIANT_OFF).await;
        assert_eq!(body["thinking"]["type"], "disabled");
        assert!(body["messages"][2].get("reasoning_content").is_none());
        // Without a toggle these keep thinking at `off`, so replay stays on.
        let (_, body) = send("kimi-k3.1-pro", VARIANT_OFF).await;
        assert!(body.get("thinking").is_none());
        assert_eq!(body["messages"][2]["reasoning_content"], "plan");
        let (_, body) = send("grok-4.7", "high").await;
        assert!(body["messages"][2].get("reasoning_content").is_none());
    }

    #[test]
    fn catalog_prices_text_models_and_borrows_vendor_metadata() {
        let body = json!({
            "group_ratio": {"default": 1.25, "claude_max": 9},
            "data": [
                {"model_name": "gpt-6.2-sol", "model_ratio": 37.5, "completion_ratio": 1,
                 "billing_expr": "len <= 272000 ? tier(\"standard\", p * 0.288 + c * 1.44 + cr * 0.0144 + cc * 0.36) : tier(\"long_context\", p * 0.576 + c * 2.16)"},
                {"model_name": "claude-fable-5-2", "billing_expr": "tier(\"base\", p * 1 + c * 5)",
                 "billing_group_expr": {"default": "tier(\"base\", p * 2 + c * 10 + cr * 0.2)"}},
                {"model_name": "deepseek-v4.1-flash-1214", "model_ratio": 0.048,
                 "completion_ratio": 4, "cache_ratio": 0.02},
                {"model_name": "minimax-m3", "model_ratio": 1, "completion_ratio": 2},
                {"model_name": "wan3.0-video", "billing_usage_schema": {}},
                {"model_name": "gpt-image-2", "supported_endpoint_types": ["image-generation"]},
                {"broken": true}
            ]
        });
        let reference = [
            ModelInfo {
                id: "MiniMax-M3".to_string(),
                name: "MiniMax-M3".to_string(),
                context_window: 1_000_000,
                supports_tools: true,
                supports_vision: true,
                supports_pdf: true,
                effort_levels: vec!["low".to_string()],
                status: Some("deprecated".to_string()),
                ..ModelInfo::default()
            },
            ModelInfo {
                id: "minimax-m3".to_string(),
                context_window: 1,
                ..ModelInfo::default()
            },
        ];
        let models = catalog_models(
            body.to_string().as_bytes(),
            "https://api.flyrouter.ai/v1/",
            &reference,
        )
        .unwrap();
        let ids: Vec<&str> = models.iter().map(|model| model.id.as_str()).collect();
        assert_eq!(
            ids,
            [
                "claude-fable-5-2",
                "deepseek-v4.1-flash-1214",
                "gpt-6.2-sol",
                "minimax-m3"
            ]
        );
        let assert_price = |index: usize, input: f64, cached: f64, output: f64| {
            let price = models[index].off_peak;
            for (actual, expected) in [
                (price.input, input),
                (price.cached_input, cached),
                (price.output, output),
            ] {
                assert!((actual - expected).abs() < 1e-9, "{index}: {price:?}");
            }
        };
        assert_price(0, 2.5, 0.25, 12.5);
        assert_price(1, 0.12, 0.0024, 0.48);
        assert_price(2, 0.36, 0.018, 1.8);
        assert_price(3, 2.5, 2.5, 5.0);
        let minimax = &models[3];
        assert_eq!(minimax.name, "MiniMax-M3");
        assert_eq!(minimax.context_window, 1_000_000);
        assert_eq!(minimax.effort_levels, ["low"]);
        assert!(minimax.supports_vision && !minimax.supports_pdf);
        assert_eq!(minimax.status, None);
        assert_eq!(minimax.source, "https://api.flyrouter.ai/api/pricing");
    }
}
