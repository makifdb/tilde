use async_stream::try_stream;
use async_trait::async_trait;
use futures_util::stream::BoxStream;
#[cfg(test)]
use futures_util::stream::StreamExt;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::Arc;
use tilde_core::{
    AttachmentBlock, CompletionRequest, ContentBlock, Provider, ProviderError, ProviderEvent, Role,
    StopReason, Usage,
};
use tokio_util::sync::CancellationToken;

use crate::attachments::{plan_attachments, AttachmentDecision, Omissions};
use crate::retry::RetryPolicy;
use crate::sse::SseDecoder;
use crate::transport::{build_client, next_chunk, send_with_retry};
use tilde_core::util::truncate_chars;

#[derive(Clone)]
pub struct GeminiProvider {
    client: reqwest::Client,
    base_url: String,
    api_key: String,
    retry: RetryPolicy,
}

impl GeminiProvider {
    pub fn new(
        base_url: impl Into<String>,
        api_key: impl Into<String>,
    ) -> Result<Self, ProviderError> {
        let client = build_client()?;
        Ok(Self {
            client,
            base_url: base_url.into().trim_end_matches('/').to_string(),
            api_key: api_key.into(),
            retry: RetryPolicy::default(),
        })
    }

    pub fn with_retry_policy(mut self, policy: RetryPolicy) -> Self {
        self.retry = policy;
        self
    }
}

#[async_trait]
impl Provider for GeminiProvider {
    fn name(&self) -> &str {
        "gemini"
    }

    async fn stream(
        &self,
        request: CompletionRequest,
        cancel: CancellationToken,
    ) -> Result<BoxStream<'static, Result<ProviderEvent, ProviderError>>, ProviderError> {
        let model = request
            .model
            .trim()
            .strip_prefix("models/")
            .unwrap_or(request.model.trim());
        let url = format!(
            "{}/models/{}:streamGenerateContent?alt=sse",
            self.base_url,
            encode_segment(model)
        );
        let body = build_request(&request);
        let response = send_with_retry(&self.retry, &cancel, || {
            self.client
                .post(&url)
                .header("x-goog-api-key", &self.api_key)
                .header("content-type", "application/json")
                .json(&body)
        })
        .await?;

        let mut chunks = response.bytes_stream();
        let events = try_stream! {
            let mut decoder = SseDecoder::new();
            let mut stop = StopReason::Stop;
            let mut tool_counter = 0usize;
            let mut latest_usage: Option<Usage> = None;
            let mut saw_terminal = false;

            loop {
                let Some(chunk) = next_chunk(&mut chunks, &cancel).await? else { break };
                for data in decoder.push(&chunk)? {
                    if data.trim().is_empty() || data.trim() == "[DONE]" {
                        continue;
                    }
                    let value: Value = serde_json::from_str(&data).map_err(|error| {
                        ProviderError::Json(format!("{error}: {}", truncate_chars(&data, 500)))
                    })?;
                    if let Some(error) = value.get("error").filter(|error| !error.is_null()) {
                        Err(crate::stream_error::from_stream_error(
                            error,
                            "gemini error",
                        ))?;
                    }
                    if let Some(reason) = value
                        .pointer("/promptFeedback/blockReason")
                        .and_then(Value::as_str)
                    {
                        Err(ProviderError::Other(format!(
                            "gemini blocked the prompt: {reason}"
                        )))?;
                    }
                    if let Some(usage) = value.get("usageMetadata") {
                        latest_usage = Some(parse_usage(usage));
                    }
                    if let Some(candidates) = value.get("candidates").and_then(Value::as_array) {
                        for candidate in candidates {
                            if let Some(reason) = candidate.get("finishReason").and_then(Value::as_str) {
                                saw_terminal = true;
                                stop = map_finish_reason(reason)?;
                            }
                            let Some(parts) = candidate
                                .pointer("/content/parts")
                                .and_then(Value::as_array)
                            else {
                                continue;
                            };
                            for part in parts {
                                if let Some(text) = part.get("text").and_then(Value::as_str) {
                                    if !text.is_empty() {
                                        if part.get("thought").and_then(Value::as_bool) == Some(true) {
                                            yield ProviderEvent::Reasoning(Arc::from(text));
                                        } else {
                                            yield ProviderEvent::Text(Arc::from(text));
                                        }
                                    }
                                }
                                if let Some(call) = part.get("functionCall") {
                                    let name = call.get("name").and_then(Value::as_str).unwrap_or("");
                                    let args = call.get("args").cloned().unwrap_or_else(|| json!({}));
                                    let index = tool_counter;
                                    tool_counter += 1;
                                    yield ProviderEvent::ToolCallDelta {
                                        index,
                                        id: Some(Arc::from(format!("gemini_call_{index}"))),
                                        name: Some(Arc::from(name)),
                                        arguments: Arc::from(args.to_string()),
                                    };
                                }
                                // Gemini 3 signs each part and rejects a replay
                                // whose signature is missing, so keep it in a
                                // reasoning item next to the part it belongs to.
                                if let Some(signature) =
                                    part.get("thoughtSignature").and_then(Value::as_str)
                                {
                                    if !signature.is_empty() {
                                        let item = json!({
                                            "type": "gemini_thought_signature",
                                            "signature": signature,
                                        });
                                        yield ProviderEvent::ReasoningItem(Arc::from(item.to_string()));
                                    }
                                }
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
            if let Some(usage) = latest_usage {
                yield ProviderEvent::Usage(usage);
            }
            yield ProviderEvent::Done { stop };
        };

        Ok(Box::pin(events))
    }
}

fn map_finish_reason(reason: &str) -> Result<StopReason, ProviderError> {
    match reason {
        "STOP" => Ok(StopReason::Stop),
        "MAX_TOKENS" => Ok(StopReason::Length),
        other => Err(ProviderError::Other(format!(
            "gemini finishReason: {other}"
        ))),
    }
}

fn build_request(request: &CompletionRequest) -> Value {
    let mut system_parts: Vec<Value> = Vec::new();
    if let Some(system) = request
        .system
        .as_deref()
        .filter(|text| !text.trim().is_empty())
    {
        system_parts.push(json!({"text": system}));
    }
    let mut call_names: HashMap<String, String> = HashMap::new();
    for message in &request.messages {
        for call in message.tool_calls() {
            call_names.insert(call.id.to_string(), call.name.to_string());
        }
    }
    let mut contents: Vec<Value> = Vec::new();
    let planned = plan_attachments(&request.messages, true, true);
    for (message_index, message) in request.messages.iter().enumerate() {
        let decisions = &planned[message_index];
        match message.role {
            Role::System => {
                let text = message.text();
                if !text.trim().is_empty() {
                    system_parts.push(json!({"text": text}));
                }
            }
            Role::User => {
                let mut parts = Vec::new();
                let mut omissions = Omissions::default();
                let mut attachment_index = 0usize;
                for block in &message.blocks {
                    match block {
                        ContentBlock::Text(text) => parts.push(json!({"text": text.as_ref()})),
                        ContentBlock::Attachment(attachment) => {
                            let decision = decisions
                                .get(attachment_index)
                                .copied()
                                .unwrap_or(AttachmentDecision::Keep);
                            attachment_index += 1;
                            match decision {
                                AttachmentDecision::Keep => {
                                    parts.push(attachment_part(attachment));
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
                    parts.push(json!({"text": note}));
                }
                if parts.is_empty() {
                    parts.push(json!({"text": "(empty)"}));
                }
                push_content(&mut contents, "user", parts);
            }
            Role::Assistant => {
                let mut parts = Vec::new();
                // Index of the last part a `thoughtSignature` can attach to.
                let mut signable: Option<usize> = None;
                for block in &message.blocks {
                    match block {
                        ContentBlock::Text(text) => {
                            if !text.is_empty() {
                                parts.push(json!({"text": text.as_ref()}));
                                signable = Some(parts.len() - 1);
                            }
                        }
                        ContentBlock::ToolCall(call) => {
                            let args: Value =
                                serde_json::from_str(&call.arguments).unwrap_or_else(|_| json!({}));
                            parts.push(json!({
                                "functionCall": {
                                    "name": call.name.as_ref(),
                                    "args": args,
                                }
                            }));
                            signable = Some(parts.len() - 1);
                        }
                        ContentBlock::ReasoningItem { data, .. } => {
                            // Gemini 3 signs each part and rejects a replay whose
                            // signature is missing, so re-attach the recorded
                            // signature to the part it was produced with.
                            if let Ok(item) = serde_json::from_str::<Value>(data) {
                                if item["type"] == "gemini_thought_signature" {
                                    if let (Some(index), Some(signature)) =
                                        (signable, item["signature"].as_str())
                                    {
                                        parts[index]["thoughtSignature"] = Value::from(signature);
                                    }
                                }
                            }
                        }
                        _ => {}
                    }
                }
                if !parts.is_empty() {
                    push_content(&mut contents, "model", parts);
                }
            }
            Role::Tool => {
                let mut parts = Vec::new();
                let mut omissions = Omissions::default();
                let mut attachment_index = 0usize;
                for result in message.tool_results() {
                    let name = call_names
                        .get(result.call_id.as_ref())
                        .cloned()
                        .unwrap_or_else(|| "tool".to_string());
                    parts.push(json!({
                        "functionResponse": {
                            "name": name,
                            "response": {
                                "result": result.content,
                                "is_error": result.is_error,
                            }
                        }
                    }));
                    for attachment in &result.attachments {
                        let decision = decisions
                            .get(attachment_index)
                            .copied()
                            .unwrap_or(AttachmentDecision::Keep);
                        attachment_index += 1;
                        match decision {
                            AttachmentDecision::Keep => {
                                parts.push(attachment_part(attachment));
                            }
                            AttachmentDecision::OmitUnsupported
                            | AttachmentDecision::OmitBudget => {
                                omissions.record(attachment.modality(), decision);
                            }
                        }
                    }
                }
                if let Some(note) = omissions.note() {
                    parts.push(json!({"text": note}));
                }
                if !parts.is_empty() {
                    push_content(&mut contents, "user", parts);
                }
            }
        }
    }
    if contents.is_empty() {
        contents.push(json!({"role": "user", "parts": [{"text": "(empty)"}]}));
    }
    let mut body = json!({"contents": contents});
    if !system_parts.is_empty() {
        body["systemInstruction"] = json!({"parts": system_parts});
    }
    if !request.tools.is_empty() {
        let declarations: Vec<Value> = request
            .tools
            .iter()
            .map(|tool| {
                json!({
                    "name": tool.name,
                    "description": tool.description,
                    "parameters": sanitize_schema(&tool.parameters),
                })
            })
            .collect();
        body["tools"] = json!([{"functionDeclarations": declarations}]);
    }
    let mut generation = json!({});
    if let Some(max_tokens) = request.max_tokens {
        generation["maxOutputTokens"] = json!(max_tokens);
    }
    if let Some(temperature) = request.temperature {
        generation["temperature"] = json!(temperature);
    }
    if request.json_mode {
        generation["responseMimeType"] = json!("application/json");
    }
    if let Some(effort) = request.reasoning_effort.as_deref() {
        if effort == "off" {
            generation["thinkingConfig"] = json!({"includeThoughts": false, "thinkingBudget": 0});
        } else {
            let budget = match effort {
                "low" | "minimal" => 1024u64,
                "high" => 8192,
                "max" => 16384,
                _ => 4096,
            };
            generation["thinkingConfig"] =
                json!({"includeThoughts": true, "thinkingBudget": budget});
        }
    }
    if generation
        .as_object()
        .is_some_and(|object| !object.is_empty())
    {
        body["generationConfig"] = generation;
    }
    body
}

fn push_content(contents: &mut Vec<Value>, role: &str, parts: Vec<Value>) {
    if let Some(last) = contents.last_mut() {
        if last.get("role").and_then(Value::as_str) == Some(role) {
            if let Some(existing) = last.get_mut("parts").and_then(Value::as_array_mut) {
                existing.extend(parts);
                return;
            }
        }
    }
    contents.push(json!({"role": role, "parts": parts}));
}

fn attachment_part(attachment: &AttachmentBlock) -> Value {
    match attachment.modality() {
        tilde_core::Modality::Image
        | tilde_core::Modality::Document
        | tilde_core::Modality::Audio
        | tilde_core::Modality::Video => json!({
            "inlineData": {
                "mimeType": attachment.mime.as_ref(),
                "data": attachment.data.as_ref(),
            }
        }),
        tilde_core::Modality::Other => json!({
            "text": format!("[unsupported {} attachment]", attachment.mime)
        }),
    }
}

fn sanitize_schema(value: &Value) -> Value {
    match value {
        Value::Object(object) => {
            let mut out = serde_json::Map::new();
            for (key, item) in object {
                if matches!(
                    key.as_str(),
                    "additionalProperties" | "$schema" | "$id" | "default" | "examples"
                ) {
                    continue;
                }
                out.insert(key.clone(), sanitize_schema(item));
            }
            Value::Object(out)
        }
        Value::Array(items) => Value::Array(items.iter().map(sanitize_schema).collect()),
        other => other.clone(),
    }
}

fn parse_usage(value: &Value) -> Usage {
    let thoughts = value
        .get("thoughtsTokenCount")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    Usage {
        input: value
            .get("promptTokenCount")
            .and_then(Value::as_u64)
            .unwrap_or(0),
        output: value
            .get("candidatesTokenCount")
            .and_then(Value::as_u64)
            .unwrap_or(0)
            + thoughts,
        cache_read: value
            .get("cachedContentTokenCount")
            .and_then(Value::as_u64)
            .unwrap_or(0),
        cache_write: 0,
        cost_usd: None,
    }
}

fn encode_segment(value: &str) -> String {
    let mut out = String::new();
    for byte in value.as_bytes() {
        if byte.is_ascii_alphanumeric() || matches!(*byte, b'-' | b'_' | b'.' | b'~') {
            out.push(*byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use tilde_core::{AttachmentBlock, Message, ToolCall, ToolResult};

    #[tokio::test]
    async fn streams_thoughts_function_calls_and_usage() {
        use std::io::{Read, Write};
        use std::net::TcpListener;
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let body = concat!(
            "data: {\"candidates\":[{\"content\":{\"parts\":[{\"text\":\"thinking\",\"thought\":true},{\"text\":\"answer\"}]}}]}\n\n",
            "data: {\"candidates\":[{\"content\":{\"parts\":[{\"functionCall\":{\"name\":\"read\",\"args\":{\"path\":\"a\"}}}]},\"finishReason\":\"STOP\"}],\"usageMetadata\":{\"promptTokenCount\":10,\"candidatesTokenCount\":4,\"cachedContentTokenCount\":3}}\n\n"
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
        let provider = GeminiProvider::new(format!("http://{address}/v1beta"), "gem-key").unwrap();
        let request = CompletionRequest {
            model: "gemini-test".to_string(),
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
        let mut text = String::new();
        let mut reasoning = String::new();
        let mut calls = Vec::new();
        let mut usage = Usage::default();
        while let Some(event) = stream.next().await {
            match event.unwrap() {
                ProviderEvent::Text(delta) => text.push_str(&delta),
                ProviderEvent::Reasoning(delta) => reasoning.push_str(&delta),
                ProviderEvent::ReasoningItem(_) => {}
                ProviderEvent::ToolCallDelta {
                    id,
                    name,
                    arguments,
                    ..
                } => calls.push((id, name, arguments)),
                ProviderEvent::Usage(next) => usage = next,
                ProviderEvent::Done { .. } => break,
            }
        }
        assert_eq!(text, "answer");
        assert_eq!(reasoning, "thinking");
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].1.as_deref(), Some("read"));
        assert_eq!(calls[0].2.as_ref(), "{\"path\":\"a\"}");
        assert_eq!(usage.input, 10);
        assert_eq!(usage.output, 4);
        assert_eq!(usage.cache_read, 3);
        let captured = server.join().unwrap();
        assert!(captured.to_lowercase().contains("x-goog-api-key: gem-key"));
        assert!(
            captured.starts_with("POST /v1beta/models/gemini-test:streamGenerateContent?alt=sse ")
        );
    }

    #[tokio::test]
    async fn null_error_field_does_not_abort_stream() {
        use std::io::{Read, Write};
        use std::net::TcpListener;
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let body = "data: {\"error\":null,\"candidates\":[{\"content\":{\"parts\":[{\"text\":\"ok\"}]},\"finishReason\":\"STOP\"}]}\n\n";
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
        let provider = GeminiProvider::new(format!("http://{address}/v1beta"), "gem-key").unwrap();
        let request = CompletionRequest {
            model: "gemini-test".to_string(),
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
            model: "gemini-test".to_string(),
            messages,
            ..CompletionRequest::default()
        };
        let body = build_request(&request);
        let images = body["contents"]
            .as_array()
            .unwrap()
            .iter()
            .flat_map(|content| content["parts"].as_array().into_iter().flatten())
            .filter(|part| part.get("inlineData").is_some())
            .count();
        assert_eq!(images, 16);
        let text = body.to_string();
        assert!(
            text.contains("2 images omitted: request image budget reached"),
            "{text}"
        );
    }

    #[test]
    fn builds_contents_tools_and_thinking_config() {
        let mut assistant = Message::assistant("", Usage::default(), StopReason::Stop);
        assistant.blocks.push(ContentBlock::ToolCall(ToolCall {
            id: Arc::from("call_1"),
            name: Arc::from("grep"),
            arguments: Arc::from(r#"{"pattern":"x"}"#),
        }));
        let mut tool = Message::user("");
        tool.role = Role::Tool;
        tool.blocks = vec![ContentBlock::ToolResult(ToolResult {
            call_id: Arc::from("call_1"),
            content: "match".to_string(),
            is_error: false,
            usage: None,
            attachments: Vec::new(),
        })];
        let request = CompletionRequest {
            model: "gemini-test".to_string(),
            system: Some("sys".to_string()),
            messages: vec![Message::user("hi"), assistant, tool],
            tools: vec![tilde_core::ToolSpec {
                name: "grep".to_string(),
                description: "search".to_string(),
                parameters: json!({
                    "type": "object",
                    "properties": {"pattern": {"type": "string"}},
                    "additionalProperties": false
                }),
            }],
            max_tokens: Some(100),
            temperature: None,
            reasoning_effort: Some("high".to_string()),
            json_mode: true,
            prompt_cache_key: None,
        };
        let body = build_request(&request);
        assert_eq!(body["systemInstruction"]["parts"][0]["text"], "sys");
        assert_eq!(body["contents"][1]["role"], "model");
        assert_eq!(
            body["contents"][1]["parts"][0]["functionCall"]["name"],
            "grep"
        );
        assert_eq!(
            body["contents"][2]["parts"][0]["functionResponse"]["name"],
            "grep"
        );
        assert_eq!(
            body["generationConfig"]["thinkingConfig"]["thinkingBudget"],
            8192
        );
        assert!(body["tools"][0]["functionDeclarations"][0]["parameters"]
            .get("additionalProperties")
            .is_none());
    }

    #[test]
    fn thought_signatures_round_trip_into_the_next_request() {
        let mut assistant = Message::assistant("answer", Usage::default(), StopReason::Stop);
        assistant.blocks.push(ContentBlock::ReasoningItem {
            origin: Arc::from("digest"),
            data: Arc::from(r#"{"type":"gemini_thought_signature","signature":"sig-1"}"#),
        });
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
            model: "gemini-3-test".to_string(),
            messages: vec![Message::user("hi"), assistant, tool],
            ..CompletionRequest::default()
        };
        let body = build_request(&request);
        let parts = body["contents"][1]["parts"].as_array().unwrap();
        assert_eq!(parts[0]["thoughtSignature"], "sig-1");
    }

    #[test]
    fn finish_reasons_map_to_stop_or_errors() {
        assert!(matches!(map_finish_reason("STOP"), Ok(StopReason::Stop)));
        assert!(matches!(
            map_finish_reason("MAX_TOKENS"),
            Ok(StopReason::Length)
        ));
        assert!(map_finish_reason("SAFETY").is_err());
        assert!(map_finish_reason("RECITATION").is_err());
        assert!(map_finish_reason("MALFORMED_FUNCTION_CALL").is_err());
    }
}
