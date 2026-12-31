use async_stream::try_stream;
use async_trait::async_trait;
use futures_util::stream::BoxStream;
#[cfg(test)]
use futures_util::stream::StreamExt;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::Arc;
use tilde_core::{
    find_model, AttachmentBlock, CompletionRequest, ContentBlock, Provider, ProviderError,
    ProviderEvent, Role, StopReason, Usage,
};
use tokio_util::sync::CancellationToken;

use crate::attachments::{plan_attachments, AttachmentDecision, Omissions};
use crate::retry::RetryPolicy;
use crate::sse::SseDecoder;
use crate::transport::{build_client, next_chunk, send_with_retry, with_session_header};
use tilde_core::util::truncate_chars;

#[derive(Clone)]
pub struct OpenAiResponsesProvider {
    client: reqwest::Client,
    base_url: String,
    api_key: String,
    /// Send effort levels unchanged instead of folding `max` into `high`.
    native_effort: bool,
    /// Request encrypted reasoning and send it back with the history.
    reasoning_replay: bool,
    /// Replay for the models the catalog of this provider lists as reasoning.
    replay_catalog: Option<&'static str>,
    reasoning_summary: bool,
    session_header: Option<&'static str>,
    retry: RetryPolicy,
}

impl OpenAiResponsesProvider {
    pub fn new(
        base_url: impl Into<String>,
        api_key: impl Into<String>,
    ) -> Result<Self, ProviderError> {
        let client = build_client()?;
        Ok(Self {
            client,
            base_url: base_url.into().trim_end_matches('/').to_string(),
            api_key: api_key.into(),
            native_effort: false,
            reasoning_replay: false,
            replay_catalog: None,
            reasoning_summary: false,
            session_header: None,
            retry: RetryPolicy::default(),
        })
    }

    pub fn with_retry_policy(mut self, policy: RetryPolicy) -> Self {
        self.retry = policy;
        self
    }

    pub fn with_native_effort(mut self, enabled: bool) -> Self {
        self.native_effort = enabled;
        self
    }

    /// Keeps reasoning across requests: nothing is stored server-side, so the
    /// model only sees earlier reasoning when it is sent back encrypted.
    pub fn with_reasoning_replay(mut self, enabled: bool) -> Self {
        self.reasoning_replay = enabled;
        self
    }

    /// Turns reasoning replay on per model. Models without reasoning reject it,
    /// so only those listed with effort levels get it.
    pub(crate) fn with_catalog_replay(mut self, provider: &'static str) -> Self {
        self.replay_catalog = Some(provider);
        self
    }

    /// Asks for readable reasoning summaries. OpenAI requires a verified
    /// organization for them.
    pub fn with_reasoning_summary(mut self, enabled: bool) -> Self {
        self.reasoning_summary = enabled;
        self
    }

    /// Sends the session's cache key in `header` for gateway attribution.
    pub fn with_session_header(mut self, header: &'static str) -> Self {
        self.session_header = Some(header);
        self
    }
}

#[async_trait]
impl Provider for OpenAiResponsesProvider {
    fn name(&self) -> &str {
        "openai-responses"
    }

    async fn stream(
        &self,
        request: CompletionRequest,
        cancel: CancellationToken,
    ) -> Result<BoxStream<'static, Result<ProviderEvent, ProviderError>>, ProviderError> {
        let url = format!("{}/responses", self.base_url);
        let mut body = build_request(&request);
        if self.native_effort && body.get("reasoning").is_some() {
            body["reasoning"]["effort"] = json!(request.reasoning_effort);
        }
        let reasoning_replay = self.reasoning_replay
            || self
                .replay_catalog
                .and_then(|provider| find_model(provider, &request.model))
                .is_some_and(|info| !info.effort_levels.is_empty());
        if reasoning_replay {
            body["include"] = json!(["reasoning.encrypted_content"]);
        }
        if self.reasoning_summary {
            body["reasoning"]["summary"] = json!("auto");
        }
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
            let mut tool_indexes: HashMap<String, usize> = HashMap::new();
            let mut streamed_args: HashMap<usize, String> = HashMap::new();
            let mut next_index = 0usize;
            let mut saw_terminal = false;

            'stream: loop {
                let Some(chunk) = next_chunk(&mut chunks, &cancel).await? else { break };
                for data in decoder.push(&chunk)? {
                    if data.trim().is_empty() || data.trim() == "[DONE]" {
                        continue;
                    }
                    let value: Value = serde_json::from_str(&data).map_err(|error| {
                        ProviderError::Json(format!("{error}: {}", truncate_chars(&data, 500)))
                    })?;
                    let event_type = value.get("type").and_then(Value::as_str).unwrap_or("");
                    match event_type {
                        "response.output_text.delta" => {
                            if let Some(delta) = value.get("delta").and_then(Value::as_str) {
                                if !delta.is_empty() {
                                    yield ProviderEvent::Text(Arc::from(delta));
                                }
                            }
                        }
                        "response.reasoning_summary_text.delta"
                        | "response.reasoning_text.delta" => {
                            if let Some(delta) = value.get("delta").and_then(Value::as_str) {
                                if !delta.is_empty() {
                                    yield ProviderEvent::Reasoning(Arc::from(delta));
                                }
                            }
                        }
                        "response.output_item.added" => {
                            if let Some(item) = value.get("item") {
                                if item.get("type").and_then(Value::as_str) == Some("function_call") {
                                    let item_id = item.get("id").and_then(Value::as_str).unwrap_or("").to_string();
                                    let call_id = item
                                        .get("call_id")
                                        .and_then(Value::as_str)
                                        .or_else(|| item.get("id").and_then(Value::as_str))
                                        .unwrap_or("")
                                        .to_string();
                                    let name = item.get("name").and_then(Value::as_str).unwrap_or("").to_string();
                                    let index = tool_indexes
                                        .get(&item_id)
                                        .or_else(|| tool_indexes.get(&call_id))
                                        .copied()
                                        .unwrap_or_else(|| {
                                            let index = next_index;
                                            next_index += 1;
                                            index
                                        });
                                    if !item_id.is_empty() {
                                        tool_indexes.insert(item_id, index);
                                    }
                                    if !call_id.is_empty() {
                                        tool_indexes.insert(call_id.clone(), index);
                                    }
                                    yield ProviderEvent::ToolCallDelta {
                                        index,
                                        id: (!call_id.is_empty()).then(|| Arc::from(call_id)),
                                        name: (!name.is_empty()).then(|| Arc::from(name)),
                                        arguments: Arc::from(""),
                                    };
                                }
                            }
                        }
                        "response.function_call_arguments.delta" => {
                            let item_id = value
                                .get("item_id")
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .to_string();
                            let index = if item_id.is_empty() {
                                0
                            } else if let Some(index) = tool_indexes.get(&item_id).copied() {
                                index
                            } else {
                                let index = next_index;
                                next_index += 1;
                                tool_indexes.insert(item_id, index);
                                index
                            };
                            if let Some(delta) = value.get("delta").and_then(Value::as_str) {
                                if !delta.is_empty() {
                                    streamed_args.entry(index).or_default().push_str(delta);
                                    yield ProviderEvent::ToolCallDelta {
                                        index,
                                        id: None,
                                        name: None,
                                        arguments: Arc::from(delta),
                                    };
                                }
                            }
                        }
                        "response.output_item.done" => {
                            if let Some(item) = value.get("item") {
                                if reasoning_replay {
                                    if let Some(data) = replayable_reasoning(item) {
                                        yield ProviderEvent::ReasoningItem(data);
                                    }
                                }
                                if item.get("type").and_then(Value::as_str) == Some("function_call") {
                                    let item_id = item.get("id").and_then(Value::as_str).unwrap_or("");
                                    let call_id = item
                                        .get("call_id")
                                        .and_then(Value::as_str)
                                        .unwrap_or("");
                                    let (index, unseen) = if item_id.is_empty() {
                                        (0, false)
                                    } else if let Some(index) = tool_indexes.get(item_id).copied() {
                                        (index, false)
                                    } else {
                                        let index = next_index;
                                        next_index += 1;
                                        tool_indexes.insert(item_id.to_string(), index);
                                        (index, true)
                                    };
                                    let arguments = item.get("arguments").and_then(Value::as_str).unwrap_or("");
                                    let already = streamed_args.get(&index).map(String::as_str).unwrap_or("");
                                    if unseen {
                                        let name = item.get("name").and_then(Value::as_str).unwrap_or("");
                                        yield ProviderEvent::ToolCallDelta {
                                            index,
                                            id: (!call_id.is_empty()).then(|| Arc::from(call_id)),
                                            name: (!name.is_empty()).then(|| Arc::from(name)),
                                            arguments: Arc::from(arguments),
                                        };
                                    } else if !arguments.is_empty() && already.is_empty() {
                                        yield ProviderEvent::ToolCallDelta {
                                            index,
                                            id: None,
                                            name: None,
                                            arguments: Arc::from(arguments),
                                        };
                                    }
                                }
                            }
                        }
                        "response.completed" | "response.incomplete" => {
                            saw_terminal = true;
                            let response = value.get("response").cloned().unwrap_or(Value::Null);
                            if let Some(raw_usage) = response.get("usage").filter(|usage| !usage.is_null()) {
                                yield ProviderEvent::Usage(parse_usage(raw_usage));
                            }
                            if event_type == "response.incomplete"
                                || response.get("status").and_then(Value::as_str) == Some("incomplete")
                            {
                                let reason = response
                                    .pointer("/incomplete_details/reason")
                                    .and_then(Value::as_str)
                                    .unwrap_or("max_output_tokens");
                                if reason == "max_output_tokens" {
                                    stop = StopReason::Length;
                                } else {
                                    Err(ProviderError::Other(format!(
                                        "response incomplete: {reason}"
                                    )))?;
                                }
                            }
                            break 'stream;
                        }
                        "response.failed" => {
                            let error = value
                                .pointer("/response/error")
                                .filter(|error| !error.is_null())
                                .or_else(|| value.get("error").filter(|error| !error.is_null()))
                                .unwrap_or(&value);
                            Err(crate::stream_error::from_stream_error(
                                error,
                                "response failed",
                            ))?;
                        }
                        "error" => {
                            let error = value
                                .get("error")
                                .filter(|error| !error.is_null())
                                .unwrap_or(&value);
                            Err(crate::stream_error::from_stream_error(
                                error,
                                "responses stream error",
                            ))?;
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
            yield ProviderEvent::Done { stop };
        };

        Ok(Box::pin(events))
    }
}

/// The input form of a finished reasoning item that carries encrypted content.
fn replayable_reasoning(item: &Value) -> Option<Arc<str>> {
    if item["type"] != "reasoning" || !item["encrypted_content"].is_string() {
        return None;
    }
    let mut replay = json!({
        "type": "reasoning",
        "summary": item.get("summary").cloned().unwrap_or_else(|| json!([])),
        "encrypted_content": item["encrypted_content"],
    });
    if let Some(id) = item.get("id").filter(|id| id.is_string()) {
        replay["id"] = id.clone();
    }
    Some(Arc::from(replay.to_string()))
}

fn build_request(request: &CompletionRequest) -> Value {
    let mut instructions = request.system.clone().unwrap_or_default();
    let mut input: Vec<Value> = Vec::new();
    let planned = plan_attachments(&request.messages, true, true);
    for (message_index, message) in request.messages.iter().enumerate() {
        let decisions = &planned[message_index];
        match message.role {
            Role::System => {
                let text = message.text();
                if !text.trim().is_empty() {
                    if !instructions.is_empty() {
                        instructions.push_str("\n\n");
                    }
                    instructions.push_str(&text);
                }
            }
            Role::User => {
                let mut content = Vec::new();
                let mut omissions = Omissions::default();
                let mut attachment_index = 0usize;
                for block in &message.blocks {
                    match block {
                        ContentBlock::Text(text) => {
                            content.push(json!({"type": "input_text", "text": text.as_ref()}));
                        }
                        ContentBlock::Attachment(attachment) => {
                            let decision = decisions
                                .get(attachment_index)
                                .copied()
                                .unwrap_or(AttachmentDecision::Keep);
                            attachment_index += 1;
                            match decision {
                                AttachmentDecision::Keep => {
                                    content.push(attachment_item(attachment));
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
                    content.push(json!({"type": "input_text", "text": note}));
                }
                if content.is_empty() {
                    content.push(json!({"type": "input_text", "text": "(empty)"}));
                }
                input.push(json!({"role": "user", "content": content}));
            }
            Role::Assistant => {
                let mut text_items = Vec::new();
                // Held until the output it belongs to; alone it is rejected.
                let mut reasoning_items: Vec<Value> = Vec::new();
                for block in &message.blocks {
                    match block {
                        ContentBlock::Text(text) => {
                            if !text.is_empty() {
                                input.append(&mut reasoning_items);
                                text_items
                                    .push(json!({"type": "output_text", "text": text.as_ref()}));
                            }
                        }
                        ContentBlock::ToolCall(call) => {
                            if !text_items.is_empty() {
                                input.push(json!({"role": "assistant", "content": text_items}));
                                text_items = Vec::new();
                            }
                            input.append(&mut reasoning_items);
                            input.push(json!({
                                "type": "function_call",
                                "call_id": call.id.as_ref(),
                                "name": call.name.as_ref(),
                                "arguments": call.arguments.as_ref(),
                            }));
                        }
                        ContentBlock::ReasoningItem { data, .. } => {
                            if !text_items.is_empty() {
                                input.push(json!({"role": "assistant", "content": text_items}));
                                text_items = Vec::new();
                            }
                            if let Ok(item) = serde_json::from_str::<Value>(data) {
                                if item["type"] == "reasoning" {
                                    reasoning_items.push(item);
                                }
                            }
                        }
                        _ => {}
                    }
                }
                if !text_items.is_empty() {
                    input.push(json!({"role": "assistant", "content": text_items}));
                }
            }
            Role::Tool => {
                let mut attachments = Vec::new();
                let mut omissions = Omissions::default();
                let mut attachment_index = 0usize;
                for result in message.tool_results() {
                    input.push(json!({
                        "type": "function_call_output",
                        "call_id": result.call_id.as_ref(),
                        "output": result.content,
                    }));
                    for attachment in &result.attachments {
                        let decision = decisions
                            .get(attachment_index)
                            .copied()
                            .unwrap_or(AttachmentDecision::Keep);
                        attachment_index += 1;
                        match decision {
                            AttachmentDecision::Keep => {
                                attachments.push(attachment_item(attachment));
                            }
                            AttachmentDecision::OmitUnsupported
                            | AttachmentDecision::OmitBudget => {
                                omissions.record(attachment.modality(), decision);
                            }
                        }
                    }
                }
                if let Some(note) = omissions.note() {
                    attachments.push(json!({"type": "input_text", "text": note}));
                }
                if !attachments.is_empty() {
                    input.push(json!({"role": "user", "content": attachments}));
                }
            }
        }
    }
    if request.json_mode {
        if !instructions.is_empty() {
            instructions.push_str("\n\n");
        }
        instructions.push_str("Respond with a single JSON object only.");
    }
    let tools: Vec<Value> = request
        .tools
        .iter()
        .map(|tool| {
            json!({
                "type": "function",
                "name": tool.name,
                "description": tool.description,
                "parameters": tool.parameters,
            })
        })
        .collect();
    let mut body = json!({
        "model": request.model,
        "input": input,
        "stream": true,
        "store": false,
    });
    if !instructions.trim().is_empty() {
        body["instructions"] = json!(instructions);
    }
    if let Some(max_tokens) = request.max_tokens {
        body["max_output_tokens"] = json!(max_tokens);
    }
    if let Some(key) = request
        .prompt_cache_key
        .as_deref()
        .filter(|key| !key.trim().is_empty())
    {
        body["prompt_cache_key"] = json!(key);
    }
    if let Some(temperature) = request.temperature {
        body["temperature"] = json!(temperature);
    }
    if let Some(effort) = request
        .reasoning_effort
        .as_deref()
        .filter(|effort| *effort != "off")
    {
        let effort = match effort {
            "max" => "high",
            other => other,
        };
        body["reasoning"] = json!({"effort": effort});
    }
    if !tools.is_empty() {
        body["tools"] = json!(tools);
    }
    if request.json_mode {
        body["text"] = json!({"format": {"type": "json_object"}});
    }
    body
}

fn attachment_item(attachment: &AttachmentBlock) -> Value {
    match attachment.modality() {
        tilde_core::Modality::Image => json!({
            "type": "input_image",
            "image_url": format!("data:{};base64,{}", attachment.mime, attachment.data),
        }),
        tilde_core::Modality::Document => json!({
            "type": "input_file",
            "filename": attachment.display_name(),
            "file_data": format!("data:{};base64,{}", attachment.mime, attachment.data),
        }),
        _ => json!({
            "type": "input_text",
            "text": format!("[unsupported {} attachment]", attachment.mime),
        }),
    }
}

fn parse_usage(value: &Value) -> Usage {
    let mut usage = Usage {
        input: value
            .get("input_tokens")
            .and_then(Value::as_u64)
            .unwrap_or(0),
        output: value
            .get("output_tokens")
            .and_then(Value::as_u64)
            .unwrap_or(0),
        cache_read: value
            .pointer("/input_tokens_details/cached_tokens")
            .and_then(Value::as_u64)
            .unwrap_or(0),
        cache_write: 0,
        // OpenGateway reports the charged amount; OpenAI omits it.
        cost_usd: value.get("cost").and_then(Value::as_f64),
    };
    crate::gateway::apply_billed_tokens(&mut usage, value);
    usage
}

#[cfg(test)]
mod tests {
    use super::*;
    use tilde_core::{AttachmentBlock, Message, ToolCall, ToolResult};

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
            model: "gpt-5".to_string(),
            messages,
            ..CompletionRequest::default()
        };
        let body = build_request(&request);
        let images = body["input"]
            .as_array()
            .unwrap()
            .iter()
            .flat_map(|item| item["content"].as_array().into_iter().flatten())
            .filter(|item| item["type"] == "input_image")
            .count();
        assert_eq!(images, 16);
        let text = body.to_string();
        assert!(
            text.contains("2 images omitted: request image budget reached"),
            "{text}"
        );
    }

    #[tokio::test]
    async fn streams_text_function_calls_and_usage() {
        use std::io::{Read, Write};
        use std::net::TcpListener;
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let body = concat!(
            "event: response.output_text.delta\ndata: {\"type\":\"response.output_text.delta\",\"delta\":\"hello\"}\n\n",
            "event: response.output_item.added\ndata: {\"type\":\"response.output_item.added\",\"item\":{\"type\":\"function_call\",\"id\":\"fc_1\",\"call_id\":\"call_1\",\"name\":\"read\",\"arguments\":\"\"}}\n\n",
            "event: response.function_call_arguments.delta\ndata: {\"type\":\"response.function_call_arguments.delta\",\"item_id\":\"fc_1\",\"delta\":\"{\\\"path\\\":\\\"a\\\"}\"}\n\n",
            "event: response.completed\ndata: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\",\"usage\":{\"input_tokens\":12,\"output_tokens\":3,\"input_tokens_details\":{\"cached_tokens\":4}}}}\n\n"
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
        let provider =
            OpenAiResponsesProvider::new(format!("http://{address}/v1"), "openai-key").unwrap();
        let request = CompletionRequest {
            model: "gpt-test".to_string(),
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
        let mut call_args = String::new();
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
                        assert_eq!(id.as_deref(), Some("call_1"));
                        assert_eq!(name.as_deref(), Some("read"));
                    }
                    call_args.push_str(&arguments);
                }
                ProviderEvent::Usage(next) => usage = next,
                ProviderEvent::Done { .. } => break,
                _ => {}
            }
        }
        assert_eq!(text, "hello");
        assert_eq!(call_args, "{\"path\":\"a\"}");
        assert_eq!(usage.input, 12);
        assert_eq!(usage.output, 3);
        assert_eq!(usage.cache_read, 4);
        let captured = server.join().unwrap();
        assert!(captured.starts_with("POST /v1/responses "));
        assert!(captured
            .to_lowercase()
            .contains("authorization: bearer openai-key"));
    }

    #[tokio::test]
    async fn unseen_tool_item_ids_allocate_distinct_indexes() {
        use std::collections::HashMap;
        use std::io::{Read, Write};
        use std::net::TcpListener;
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let body = concat!(
            "event: response.function_call_arguments.delta\ndata: {\"type\":\"response.function_call_arguments.delta\",\"item_id\":\"fc_a\",\"delta\":\"{\\\"path\\\":\\\"a\\\"}\"}\n\n",
            "event: response.function_call_arguments.delta\ndata: {\"type\":\"response.function_call_arguments.delta\",\"item_id\":\"fc_b\",\"delta\":\"{\\\"path\\\":\\\"b\\\"}\"}\n\n",
            "event: response.output_item.added\ndata: {\"type\":\"response.output_item.added\",\"item\":{\"type\":\"function_call\",\"id\":\"fc_a\",\"call_id\":\"call_a\",\"name\":\"read\",\"arguments\":\"\"}}\n\n",
            "event: response.output_item.added\ndata: {\"type\":\"response.output_item.added\",\"item\":{\"type\":\"function_call\",\"id\":\"fc_b\",\"call_id\":\"call_b\",\"name\":\"read\",\"arguments\":\"\"}}\n\n",
            "event: response.output_item.done\ndata: {\"type\":\"response.output_item.done\",\"item\":{\"type\":\"function_call\",\"id\":\"fc_c\",\"call_id\":\"call_c\",\"name\":\"grep\",\"arguments\":\"{\\\"pattern\\\":\\\"c\\\"}\"}}\n\n",
            "event: response.completed\ndata: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\"}}\n\n"
        );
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
        let provider =
            OpenAiResponsesProvider::new(format!("http://{address}/v1"), "openai-key").unwrap();
        let request = CompletionRequest {
            model: "gpt-test".to_string(),
            system: None,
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
        let mut calls: HashMap<usize, (Option<String>, Option<String>, String)> = HashMap::new();
        while let Some(event) = stream.next().await {
            match event.unwrap() {
                ProviderEvent::ToolCallDelta {
                    index,
                    id,
                    name,
                    arguments,
                } => {
                    let entry = calls.entry(index).or_default();
                    if let Some(id) = id {
                        entry.0 = Some(id.to_string());
                    }
                    if let Some(name) = name {
                        entry.1 = Some(name.to_string());
                    }
                    entry.2.push_str(&arguments);
                }
                ProviderEvent::Done { .. } => break,
                _ => {}
            }
        }
        server.join().unwrap();
        assert_eq!(calls.len(), 3, "{calls:?}");
        assert_eq!(calls[&0].0.as_deref(), Some("call_a"));
        assert_eq!(calls[&0].2, r#"{"path":"a"}"#);
        assert_eq!(calls[&1].0.as_deref(), Some("call_b"));
        assert_eq!(calls[&1].2, r#"{"path":"b"}"#);
        assert_eq!(calls[&2].0.as_deref(), Some("call_c"));
        assert_eq!(calls[&2].1.as_deref(), Some("grep"));
        assert_eq!(calls[&2].2, r#"{"pattern":"c"}"#);
    }

    #[tokio::test]
    async fn null_error_field_falls_back_to_event_message() {
        use std::io::{Read, Write};
        use std::net::TcpListener;
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (mut socket, _) = listener.accept().unwrap();
            let mut buffer = [0u8; 8192];
            let _ = socket.read(&mut buffer);
            let body = "event: error\ndata: {\"type\":\"error\",\"error\":null,\"message\":\"upstream failed\"}\n\n";
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            let _ = socket.write_all(response.as_bytes());
        });
        let provider =
            OpenAiResponsesProvider::new(format!("http://{address}/v1"), "openai-key").unwrap();
        let request = CompletionRequest {
            model: "gpt-test".to_string(),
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
        let error = loop {
            match stream.next().await {
                Some(Err(error)) => break error,
                Some(Ok(_)) => continue,
                None => panic!("stream ended without an error"),
            }
        };
        server.join().unwrap();
        assert!(error.to_string().contains("upstream failed"), "{error}");
    }

    #[tokio::test]
    async fn catalog_replay_covers_only_reasoning_models() {
        const SSE: &str =
            "data: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\"}}\n\n";
        for (model, replays) in [("deepseek-flash", true), ("unlisted-model", false)] {
            let build = |base_url: &str| {
                OpenAiResponsesProvider::new(base_url, "openai-key")
                    .unwrap()
                    .with_catalog_replay("deepseek")
            };
            let request = crate::gateway::tests::request(model);
            let (_, body, _) = crate::gateway::tests::serve_once(build, request, SSE).await;
            assert_eq!(body.get("include").is_some(), replays, "{model}");
            assert!(body["reasoning"].get("summary").is_none());
        }
    }

    #[test]
    fn builds_responses_input_with_function_calls_and_outputs() {
        let mut assistant = Message::assistant("calling", Usage::default(), StopReason::Stop);
        assistant.blocks.push(ContentBlock::ToolCall(ToolCall {
            id: Arc::from("call_1"),
            name: Arc::from("read"),
            arguments: Arc::from(r#"{"path":"a"}"#),
        }));
        let mut tool = Message::user("");
        tool.role = Role::Tool;
        tool.blocks = vec![ContentBlock::ToolResult(ToolResult {
            call_id: Arc::from("call_1"),
            content: "ok".to_string(),
            is_error: false,
            usage: None,
            attachments: Vec::new(),
        })];
        let request = CompletionRequest {
            model: "gpt-test".to_string(),
            system: Some("sys".to_string()),
            messages: vec![Message::user("hi"), assistant, tool],
            tools: vec![tilde_core::ToolSpec {
                name: "read".to_string(),
                description: "read".to_string(),
                parameters: json!({"type": "object"}),
            }],
            max_tokens: Some(100),
            temperature: None,
            reasoning_effort: Some("high".to_string()),
            json_mode: true,
            prompt_cache_key: Some("thread-123".to_string()),
        };
        let body = build_request(&request);
        assert!(body["instructions"].as_str().unwrap().contains("sys"));
        assert_eq!(body["tools"][0]["type"], "function");
        assert_eq!(body["reasoning"]["effort"], "high");
        assert_eq!(body["text"]["format"]["type"], "json_object");
        assert_eq!(body["prompt_cache_key"], "thread-123");
        let input = body["input"].as_array().unwrap();
        assert!(input.iter().any(|item| item["type"] == "function_call"));
        assert!(input
            .iter()
            .any(|item| item["type"] == "function_call_output"));
    }
}
