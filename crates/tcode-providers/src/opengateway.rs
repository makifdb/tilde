//! OpenGateway support.
//!
//! One key and base URL serve Chat Completions, Responses and Anthropic
//! Messages, but each model only accepts the endpoints its catalog entry lists
//! (recent GPT models are Responses-only, Grok and Qwen are Chat-only). The
//! provider therefore picks the wire per request and prefers the creator's
//! native one: Messages keeps explicit `cache_control` breakpoints for Claude,
//! and Responses keeps `prompt_cache_key` for OpenAI models.

use async_trait::async_trait;
use futures_util::stream::BoxStream;
use serde::Deserialize;
use serde_json::Value;
use tcode_core::{
    find_model, CompletionRequest, ModelInfo, ModelPricing, Provider, ProviderError, ProviderEvent,
    VARIANT_OFF,
};
use tokio_util::sync::CancellationToken;

use crate::openrouter::{RemoteModel, RemotePricing};
use crate::{AnthropicProvider, OpenAiProvider, OpenAiResponsesProvider};

pub const PROVIDER_ID: &str = "opengateway";
/// Groups a session's requests in the gateway's usage records.
const SESSION_HEADER: &str = "x-opengateway-session-id";
const EFFORT_NONE: &str = "none";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Wire {
    Chat,
    Responses,
    Messages,
}

impl Wire {
    /// Value used in the catalog's `endpoints` list.
    fn endpoint(self) -> &'static str {
        match self {
            Self::Chat => "chat_completions",
            Self::Responses => "responses",
            Self::Messages => "messages",
        }
    }
}

/// Picks the most native wire the model supports. Without catalog endpoints
/// (offline or unlisted model) the creator's preferred wire is assumed.
fn select_wire(model: &str, endpoints: &[String]) -> Wire {
    let preferred = match model.split('/').next() {
        Some("anthropic") => [Wire::Messages, Wire::Chat, Wire::Responses],
        Some("openai") => [Wire::Responses, Wire::Chat, Wire::Messages],
        _ => [Wire::Chat, Wire::Responses, Wire::Messages],
    };
    preferred
        .into_iter()
        .find(|wire| endpoints.iter().any(|name| name == wire.endpoint()))
        .unwrap_or(preferred[0])
}

/// Adapts request fields whose meaning depends on the model and wire.
pub(crate) fn prepare_request(
    request: &mut CompletionRequest,
    wire: Wire,
    info: Option<&ModelInfo>,
) {
    if request.reasoning_effort.as_deref() == Some(VARIANT_OFF) {
        // Omitting the effort leaves models that reason by default thinking.
        let accepts_none = info.is_some_and(|info| {
            info.effort_levels.iter().any(|level| level == EFFORT_NONE)
                || (wire == Wire::Chat && info.default_effort.is_some())
        });
        if accepts_none && wire != Wire::Messages {
            request.reasoning_effort = Some(EFFORT_NONE.to_string());
        }
    }
    // OpenAI reasoning models do not take sampling parameters.
    if wire == Wire::Responses && info.is_none_or(|info| !info.effort_levels.is_empty()) {
        request.temperature = None;
    }
}

pub struct OpenGatewayProvider {
    chat: OpenAiProvider,
    responses: OpenAiResponsesProvider,
    messages: AnthropicProvider,
}

impl OpenGatewayProvider {
    pub fn new(base_url: &str, api_key: &str) -> Result<Self, ProviderError> {
        Ok(Self {
            chat: OpenAiProvider::new(base_url, api_key)?
                .with_provider_kind(PROVIDER_ID)
                .with_max_completion_tokens(true)
                .with_session_header(SESSION_HEADER),
            responses: OpenAiResponsesProvider::new(base_url, api_key)?
                .with_native_effort(true)
                .with_session_header(SESSION_HEADER),
            messages: AnthropicProvider::new(base_url, api_key)?
                .with_bearer_auth(true)
                .with_session_header(SESSION_HEADER),
        })
    }
}

#[async_trait]
impl Provider for OpenGatewayProvider {
    fn name(&self) -> &str {
        PROVIDER_ID
    }

    async fn stream(
        &self,
        mut request: CompletionRequest,
        cancel: CancellationToken,
    ) -> Result<BoxStream<'static, Result<ProviderEvent, ProviderError>>, ProviderError> {
        let info = find_model(PROVIDER_ID, &request.model);
        let endpoints = info.as_ref().map_or(&[][..], |info| &info.endpoints);
        let wire = select_wire(&request.model, endpoints);
        prepare_request(&mut request, wire, info.as_ref());
        match wire {
            Wire::Chat => self.chat.stream(request, cancel).await,
            Wire::Responses => self.responses.stream(request, cancel).await,
            Wire::Messages => self.messages.stream(request, cancel).await,
        }
    }
}

#[derive(Debug, Deserialize)]
struct GatewayModel {
    id: String,
    #[serde(default)]
    status: Option<String>,
    #[serde(default)]
    endpoints: Vec<String>,
    #[serde(default)]
    modalities: GatewayModalities,
    #[serde(default)]
    context_window: Option<u64>,
    #[serde(default)]
    max_output_tokens: Option<u64>,
    #[serde(default)]
    pricing: Option<RemotePricing>,
    #[serde(default)]
    reasoning: Option<GatewayReasoning>,
}

#[derive(Debug, Default, Deserialize)]
struct GatewayModalities {
    #[serde(default)]
    input: Vec<String>,
    #[serde(default)]
    output: Vec<String>,
}

#[derive(Debug, Deserialize)]
struct GatewayReasoning {
    #[serde(default)]
    supported_efforts: Option<Vec<String>>,
    #[serde(default)]
    default_effort: Option<String>,
}

impl GatewayModel {
    fn is_agent_model(&self) -> bool {
        self.status.as_deref() != Some("retired")
            && self.modalities.output.iter().any(|mode| mode == "text")
            && [Wire::Chat, Wire::Responses, Wire::Messages]
                .iter()
                .any(|wire| self.endpoints.iter().any(|name| name == wire.endpoint()))
    }

    fn into_model_info(self, base_url: &str, upstream: Option<&ModelInfo>) -> ModelInfo {
        let price = |pick: fn(&RemotePricing) -> Option<&String>| {
            RemoteModel::price_per_million(self.pricing.as_ref().and_then(pick))
        };
        let input = price(|pricing| pricing.prompt.as_ref()).unwrap_or(0.0);
        // The gateway already reports the price of the active schedule, so both
        // local tiers carry it.
        let pricing = ModelPricing {
            input,
            cached_input: price(|pricing| pricing.input_cache_read.as_ref()).unwrap_or(input),
            output: price(|pricing| pricing.completion.as_ref()).unwrap_or(0.0),
        };
        let (effort_levels, default_effort) = effort_levels(self.reasoning.as_ref(), upstream);
        let native_wire = select_wire(&self.id, &self.endpoints) != Wire::Chat;
        ModelInfo {
            provider: PROVIDER_ID.to_string(),
            name: upstream.map_or_else(|| self.id.clone(), |info| info.name.clone()),
            context_window: self.context_window.unwrap_or(0),
            max_output_tokens: self
                .max_output_tokens
                .or_else(|| upstream.map(|info| info.max_output_tokens))
                .unwrap_or(0),
            // The catalog has no tool flag; the documented endpoints accept tools.
            supports_tools: upstream.is_none_or(|info| info.supports_tools),
            supports_vision: self.modalities.input.iter().any(|mode| mode == "image"),
            // Not reported either, so documents stay on for native wires only.
            supports_pdf: native_wire && upstream.is_some_and(|info| info.supports_pdf),
            off_peak: pricing,
            peak: pricing,
            effort_levels,
            default_effort,
            source: format!("{}/models", base_url.trim_end_matches('/')),
            updated: String::new(),
            status: self.status.filter(|status| status != "active"),
            endpoints: self.endpoints,
            id: self.id,
        }
    }
}

/// Gateway metadata wins, then the creator's own catalog entry. A reasoning
/// model without a level list gets the common documented labels.
fn effort_levels(
    reasoning: Option<&GatewayReasoning>,
    upstream: Option<&ModelInfo>,
) -> (Vec<String>, Option<String>) {
    let default = reasoning
        .and_then(|reasoning| reasoning.default_effort.clone())
        .or_else(|| upstream.and_then(|info| info.default_effort.clone()));
    if let Some(levels) = reasoning.and_then(|reasoning| reasoning.supported_efforts.clone()) {
        return (levels, default);
    }
    if let Some(info) = upstream.filter(|info| !info.effort_levels.is_empty()) {
        return (info.effort_levels.clone(), default);
    }
    if reasoning.is_none() {
        return (Vec::new(), None);
    }
    let mut levels = ["low", "medium", "high"].map(str::to_string).to_vec();
    if let Some(default) = default.as_ref().filter(|level| !levels.contains(level)) {
        levels.push(default.clone());
    }
    (levels, default)
}

/// Parses `GET /models` into catalog entries, keeping only models the agent can
/// drive. `reference` supplies upstream metadata the gateway does not report.
pub(crate) fn catalog_models(
    body: &[u8],
    base_url: &str,
    reference: &[ModelInfo],
) -> Result<Vec<ModelInfo>, String> {
    let value: Value =
        serde_json::from_slice(body).map_err(|error| format!("invalid JSON: {error}"))?;
    let list = value
        .get("data")
        .and_then(Value::as_array)
        .ok_or_else(|| "response has no data array".to_string())?;
    let mut models: Vec<ModelInfo> = list
        .iter()
        .filter_map(|entry| GatewayModel::deserialize(entry).ok())
        .filter(GatewayModel::is_agent_model)
        .map(|model| {
            let upstream = model.id.split_once('/').and_then(|(creator, id)| {
                let provider = if creator == "google" {
                    "gemini"
                } else {
                    creator
                };
                reference
                    .iter()
                    .find(|info| info.provider == provider && info.id == id)
            });
            model.into_model_info(base_url, upstream)
        })
        .filter(|model| model.supports_tools)
        .collect();
    models.sort_by(|a, b| a.id.cmp(&b.id));
    Ok(models)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use futures_util::stream::StreamExt;
    use serde_json::json;
    use std::io::{Read as _, Write as _};
    use std::net::TcpListener;
    use tcode_core::{Message, Usage};

    fn names(endpoints: &[&str]) -> Vec<String> {
        endpoints.iter().map(|name| name.to_string()).collect()
    }

    #[test]
    fn wire_follows_catalog_endpoints_then_creator() {
        let all = names(&["chat_completions", "messages", "responses"]);
        assert_eq!(select_wire("anthropic/claude", &all), Wire::Messages);
        assert_eq!(select_wire("openai/gpt", &all), Wire::Responses);
        assert_eq!(select_wire("deepseek/flash", &all), Wire::Chat);
        assert_eq!(
            select_wire("openai/gpt-4", &names(&["chat_completions"])),
            Wire::Chat
        );
        assert_eq!(
            select_wire("vendor/new", &names(&["responses"])),
            Wire::Responses
        );
        assert_eq!(select_wire("anthropic/claude", &[]), Wire::Messages);
        assert_eq!(select_wire("openai/gpt", &[]), Wire::Responses);
        assert_eq!(select_wire("x-ai/grok", &[]), Wire::Chat);
    }

    #[test]
    fn off_maps_to_none_only_where_it_disables_reasoning() {
        let off = |wire, info: Option<&ModelInfo>| {
            let mut request = CompletionRequest {
                reasoning_effort: Some(VARIANT_OFF.to_string()),
                temperature: Some(0.0),
                ..CompletionRequest::default()
            };
            prepare_request(&mut request, wire, info);
            (request.reasoning_effort.unwrap(), request.temperature)
        };
        let default_on = ModelInfo {
            effort_levels: names(&["low", "high"]),
            default_effort: Some("high".to_string()),
            ..ModelInfo::default()
        };
        let with_none = ModelInfo {
            effort_levels: names(&["none", "low"]),
            ..ModelInfo::default()
        };
        assert_eq!(
            off(Wire::Chat, Some(&default_on)),
            ("none".to_string(), Some(0.0))
        );
        assert_eq!(
            off(Wire::Responses, Some(&with_none)),
            ("none".to_string(), None)
        );
        assert_eq!(
            off(Wire::Responses, Some(&default_on)),
            ("off".to_string(), None)
        );
        assert_eq!(off(Wire::Messages, Some(&default_on)).0, "off");
        assert_eq!(off(Wire::Chat, None), ("off".to_string(), Some(0.0)));
        assert_eq!(
            off(Wire::Responses, Some(&ModelInfo::default())).1,
            Some(0.0)
        );
    }

    #[test]
    fn catalog_keeps_agent_models_and_fills_upstream_metadata() {
        let entry = |id: &str, status: &str, endpoints: &[&str], output: &str| {
            json!({
                "id": id, "status": status, "endpoints": endpoints,
                "modalities": {"input": ["text", "image"], "output": [output]},
                "context_window": 1000000,
                "pricing": {
                    "prompt": "0.000004", "completion": "0.00002",
                    "input_cache_read": "0.0000002"
                }
            })
        };
        let mut hosted = entry(
            "deepseek/flash-ultrafast",
            "active",
            &["chat_completions"],
            "text",
        );
        hosted["max_output_tokens"] = json!(131072);
        hosted["reasoning"] = json!({"supported_efforts": null, "default_effort": "max"});
        let body = json!({"data": [
            entry("anthropic/claude-opus-5-6", "active", &["chat_completions", "messages"], "text"),
            entry("openai/old", "retired", &["responses"], "text"),
            entry("openai/legacy", "deprecated", &["chat_completions"], "text"),
            entry("openai/image", "active", &["images_generations"], "image"),
            {"broken": true},
            hosted,
        ]});
        let reference = [ModelInfo {
            provider: "anthropic".to_string(),
            id: "claude-opus-5-6".to_string(),
            name: "Claude Opus 5.6".to_string(),
            max_output_tokens: 128_000,
            supports_tools: true,
            supports_pdf: true,
            effort_levels: names(&["low", "high"]),
            default_effort: Some("medium".to_string()),
            ..ModelInfo::default()
        }];
        let models = catalog_models(
            body.to_string().as_bytes(),
            "https://apis.opengateway.ai/v1/",
            &reference,
        )
        .unwrap();
        let ids: Vec<&str> = models.iter().map(|model| model.id.as_str()).collect();
        assert_eq!(
            ids,
            [
                "anthropic/claude-opus-5-6",
                "deepseek/flash-ultrafast",
                "openai/legacy"
            ]
        );
        let claude = &models[0];
        assert_eq!(claude.name, "Claude Opus 5.6");
        assert_eq!(claude.max_output_tokens, 128_000);
        assert_eq!(claude.effort_levels, ["low", "high"]);
        assert!(claude.supports_pdf && claude.supports_vision);
        assert_eq!(claude.status, None);
        assert!((claude.off_peak.input - 4.0).abs() < 1e-9);
        assert!((claude.peak.cached_input - 0.2).abs() < 1e-9);
        assert_eq!(claude.source, "https://apis.opengateway.ai/v1/models");
        assert_eq!(models[1].effort_levels, ["low", "medium", "high", "max"]);
        assert_eq!(models[1].default_effort.as_deref(), Some("max"));
        assert!(models[2].deprecated());
        assert!(models[2].effort_levels.is_empty());
    }

    /// Serves one SSE response to the provider built for its base URL and returns
    /// the lowercased request head, the JSON body and the events.
    pub(crate) async fn serve_once<P: Provider>(
        build: impl FnOnce(&str) -> P,
        request: CompletionRequest,
        sse: &'static str,
    ) -> (String, Value, Vec<ProviderEvent>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (mut socket, _) = listener.accept().unwrap();
            let mut raw = Vec::new();
            let mut buffer = [0u8; 8192];
            loop {
                let read = socket.read(&mut buffer).unwrap();
                raw.extend_from_slice(&buffer[..read]);
                let text = String::from_utf8_lossy(&raw).to_string();
                if let Some((head, body)) = text.split_once("\r\n\r\n") {
                    let length = head
                        .lines()
                        .find_map(|line| {
                            line.to_lowercase()
                                .strip_prefix("content-length: ")
                                .and_then(|value| value.parse::<usize>().ok())
                        })
                        .unwrap_or(0);
                    if body.len() >= length || read == 0 {
                        break;
                    }
                }
            }
            write!(
                socket,
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{sse}",
                sse.len()
            )
            .unwrap();
            String::from_utf8(raw).unwrap()
        });
        let provider = build(&format!("http://{address}/v1"));
        let events = provider
            .stream(request, CancellationToken::new())
            .await
            .unwrap()
            .map(|event| event.unwrap())
            .collect()
            .await;
        let raw = server.join().unwrap();
        let (head, body) = raw.split_once("\r\n\r\n").unwrap();
        (
            head.to_lowercase(),
            serde_json::from_str(body).unwrap(),
            events,
        )
    }

    pub(crate) fn request(model: &str) -> CompletionRequest {
        CompletionRequest {
            model: model.to_string(),
            system: Some("sys".to_string()),
            messages: vec![Message::user("hi")],
            max_tokens: Some(64),
            reasoning_effort: Some("max".to_string()),
            prompt_cache_key: Some("tcode-session".to_string()),
            ..CompletionRequest::default()
        }
    }

    async fn round_trip(model: &str, sse: &'static str) -> (String, Value, Vec<ProviderEvent>) {
        let build = |base_url: &str| OpenGatewayProvider::new(base_url, "og-key").unwrap();
        serve_once(build, request(model), sse).await
    }

    fn usage(events: &[ProviderEvent]) -> Usage {
        events
            .iter()
            .find_map(|event| match event {
                ProviderEvent::Usage(usage) => Some(*usage),
                _ => None,
            })
            .expect("usage event")
    }

    fn assert_common_headers(head: &str, path: &str) {
        assert!(head.starts_with(&format!("post /v1/{path} ")), "{head}");
        assert!(head.contains("authorization: bearer og-key"), "{head}");
        assert!(
            head.contains("x-opengateway-session-id: tcode-session"),
            "{head}"
        );
        assert!(!head.contains("x-api-key"), "{head}");
    }

    #[tokio::test]
    async fn claude_uses_messages_with_cache_breakpoints_and_reported_cost() {
        let (head, body, events) = round_trip(
            "anthropic/claude-opus-5-6",
            "data: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":5,\"cache_read_input_tokens\":7,\"cache_creation_input_tokens\":3}}}\n\n\
             data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":2,\"cost\":0.25}}\n\n\
             data: {\"type\":\"message_stop\"}\n\n",
        )
        .await;
        assert_common_headers(&head, "messages");
        assert_eq!(body["system"][0]["cache_control"]["type"], "ephemeral");
        assert_eq!(body["thinking"]["type"], "adaptive");
        assert_eq!(body["output_config"]["effort"], "max");
        let usage = usage(&events);
        assert_eq!(
            (usage.input, usage.cache_read, usage.cache_write),
            (15, 7, 3)
        );
        assert_eq!(usage.cost_usd, Some(0.25));
    }

    #[tokio::test]
    async fn openai_models_use_responses_with_prompt_cache_key() {
        let (head, body, events) = round_trip(
            "openai/gpt-6.2-sol",
            "data: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\",\"usage\":{\"input_tokens\":12,\"output_tokens\":2,\"input_tokens_details\":{\"cached_tokens\":8},\"cost\":0.5}}}\n\n",
        )
        .await;
        assert_common_headers(&head, "responses");
        assert_eq!(body["prompt_cache_key"], "tcode-session");
        assert_eq!(body["reasoning"]["effort"], "max");
        let usage = usage(&events);
        assert_eq!(usage.cache_read, 8);
        assert_eq!(usage.cost_usd, Some(0.5));
    }

    #[tokio::test]
    async fn other_models_use_chat_completions() {
        let (head, body, events) = round_trip(
            "deepseek/deepseek-v4.1-flash-ultrafast",
            "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"ok\"},\"finish_reason\":\"stop\"}]}\n\n\
             data: {\"choices\":[],\"usage\":{\"prompt_tokens\":9,\"completion_tokens\":1,\"prompt_tokens_details\":{\"cached_tokens\":4},\"cost\":0.125}}\n\n\
             data: [DONE]\n\n",
        )
        .await;
        assert_common_headers(&head, "chat/completions");
        assert_eq!(body["max_completion_tokens"], 64);
        assert!(body.get("max_tokens").is_none());
        assert_eq!(body["stream_options"]["include_usage"], true);
        assert_eq!(body["reasoning_effort"], "max");
        let usage = usage(&events);
        assert_eq!(usage.cache_read, 4);
        assert_eq!(usage.cost_usd, Some(0.125));
    }
}
