use async_trait::async_trait;
use futures_util::stream::{self, BoxStream};
use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use tilde_core::{CompletionRequest, Provider, ProviderError, ProviderEvent, StopReason};
use tokio_util::sync::CancellationToken;

#[derive(Debug, Clone)]
pub struct MockProvider {
    response: String,
    chunk_chars: usize,
}

impl MockProvider {
    pub fn new(response: impl Into<String>) -> Self {
        Self {
            response: response.into(),
            chunk_chars: 8,
        }
    }

    pub fn with_chunk_chars(mut self, chunk_chars: usize) -> Self {
        self.chunk_chars = chunk_chars.max(1);
        self
    }
}

impl Default for MockProvider {
    fn default() -> Self {
        Self::new("Hello from the mock provider.")
    }
}

#[async_trait]
impl Provider for MockProvider {
    fn name(&self) -> &str {
        "mock"
    }

    async fn stream(
        &self,
        _request: CompletionRequest,
        _cancel: CancellationToken,
    ) -> Result<BoxStream<'static, Result<ProviderEvent, ProviderError>>, ProviderError> {
        let chars: Vec<char> = self.response.chars().collect();
        let mut events: Vec<Result<ProviderEvent, ProviderError>> = chars
            .chunks(self.chunk_chars)
            .map(|chunk| {
                let text: String = chunk.iter().collect();
                Ok(ProviderEvent::Text(Arc::from(text)))
            })
            .collect();
        events.push(Ok(ProviderEvent::Done {
            stop: StopReason::Stop,
        }));
        Ok(Box::pin(stream::iter(events)))
    }
}

/// A test provider that returns one prepared event list per request.
#[derive(Debug, Clone)]
pub struct ScriptedProvider {
    scripts: Arc<Mutex<VecDeque<Vec<ProviderEvent>>>>,
    requests: Arc<Mutex<Vec<CompletionRequest>>>,
}

impl ScriptedProvider {
    pub fn new(scripts: Vec<Vec<ProviderEvent>>) -> Self {
        Self {
            scripts: Arc::new(Mutex::new(scripts.into())),
            requests: Arc::new(Mutex::new(Vec::new())),
        }
    }

    /// Every request this provider has served, in order.
    pub fn requests(&self) -> Vec<CompletionRequest> {
        self.requests
            .lock()
            .expect("scripted provider poisoned")
            .clone()
    }
}

#[async_trait]
impl Provider for ScriptedProvider {
    fn name(&self) -> &str {
        "scripted"
    }

    async fn stream(
        &self,
        request: CompletionRequest,
        _cancel: CancellationToken,
    ) -> Result<BoxStream<'static, Result<ProviderEvent, ProviderError>>, ProviderError> {
        self.requests
            .lock()
            .expect("scripted provider poisoned")
            .push(request);
        let events = self
            .scripts
            .lock()
            .expect("scripted provider poisoned")
            .pop_front()
            .ok_or_else(|| ProviderError::Other("scripted provider is exhausted".to_string()))?;
        Ok(Box::pin(stream::iter(events.into_iter().map(Ok))))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures_util::StreamExt;
    use tilde_core::AgentConfig;

    async fn collect(provider: &MockProvider) -> String {
        let mut stream = provider
            .stream(
                CompletionRequest {
                    model: AgentConfig::default().model,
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
                ProviderEvent::Usage(_) => {}
                ProviderEvent::Reasoning(_) | ProviderEvent::ReasoningItem(_) => {}
                ProviderEvent::ToolCallDelta { .. } => {
                    panic!("mock provider does not emit tool calls")
                }
            }
        }
        text
    }

    #[tokio::test]
    async fn mock_stream_is_deterministic() {
        let provider = MockProvider::new("hello world").with_chunk_chars(3);
        assert_eq!(collect(&provider).await, "hello world");
        assert_eq!(collect(&provider).await, "hello world");
    }
}
