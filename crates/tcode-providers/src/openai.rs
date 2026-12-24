use async_stream::try_stream;
use async_trait::async_trait;
use futures_util::stream::BoxStream;
#[cfg(test)]
use futures_util::stream::StreamExt;
use serde::Serialize;
use serde_json::Value;
use std::sync::Arc;
use tcode_core::{
    supports_modality, AttachmentBlock, CompletionRequest, Message, Modality, Provider,
    ProviderError, ProviderEvent, Role, StopReason, ToolSpec, Usage, VARIANT_OFF,
};
use tokio_util::sync::CancellationToken;

use crate::retry::RetryPolicy;
use crate::sse::SseDecoder;
use crate::transport::{build_client, next_chunk, send_with_retry, with_session_header};
use tcode_core::util::truncate_chars;

#[derive(Clone)]
pub struct OpenAiProvider {
    client: reqwest::Client,
    base_url: String,
    api_key: String,
    include_usage: bool,
    /// DeepSeek-style `thinking` toggle plus `reasoning_content` replay.
    thinking_controls: bool,
    /// `reasoning_content` replay without the `thinking` toggle.
    reasoning_replay: bool,
    provider_kind: String,
    /// Insert a synthetic assistant message between tool results and a
    /// following user message (Mistral-style compat; default off).
    assistant_after_tool_result: bool,
    max_completion_tokens: bool,
    session_header: Option<&'static str>,
    /// Catalog-only id prefix that is not sent to the API.
    model_prefix: &'static str,
    retry: RetryPolicy,
}

impl OpenAiProvider {
    pub fn new(
        base_url: impl Into<String>,
        api_key: impl Into<String>,
    ) -> Result<Self, ProviderError> {
        let client = build_client()?;
        Ok(Self {
            client,
            base_url: base_url.into().trim_end_matches('/').to_string(),
            api_key: api_key.into(),
            include_usage: true,
            thinking_controls: false,
            reasoning_replay: false,
            provider_kind: "openai".to_string(),
            assistant_after_tool_result: false,
            max_completion_tokens: false,
            session_header: None,
            model_prefix: "",
            retry: RetryPolicy::default(),
        })
    }

    /// Enables DeepSeek thinking controls: `thinking` on the request and
    /// `reasoning_content` replay on assistant turns.
    pub fn with_thinking_controls(mut self, enabled: bool) -> Self {
        self.thinking_controls = enabled;
        self
    }

    /// Replays `reasoning_content` on assistant turns for gateways that forward
    /// to models expecting it, without sending the DeepSeek `thinking` toggle.
    pub fn with_reasoning_replay(mut self, enabled: bool) -> Self {
        self.reasoning_replay = enabled;
        self
    }

    /// Preset kind (`openai`, `deepseek`, `openrouter`) used for catalog
    /// capability checks such as vision support.
    pub fn with_provider_kind(mut self, kind: impl Into<String>) -> Self {
        self.provider_kind = kind.into();
        self
    }

    /// Enables the assistant-bridge compatibility mode for hosts that reject
    /// a user message directly after tool results (Mistral-style wire).
    pub fn with_assistant_after_tool_result(mut self, enabled: bool) -> Self {
        self.assistant_after_tool_result = enabled;
        self
    }

    /// Sends the output limit as `max_completion_tokens` instead of the
    /// deprecated `max_tokens`.
    pub fn with_max_completion_tokens(mut self, enabled: bool) -> Self {
        self.max_completion_tokens = enabled;
        self
    }

    /// Sends the session's cache key in `header` for gateway attribution.
    pub fn with_session_header(mut self, header: &'static str) -> Self {
        self.session_header = Some(header);
        self
    }

    /// Strips `prefix` from the model id on the wire; catalog lookups keep it.
    pub fn with_model_prefix(mut self, prefix: &'static str) -> Self {
        self.model_prefix = prefix;
        self
    }

    fn supports_images(&self, model: &str) -> bool {
        supports_modality(&self.provider_kind, model, Modality::Image) != Some(false)
    }

    fn supports_documents(&self, model: &str) -> bool {
        supports_modality(&self.provider_kind, model, Modality::Document) != Some(false)
    }

    /// Replaces the default retry policy (4 attempts, 400 ms base delay).
    pub fn with_retry_policy(mut self, policy: RetryPolicy) -> Self {
        self.retry = policy;
        self
    }
}

#[async_trait]
impl Provider for OpenAiProvider {
    fn name(&self) -> &str {
        &self.provider_kind
    }

    async fn stream(
        &self,
        request: CompletionRequest,
        cancel: CancellationToken,
    ) -> Result<BoxStream<'static, Result<ProviderEvent, ProviderError>>, ProviderError> {
        let url = format!("{}/chat/completions", self.base_url);
        let options = RequestOptions {
            include_usage: self.include_usage,
            thinking_controls: self.thinking_controls,
            reasoning_replay: self.reasoning_replay,
            supports_images: self.supports_images(&request.model),
            supports_documents: self.supports_documents(&request.model),
            assistant_after_tool_result: self.assistant_after_tool_result,
            max_completion_tokens: self.max_completion_tokens,
        };
        let mut body = ChatRequest::try_new(&request, options)?;
        if let Some(model) = body.model.strip_prefix(self.model_prefix) {
            body.model = model.to_string();
        }

        // Retry only what cannot have reached the transcript: connect errors,
        // timeouts before any byte, and retryable statuses. Once the SSE stream
        // starts flowing the agent decides whether a retry is safe.
        let response = send_with_retry(&self.retry, &cancel, || {
            with_session_header(
                self.client.post(&url).bearer_auth(&self.api_key),
                self.session_header,
                request.prompt_cache_key.as_deref(),
            )
            .json(&body)
        })
        .await?;

        let mut chunks = response.bytes_stream();
        let events = try_stream! {
            let mut decoder = SseDecoder::new();
            let mut stop = StopReason::Stop;
            let mut saw_terminal = false;

            'stream: loop {
                let Some(chunk) = next_chunk(&mut chunks, &cancel).await? else { break };

                for data in decoder.push(&chunk)? {
                    if data.trim() == "[DONE]" {
                        break 'stream;
                    }
                    let value: Value = serde_json::from_str(&data).map_err(|error| {
                        ProviderError::Json(format!("{error}: {}", truncate_chars(&data, 500)))
                    })?;

                    if let Some(error) = value.get("error").filter(|error| !error.is_null()) {
                        Err(crate::stream_error::from_stream_error(
                            error,
                            "openai stream error",
                        ))?;
                    }
                    if let Some(usage) = value.get("usage").filter(|value| !value.is_null()) {
                        yield ProviderEvent::Usage(parse_usage(usage));
                    }
                    if let Some(choices) = value.get("choices").and_then(Value::as_array) {
                        for choice in choices {
                            if let Some(delta) = choice.get("delta") {
                                if let Some(content) = delta.get("content").and_then(Value::as_str) {
                                    if !content.is_empty() {
                                        yield ProviderEvent::Text(Arc::from(content));
                                    }
                                }
                                if let Some(reasoning) =
                                    delta.get("reasoning_content").and_then(Value::as_str)
                                {
                                    if !reasoning.is_empty() {
                                        yield ProviderEvent::Reasoning(Arc::from(reasoning));
                                    }
                                }
                                if let Some(tool_calls) =
                                    delta.get("tool_calls").and_then(Value::as_array)
                                {
                                    for tool_call in tool_calls {
                                        let index = tool_call
                                            .get("index")
                                            .and_then(Value::as_u64)
                                            .unwrap_or(0) as usize;
                                        let id = tool_call
                                            .get("id")
                                            .and_then(Value::as_str)
                                            .map(Arc::from);
                                        let function = tool_call.get("function");
                                        let name = function
                                            .and_then(|function| function.get("name"))
                                            .and_then(Value::as_str)
                                            .map(Arc::from);
                                        let arguments = function
                                            .and_then(|function| function.get("arguments"))
                                            .and_then(Value::as_str)
                                            .unwrap_or("");
                                        if id.is_some() || name.is_some() || !arguments.is_empty() {
                                            yield ProviderEvent::ToolCallDelta {
                                                index,
                                                id,
                                                name,
                                                arguments: Arc::from(arguments),
                                            };
                                        }
                                    }
                                }
                            }
                            if let Some(reason) =
                                choice.get("finish_reason").and_then(Value::as_str)
                            {
                                stop = map_stop(reason)?;
                                saw_terminal = true;
                            }
                        }
                    }
                }
            }

            if cancel.is_cancelled() {
                Err(ProviderError::Cancelled)?;
            }
            if !saw_terminal {
                Err(ProviderError::StreamIncomplete)?;
            }
            yield ProviderEvent::Done { stop };
        };

        Ok(Box::pin(events))
    }
}

fn role_name(role: Role) -> &'static str {
    match role {
        Role::System => "system",
        Role::User => "user",
        Role::Assistant => "assistant",
        Role::Tool => "tool",
    }
}

fn map_stop(reason: &str) -> Result<StopReason, ProviderError> {
    match reason {
        "length" => Ok(StopReason::Length),
        "stop" | "end" | "tool_calls" | "function_call" => Ok(StopReason::Stop),
        other => Err(ProviderError::Other(format!(
            "provider finish_reason: {other}"
        ))),
    }
}

fn parse_usage(value: &Value) -> Usage {
    let mut usage = Usage {
        input: value
            .get("prompt_tokens")
            .and_then(Value::as_u64)
            .unwrap_or(0),
        output: value
            .get("completion_tokens")
            .and_then(Value::as_u64)
            .unwrap_or(0),
        // DeepSeek's native API reports top-level `prompt_cache_hit_tokens`
        // alongside (or instead of) the OpenAI-style nested detail.
        cache_read: value
            .get("prompt_tokens_details")
            .and_then(|details| details.get("cached_tokens"))
            .and_then(Value::as_u64)
            .or_else(|| value.get("prompt_cache_hit_tokens").and_then(Value::as_u64))
            .unwrap_or(0),
        cache_write: 0,
        // OpenRouter and OpenGateway report the actual credit cost of this generation.
        cost_usd: value.get("cost").and_then(Value::as_f64),
    };
    crate::gateway::apply_billed_tokens(&mut usage, value);
    usage
}

#[derive(Serialize)]
struct ChatRequest {
    model: String,
    messages: Vec<ChatMessage>,
    stream: bool,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    tools: Vec<ChatTool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    max_tokens: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    max_completion_tokens: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    temperature: Option<f32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reasoning_effort: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    thinking: Option<ThinkingToggle>,
    #[serde(skip_serializing_if = "Option::is_none")]
    response_format: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    stream_options: Option<StreamOptions>,
}

#[derive(Serialize)]
struct ChatMessage {
    role: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    content: Option<ChatContent>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tool_calls: Option<Vec<ChatToolCall>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tool_call_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reasoning_content: Option<String>,
}

/// Text-only messages keep the plain string content form; multimodal user
/// messages become an array of typed content parts.
#[derive(Serialize)]
#[serde(untagged)]
enum ChatContent {
    Text(String),
    Parts(Vec<ContentPart>),
}

#[derive(Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum ContentPart {
    Text { text: String },
    ImageUrl { image_url: ImageUrl },
    File { file: FileData },
}

#[derive(Serialize)]
struct ImageUrl {
    url: String,
}

#[derive(Serialize)]
struct FileData {
    filename: String,
    file_data: String,
}

#[derive(Debug, Clone, Copy)]
struct RequestOptions {
    include_usage: bool,
    thinking_controls: bool,
    reasoning_replay: bool,
    supports_images: bool,
    supports_documents: bool,
    assistant_after_tool_result: bool,
    max_completion_tokens: bool,
}

impl Default for RequestOptions {
    fn default() -> Self {
        Self {
            include_usage: true,
            thinking_controls: false,
            reasoning_replay: false,
            supports_images: true,
            supports_documents: true,
            assistant_after_tool_result: false,
            max_completion_tokens: false,
        }
    }
}

#[derive(Serialize)]
struct ThinkingToggle {
    #[serde(rename = "type")]
    kind: &'static str,
}

#[derive(Serialize)]
struct ChatToolCall {
    id: String,
    #[serde(rename = "type")]
    kind: &'static str,
    function: ChatFunctionCall,
}

#[derive(Serialize)]
struct ChatFunctionCall {
    name: String,
    arguments: String,
}

#[derive(Serialize)]
struct ChatTool {
    #[serde(rename = "type")]
    kind: &'static str,
    function: ChatFunction,
}

#[derive(Serialize)]
struct ChatFunction {
    name: String,
    description: String,
    parameters: Value,
}

#[derive(Serialize)]
struct StreamOptions {
    include_usage: bool,
}

const MAX_REQUEST_IMAGES: usize = 16;
const MAX_REQUEST_ATTACHMENT_BASE64_BYTES: usize = 20 * 1024 * 1024;
const IMAGE_NO_VISION_REASON: &str = "model does not support vision";
const DOCUMENT_NO_SUPPORT_REASON: &str = "model does not support document input";
const IMAGE_BUDGET_REASON: &str = "request image budget reached";
const DOCUMENT_BUDGET_REASON: &str = "request size budget reached";
const TOOL_IMAGE_LABEL: &str = "Attached image(s) from tool result:";
const TOOL_FILE_LABEL: &str = "Attached file(s) from tool result:";
const ASSISTANT_BRIDGE: &str = "I have processed the tool results.";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AttachmentDecision {
    Keep,
    OmitUnsupported,
    OmitBudget,
}

#[derive(Default)]
struct Omissions {
    images_unsupported: usize,
    images_budget: usize,
    documents_unsupported: usize,
    documents_budget: usize,
}

impl Omissions {
    fn record(&mut self, modality: Modality, decision: AttachmentDecision) {
        match (modality, decision) {
            (Modality::Image, AttachmentDecision::OmitUnsupported) => self.images_unsupported += 1,
            (Modality::Image, AttachmentDecision::OmitBudget) => self.images_budget += 1,
            (Modality::Document, AttachmentDecision::OmitUnsupported) => {
                self.documents_unsupported += 1
            }
            (Modality::Document, AttachmentDecision::OmitBudget) => self.documents_budget += 1,
            _ => {}
        }
    }

    fn append_to(&self, text: &mut String) {
        for (kind, count, reason) in [
            ("image", self.images_unsupported, IMAGE_NO_VISION_REASON),
            ("image", self.images_budget, IMAGE_BUDGET_REASON),
            (
                "document",
                self.documents_unsupported,
                DOCUMENT_NO_SUPPORT_REASON,
            ),
            ("document", self.documents_budget, DOCUMENT_BUDGET_REASON),
        ] {
            if count > 0 {
                push_text_line(text, &omission_line(kind, count, reason));
            }
        }
    }
}

fn push_text_line(text: &mut String, line: &str) {
    if !text.is_empty() {
        text.push('\n');
    }
    text.push_str(line);
}

fn omission_line(kind: &str, count: usize, reason: &str) -> String {
    if count == 1 {
        format!("[{kind} omitted: {reason}]")
    } else {
        format!("[{count} {kind}s omitted: {reason}]")
    }
}

fn message_attachments(message: &Message) -> Vec<&AttachmentBlock> {
    if message.role == Role::Tool {
        return message
            .tool_results()
            .next()
            .map(|result| result.attachments.iter().collect())
            .unwrap_or_default();
    }
    message.attachments().collect()
}

fn plan_attachments(messages: &[Message], options: RequestOptions) -> Vec<Vec<AttachmentDecision>> {
    plan_attachments_with_budget(
        messages,
        options.supports_images,
        options.supports_documents,
        MAX_REQUEST_IMAGES,
        MAX_REQUEST_ATTACHMENT_BASE64_BYTES,
    )
}

fn plan_attachments_with_budget(
    messages: &[Message],
    supports_images: bool,
    supports_documents: bool,
    max_images: usize,
    max_base64_bytes: usize,
) -> Vec<Vec<AttachmentDecision>> {
    let mut decisions: Vec<Vec<AttachmentDecision>> = messages
        .iter()
        .map(|message| vec![AttachmentDecision::Keep; message_attachments(message).len()])
        .collect();
    let mut image_count = 0usize;
    let mut base64_bytes = 0usize;
    for (message_index, message) in messages.iter().enumerate().rev() {
        let attachments = message_attachments(message);
        for (attachment_index, attachment) in attachments.iter().enumerate().rev() {
            let len = attachment.data.len();
            let decision = match attachment.modality() {
                Modality::Image => {
                    if !supports_images {
                        AttachmentDecision::OmitUnsupported
                    } else if image_count >= max_images
                        || base64_bytes.saturating_add(len) > max_base64_bytes
                    {
                        AttachmentDecision::OmitBudget
                    } else {
                        image_count += 1;
                        base64_bytes += len;
                        AttachmentDecision::Keep
                    }
                }
                Modality::Document => {
                    if !supports_documents {
                        AttachmentDecision::OmitUnsupported
                    } else if base64_bytes.saturating_add(len) > max_base64_bytes {
                        AttachmentDecision::OmitBudget
                    } else {
                        base64_bytes += len;
                        AttachmentDecision::Keep
                    }
                }
                _ => AttachmentDecision::Keep,
            };
            decisions[message_index][attachment_index] = decision;
        }
    }
    decisions
}

impl ChatRequest {
    fn try_new(
        request: &CompletionRequest,
        options: RequestOptions,
    ) -> Result<Self, ProviderError> {
        let planned = plan_attachments(&request.messages, options);
        // DeepSeek thinking mode requires `reasoning_content` on every
        // assistant turn; replaying it all-or-none keeps history bytes stable
        // across turns so the prefix cache stays warm.
        let replay_reasoning = options.reasoning_replay
            || (options.thinking_controls
                && request.reasoning_effort.as_deref() != Some(VARIANT_OFF));
        let mut messages = Vec::with_capacity(request.messages.len() + 1);
        if let Some(system) = &request.system {
            messages.push(text_message("system", system.clone()));
        }
        let mut pending_tool_attachments: Vec<ContentPart> = Vec::new();
        let mut last_role: Option<&'static str> = None;
        for (message_index, message) in request.messages.iter().enumerate() {
            let decisions = &planned[message_index];
            if message.role == Role::Tool {
                if let Some(result) = message.tool_results().next() {
                    let mut text = result.content.clone();
                    let mut kept = Vec::new();
                    let mut omissions = Omissions::default();
                    for (attachment_index, attachment) in result.attachments.iter().enumerate() {
                        let decision = decisions
                            .get(attachment_index)
                            .copied()
                            .unwrap_or(AttachmentDecision::Keep);
                        match attachment.modality() {
                            Modality::Image => match decision {
                                AttachmentDecision::Keep => {
                                    kept.push(image_content_part(attachment))
                                }
                                AttachmentDecision::OmitUnsupported
                                | AttachmentDecision::OmitBudget => {
                                    omissions.record(Modality::Image, decision)
                                }
                            },
                            Modality::Document => match decision {
                                AttachmentDecision::Keep => {
                                    kept.push(file_content_part(attachment))
                                }
                                AttachmentDecision::OmitUnsupported
                                | AttachmentDecision::OmitBudget => {
                                    omissions.record(Modality::Document, decision)
                                }
                            },
                            modality => {
                                return Err(unsupported_attachment(attachment, modality));
                            }
                        }
                    }
                    omissions.append_to(&mut text);
                    if !kept.is_empty() && text.trim().is_empty() {
                        let has_document = kept
                            .iter()
                            .any(|part| matches!(part, ContentPart::File { .. }));
                        text = if has_document {
                            "(see attached file)".to_string()
                        } else {
                            "(see attached image)".to_string()
                        };
                    }
                    messages.push(ChatMessage {
                        role: "tool",
                        content: Some(ChatContent::Text(text)),
                        tool_calls: None,
                        tool_call_id: Some(result.call_id.to_string()),
                        reasoning_content: None,
                    });
                    last_role = Some("tool");
                    pending_tool_attachments.extend(kept);
                    continue;
                }
            }
            flush_tool_attachments(
                &mut messages,
                &mut pending_tool_attachments,
                &mut last_role,
                options.assistant_after_tool_result,
            );
            let converted = convert_message(message, replay_reasoning, decisions)?;
            if options.assistant_after_tool_result
                && last_role == Some("tool")
                && converted.role == "user"
            {
                messages.push(assistant_bridge_message());
            }
            last_role = Some(converted.role);
            messages.push(converted);
        }
        flush_tool_attachments(
            &mut messages,
            &mut pending_tool_attachments,
            &mut last_role,
            options.assistant_after_tool_result,
        );
        let (reasoning_effort, thinking) = match request.reasoning_effort.as_deref() {
            Some(VARIANT_OFF) if options.thinking_controls => {
                (None, Some(ThinkingToggle { kind: "disabled" }))
            }
            Some(VARIANT_OFF) => (None, None),
            Some(level) => (
                Some(level.to_string()),
                options
                    .thinking_controls
                    .then_some(ThinkingToggle { kind: "enabled" }),
            ),
            None => (None, None),
        };
        Ok(Self {
            model: request.model.clone(),
            messages,
            stream: true,
            tools: request.tools.iter().map(convert_tool).collect(),
            max_tokens: request
                .max_tokens
                .filter(|_| !options.max_completion_tokens),
            max_completion_tokens: request.max_tokens.filter(|_| options.max_completion_tokens),
            temperature: request.temperature,
            reasoning_effort,
            thinking,
            response_format: request
                .json_mode
                .then(|| serde_json::json!({"type": "json_object"})),
            stream_options: options.include_usage.then_some(StreamOptions {
                include_usage: true,
            }),
        })
    }
}

fn text_message(role: &'static str, content: String) -> ChatMessage {
    ChatMessage {
        role,
        content: Some(ChatContent::Text(content)),
        tool_calls: None,
        tool_call_id: None,
        reasoning_content: None,
    }
}

fn image_content_part(attachment: &AttachmentBlock) -> ContentPart {
    ContentPart::ImageUrl {
        image_url: ImageUrl {
            url: format!("data:{};base64,{}", attachment.mime, attachment.data),
        },
    }
}

fn file_content_part(attachment: &AttachmentBlock) -> ContentPart {
    ContentPart::File {
        file: FileData {
            filename: attachment.display_name().to_string(),
            file_data: format!("data:{};base64,{}", attachment.mime, attachment.data),
        },
    }
}

fn unsupported_attachment(attachment: &AttachmentBlock, modality: Modality) -> ProviderError {
    ProviderError::Other(format!(
        "unsupported attachment type: {} ({modality:?})",
        attachment.mime
    ))
}

fn assistant_bridge_message() -> ChatMessage {
    text_message("assistant", ASSISTANT_BRIDGE.to_string())
}

fn flush_tool_attachments(
    messages: &mut Vec<ChatMessage>,
    pending: &mut Vec<ContentPart>,
    last_role: &mut Option<&'static str>,
    assistant_bridge: bool,
) {
    if pending.is_empty() {
        return;
    }
    if assistant_bridge && *last_role == Some("tool") {
        messages.push(assistant_bridge_message());
        *last_role = Some("assistant");
    }
    let has_document = pending
        .iter()
        .any(|part| matches!(part, ContentPart::File { .. }));
    let label = if has_document {
        TOOL_FILE_LABEL
    } else {
        TOOL_IMAGE_LABEL
    };
    let mut parts = Vec::with_capacity(pending.len() + 1);
    parts.push(ContentPart::Text {
        text: label.to_string(),
    });
    parts.append(pending);
    messages.push(ChatMessage {
        role: "user",
        content: Some(ChatContent::Parts(parts)),
        tool_calls: None,
        tool_call_id: None,
        reasoning_content: None,
    });
    *last_role = Some("user");
}

fn convert_message(
    message: &Message,
    replay_reasoning: bool,
    decisions: &[AttachmentDecision],
) -> Result<ChatMessage, ProviderError> {
    if message.role == Role::Assistant {
        let text = message.text();
        let tool_calls: Vec<ChatToolCall> = message
            .tool_calls()
            .map(|call| ChatToolCall {
                id: call.id.to_string(),
                kind: "function",
                function: ChatFunctionCall {
                    name: call.name.to_string(),
                    arguments: call.arguments.to_string(),
                },
            })
            .collect();
        let reasoning_content =
            replay_reasoning.then(|| message.reasoning().unwrap_or_default().to_string());
        return Ok(ChatMessage {
            role: "assistant",
            content: (!text.is_empty()).then_some(ChatContent::Text(text)),
            tool_calls: (!tool_calls.is_empty()).then_some(tool_calls),
            tool_call_id: None,
            reasoning_content,
        });
    }

    let mut text = message.text();
    let attachments: Vec<_> = message.attachments().collect();
    if attachments.is_empty() {
        return Ok(text_message(role_name(message.role), text));
    }
    let mut kept = Vec::with_capacity(attachments.len());
    let mut omissions = Omissions::default();
    for (attachment_index, attachment) in attachments.iter().enumerate() {
        let decision = decisions
            .get(attachment_index)
            .copied()
            .unwrap_or(AttachmentDecision::Keep);
        match attachment.modality() {
            Modality::Image => match decision {
                AttachmentDecision::Keep => kept.push(image_content_part(attachment)),
                AttachmentDecision::OmitUnsupported | AttachmentDecision::OmitBudget => {
                    omissions.record(Modality::Image, decision)
                }
            },
            Modality::Document => match decision {
                AttachmentDecision::Keep => kept.push(file_content_part(attachment)),
                AttachmentDecision::OmitUnsupported | AttachmentDecision::OmitBudget => {
                    omissions.record(Modality::Document, decision)
                }
            },
            modality => return Err(unsupported_attachment(attachment, modality)),
        }
    }
    omissions.append_to(&mut text);
    if kept.is_empty() {
        return Ok(text_message(role_name(message.role), text));
    }
    let mut parts = Vec::with_capacity(kept.len() + 1);
    if !text.is_empty() {
        parts.push(ContentPart::Text { text });
    }
    parts.extend(kept);
    Ok(ChatMessage {
        role: role_name(message.role),
        content: Some(ChatContent::Parts(parts)),
        tool_calls: None,
        tool_call_id: None,
        reasoning_content: None,
    })
}

fn convert_tool(tool: &ToolSpec) -> ChatTool {
    ChatTool {
        kind: "function",
        function: ChatFunction {
            name: tool.name.clone(),
            description: tool.description.clone(),
            parameters: tool.parameters.clone(),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{json, Value};
    use tcode_core::{AttachmentBlock, ContentBlock, ToolCall, ToolResult};

    fn request_body(request: &CompletionRequest, include_usage: bool, thinking: bool) -> Value {
        request_body_with_vision(request, include_usage, thinking, true)
    }

    fn request_body_with_options(request: &CompletionRequest, options: RequestOptions) -> Value {
        serde_json::to_value(ChatRequest::try_new(request, options).unwrap()).unwrap()
    }

    fn request_body_with_vision(
        request: &CompletionRequest,
        include_usage: bool,
        thinking: bool,
        supports_images: bool,
    ) -> Value {
        request_body_with_options(
            request,
            RequestOptions {
                include_usage,
                thinking_controls: thinking,
                supports_images,
                ..RequestOptions::default()
            },
        )
    }

    #[test]
    fn request_maps_roles_and_system_prompt() {
        let request = CompletionRequest {
            model: "test-model".to_string(),
            system: Some("be terse".to_string()),
            messages: vec![Message::user("hi")],
            max_tokens: Some(64),
            temperature: Some(0.2),
            ..Default::default()
        };
        let body = request_body(&request, true, false);
        assert_eq!(body["model"], json!("test-model"));
        assert_eq!(body["stream"], json!(true));
        assert_eq!(body["messages"][0]["role"], json!("system"));
        assert_eq!(body["messages"][0]["content"], json!("be terse"));
        assert_eq!(body["messages"][1]["role"], json!("user"));
        assert_eq!(body["stream_options"]["include_usage"], json!(true));
    }

    #[test]
    fn json_mode_sets_response_format() {
        let request = CompletionRequest {
            model: "test".to_string(),
            json_mode: true,
            ..Default::default()
        };
        let body = request_body(&request, false, false);
        assert_eq!(body["response_format"]["type"], json!("json_object"));
        let body = request_body(
            &CompletionRequest {
                model: "test".to_string(),
                ..Default::default()
            },
            false,
            false,
        );
        assert!(body.get("response_format").is_none());
    }

    #[test]
    fn deepseek_variants_map_to_reasoning_and_thinking_fields() {
        let request = CompletionRequest {
            model: "deepseek-flash".to_string(),
            reasoning_effort: Some("max".to_string()),
            ..Default::default()
        };
        let body_value = request_body(&request, false, true);
        assert_eq!(body_value["reasoning_effort"], json!("max"));
        assert_eq!(body_value["thinking"]["type"], json!("enabled"));

        let off = CompletionRequest {
            reasoning_effort: Some("off".to_string()),
            ..request.clone()
        };
        let body_value = request_body(&off, false, true);
        assert!(body_value.get("reasoning_effort").is_none());
        assert_eq!(body_value["thinking"]["type"], json!("disabled"));

        let body_value = request_body(&request, false, false);
        assert_eq!(body_value["reasoning_effort"], json!("max"));
        assert!(body_value.get("thinking").is_none());

        let body_value = request_body(&off, false, false);
        assert!(body_value.get("reasoning_effort").is_none());
        assert!(body_value.get("thinking").is_none());
    }

    #[test]
    fn deepseek_replays_reasoning_content_on_assistant_turns() {
        use tcode_core::ContentBlock;
        let assistant = Message::assistant_blocks(
            vec![
                ContentBlock::Reasoning(Arc::from("check the file")),
                ContentBlock::Text(Arc::from("done")),
            ],
            Usage::default(),
            StopReason::Stop,
        );
        let request = CompletionRequest {
            model: "deepseek-flash".to_string(),
            messages: vec![Message::user("hi"), assistant],
            ..Default::default()
        };
        let body_value = request_body(&request, false, true);
        assert_eq!(
            body_value["messages"][1]["reasoning_content"],
            json!("check the file")
        );
        let body_value = request_body(&request, false, false);
        assert!(body_value["messages"][1].get("reasoning_content").is_none());
    }

    #[test]
    fn deepseek_replays_reasoning_content_on_every_assistant_turn() {
        use tcode_core::ContentBlock;
        let with_reasoning = Message::assistant_blocks(
            vec![
                ContentBlock::Reasoning(Arc::from("check the file")),
                ContentBlock::Text(Arc::from("done")),
            ],
            Usage::default(),
            StopReason::Stop,
        );
        let plain = Message::assistant("plain", Usage::default(), StopReason::Stop);
        let request = CompletionRequest {
            model: "deepseek-flash".to_string(),
            reasoning_effort: Some("high".to_string()),
            messages: vec![
                Message::user("hi"),
                with_reasoning,
                Message::user("again"),
                plain,
            ],
            ..Default::default()
        };
        let body_value = request_body(&request, false, true);
        assert_eq!(
            body_value["messages"][1]["reasoning_content"],
            json!("check the file")
        );
        assert_eq!(body_value["messages"][3]["reasoning_content"], json!(""));

        let default_mode = CompletionRequest {
            reasoning_effort: None,
            ..request.clone()
        };
        let body_value = request_body(&default_mode, false, true);
        assert_eq!(
            body_value["messages"][1]["reasoning_content"],
            json!("check the file")
        );
        assert_eq!(body_value["messages"][3]["reasoning_content"], json!(""));

        let off = CompletionRequest {
            reasoning_effort: Some("off".to_string()),
            ..request.clone()
        };
        let body_value = request_body(&off, false, true);
        assert!(body_value["messages"][1].get("reasoning_content").is_none());
        assert!(body_value["messages"][3].get("reasoning_content").is_none());

        let body_value = request_body(&request, false, false);
        assert!(body_value["messages"][1].get("reasoning_content").is_none());
        assert!(body_value["messages"][3].get("reasoning_content").is_none());
    }

    #[test]
    fn request_maps_tool_calls_and_results() {
        let call = ToolCall {
            id: Arc::from("call_1"),
            name: Arc::from("read"),
            arguments: Arc::from("{\"path\":\"a.txt\"}"),
        };
        let assistant = Message::assistant_blocks(
            vec![
                ContentBlock::Text(Arc::from("reading")),
                ContentBlock::ToolCall(call),
            ],
            Usage::default(),
            StopReason::Stop,
        );
        let tool = Message::tool(ToolResult {
            call_id: Arc::from("call_1"),
            content: "file body".to_string(),
            is_error: false,
            usage: None,
            attachments: Vec::new(),
        });
        let request = CompletionRequest {
            model: "test".to_string(),
            messages: vec![Message::user("hi"), assistant, tool],
            tools: vec![ToolSpec {
                name: "read".to_string(),
                description: "read a file".to_string(),
                parameters: json!({"type": "object"}),
            }],
            ..Default::default()
        };
        let body_value = request_body(&request, false, false);
        assert_eq!(
            body_value["messages"][1]["tool_calls"][0]["id"],
            json!("call_1")
        );
        assert_eq!(
            body_value["messages"][1]["tool_calls"][0]["function"]["name"],
            json!("read")
        );
        assert_eq!(body_value["messages"][2]["role"], json!("tool"));
        assert_eq!(body_value["messages"][2]["tool_call_id"], json!("call_1"));
        assert_eq!(body_value["tools"][0]["function"]["name"], json!("read"));
    }

    fn image_attachment(mime: &str) -> AttachmentBlock {
        AttachmentBlock {
            mime: Arc::from(mime),
            data: Arc::from("QUJD"),
            name: Some(Arc::from("shot.png")),
            width: Some(4),
            height: Some(3),
            bytes: 3,
        }
    }

    #[test]
    fn user_message_with_image_maps_to_content_parts() {
        let request = CompletionRequest {
            model: "test".to_string(),
            messages: vec![Message::user_with_attachments(
                "describe",
                vec![image_attachment("image/png")],
            )],
            ..Default::default()
        };
        let body_value = request_body(&request, false, false);
        let content = &body_value["messages"][0]["content"];
        assert_eq!(body_value["messages"][0]["role"], json!("user"));
        assert_eq!(content[0]["type"], json!("text"));
        assert_eq!(content[0]["text"], json!("describe"));
        assert_eq!(content[1]["type"], json!("image_url"));
        assert_eq!(
            content[1]["image_url"]["url"],
            json!("data:image/png;base64,QUJD")
        );
    }

    #[test]
    fn image_only_message_omits_text_part() {
        let request = CompletionRequest {
            model: "test".to_string(),
            messages: vec![Message::user_with_attachments(
                "",
                vec![
                    image_attachment("image/png"),
                    image_attachment("image/jpeg"),
                ],
            )],
            ..Default::default()
        };
        let body_value = request_body(&request, false, false);
        let content = body_value["messages"][0]["content"].as_array().unwrap();
        assert_eq!(content.len(), 2);
        assert_eq!(content[0]["type"], json!("image_url"));
        assert_eq!(
            content[1]["image_url"]["url"],
            json!("data:image/jpeg;base64,QUJD")
        );
    }

    #[test]
    fn tool_result_image_becomes_a_followup_user_message() {
        let call = ToolCall {
            id: Arc::from("call_1"),
            name: Arc::from("read"),
            arguments: Arc::from("{\"path\":\"shot.png\"}"),
        };
        let assistant = Message::assistant_blocks(
            vec![ContentBlock::ToolCall(call)],
            Usage::default(),
            StopReason::Stop,
        );
        let tool = Message::tool(ToolResult {
            call_id: Arc::from("call_1"),
            content: "Read image file [image/png]".to_string(),
            is_error: false,
            usage: None,
            attachments: vec![image_attachment("image/png")],
        });
        let request = CompletionRequest {
            model: "test".to_string(),
            messages: vec![Message::user("look"), assistant, tool],
            ..Default::default()
        };
        let body_value = request_body(&request, false, false);
        let messages = body_value["messages"].as_array().unwrap();
        assert_eq!(messages.len(), 4);
        assert_eq!(messages[2]["role"], json!("tool"));
        assert_eq!(messages[2]["content"], json!("Read image file [image/png]"));
        assert_eq!(messages[3]["role"], json!("user"));
        assert_eq!(
            messages[3]["content"][0]["text"],
            json!("Attached image(s) from tool result:")
        );
        assert_eq!(messages[3]["content"][1]["type"], json!("image_url"));
        assert_eq!(
            messages[3]["content"][1]["image_url"]["url"],
            json!("data:image/png;base64,QUJD")
        );
    }

    #[test]
    fn consecutive_tool_result_images_batch_into_one_user_message() {
        let assistant = Message::assistant_blocks(
            vec![
                ContentBlock::ToolCall(ToolCall {
                    id: Arc::from("call_1"),
                    name: Arc::from("read"),
                    arguments: Arc::from("{}"),
                }),
                ContentBlock::ToolCall(ToolCall {
                    id: Arc::from("call_2"),
                    name: Arc::from("read"),
                    arguments: Arc::from("{}"),
                }),
            ],
            Usage::default(),
            StopReason::Stop,
        );
        let tool_with_image = |id: &str, mime: &str| {
            Message::tool(ToolResult {
                call_id: Arc::from(id),
                content: "Read image file".to_string(),
                is_error: false,
                usage: None,
                attachments: vec![image_attachment(mime)],
            })
        };
        let request = CompletionRequest {
            model: "test".to_string(),
            messages: vec![
                Message::user("look"),
                assistant,
                tool_with_image("call_1", "image/png"),
                tool_with_image("call_2", "image/jpeg"),
            ],
            ..Default::default()
        };
        let body_value = request_body(&request, false, false);
        let messages = body_value["messages"].as_array().unwrap();
        assert_eq!(messages.len(), 5);
        assert_eq!(messages[2]["role"], json!("tool"));
        assert_eq!(messages[3]["role"], json!("tool"));
        assert_eq!(messages[4]["role"], json!("user"));
        let parts = messages[4]["content"].as_array().unwrap();
        assert_eq!(parts.len(), 3);
        assert_eq!(
            parts[1]["image_url"]["url"],
            json!("data:image/png;base64,QUJD")
        );
        assert_eq!(
            parts[2]["image_url"]["url"],
            json!("data:image/jpeg;base64,QUJD")
        );
    }

    #[test]
    fn non_vision_model_replaces_images_with_placeholder_text() {
        let call = ToolCall {
            id: Arc::from("call_1"),
            name: Arc::from("read"),
            arguments: Arc::from("{}"),
        };
        let assistant = Message::assistant_blocks(
            vec![ContentBlock::ToolCall(call)],
            Usage::default(),
            StopReason::Stop,
        );
        let tool = Message::tool(ToolResult {
            call_id: Arc::from("call_1"),
            content: "Read image file".to_string(),
            is_error: false,
            usage: None,
            attachments: vec![image_attachment("image/png")],
        });
        let request = CompletionRequest {
            model: "deepseek-v4-pro".to_string(),
            messages: vec![
                Message::user_with_attachments("look", vec![image_attachment("image/png")]),
                assistant,
                tool,
            ],
            ..Default::default()
        };
        let body_value = request_body_with_vision(&request, false, false, false);
        let serialized = serde_json::to_string(&body_value).unwrap();
        assert!(!serialized.contains("image_url"), "{serialized}");
        assert_eq!(body_value["messages"][0]["role"], json!("user"));
        assert_eq!(
            body_value["messages"][0]["content"],
            json!("look\n[image omitted: model does not support vision]")
        );
        assert_eq!(body_value["messages"][2]["role"], json!("tool"));
        assert_eq!(
            body_value["messages"][2]["content"],
            json!("Read image file\n[image omitted: model does not support vision]")
        );
        let messages = body_value["messages"].as_array().unwrap();
        assert_eq!(messages.len(), 3);
    }

    #[test]
    fn provider_kind_resolves_catalog_vision_support() {
        let provider = OpenAiProvider::new("http://localhost/v1", "key")
            .unwrap()
            .with_provider_kind("deepseek");
        assert!(provider.supports_images("deepseek-flash"));
        assert!(!provider.supports_images("deepseek-v4-pro"));
        assert_eq!(provider.name(), "deepseek");
        assert_eq!(provider.resolved_name(), "deepseek");
        let openrouter = provider.with_provider_kind("openrouter");
        assert!(openrouter.supports_images("deepseek/deepseek-v4-pro"));
        assert_eq!(openrouter.name(), "openrouter");
    }

    #[test]
    fn unsupported_attachment_modality_is_rejected() {
        let request = CompletionRequest {
            model: "test".to_string(),
            messages: vec![Message::user_with_attachments(
                "listen",
                vec![image_attachment("audio/wav")],
            )],
            ..Default::default()
        };
        let error = ChatRequest::try_new(&request, RequestOptions::default())
            .err()
            .expect("audio must be rejected");
        assert!(error.to_string().contains("unsupported attachment type"));
    }

    fn pdf_attachment(name: &str) -> AttachmentBlock {
        AttachmentBlock {
            mime: Arc::from("application/pdf"),
            data: Arc::from("JVBERi0xLjcK"),
            name: Some(Arc::from(name)),
            width: None,
            height: None,
            bytes: 9,
        }
    }

    #[test]
    fn user_message_with_pdf_maps_to_file_part() {
        let request = CompletionRequest {
            model: "test".to_string(),
            messages: vec![Message::user_with_attachments(
                "summarize",
                vec![pdf_attachment("spec.pdf")],
            )],
            ..Default::default()
        };
        let body_value = request_body(&request, false, false);
        let content = &body_value["messages"][0]["content"];
        assert_eq!(content[0]["type"], json!("text"));
        assert_eq!(content[1]["type"], json!("file"));
        assert_eq!(content[1]["file"]["filename"], json!("spec.pdf"));
        assert_eq!(
            content[1]["file"]["file_data"],
            json!("data:application/pdf;base64,JVBERi0xLjcK")
        );
    }

    #[test]
    fn tool_result_pdf_becomes_a_followup_file_message() {
        let assistant = Message::assistant_blocks(
            vec![ContentBlock::ToolCall(ToolCall {
                id: Arc::from("call_1"),
                name: Arc::from("read"),
                arguments: Arc::from("{}"),
            })],
            Usage::default(),
            StopReason::Stop,
        );
        let tool = Message::tool(ToolResult {
            call_id: Arc::from("call_1"),
            content: "Read document [application/pdf]".to_string(),
            is_error: false,
            usage: None,
            attachments: vec![pdf_attachment("spec.pdf")],
        });
        let request = CompletionRequest {
            model: "test".to_string(),
            messages: vec![Message::user("look"), assistant, tool],
            ..Default::default()
        };
        let body_value = request_body(&request, false, false);
        let messages = body_value["messages"].as_array().unwrap();
        assert_eq!(messages.len(), 4);
        assert_eq!(messages[2]["role"], json!("tool"));
        assert_eq!(messages[3]["role"], json!("user"));
        assert_eq!(
            messages[3]["content"][0]["text"],
            json!("Attached file(s) from tool result:")
        );
        assert_eq!(messages[3]["content"][1]["type"], json!("file"));
        assert_eq!(
            messages[3]["content"][1]["file"]["filename"],
            json!("spec.pdf")
        );
    }

    #[test]
    fn non_document_model_omits_pdf_with_placeholder() {
        let request = CompletionRequest {
            model: "deepseek-flash".to_string(),
            messages: vec![Message::user_with_attachments(
                "summarize",
                vec![pdf_attachment("spec.pdf")],
            )],
            ..Default::default()
        };
        let body_value = request_body_with_options(
            &request,
            RequestOptions {
                supports_documents: false,
                ..RequestOptions::default()
            },
        );
        let serialized = serde_json::to_string(&body_value).unwrap();
        assert!(!serialized.contains("\"file\""), "{serialized}");
        assert_eq!(
            body_value["messages"][0]["content"],
            json!("summarize\n[document omitted: model does not support document input]")
        );
    }

    #[test]
    fn request_budget_keeps_newest_attachments_and_omits_oldest() {
        let image = |name: &str| AttachmentBlock {
            mime: Arc::from("image/png"),
            data: Arc::from("QUJD"),
            name: Some(Arc::from(name)),
            width: Some(1),
            height: Some(1),
            bytes: 3,
        };
        let messages: Vec<Message> = (0..4)
            .map(|index| {
                Message::user_with_attachments(format!("turn {index}"), vec![image("shot.png")])
            })
            .collect();
        let decisions = plan_attachments_with_budget(&messages, true, true, 2, 1024);
        assert_eq!(decisions[0], vec![AttachmentDecision::OmitBudget]);
        assert_eq!(decisions[1], vec![AttachmentDecision::OmitBudget]);
        assert_eq!(decisions[2], vec![AttachmentDecision::Keep]);
        assert_eq!(decisions[3], vec![AttachmentDecision::Keep]);

        let byte_decisions = plan_attachments_with_budget(&messages, true, true, 10, 8);
        assert_eq!(byte_decisions[0], vec![AttachmentDecision::OmitBudget]);
        assert_eq!(byte_decisions[1], vec![AttachmentDecision::OmitBudget]);
        assert_eq!(byte_decisions[2], vec![AttachmentDecision::Keep]);
        assert_eq!(byte_decisions[3], vec![AttachmentDecision::Keep]);

        let mixed = vec![
            Message::user_with_attachments(
                "old",
                vec![AttachmentBlock {
                    mime: Arc::from("application/pdf"),
                    data: Arc::from("QUJD"),
                    name: Some(Arc::from("spec.pdf")),
                    width: None,
                    height: None,
                    bytes: 3,
                }],
            ),
            Message::user("plain"),
            Message::user_with_attachments("new", vec![image("now.png")]),
        ];
        let doc_decisions = plan_attachments_with_budget(&mixed, true, true, 10, 4);
        assert_eq!(doc_decisions[0], vec![AttachmentDecision::OmitBudget]);
        assert_eq!(doc_decisions[1], Vec::<AttachmentDecision>::new());
        assert_eq!(doc_decisions[2], vec![AttachmentDecision::Keep]);
    }

    #[test]
    fn request_image_count_budget_applies_to_real_conversion() {
        let image = image_attachment("image/png");
        let messages: Vec<Message> = (0..(MAX_REQUEST_IMAGES + 3))
            .map(|index| {
                Message::user_with_attachments(format!("turn {index}"), vec![image.clone()])
            })
            .collect();
        let request = CompletionRequest {
            model: "test".to_string(),
            messages,
            ..Default::default()
        };
        let body_value = request_body(&request, false, false);
        let serialized = serde_json::to_string(&body_value).unwrap();
        assert_eq!(
            serialized.matches("\"image_url\":{").count(),
            MAX_REQUEST_IMAGES
        );
        let messages = body_value["messages"].as_array().unwrap();
        for message in messages.iter().take(3) {
            let content = message["content"]
                .as_str()
                .expect("omitted message is text");
            assert!(
                content.contains("[image omitted: request image budget reached]"),
                "{content}"
            );
        }
        let kept = messages[MAX_REQUEST_IMAGES + 2]["content"][1]["type"].clone();
        assert_eq!(kept, json!("image_url"));
    }

    #[test]
    fn assistant_bridge_satisfies_mistral_style_tool_alternation() {
        let call = ToolCall {
            id: Arc::from("call_1"),
            name: Arc::from("read"),
            arguments: Arc::from("{}"),
        };
        let assistant = Message::assistant_blocks(
            vec![ContentBlock::ToolCall(call)],
            Usage::default(),
            StopReason::Stop,
        );
        let tool = Message::tool(ToolResult {
            call_id: Arc::from("call_1"),
            content: "Read image file [image/png]".to_string(),
            is_error: false,
            usage: None,
            attachments: vec![image_attachment("image/png")],
        });
        let request = CompletionRequest {
            model: "test".to_string(),
            messages: vec![
                Message::user("look"),
                assistant.clone(),
                tool.clone(),
                Message::user("follow up"),
            ],
            ..Default::default()
        };
        let body_value = request_body_with_options(
            &request,
            RequestOptions {
                assistant_after_tool_result: true,
                ..RequestOptions::default()
            },
        );
        let messages = body_value["messages"].as_array().unwrap();
        assert_eq!(messages.len(), 6);
        assert_eq!(messages[2]["role"], json!("tool"));
        assert_eq!(messages[3]["role"], json!("assistant"));
        assert_eq!(messages[3]["content"], json!(ASSISTANT_BRIDGE));
        assert_eq!(messages[4]["role"], json!("user"));
        assert_eq!(
            messages[4]["content"][0]["text"],
            json!("Attached image(s) from tool result:")
        );
        assert_eq!(messages[5]["role"], json!("user"));
        assert_eq!(messages[5]["content"], json!("follow up"));

        let request_without_image = CompletionRequest {
            model: "test".to_string(),
            messages: vec![
                Message::user("look"),
                assistant,
                Message::tool(ToolResult {
                    call_id: Arc::from("call_1"),
                    content: "ok".to_string(),
                    is_error: false,
                    usage: None,
                    attachments: Vec::new(),
                }),
                Message::user("follow up"),
            ],
            ..Default::default()
        };
        let body_value = request_body_with_options(
            &request_without_image,
            RequestOptions {
                assistant_after_tool_result: true,
                ..RequestOptions::default()
            },
        );
        let messages = body_value["messages"].as_array().unwrap();
        assert_eq!(messages.len(), 5);
        assert_eq!(messages[3]["role"], json!("assistant"));
        assert_eq!(messages[4]["role"], json!("user"));
        assert_eq!(messages[4]["content"], json!("follow up"));
    }

    #[test]
    fn usage_maps_cached_tokens() {
        let usage = parse_usage(&json!({
            "prompt_tokens": 12,
            "completion_tokens": 3,
            "prompt_tokens_details": { "cached_tokens": 7 }
        }));
        assert_eq!(
            usage,
            Usage {
                input: 12,
                output: 3,
                cache_read: 7,
                cache_write: 0,
                cost_usd: None,
            }
        );
    }

    #[test]
    fn usage_maps_deepseek_native_cache_hit_tokens() {
        let usage = parse_usage(&json!({
            "prompt_tokens": 100,
            "completion_tokens": 8,
            "prompt_cache_hit_tokens": 64,
            "prompt_cache_miss_tokens": 36
        }));
        assert_eq!(usage.input, 100);
        assert_eq!(usage.output, 8);
        assert_eq!(usage.cache_read, 64);
    }

    #[test]
    fn usage_prefers_nested_cached_tokens_when_both_are_present() {
        let usage = parse_usage(&json!({
            "prompt_tokens": 100,
            "completion_tokens": 8,
            "prompt_tokens_details": { "cached_tokens": 50 },
            "prompt_cache_hit_tokens": 64
        }));
        assert_eq!(usage.cache_read, 50);
    }

    #[test]
    fn usage_maps_provider_reported_cost() {
        let usage = parse_usage(&json!({
            "prompt_tokens": 10,
            "completion_tokens": 2,
            "cost": 0.00042
        }));
        assert_eq!(usage.cost_usd, Some(0.00042));
    }

    #[tokio::test]
    async fn retries_rate_limit_then_streams() {
        use std::io::{Read, Write};
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            // First attempt: 429 with server advice.
            let (mut socket, _) = listener.accept().unwrap();
            let mut request = [0u8; 8192];
            let _ = socket.read(&mut request);
            let _ = socket.write_all(
                b"HTTP/1.1 429 Too Many Requests\r\nRetry-After: 0\r\nConnection: close\r\nContent-Length: 4\r\n\r\nslow",
            );
            let _ = socket.flush();

            // Second attempt: a normal SSE stream.
            let (mut socket, _) = listener.accept().unwrap();
            let _ = socket.read(&mut request);
            let body = concat!(
                "data: {\"choices\":[{\"delta\":{\"content\":\"ok\"},\"finish_reason\":\"stop\"}]}\n\n",
                "data: [DONE]\n\n"
            );
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{}",
                body.len(),
                body
            );
            let _ = socket.write_all(response.as_bytes());
            let _ = socket.flush();
        });

        let policy = RetryPolicy {
            max_attempts: 3,
            base_delay: std::time::Duration::from_millis(1),
            max_delay: std::time::Duration::from_millis(10),
            retry_on: crate::retry::RetryOn::default(),
        };
        let provider = OpenAiProvider::new(format!("http://{address}/v1"), "test-key")
            .unwrap()
            .with_retry_policy(policy);
        let mut stream = provider
            .stream(
                CompletionRequest {
                    model: "test-model".to_string(),
                    messages: vec![Message::user("hi")],
                    ..Default::default()
                },
                CancellationToken::new(),
            )
            .await
            .unwrap();

        let mut text = String::new();
        while let Some(event) = stream.next().await {
            match event.unwrap() {
                ProviderEvent::Text(delta) => text.push_str(&delta),
                ProviderEvent::Done { .. } => break,
                _ => {}
            }
        }
        server.join().unwrap();
        assert_eq!(text, "ok");
    }

    #[tokio::test]
    async fn client_errors_fail_without_retry() {
        use std::io::{Read, Write};
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (mut socket, _) = listener.accept().unwrap();
            let mut request = [0u8; 8192];
            let _ = socket.read(&mut request);
            let _ = socket.write_all(
                b"HTTP/1.1 400 Bad Request\r\nConnection: close\r\nContent-Length: 13\r\n\r\nbad request!x",
            );
            let _ = socket.flush();
        });

        let policy = RetryPolicy {
            max_attempts: 4,
            base_delay: std::time::Duration::from_millis(1),
            max_delay: std::time::Duration::from_millis(10),
            retry_on: crate::retry::RetryOn::default(),
        };
        let provider = OpenAiProvider::new(format!("http://{address}/v1"), "test-key")
            .unwrap()
            .with_retry_policy(policy);
        let error = provider
            .stream(
                CompletionRequest {
                    model: "test-model".to_string(),
                    messages: vec![Message::user("hi")],
                    ..Default::default()
                },
                CancellationToken::new(),
            )
            .await
            .err()
            .expect("400 must fail");
        server.join().unwrap();
        assert_eq!(error.status(), Some(400));
        assert!(!error.is_retryable());
    }

    #[tokio::test]
    async fn streams_sse_over_http() {
        use std::io::{Read, Write};
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (mut socket, _) = listener.accept().unwrap();
            let mut request = [0u8; 8192];
            let _ = socket.read(&mut request);

            let body = concat!(
                "data: {\"choices\":[{\"delta\":{\"reasoning_content\":\"plan\"}}]}\n\n",
                "data: {\"choices\":[{\"delta\":{\"content\":\"Hello\"}}]}\n\n",
                "data: {\"choices\":[{\"delta\":{\"content\":\" world\"},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":5,\"completion_tokens\":2}}\n\n",
                "data: [DONE]\n\n"
            );
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{}",
                body.len(),
                body
            );
            let _ = socket.write_all(response.as_bytes());
            let _ = socket.flush();
        });

        let provider = OpenAiProvider::new(format!("http://{address}/v1"), "test-key").unwrap();
        let mut stream = provider
            .stream(
                CompletionRequest {
                    model: "test-model".to_string(),
                    messages: vec![Message::user("hi")],
                    ..Default::default()
                },
                CancellationToken::new(),
            )
            .await
            .unwrap();

        let mut text = String::new();
        let mut reasoning = String::new();
        let mut usage = None;
        let mut stop = None;
        while let Some(event) = stream.next().await {
            match event.unwrap() {
                ProviderEvent::Text(delta) => text.push_str(&delta),
                ProviderEvent::Reasoning(delta) => reasoning.push_str(&delta),
                ProviderEvent::ReasoningItem(_) => {}
                ProviderEvent::Usage(next) => usage = Some(next),
                ProviderEvent::Done { stop: next } => {
                    stop = Some(next);
                    break;
                }
                ProviderEvent::ToolCallDelta { .. } => {
                    panic!("unexpected tool call delta")
                }
            }
        }
        server.join().unwrap();

        assert_eq!(text, "Hello world");
        assert_eq!(reasoning, "plan");
        assert_eq!(stop, Some(StopReason::Stop));
        assert_eq!(usage.unwrap().input, 5);
    }

    #[tokio::test]
    async fn null_error_field_does_not_abort_stream() {
        use std::io::{Read, Write};
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (mut socket, _) = listener.accept().unwrap();
            let mut request = [0u8; 8192];
            let _ = socket.read(&mut request);
            let body = concat!(
                "data: {\"error\":null,\"choices\":[{\"delta\":{\"content\":\"ok\"}}]}\n\n",
                "data: {\"error\":null,\"choices\":[{\"delta\":{\"content\":\"!\"},\"finish_reason\":\"stop\"}]}\n\n",
                "data: [DONE]\n\n"
            );
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{}",
                body.len(),
                body
            );
            let _ = socket.write_all(response.as_bytes());
            let _ = socket.flush();
        });

        let provider = OpenAiProvider::new(format!("http://{address}/v1"), "test-key").unwrap();
        let mut stream = provider
            .stream(
                CompletionRequest {
                    model: "test-model".to_string(),
                    messages: vec![Message::user("hi")],
                    ..Default::default()
                },
                CancellationToken::new(),
            )
            .await
            .unwrap();
        let mut text = String::new();
        let mut done = false;
        while let Some(event) = stream.next().await {
            match event.unwrap() {
                ProviderEvent::Text(delta) => text.push_str(&delta),
                ProviderEvent::Done { .. } => {
                    done = true;
                    break;
                }
                _ => {}
            }
        }
        server.join().unwrap();
        assert!(done);
        assert_eq!(text, "ok!");
    }

    #[tokio::test]
    async fn streams_tool_call_deltas() {
        use std::io::{Read, Write};
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (mut socket, _) = listener.accept().unwrap();
            let mut request = [0u8; 8192];
            let _ = socket.read(&mut request);
            let body = concat!(
                "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_1\",\"function\":{\"name\":\"read\",\"arguments\":\"{\\\"path\\\":\"}}]}}]}\n\n",
                "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"arguments\":\"\\\"a.txt\\\"}\"}}]},\"finish_reason\":\"tool_calls\"}]}\n\n",
                "data: [DONE]\n\n"
            );
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{}",
                body.len(),
                body
            );
            let _ = socket.write_all(response.as_bytes());
            let _ = socket.flush();
        });

        let provider = OpenAiProvider::new(format!("http://{address}/v1"), "test-key").unwrap();
        let mut stream = provider
            .stream(
                CompletionRequest {
                    model: "test-model".to_string(),
                    ..Default::default()
                },
                CancellationToken::new(),
            )
            .await
            .unwrap();

        let mut arguments = String::new();
        while let Some(event) = stream.next().await {
            match event.unwrap() {
                ProviderEvent::ToolCallDelta {
                    index,
                    id,
                    name,
                    arguments: delta,
                } => {
                    assert_eq!(index, 0);
                    if let Some(id) = id {
                        assert_eq!(id.as_ref(), "call_1");
                    }
                    if let Some(name) = name {
                        assert_eq!(name.as_ref(), "read");
                    }
                    arguments.push_str(&delta);
                }
                ProviderEvent::Done { .. } => break,
                _ => {}
            }
        }
        server.join().unwrap();
        assert_eq!(arguments, "{\"path\":\"a.txt\"}");
    }

    #[tokio::test]
    async fn eof_without_finish_reason_reports_an_incomplete_stream() {
        use std::io::{Read, Write};
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (mut socket, _) = listener.accept().unwrap();
            let mut request = [0u8; 8192];
            let _ = socket.read(&mut request);
            let body = "data: {\"choices\":[{\"delta\":{\"content\":\"partial\"}}]}\n\n";
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{}",
                body.len(),
                body
            );
            let _ = socket.write_all(response.as_bytes());
        });
        let provider = OpenAiProvider::new(format!("http://{address}/v1"), "test-key").unwrap();
        let mut stream = provider
            .stream(
                CompletionRequest {
                    model: "test-model".to_string(),
                    ..Default::default()
                },
                CancellationToken::new(),
            )
            .await
            .unwrap();
        assert!(matches!(
            stream.next().await.unwrap().unwrap(),
            ProviderEvent::Text(_)
        ));
        let error = stream.next().await.unwrap().unwrap_err();
        assert!(matches!(error, ProviderError::StreamIncomplete));
        assert!(error.is_retryable());
        server.join().unwrap();
    }

    #[tokio::test]
    async fn content_filter_finish_reason_fails_the_stream() {
        use std::io::{Read, Write};
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (mut socket, _) = listener.accept().unwrap();
            let mut request = [0u8; 8192];
            let _ = socket.read(&mut request);
            let body = "data: {\"choices\":[{\"delta\":{\"content\":\"blocked\"},\"finish_reason\":\"content_filter\"}]}\n\n";
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{}",
                body.len(),
                body
            );
            let _ = socket.write_all(response.as_bytes());
        });
        let provider = OpenAiProvider::new(format!("http://{address}/v1"), "test-key").unwrap();
        let mut stream = provider
            .stream(
                CompletionRequest {
                    model: "test-model".to_string(),
                    ..Default::default()
                },
                CancellationToken::new(),
            )
            .await
            .unwrap();
        assert!(matches!(
            stream.next().await.unwrap().unwrap(),
            ProviderEvent::Text(_)
        ));
        let error = stream.next().await.unwrap().unwrap_err();
        assert!(error.to_string().contains("content_filter"));
        server.join().unwrap();
    }

    #[test]
    fn unknown_and_filtered_finish_reasons_are_errors() {
        assert!(matches!(map_stop("stop"), Ok(StopReason::Stop)));
        assert!(matches!(map_stop("length"), Ok(StopReason::Length)));
        assert!(map_stop("content_filter").is_err());
        assert!(map_stop("network_error").is_err());
        assert!(map_stop("something_new").is_err());
    }
}
