use async_stream::try_stream;
use async_trait::async_trait;
use futures_util::stream::BoxStream;
#[cfg(test)]
use futures_util::stream::StreamExt;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::Arc;
use tcode_core::{
    AttachmentBlock, CompletionRequest, ContentBlock, Provider, ProviderError, ProviderEvent, Role,
    StopReason, ToolSpec, Usage,
};
use tokio_util::sync::CancellationToken;

use crate::attachments::{plan_attachments, AttachmentDecision, Omissions};
use crate::retry::RetryPolicy;
use crate::sse::SseDecoder;
use crate::transport::{build_client, next_chunk, send_with_retry, with_session_header};
use tcode_core::util::truncate_chars;

const ANTHROPIC_VERSION: &str = "2023-06-01";

/// Behavior that differs between the models gateways serve over this wire.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct MessageOptions {
    /// Send `off` as an explicit switch for models that think by default.
    pub(crate) explicit_off: bool,
    /// Send the effort level itself instead of a token budget.
    pub(crate) native_effort: bool,
}

#[derive(Clone)]
pub struct AnthropicProvider {
    client: reqwest::Client,
    base_url: String,
    api_key: String,
    bearer_auth: bool,
    options: MessageOptions,
    session_header: Option<&'static str>,
    retry: RetryPolicy,
}

impl AnthropicProvider {
    pub fn new(
        base_url: impl Into<String>,
        api_key: impl Into<String>,
    ) -> Result<Self, ProviderError> {
        let client = build_client()?;
        Ok(Self {
            client,
            base_url: base_url.into().trim_end_matches('/').to_string(),
            api_key: api_key.into(),
            bearer_auth: false,
            options: MessageOptions::default(),
            session_header: None,
            retry: RetryPolicy::default(),
        })
    }

    pub fn with_retry_policy(mut self, policy: RetryPolicy) -> Self {
        self.retry = policy;
        self
    }

    /// Authenticates with `Authorization: Bearer` instead of `x-api-key`.
    pub fn with_bearer_auth(mut self, enabled: bool) -> Self {
        self.bearer_auth = enabled;
        self
    }

    pub(crate) fn with_options(mut self, options: MessageOptions) -> Self {
        self.options = options;
        self
    }

    /// Sends the session's cache key in `header` for gateway attribution.
    pub fn with_session_header(mut self, header: &'static str) -> Self {
        self.session_header = Some(header);
        self
    }
}

#[async_trait]
impl Provider for AnthropicProvider {
    fn name(&self) -> &str {
        "anthropic"
    }

    async fn stream(
        &self,
        request: CompletionRequest,
        cancel: CancellationToken,
    ) -> Result<BoxStream<'static, Result<ProviderEvent, ProviderError>>, ProviderError> {
        let url = if self.base_url.ends_with("/messages") {
            self.base_url.clone()
        } else {
            format!("{}/messages", self.base_url)
        };
        let body = build_request(&request, self.options)?;
        let response = send_with_retry(&self.retry, &cancel, || {
            let builder = self.client.post(&url);
            let builder = if self.bearer_auth {
                builder.bearer_auth(&self.api_key)
            } else {
                builder.header("x-api-key", &self.api_key)
            };
            with_session_header(
                builder,
                self.session_header,
                request.prompt_cache_key.as_deref(),
            )
            .header("anthropic-version", ANTHROPIC_VERSION)
            .header("content-type", "application/json")
            .json(&body)
        })
        .await?;

        let mut chunks = response.bytes_stream();
        let events = try_stream! {
            let mut decoder = SseDecoder::new();
            let mut stop = StopReason::Stop;
            let mut input_tokens = 0u64;
            let mut output_tokens = 0u64;
            let mut cache_read = 0u64;
            let mut cache_write = 0u64;
            let mut cost_usd = None;
            let mut billed_usage = Value::Null;
            let mut saw_terminal = false;
            // Open thinking blocks by index, rebuilt to be sent back unchanged.
            let mut thinking_blocks: HashMap<usize, Value> = HashMap::new();

            'stream: loop {
                let Some(chunk) = next_chunk(&mut chunks, &cancel).await? else { break };
                for data in decoder.push(&chunk)? {
                    if data.trim().is_empty() || data.trim() == "[DONE]" {
                        continue;
                    }
                    let value: Value = serde_json::from_str(&data).map_err(|error| {
                        ProviderError::Json(format!("{error}: {}", truncate_chars(&data, 500)))
                    })?;
                    match value.get("type").and_then(Value::as_str).unwrap_or("") {
                        "error" => {
                            let error = value.get("error").unwrap_or(&value);
                            Err(crate::stream_error::from_stream_error(
                                error,
                                "anthropic stream error",
                            ))?;
                        }
                        "message_start" => {
                            if let Some(usage) = value.pointer("/message/usage") {
                                input_tokens = usage
                                    .get("input_tokens")
                                    .and_then(Value::as_u64)
                                    .unwrap_or(0);
                                cache_read = usage
                                    .get("cache_read_input_tokens")
                                    .and_then(Value::as_u64)
                                    .unwrap_or(0);
                                cache_write = usage
                                    .get("cache_creation_input_tokens")
                                    .and_then(Value::as_u64)
                                    .unwrap_or(0);
                            }
                        }
                        "content_block_start" => {
                            let index = value.get("index").and_then(Value::as_u64).unwrap_or(0)
                                as usize;
                            let Some(block) = value.get("content_block") else {
                                continue;
                            };
                            if matches!(
                                    block.get("type").and_then(Value::as_str),
                                    Some("thinking" | "redacted_thinking")
                                )
                            {
                                thinking_blocks.insert(index, block.clone());
                            }
                            match block.get("type").and_then(Value::as_str) {
                                Some("text") => {
                                    if let Some(text) = block.get("text").and_then(Value::as_str) {
                                        if !text.is_empty() {
                                            yield ProviderEvent::Text(Arc::from(text));
                                        }
                                    }
                                }
                                Some("thinking") => {
                                    if let Some(text) = block.get("thinking").and_then(Value::as_str) {
                                        if !text.is_empty() {
                                            yield ProviderEvent::Reasoning(Arc::from(text));
                                        }
                                    }
                                }
                                Some("tool_use") => {
                                    let id = block.get("id").and_then(Value::as_str).unwrap_or("");
                                    let name = block.get("name").and_then(Value::as_str).unwrap_or("");
                                    yield ProviderEvent::ToolCallDelta {
                                        index,
                                        id: (!id.is_empty()).then(|| Arc::from(id)),
                                        name: (!name.is_empty()).then(|| Arc::from(name)),
                                        arguments: Arc::from(""),
                                    };
                                    if let Some(input) = block.get("input").filter(|input| {
                                        input.as_object().is_some_and(|object| !object.is_empty())
                                    }) {
                                        yield ProviderEvent::ToolCallDelta {
                                            index,
                                            id: None,
                                            name: None,
                                            arguments: Arc::from(input.to_string()),
                                        };
                                    }
                                }
                                _ => {}
                            }
                        }
                        "content_block_delta" => {
                            let index = value.get("index").and_then(Value::as_u64).unwrap_or(0)
                                as usize;
                            let Some(delta) = value.get("delta") else {
                                continue;
                            };
                            if let Some(block) = thinking_blocks.get_mut(&index) {
                                extend_thinking(block, delta);
                            }
                            match delta.get("type").and_then(Value::as_str) {
                                Some("text_delta") => {
                                    if let Some(text) = delta.get("text").and_then(Value::as_str) {
                                        if !text.is_empty() {
                                            yield ProviderEvent::Text(Arc::from(text));
                                        }
                                    }
                                }
                                Some("thinking_delta") => {
                                    if let Some(text) = delta.get("thinking").and_then(Value::as_str) {
                                        if !text.is_empty() {
                                            yield ProviderEvent::Reasoning(Arc::from(text));
                                        }
                                    }
                                }
                                Some("input_json_delta") => {
                                    if let Some(partial) = delta.get("partial_json").and_then(Value::as_str) {
                                        if !partial.is_empty() {
                                            yield ProviderEvent::ToolCallDelta {
                                                index,
                                                id: None,
                                                name: None,
                                                arguments: Arc::from(partial),
                                            };
                                        }
                                    }
                                }
                                _ => {}
                            }
                        }
                        "content_block_stop" => {
                            let index = value.get("index").and_then(Value::as_u64).unwrap_or(0)
                                as usize;
                            if let Some(block) = thinking_blocks.remove(&index) {
                                yield ProviderEvent::ReasoningItem(Arc::from(block.to_string()));
                            }
                        }
                        "message_delta" => {
                            if let Some(reason) = value.pointer("/delta/stop_reason").and_then(Value::as_str) {
                                stop = map_stop(reason);
                            }
                            if let Some(tokens) = value.pointer("/usage/output_tokens").and_then(Value::as_u64) {
                                output_tokens = tokens;
                            }
                            if let Some(usage) = value.get("usage") {
                                billed_usage = usage.clone();
                            }
                            // Gateways add the charged amount; Anthropic omits it.
                            if let Some(cost) = value.pointer("/usage/cost").and_then(Value::as_f64) {
                                cost_usd = Some(cost);
                            }
                        }
                        "message_stop" => {
                            saw_terminal = true;
                            break 'stream;
                        }
                        _ => {}
                    }
                }
            }
            if cancel.is_cancelled() {
                Err(ProviderError::Cancelled)?;
            }
            if !saw_terminal {
                Err(ProviderError::StreamIncomplete)?;
            }
            let mut usage = Usage {
                input: input_tokens + cache_read + cache_write,
                output: output_tokens,
                cache_read,
                cache_write,
                cost_usd,
            };
            crate::gateway::apply_billed_tokens(&mut usage, &billed_usage);
            yield ProviderEvent::Usage(usage);
            yield ProviderEvent::Done { stop };
        };

        Ok(Box::pin(events))
    }
}

/// Applies a streamed delta to a thinking block. The first `signature_delta`
/// replaces the empty signature the block started with.
fn extend_thinking(block: &mut Value, delta: &Value) {
    let (field, text) = match delta.get("type").and_then(Value::as_str) {
        Some("thinking_delta") => ("thinking", &delta["thinking"]),
        Some("signature_delta") => ("signature", &delta["signature"]),
        _ => return,
    };
    let current = block[field].as_str().unwrap_or("");
    block[field] = json!(format!("{current}{}", text.as_str().unwrap_or("")));
}

fn build_request(
    request: &CompletionRequest,
    options: MessageOptions,
) -> Result<Value, ProviderError> {
    let off = request.reasoning_effort.as_deref() == Some("off");
    let mut system = request.system.clone().unwrap_or_default();
    let mut messages: Vec<Value> = Vec::new();
    let mut last_was_tool = false;
    let planned = plan_attachments(&request.messages, true, true);
    for (message_index, message) in request.messages.iter().enumerate() {
        let decisions = &planned[message_index];
        match message.role {
            Role::System => {
                let text = message.text();
                if !text.trim().is_empty() {
                    if !system.is_empty() {
                        system.push_str("\n\n");
                    }
                    system.push_str(&text);
                }
            }
            Role::User => {
                let mut content = Vec::new();
                let mut omissions = Omissions::default();
                let mut attachment_index = 0usize;
                for block in &message.blocks {
                    match block {
                        ContentBlock::Text(text) => {
                            content.push(json!({"type": "text", "text": text.as_ref()}));
                        }
                        ContentBlock::Attachment(attachment) => {
                            let decision = decisions
                                .get(attachment_index)
                                .copied()
                                .unwrap_or(AttachmentDecision::Keep);
                            attachment_index += 1;
                            match decision {
                                AttachmentDecision::Keep => {
                                    content.push(attachment_block(attachment));
                                }
                                AttachmentDecision::OmitUnsupported
                                | AttachmentDecision::OmitBudget => {
                                    omissions.record(attachment.modality(), decision);
                                }
                            }
                        }
                        _ => {}
                    }
                }
                if let Some(note) = omissions.note() {
                    content.push(json!({"type": "text", "text": note}));
                }
                if content.is_empty() {
                    content.push(json!({"type": "text", "text": "(empty)"}));
                }
                push_message(&mut messages, "user", content);
                last_was_tool = false;
            }
            Role::Assistant => {
                let mut content = Vec::new();
                for block in &message.blocks {
                    match block {
                        ContentBlock::Text(text) => {
                            if !text.is_empty() {
                                content.push(json!({"type": "text", "text": text.as_ref()}));
                            }
                        }
                        // The API rejects thinking blocks while thinking is off.
                        ContentBlock::ReasoningItem { data, .. } if !off => {
                            if let Ok(block) = serde_json::from_str::<Value>(data) {
                                if matches!(
                                    block["type"].as_str(),
                                    Some("thinking" | "redacted_thinking")
                                ) {
                                    content.push(block);
                                }
                            }
                        }
                        ContentBlock::ToolCall(call) => {
                            let input: Value =
                                serde_json::from_str(&call.arguments).unwrap_or_else(|_| json!({}));
                            content.push(json!({
                                "type": "tool_use",
                                "id": call.id.as_ref(),
                                "name": call.name.as_ref(),
                                "input": input,
                            }));
                        }
                        _ => {}
                    }
                }
                if content.is_empty() {
                    continue;
                }
                push_message(&mut messages, "assistant", content);
                last_was_tool = false;
            }
            Role::Tool => {
                let mut content = Vec::new();
                let mut attachment_index = 0usize;
                for result in message.tool_results() {
                    let mut tool_content = vec![json!({
                        "type": "text",
                        "text": result.content,
                    })];
                    let mut omissions = Omissions::default();
                    for attachment in &result.attachments {
                        let decision = decisions
                            .get(attachment_index)
                            .copied()
                            .unwrap_or(AttachmentDecision::Keep);
                        attachment_index += 1;
                        match decision {
                            AttachmentDecision::Keep => {
                                tool_content.push(attachment_block(attachment));
                            }
                            AttachmentDecision::OmitUnsupported
                            | AttachmentDecision::OmitBudget => {
                                omissions.record(attachment.modality(), decision);
                            }
                        }
                    }
                    if let Some(note) = omissions.note() {
                        tool_content.push(json!({"type": "text", "text": note}));
                    }
                    content.push(json!({
                        "type": "tool_result",
                        "tool_use_id": result.call_id.as_ref(),
                        "content": tool_content,
                        "is_error": result.is_error,
                    }));
                }
                if content.is_empty() {
                    continue;
                }
                if last_was_tool {
                    if let Some(last) = messages.last_mut() {
                        if last.get("role").and_then(Value::as_str) == Some("user") {
                            if let Some(items) =
                                last.get_mut("content").and_then(Value::as_array_mut)
                            {
                                items.extend(content);
                                continue;
                            }
                        }
                    }
                }
                messages.push(json!({"role": "user", "content": content}));
                last_was_tool = true;
            }
        }
    }
    if messages.is_empty() {
        messages.push(json!({"role": "user", "content": [{"type": "text", "text": "(empty)"}]}));
    }
    if request.json_mode {
        if !system.is_empty() {
            system.push_str("\n\n");
        }
        system.push_str("Respond with a single JSON object only.");
    }
    // Cache the growing conversation prefix through the latest user/tool-result
    // block. System and tool definitions get their own breakpoints below.
    add_message_cache_control(&mut messages);
    let adaptive = uses_adaptive_thinking(&request.model);
    let mut max_tokens = request
        .max_tokens
        .unwrap_or(if adaptive { 32_000 } else { 8192 });
    let effort = request
        .reasoning_effort
        .as_deref()
        .filter(|effort| *effort != "off");
    let thinking = effort.map(|effort| {
        if adaptive {
            return json!({"type": "adaptive", "display": "summarized"});
        }
        if options.native_effort {
            return json!({"type": "enabled"});
        }
        let budget = match effort {
            "low" | "minimal" => 1024u32,
            "high" => 8192,
            "xhigh" | "max" => 16000,
            _ => 4096,
        };
        max_tokens = max_tokens.max(budget + 4096).max(budget + 1024);
        json!({"type": "enabled", "budget_tokens": budget})
    });
    let tools: Vec<Value> = request
        .tools
        .iter()
        .enumerate()
        .map(|(index, tool): (usize, &ToolSpec)| {
            let mut value = json!({
                "name": tool.name,
                "description": tool.description,
                "input_schema": tool.parameters,
            });
            if index + 1 == request.tools.len() {
                value["cache_control"] = cache_control();
            }
            value
        })
        .collect();
    let mut body = json!({
        "model": request.model,
        "max_tokens": max_tokens,
        "messages": messages,
        "stream": true,
    });
    if !system.trim().is_empty() {
        body["system"] = json!([{
            "type": "text",
            "text": system,
            "cache_control": cache_control(),
        }]);
    }
    if !tools.is_empty() {
        body["tools"] = json!(tools);
    }
    if let Some(thinking) = thinking {
        body["thinking"] = thinking;
        if let Some(effort) = effort.filter(|_| adaptive || options.native_effort) {
            let effort = if effort == "minimal" { "low" } else { effort };
            body["output_config"] = json!({"effort": effort});
        }
    } else {
        if off && options.explicit_off {
            body["thinking"] = json!({"type": "disabled"});
        }
        if let Some(temperature) = request.temperature.filter(|_| !adaptive) {
            body["temperature"] = json!(temperature);
        }
    }
    Ok(body)
}

/// Claude 4.6 and later take adaptive thinking plus an effort level. Most of
/// them reject `budget_tokens` and sampling parameters with a 400; older models
/// only know the token budget.
fn uses_adaptive_thinking(model: &str) -> bool {
    let id = model.rsplit('/').next().unwrap_or(model);
    let Some(rest) = id.strip_prefix("claude-") else {
        return false;
    };
    let mut parts = rest.split('-').skip(1).map(str::parse::<u32>);
    let Some(Ok(major)) = parts.next() else {
        return false;
    };
    // A long number is a snapshot date, not a minor version.
    let minor = match parts.next() {
        Some(Ok(minor)) if minor < 100 => minor,
        _ => 0,
    };
    // `claude-3-5-sonnet` style ids put the version first.
    !rest.starts_with(|ch: char| ch.is_ascii_digit()) && (major, minor) >= (4, 6)
}

fn cache_control() -> Value {
    json!({"type": "ephemeral"})
}

fn add_message_cache_control(messages: &mut [Value]) {
    let Some(last) = messages.last_mut() else {
        return;
    };
    if last.get("role").and_then(Value::as_str) != Some("user") {
        return;
    }
    let Some(content) = last.get_mut("content").and_then(Value::as_array_mut) else {
        return;
    };
    for block in content.iter_mut().rev() {
        let kind = block.get("type").and_then(Value::as_str).unwrap_or("");
        if matches!(kind, "text" | "image" | "document" | "tool_result") {
            if let Some(object) = block.as_object_mut() {
                object.insert("cache_control".to_string(), cache_control());
            }
            break;
        }
    }
}

fn push_message(messages: &mut Vec<Value>, role: &str, content: Vec<Value>) {
    if let Some(last) = messages.last_mut() {
        if last.get("role").and_then(Value::as_str) == Some(role) {
            if let Some(items) = last.get_mut("content").and_then(Value::as_array_mut) {
                items.extend(content);
                return;
            }
        }
    }
    messages.push(json!({"role": role, "content": content}));
}

fn attachment_block(attachment: &AttachmentBlock) -> Value {
    match attachment.modality() {
        tcode_core::Modality::Image => json!({
            "type": "image",
            "source": {
                "type": "base64",
                "media_type": attachment.mime.as_ref(),
                "data": attachment.data.as_ref(),
            }
        }),
        tcode_core::Modality::Document => json!({
            "type": "document",
            "source": {
                "type": "base64",
                "media_type": "application/pdf",
                "data": attachment.data.as_ref(),
            }
        }),
        _ => json!({
            "type": "text",
            "text": format!("[unsupported {} attachment]", attachment.mime)
        }),
    }
}

fn map_stop(reason: &str) -> StopReason {
    match reason {
        "max_tokens" => StopReason::Length,
        _ => StopReason::Stop,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tcode_core::{Message, ToolCall};

    #[test]
    fn request_budget_omits_old_images_with_a_note() {
        let attachment = AttachmentBlock {
            mime: "image/png".into(),
            data: "QUJD".into(),
            name: Some("shot.png".into()),
            width: Some(1),
            height: Some(1),
            bytes: 3,
        };
        let messages = vec![Message::user_with_attachments(
            "many",
            (0..18).map(|_| attachment.clone()).collect(),
        )];
        let request = CompletionRequest {
            model: "claude-test".to_string(),
            messages,
            ..CompletionRequest::default()
        };
        let body = build_request(&request, MessageOptions::default()).unwrap();
        let images = body["messages"]
            .as_array()
            .unwrap()
            .iter()
            .flat_map(|message| message["content"].as_array().into_iter().flatten())
            .filter(|block| block["type"] == "image")
            .count();
        assert_eq!(images, 16);
        let text = body.to_string();
        assert!(
            text.contains("2 images omitted: request image budget reached"),
            "{text}"
        );
    }

    #[test]
    fn thinking_format_follows_the_claude_generation() {
        for model in [
            "claude-opus-4-6",
            "claude-opus-4-8",
            "claude-sonnet-5",
            "claude-fable-5-2",
            "anthropic/claude-haiku-5-5",
        ] {
            assert!(uses_adaptive_thinking(model), "{model}");
        }
        for model in [
            "claude-haiku-4-5",
            "claude-opus-4-5-20251101",
            "claude-sonnet-4-20250514",
            "claude-3-7-sonnet-20250219",
            "deepseek/deepseek-v4-pro",
        ] {
            assert!(!uses_adaptive_thinking(model), "{model}");
        }
        let body = build_request(
            &CompletionRequest {
                model: "claude-opus-5-6".to_string(),
                temperature: Some(0.0),
                ..CompletionRequest::default()
            },
            MessageOptions::default(),
        )
        .unwrap();
        assert!(body.get("temperature").is_none());
        assert!(body.get("thinking").is_none());
    }

    #[test]
    fn serializes_system_tools_and_anthropic_messages() {
        let mut assistant = Message::assistant("", Usage::default(), StopReason::Stop);
        assistant.blocks.push(ContentBlock::ToolCall(ToolCall {
            id: Arc::from("toolu_1"),
            name: Arc::from("read"),
            arguments: Arc::from(r#"{"path":"a.rs"}"#),
        }));
        let mut tool_message = Message::user("ignored");
        tool_message.role = Role::Tool;
        tool_message.blocks = vec![ContentBlock::ToolResult(tcode_core::ToolResult {
            call_id: Arc::from("toolu_1"),
            content: "file body".to_string(),
            is_error: false,
            usage: None,
            attachments: Vec::new(),
        })];
        let request = CompletionRequest {
            model: "claude-test".to_string(),
            system: Some("be concise".to_string()),
            messages: vec![Message::user("hi"), assistant, tool_message],
            tools: vec![ToolSpec {
                name: "read".to_string(),
                description: "read a file".to_string(),
                parameters: json!({"type":"object"}),
            }],
            max_tokens: Some(500),
            temperature: None,
            reasoning_effort: None,
            json_mode: false,
            prompt_cache_key: None,
        };
        let body = build_request(&request, MessageOptions::default()).unwrap();
        assert_eq!(body["system"][0]["type"], "text");
        assert_eq!(body["system"][0]["text"], "be concise");
        assert_eq!(body["system"][0]["cache_control"]["type"], "ephemeral");
        assert_eq!(body["max_tokens"], 500);
        assert_eq!(body["tools"][0]["input_schema"]["type"], "object");
        assert_eq!(body["tools"][0]["cache_control"]["type"], "ephemeral");
        assert_eq!(body["messages"][1]["content"][0]["type"], "tool_use");
        assert_eq!(body["messages"][2]["content"][0]["type"], "tool_result");
        assert_eq!(body["messages"][2]["content"][0]["tool_use_id"], "toolu_1");
        assert_eq!(
            body["messages"][2]["content"][0]["cache_control"]["type"],
            "ephemeral"
        );
        assert!(body.get("thinking").is_none());
    }

    #[test]
    fn prompt_caching_marks_only_last_tool_and_last_user_block() {
        let tool = |name: &str| ToolSpec {
            name: name.to_string(),
            description: "test".to_string(),
            parameters: json!({"type": "object"}),
        };
        let request = CompletionRequest {
            model: "claude-test".to_string(),
            system: None,
            messages: vec![
                Message::user("first"),
                Message::assistant("reply", Usage::default(), StopReason::Stop),
                Message::user("last"),
            ],
            tools: vec![tool("read"), tool("edit")],
            max_tokens: None,
            temperature: None,
            reasoning_effort: None,
            json_mode: false,
            prompt_cache_key: None,
        };
        let body = build_request(&request, MessageOptions::default()).unwrap();
        assert!(body.get("system").is_none());
        assert!(body["tools"][0].get("cache_control").is_none());
        assert_eq!(body["tools"][1]["cache_control"]["type"], "ephemeral");
        assert!(body["messages"][0]["content"][0]
            .get("cache_control")
            .is_none());
        assert_eq!(
            body["messages"][2]["content"][0]["cache_control"]["type"],
            "ephemeral"
        );

        let assistant_last = CompletionRequest {
            messages: vec![Message::assistant(
                "reply",
                Usage::default(),
                StopReason::Stop,
            )],
            tools: Vec::new(),
            system: None,
            ..request
        };
        let body = build_request(&assistant_last, MessageOptions::default()).unwrap();
        assert!(body["messages"][0]["content"][0]
            .get("cache_control")
            .is_none());
    }

    #[tokio::test]
    async fn streams_text_tools_and_usage_over_http() {
        use std::io::{Read, Write};
        use std::net::TcpListener;
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let body = concat!(
            "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":10,\"cache_read_input_tokens\":2,\"cache_creation_input_tokens\":1}}}\n\n",
            "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
            "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"hi\"}}\n\n",
            "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":1,\"content_block\":{\"type\":\"tool_use\",\"id\":\"toolu_1\",\"name\":\"read\",\"input\":{}}}\n\n",
            "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":1,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"{\\\"path\\\":\\\"a\\\"}\"}}\n\n",
            "event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"tool_use\"},\"usage\":{\"output_tokens\":5}}\n\n",
            "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n"
        );
        let server = std::thread::spawn(move || {
            let (mut socket, _) = listener.accept().unwrap();
            let mut buffer = [0u8; 8192];
            let read = socket.read(&mut buffer).unwrap_or(0);
            let request = String::from_utf8_lossy(&buffer[..read]).to_string();
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            let _ = socket.write_all(response.as_bytes());
            request
        });
        let provider = AnthropicProvider::new(format!("http://{address}/v1"), "key-123").unwrap();
        let request = CompletionRequest {
            model: "claude-test".to_string(),
            system: Some("sys".to_string()),
            messages: vec![Message::user("hi")],
            tools: Vec::new(),
            max_tokens: None,
            temperature: None,
            reasoning_effort: None,
            json_mode: false,
            prompt_cache_key: None,
        };
        let mut stream = provider
            .stream(request, CancellationToken::new())
            .await
            .unwrap();
        let mut text = String::new();
        let mut tool_args = String::new();
        let mut usage = Usage::default();
        while let Some(event) = stream.next().await {
            match event.unwrap() {
                ProviderEvent::Text(delta) => text.push_str(&delta),
                ProviderEvent::ToolCallDelta {
                    id,
                    name,
                    arguments,
                    ..
                } => {
                    if id.is_some() {
                        assert_eq!(id.as_deref(), Some("toolu_1"));
                        assert_eq!(name.as_deref(), Some("read"));
                    }
                    tool_args.push_str(&arguments);
                }
                ProviderEvent::Usage(next) => usage = next,
                ProviderEvent::Done { .. } => break,
                _ => {}
            }
        }
        assert_eq!(text, "hi");
        assert_eq!(tool_args, "{\"path\":\"a\"}");
        assert_eq!(usage.input, 13);
        assert_eq!(usage.cache_read, 2);
        assert_eq!(usage.cache_write, 1);
        assert_eq!(usage.output, 5);
        let captured = server.join().unwrap();
        assert!(captured.to_lowercase().contains("x-api-key: key-123"));
        assert!(captured.contains("anthropic-version: 2023-06-01"));
        assert!(captured.starts_with("POST /v1/messages "));
        assert!(captured.contains("\"cache_control\""));
        assert!(captured.contains("\"type\":\"ephemeral\""));
    }

    #[test]
    fn thinking_effort_allocates_budget_and_disables_temperature() {
        let request = CompletionRequest {
            model: "claude-test".to_string(),
            system: None,
            messages: vec![Message::user("plan")],
            tools: Vec::new(),
            max_tokens: Some(500),
            temperature: Some(0.5),
            reasoning_effort: Some("high".to_string()),
            json_mode: false,
            prompt_cache_key: None,
        };
        let body = build_request(&request, MessageOptions::default()).unwrap();
        assert_eq!(body["thinking"]["budget_tokens"], 8192);
        assert!(body["max_tokens"].as_u64().unwrap() > 8192);
        assert!(body.get("temperature").is_none());
    }

    async fn stream_single_response(
        body: &'static str,
    ) -> BoxStream<'static, Result<ProviderEvent, ProviderError>> {
        use std::io::{Read, Write};
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (mut socket, _) = listener.accept().unwrap();
            let mut buffer = [0u8; 8192];
            let _ = socket.read(&mut buffer);
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            let _ = socket.write_all(response.as_bytes());
        });
        let provider = AnthropicProvider::new(format!("http://{address}/v1"), "key-123").unwrap();
        let stream = provider
            .stream(
                CompletionRequest {
                    model: "claude-test".to_string(),
                    messages: vec![Message::user("hi")],
                    ..Default::default()
                },
                CancellationToken::new(),
            )
            .await
            .unwrap();
        server.join().unwrap();
        stream
    }

    #[tokio::test]
    async fn overloaded_stream_error_is_retryable() {
        let body = "event: error\ndata: {\"type\":\"error\",\"error\":{\"type\":\"overloaded_error\",\"message\":\"Overloaded\"}}\n\n";
        let mut stream = stream_single_response(body).await;
        let error = stream.next().await.unwrap().unwrap_err();
        assert_eq!(error.status(), Some(529));
        assert!(error.is_retryable());
        assert!(error.to_string().contains("Overloaded"));
    }

    #[tokio::test]
    async fn eof_without_message_stop_is_incomplete() {
        let body = "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"partial\"}}\n\n";
        let mut stream = stream_single_response(body).await;
        assert!(matches!(
            stream.next().await.unwrap().unwrap(),
            ProviderEvent::Text(_)
        ));
        let error = stream.next().await.unwrap().unwrap_err();
        assert!(matches!(error, ProviderError::StreamIncomplete));
    }
}
