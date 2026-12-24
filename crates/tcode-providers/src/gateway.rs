//! Shared pieces of the gateways that serve several wire protocols behind one
//! key and base URL.

use serde_json::Value;
use tcode_core::{CompletionRequest, ModelInfo, Usage, VARIANT_OFF};

const EFFORT_NONE: &str = "none";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Wire {
    Chat,
    Responses,
    Messages,
}

impl Wire {
    /// Value used in the catalog's `endpoints` list.
    pub(crate) fn endpoint(self) -> &'static str {
        match self {
            Self::Chat => "chat_completions",
            Self::Responses => "responses",
            Self::Messages => "messages",
        }
    }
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

/// Overrides token counts with the billed ones OpenCode adds to every wire's
/// usage. They are the only source of cache writes on the OpenAI wires.
pub(crate) fn apply_billed_tokens(usage: &mut Usage, raw: &Value) {
    let Some(tokens) = raw.pointer("/opencode/tokens") else {
        return;
    };
    let count = |name: &str| tokens.get(name).and_then(Value::as_u64).unwrap_or(0);
    let cache_read = count("cache_read");
    let cache_write = count("cache_write_5m") + count("cache_write_1h");
    let input = count("input") + cache_read + cache_write;
    if input > 0 {
        usage.input = input;
        usage.output = count("output");
        usage.cache_read = cache_read;
        usage.cache_write = cache_write;
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use futures_util::stream::StreamExt;
    use std::io::{Read as _, Write as _};
    use std::net::TcpListener;
    use tcode_core::{Message, Provider, ProviderEvent};
    use tokio_util::sync::CancellationToken;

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
}
