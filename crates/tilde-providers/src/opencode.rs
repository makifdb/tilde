//! OpenCode support.
//!
//! One Console API key serves pay-as-you-go models and the Go subscription from
//! two base URLs. Go models carry a `go/` prefix in the catalog, so both plans
//! can sit in one list. Every API accepts every text model, but only the one a
//! model's catalog entry recommends avoids a translation at the gateway.

use std::time::{SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use futures_util::stream::BoxStream;
use serde::Deserialize;
use serde_json::Value;
use tilde_core::{
    find_model, CompletionRequest, ModelInfo, ModelPricing, Provider, ProviderError, ProviderEvent,
};
use tokio_util::sync::CancellationToken;

use crate::anthropic::MessageOptions;
use crate::gateway::{prepare_request, Wire};
use crate::{AnthropicProvider, OpenAiProvider, OpenAiResponsesProvider};

pub const PROVIDER_ID: &str = "opencode";
/// Routes a conversation and its prompt cache. Go rejects requests without it.
const SESSION_HEADER: &str = "x-opencode-session";
const GO_PREFIX: &str = "go/";
const DEEPSEEK_PREFIX: &str = "deepseek-";

/// Uses the catalog's wire, or the model family's for an unlisted model.
fn select_wire(model: &str, info: Option<&ModelInfo>) -> Wire {
    if let Some(endpoint) = info.and_then(|info| info.endpoints.first()) {
        return [Wire::Responses, Wire::Messages]
            .into_iter()
            .find(|wire| wire.endpoint() == endpoint)
            .unwrap_or(Wire::Chat);
    }
    if model.starts_with("claude-") {
        Wire::Messages
    } else if model.starts_with("gpt-") {
        Wire::Responses
    } else {
        Wire::Chat
    }
}

/// The wires of one plan.
struct Plan {
    chat: OpenAiProvider,
    responses: OpenAiResponsesProvider,
    messages: AnthropicProvider,
}

impl Plan {
    fn new(root: &str, api_key: &str) -> Result<Self, ProviderError> {
        let openai = format!("{root}/openai/v1");
        Ok(Self {
            chat: OpenAiProvider::new(&openai, api_key)?
                .with_provider_kind(PROVIDER_ID)
                .with_session_header(SESSION_HEADER),
            responses: OpenAiResponsesProvider::new(&openai, api_key)?
                .with_native_effort(true)
                .with_session_header(SESSION_HEADER),
            messages: AnthropicProvider::new(format!("{root}/anthropic/v1"), api_key)?
                .with_bearer_auth(true)
                .with_session_header(SESSION_HEADER),
        })
    }
}

pub struct OpenCodeProvider {
    balance: Plan,
    go: Plan,
    /// Session id for requests that carry none, such as command reviews.
    fallback_session: String,
}

impl OpenCodeProvider {
    pub fn new(base_url: &str, api_key: &str) -> Result<Self, ProviderError> {
        let root = base_url.trim_end_matches('/');
        let mut go = Plan::new(&format!("{root}/go"), api_key)?;
        go.chat = go.chat.with_model_prefix(GO_PREFIX);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        Ok(Self {
            balance: Plan::new(root, api_key)?,
            go,
            fallback_session: format!("tilde-{}-{nanos}", std::process::id()),
        })
    }

    async fn stream_with(
        &self,
        mut request: CompletionRequest,
        info: Option<ModelInfo>,
        cancel: CancellationToken,
    ) -> Result<BoxStream<'static, Result<ProviderEvent, ProviderError>>, ProviderError> {
        request
            .prompt_cache_key
            .get_or_insert_with(|| self.fallback_session.clone());
        let (plan, model) = match request.model.strip_prefix(GO_PREFIX) {
            Some(model) => (&self.go, model.to_string()),
            None => (&self.balance, request.model.clone()),
        };
        // Effort lists are complete here, so a default does not imply `none`.
        let info = info.map(|info| ModelInfo {
            default_effort: None,
            ..info
        });
        let wire = select_wire(&model, info.as_ref());
        prepare_request(&mut request, wire, info.as_ref());
        if info.as_ref().is_some_and(|info| info.fixed_sampling) {
            request.temperature = None;
        }
        match wire {
            // Keeps the prefixed id for the catalog's attachment checks.
            Wire::Chat => {
                plan.chat
                    .clone()
                    .with_thinking_controls(model.starts_with(DEEPSEEK_PREFIX))
                    .with_reasoning_replay(
                        !model.starts_with(DEEPSEEK_PREFIX)
                            && info.is_some_and(|info| info.replays_reasoning),
                    )
                    .stream(request, cancel)
                    .await
            }
            Wire::Responses => {
                request.model = model;
                // Models without reasoning reject the encrypted content option.
                let reasons = info.is_some_and(|info| !info.effort_levels.is_empty());
                plan.responses
                    .clone()
                    .with_reasoning_replay(reasons)
                    .with_reasoning_summary(reasons)
                    .stream(request, cancel)
                    .await
            }
            Wire::Messages => {
                request.model = model;
                let options = MessageOptions {
                    explicit_off: info.as_ref().is_some_and(|info| info.thinking_toggle),
                    // Budget-only Qwen models list none of the native levels.
                    native_effort: request.model.starts_with("qwen")
                        && info.is_some_and(|info| {
                            info.effort_levels.iter().any(|level| level == "xhigh")
                        }),
                };
                plan.messages
                    .clone()
                    .with_options(options)
                    .stream(request, cancel)
                    .await
            }
        }
    }
}

#[async_trait]
impl Provider for OpenCodeProvider {
    fn name(&self) -> &str {
        PROVIDER_ID
    }

    async fn stream(
        &self,
        request: CompletionRequest,
        cancel: CancellationToken,
    ) -> Result<BoxStream<'static, Result<ProviderEvent, ProviderError>>, ProviderError> {
        let info = find_model(PROVIDER_ID, &request.model);
        self.stream_with(request, info, cancel).await
    }
}

#[derive(Debug, Deserialize)]
struct GoUsage {
    usage: GoMeters,
}

#[derive(Debug, Deserialize)]
struct GoMeters {
    rolling: GoMeter,
    weekly: GoMeter,
    monthly: GoMeter,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct GoMeter {
    status: String,
    percent: f64,
    #[serde(default)]
    resets_at: String,
}

impl GoMeter {
    fn describe(&self) -> String {
        let limited = if self.status == "rate-limited" {
            " · limit reached"
        } else {
            ""
        };
        // `2026-11-21T15:00:00.000Z` to minutes.
        let reset = match self.resets_at.get(..16) {
            Some(time) => format!(" · resets {} UTC", time.replace('T', " ")),
            None => String::new(),
        };
        format!("{:.0}% used{limited}{reset}", self.percent)
    }
}

/// True for models billed to the Go subscription.
pub fn is_go_model(provider: &str, model: &str) -> bool {
    provider == PROVIDER_ID && model.starts_with(GO_PREFIX)
}

/// Reads how much of each Go limit is used, as `(limit, description)` rows.
pub async fn fetch_go_usage(
    base_url: &str,
    api_key: &str,
) -> Result<Vec<(&'static str, String)>, String> {
    let url = format!("{}/go/v1/usage", base_url.trim_end_matches('/'));
    let client = crate::transport::build_client().map_err(|error| error.to_string())?;
    let request = async {
        let response = client.get(&url).bearer_auth(api_key).send().await?;
        let status = response.status();
        Ok::<_, reqwest::Error>((status, response.text().await?))
    };
    let (status, body) = tokio::time::timeout(crate::auth::VERIFY_TIMEOUT, request)
        .await
        .map_err(|_| "request timed out".to_string())?
        .map_err(|error| error.to_string())?;
    if !status.is_success() {
        let message = crate::transport::extract_error_message(&body);
        return Err(format!("HTTP {}: {message}", status.as_u16()));
    }
    let GoUsage { usage } =
        serde_json::from_str(&body).map_err(|error| format!("invalid JSON: {error}"))?;
    Ok(vec![
        ("5-hour limit", usage.rolling.describe()),
        ("weekly limit", usage.weekly.describe()),
        ("monthly limit", usage.monthly.describe()),
    ])
}

/// Public model lists: pay-as-you-go, then Go.
pub(crate) fn catalog_urls(base_url: &str) -> [String; 2] {
    let root = base_url.trim_end_matches('/');
    [format!("{root}/v1/models"), format!("{root}/go/v1/models")]
}

#[derive(Debug, Deserialize)]
struct ListedModel {
    id: String,
    #[serde(default)]
    name: String,
    #[serde(default, rename = "type")]
    kind: String,
    #[serde(default)]
    last_updated: String,
    #[serde(default)]
    modalities: Modalities,
    #[serde(default)]
    capabilities: Capabilities,
    #[serde(default)]
    limit: Limit,
    #[serde(default)]
    cost: Cost,
    /// API name to its settings.
    #[serde(default)]
    api: Value,
    #[serde(default)]
    recommended_api: String,
}

#[derive(Debug, Default, Deserialize)]
struct Modalities {
    #[serde(default)]
    input: Vec<String>,
}

#[derive(Debug, Default, Deserialize)]
struct Capabilities {
    #[serde(default)]
    tools: Tools,
    #[serde(default)]
    reasoning: Reasoning,
    #[serde(default)]
    temperature: Option<bool>,
}

#[derive(Debug, Default, Deserialize)]
struct Tools {
    #[serde(default)]
    supported: bool,
}

#[derive(Debug, Default, Deserialize)]
struct Reasoning {
    #[serde(default)]
    effort: Vec<String>,
    #[serde(default)]
    default: Option<Value>,
    #[serde(default)]
    toggle: bool,
    #[serde(default)]
    budget: Option<Value>,
}

#[derive(Debug, Default, Deserialize)]
struct Limit {
    #[serde(default)]
    context: u64,
    #[serde(default)]
    output: u64,
}

#[derive(Debug, Default, Deserialize)]
struct Cost {
    #[serde(default)]
    text: TextCost,
}

#[derive(Debug, Default, Deserialize)]
struct TextCost {
    #[serde(default)]
    input: Rate,
    #[serde(default)]
    output: Rate,
}

/// USD per 1M tokens.
#[derive(Debug, Default, Deserialize)]
struct Rate {
    #[serde(default)]
    price: f64,
    #[serde(default)]
    cache: CacheRate,
}

#[derive(Debug, Default, Deserialize)]
struct CacheRate {
    #[serde(default)]
    read: Option<f64>,
}

impl ListedModel {
    fn is_agent_model(&self) -> bool {
        self.kind == "chat" && self.capabilities.tools.supported
    }

    fn is_free(&self) -> bool {
        self.cost.text.input.price == 0.0 && self.cost.text.output.price == 0.0
    }

    fn into_model_info(self, prefix: &str, source: &str) -> ModelInfo {
        let wire = match self.recommended_api.as_str() {
            "messages" => Wire::Messages,
            "responses" => Wire::Responses,
            // Includes the Gemini APIs, which the gateway translates.
            _ => Wire::Chat,
        };
        let input = self.cost.text.input;
        let pricing = ModelPricing {
            input: input.price,
            cached_input: input.cache.read.unwrap_or(input.price),
            output: self.cost.text.output.price,
        };
        let reasoning = self.capabilities.reasoning;
        let effort_levels = if reasoning.effort.is_empty() && reasoning.budget.is_some() {
            // The Messages wire turns these into token budgets.
            ["low", "medium", "high"].map(str::to_string).to_vec()
        } else {
            reasoning.effort
        };
        let accepts = |kind: &str| {
            self.modalities
                .input
                .iter()
                .any(|mode| mode.starts_with(kind))
        };
        let name = if self.name.is_empty() {
            &self.id
        } else {
            &self.name
        };
        ModelInfo {
            provider: PROVIDER_ID.to_string(),
            name: if prefix.is_empty() {
                name.clone()
            } else {
                format!("{name} (Go)")
            },
            context_window: self.limit.context,
            max_output_tokens: self.limit.output,
            supports_tools: true,
            supports_vision: accepts("image/"),
            supports_pdf: accepts("application/pdf"),
            off_peak: pricing,
            peak: pricing,
            effort_levels,
            default_effort: reasoning
                .default
                .filter(|default| default["type"] == "effort")
                .and_then(|default| default["value"].as_str().map(str::to_string)),
            source: source.to_string(),
            updated: self.last_updated,
            status: None,
            endpoints: vec![wire.endpoint().to_string()],
            fixed_sampling: self.capabilities.temperature == Some(false),
            replays_reasoning: self.api["chat-completions"]["compatibility"]["reasoning_field"]
                == "reasoning_content",
            thinking_toggle: reasoning.toggle,
            id: format!("{prefix}{}", self.id),
        }
    }
}

fn parse_list(body: &[u8]) -> Result<Vec<ListedModel>, String> {
    let value: Value =
        serde_json::from_slice(body).map_err(|error| format!("invalid JSON: {error}"))?;
    let list = value
        .get("data")
        .and_then(Value::as_array)
        .ok_or_else(|| "response has no data array".to_string())?;
    Ok(list
        .iter()
        .filter_map(|entry| ListedModel::deserialize(entry).ok())
        .filter(ListedModel::is_agent_model)
        .collect())
}

/// Merges both plans' lists. Free pay-as-you-go models are dropped because they
/// answer 403 to every client but OpenCode; Go serves its free ones to all.
pub(crate) fn catalog_models(
    balance: &[u8],
    go: &[u8],
    base_url: &str,
) -> Result<Vec<ModelInfo>, String> {
    let [balance_url, go_url] = catalog_urls(base_url);
    let mut models: Vec<ModelInfo> = parse_list(balance)?
        .into_iter()
        .filter(|model| !model.is_free())
        .map(|model| model.into_model_info("", &balance_url))
        .collect();
    models.extend(
        parse_list(go)?
            .into_iter()
            .map(|model| model.into_model_info(GO_PREFIX, &go_url)),
    );
    models.sort_by(|a, b| a.id.cmp(&b.id));
    Ok(models)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gateway::tests::{request, serve_once};
    use serde_json::json;
    use std::sync::Arc;
    use tilde_core::{ContentBlock, Message, StopReason, Usage, VARIANT_OFF};

    const CHAT_SSE: &str = "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"ok\"},\"finish_reason\":\"stop\"}]}\n\ndata: {\"choices\":[],\"usage\":{\"prompt_tokens\":3,\"completion_tokens\":1,\"cost\":0}}\n\ndata: [DONE]\n\n";
    const MESSAGES_SSE: &str = "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"}}\n\ndata: {\"type\":\"message_stop\"}\n\n";
    const RESPONSES_SSE: &str =
        "data: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\"}}\n\n";

    /// Provider with a fixed catalog entry instead of the global snapshot.
    struct WithInfo(OpenCodeProvider, Option<ModelInfo>);

    #[async_trait]
    impl Provider for WithInfo {
        fn name(&self) -> &str {
            PROVIDER_ID
        }

        async fn stream(
            &self,
            request: CompletionRequest,
            cancel: CancellationToken,
        ) -> Result<BoxStream<'static, Result<ProviderEvent, ProviderError>>, ProviderError>
        {
            self.0.stream_with(request, self.1.clone(), cancel).await
        }
    }

    async fn round_trip(
        request: CompletionRequest,
        info: Option<ModelInfo>,
        sse: &'static str,
    ) -> (String, Value, Vec<ProviderEvent>) {
        let build = |base_url: &str| {
            let root = base_url.strip_suffix("/v1").unwrap();
            WithInfo(OpenCodeProvider::new(root, "oc_sk_test").unwrap(), info)
        };
        let (head, body, events) = serve_once(build, request, sse).await;
        assert!(head.contains("authorization: bearer oc_sk_test"), "{head}");
        assert!(head.contains("user-agent: tilde/"), "{head}");
        (head, body, events)
    }

    #[tokio::test]
    async fn plan_and_family_pick_the_url_without_a_catalog() {
        for (model, path, wire_model, sse) in [
            (
                "claude-opus-5-6",
                "/anthropic/v1/messages",
                "claude-opus-5-6",
                MESSAGES_SSE,
            ),
            (
                "go/claude-haiku-5-5",
                "/go/anthropic/v1/messages",
                "claude-haiku-5-5",
                MESSAGES_SSE,
            ),
            (
                "gpt-6.2-sol",
                "/openai/v1/responses",
                "gpt-6.2-sol",
                RESPONSES_SSE,
            ),
            (
                "go/gpt-6-luna",
                "/go/openai/v1/responses",
                "gpt-6-luna",
                RESPONSES_SSE,
            ),
            (
                "glm-5.3",
                "/openai/v1/chat/completions",
                "glm-5.3",
                CHAT_SSE,
            ),
            (
                "go/kimi-k3",
                "/go/openai/v1/chat/completions",
                "kimi-k3",
                CHAT_SSE,
            ),
        ] {
            let (head, body, _) = round_trip(request(model), None, sse).await;
            assert!(head.starts_with(&format!("post {path} ")), "{head}");
            assert!(head.contains("x-opencode-session: tilde-session"), "{head}");
            assert_eq!(body["model"], wire_model);
        }
    }

    #[tokio::test]
    async fn requests_without_a_session_still_send_one_and_report_cost() {
        let mut request = request("go/glm-5.3");
        request.prompt_cache_key = None;
        let (head, _, events) = round_trip(request, None, CHAT_SSE).await;
        assert!(head.contains("x-opencode-session: tilde-"), "{head}");
        // Go usage within its limits is free and must not be estimated.
        assert!(events.iter().any(
            |event| matches!(event, ProviderEvent::Usage(usage) if usage.cost_usd == Some(0.0))
        ));
    }

    #[tokio::test]
    async fn catalog_entry_controls_wire_sampling_reasoning_and_off() {
        let info = |wire: Wire| ModelInfo {
            endpoints: vec![wire.endpoint().to_string()],
            ..ModelInfo::default()
        };
        let (head, _, _) = round_trip(
            request("go/qwen4-max"),
            Some(info(Wire::Messages)),
            MESSAGES_SSE,
        )
        .await;
        assert!(
            head.starts_with("post /go/anthropic/v1/messages "),
            "{head}"
        );

        let mut history = request("go/kimi-k3.1-pro");
        history.temperature = Some(0.0);
        history.reasoning_effort = Some(VARIANT_OFF.to_string());
        history.messages = vec![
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
        let kimi = ModelInfo {
            fixed_sampling: true,
            replays_reasoning: true,
            effort_levels: vec!["max".to_string()],
            default_effort: Some("max".to_string()),
            ..info(Wire::Chat)
        };
        let (_, body, _) = round_trip(history.clone(), Some(kimi), CHAT_SSE).await;
        assert!(body.get("temperature").is_none());
        assert!(body.get("reasoning_effort").is_none());
        assert_eq!(body["messages"][2]["reasoning_content"], "plan");

        history.model = "go/hy4".to_string();
        let hy4 = ModelInfo {
            effort_levels: vec!["none".to_string(), "high".to_string()],
            ..info(Wire::Chat)
        };
        let (_, body, _) = round_trip(history, Some(hy4), CHAT_SSE).await;
        assert_eq!(body["temperature"], 0.0);
        assert_eq!(body["reasoning_effort"], "none");
        assert!(body["messages"][2].get("reasoning_content").is_none());
    }

    /// Sends the events' reasoning items back as history of a second request.
    async fn replay(model: &str, info: ModelInfo, sse: &'static str) -> (Value, Value, Usage) {
        let (_, first, events) = round_trip(request(model), Some(info.clone()), sse).await;
        let mut blocks = Vec::new();
        let mut usage = Usage::default();
        for event in events {
            match event {
                ProviderEvent::ReasoningItem(data) => blocks.push(ContentBlock::ReasoningItem {
                    origin: Arc::from("opencode"),
                    data,
                }),
                ProviderEvent::Usage(next) => usage = next,
                _ => {}
            }
        }
        blocks.push(ContentBlock::Text(Arc::from("done")));
        let mut next = request(model);
        next.messages = vec![
            Message::user("hi"),
            Message::assistant_blocks(blocks, Usage::default(), StopReason::Stop),
            Message::user("next"),
        ];
        let (_, second, _) = round_trip(next, Some(info), sse).await;
        (first, second, usage)
    }

    #[tokio::test]
    async fn signed_thinking_returns_unchanged_on_messages() {
        const SSE: &str = concat!(
            "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"thinking\",\"thinking\":\"\",\"signature\":\"\"}}\n\n",
            "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"thinking_delta\",\"thinking\":\"pl\"}}\n\n",
            "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"thinking_delta\",\"thinking\":\"an\"}}\n\n",
            "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"signature_delta\",\"signature\":\"sig\"}}\n\n",
            "data: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
            "data: {\"type\":\"content_block_start\",\"index\":1,\"content_block\":{\"type\":\"redacted_thinking\",\"data\":\"xx\"}}\n\n",
            "data: {\"type\":\"content_block_stop\",\"index\":1}\n\n",
            "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":5,\"cost\":0.1,\"opencode\":{\"tokens\":{\"input\":10,\"output\":5,\"cache_read\":20,\"cache_write_5m\":3,\"cache_write_1h\":4}}}}\n\n",
            "data: {\"type\":\"message_stop\"}\n\n",
        );
        let (_, body, usage) = replay("claude-opus-5-6", ModelInfo::default(), SSE).await;
        assert_eq!(
            body["messages"][1]["content"],
            json!([
                {"type": "thinking", "thinking": "plan", "signature": "sig"},
                {"type": "redacted_thinking", "data": "xx"},
                {"type": "text", "text": "done"}
            ])
        );
        assert_eq!(
            (usage.input, usage.cache_read, usage.cache_write),
            (37, 20, 7)
        );
    }

    #[tokio::test]
    async fn encrypted_reasoning_returns_on_responses() {
        const SSE: &str = concat!(
            "data: {\"type\":\"response.output_item.done\",\"item\":{\"type\":\"reasoning\",\"id\":\"rs_1\",\"summary\":[],\"encrypted_content\":\"enc\",\"status\":\"completed\"}}\n\n",
            "data: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\"}}\n\n",
        );
        let info = ModelInfo {
            effort_levels: vec!["max".to_string()],
            ..ModelInfo::default()
        };
        let (first, second, _) = replay("gpt-6.2-sol", info, SSE).await;
        assert_eq!(first["include"], json!(["reasoning.encrypted_content"]));
        assert_eq!(
            first["reasoning"],
            json!({"effort": "max", "summary": "auto"})
        );
        assert_eq!(
            second["input"][1],
            json!({"type": "reasoning", "id": "rs_1", "summary": [], "encrypted_content": "enc"})
        );
        assert_eq!(second["input"][2]["role"], "assistant");
        let (_, plain, _) = round_trip(request("gpt-x"), None, SSE).await;
        assert!(plain.get("include").is_none());
    }

    #[tokio::test]
    async fn qwen_takes_native_effort_and_an_explicit_off() {
        let info = ModelInfo {
            endpoints: vec![Wire::Messages.endpoint().to_string()],
            effort_levels: vec!["low".to_string(), "xhigh".to_string()],
            thinking_toggle: true,
            ..ModelInfo::default()
        };
        let mut request = request("go/qwen4-max");
        request.reasoning_effort = Some("xhigh".to_string());
        let (_, body, _) = round_trip(request.clone(), Some(info.clone()), MESSAGES_SSE).await;
        assert_eq!(body["thinking"], json!({"type": "enabled"}));
        assert_eq!(body["output_config"]["effort"], "xhigh");
        request.reasoning_effort = Some(VARIANT_OFF.to_string());
        let (_, body, _) = round_trip(request, Some(info), MESSAGES_SSE).await;
        assert_eq!(body["thinking"], json!({"type": "disabled"}));
        assert!(body.get("output_config").is_none());
    }

    #[tokio::test]
    async fn go_usage_reads_all_meters() {
        use std::io::{Read as _, Write as _};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let base_url = format!("http://{}", listener.local_addr().unwrap());
        let server = std::thread::spawn(move || {
            let (mut socket, _) = listener.accept().unwrap();
            let mut buffer = [0u8; 4096];
            let read = socket.read(&mut buffer).unwrap();
            let body = r#"{"usage":{"rolling":{"status":"ok","percent":30,"resetsAt":"2026-11-21T15:00:00.000Z"},"weekly":{"status":"rate-limited","percent":100,"resetsAt":"2026-11-23T00:00:00.000Z"},"monthly":{"status":"ok","percent":50}}}"#;
            write!(
                socket,
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )
            .unwrap();
            String::from_utf8_lossy(&buffer[..read]).to_lowercase()
        });
        let rows = fetch_go_usage(&base_url, "oc_sk_test").await.unwrap();
        let head = server.join().unwrap();
        assert!(head.starts_with("get /go/v1/usage "), "{head}");
        assert!(head.contains("authorization: bearer oc_sk_test"), "{head}");
        assert_eq!(rows[0].1, "30% used · resets 2026-11-21 15:00 UTC");
        assert_eq!(
            rows[1].1,
            "100% used · limit reached · resets 2026-11-23 00:00 UTC"
        );
        assert_eq!(rows[2], ("monthly limit", "50% used".to_string()));
    }

    #[test]
    fn catalog_merges_both_plans() {
        let tools = json!({"supported": true});
        let price = json!({"text": {"input": {"price": 3, "cache": {"read": 0.3}}, "output": {"price": 15}}});
        let balance = json!({"data": [
            {"id": "kimi-k3", "name": "Kimi K3", "type": "chat", "cost": price,
             "modalities": {"input": ["text", "image/png"]},
             "limit": {"context": 1048576, "output": 131072},
             "capabilities": {"tools": tools, "temperature": false,
                "reasoning": {"effort": ["low", "max"], "default": {"type": "effort", "value": "max"}}},
             "api": {"chat-completions": {"compatibility": {"reasoning_field": "reasoning_content"}}},
             "recommended_api": "chat-completions"},
            {"id": "claude-haiku-4-5", "type": "chat", "cost": price,
             "modalities": {"input": ["text", "application/pdf"]},
             "capabilities": {"tools": tools, "reasoning": {"budget": {"min": 1024}}},
             "recommended_api": "messages"},
            {"id": "gemini-4-argon", "type": "chat", "cost": price,
             "capabilities": {"tools": tools}, "recommended_api": "interactions"},
            {"id": "big-pickle", "type": "chat", "capabilities": {"tools": tools}},
            {"id": "jev-1.14", "type": "decision", "cost": price, "capabilities": {"tools": tools}},
            {"broken": true}
        ]});
        let go = json!({"data": [
            {"id": "beam-contributor", "name": "Beam", "type": "chat",
             "capabilities": {"tools": tools}, "recommended_api": "chat-completions"},
            {"id": "grok-4.7", "name": "Grok 4.7", "type": "chat", "cost": price,
             "capabilities": {"tools": tools}, "recommended_api": "responses"}
        ]});
        let models = catalog_models(
            balance.to_string().as_bytes(),
            go.to_string().as_bytes(),
            "https://opencode.ai/inference/",
        )
        .unwrap();
        let summary: Vec<(&str, &str, &str)> = models
            .iter()
            .map(|model| {
                (
                    model.id.as_str(),
                    model.name.as_str(),
                    model.endpoints[0].as_str(),
                )
            })
            .collect();
        assert_eq!(
            summary,
            [
                ("claude-haiku-4-5", "claude-haiku-4-5", "messages"),
                ("gemini-4-argon", "gemini-4-argon", "chat_completions"),
                ("go/beam-contributor", "Beam (Go)", "chat_completions"),
                ("go/grok-4.7", "Grok 4.7 (Go)", "responses"),
                ("kimi-k3", "Kimi K3", "chat_completions"),
            ]
        );
        assert_eq!(models[0].effort_levels, ["low", "medium", "high"]);
        assert!(models[0].supports_pdf && !models[0].supports_vision);
        assert_eq!(
            models[3].source,
            "https://opencode.ai/inference/go/v1/models"
        );
        let kimi = &models[4];
        assert_eq!(kimi.default_effort.as_deref(), Some("max"));
        assert_eq!(kimi.context_window, 1_048_576);
        assert_eq!(kimi.off_peak.cached_input, 0.3);
        assert!(kimi.supports_vision && kimi.fixed_sampling && kimi.replays_reasoning);
    }
}
