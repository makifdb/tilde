use async_trait::async_trait;
use futures_util::stream::{self, BoxStream, StreamExt};
use std::collections::VecDeque;
use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::Path;
use std::sync::{Arc, Mutex};
use tcode_core::{CompletionRequest, Provider, ProviderError, ProviderEvent};
use tokio_util::sync::CancellationToken;

#[derive(Debug, Clone)]
pub struct RecordedProvider {
    turns: Arc<Mutex<VecDeque<Vec<ProviderEvent>>>>,
}

impl RecordedProvider {
    pub fn from_path(path: impl AsRef<Path>) -> Result<Self, ProviderError> {
        let path = path.as_ref();
        let text = std::fs::read_to_string(path).map_err(|error| {
            ProviderError::Other(format!("cannot read replay {}: {error}", path.display()))
        })?;
        let mut turns = VecDeque::new();
        let mut current = Vec::new();
        for (line_no, line) in text.lines().enumerate() {
            let line = line.trim();
            if line.is_empty() {
                continue;
            }
            let event: ProviderEvent = serde_json::from_str(line).map_err(|error| {
                ProviderError::Json(format!("{}:{}: {error}", path.display(), line_no + 1))
            })?;
            let done = matches!(event, ProviderEvent::Done { .. });
            current.push(event);
            if done {
                turns.push_back(std::mem::take(&mut current));
            }
        }
        if !current.is_empty() {
            turns.push_back(current);
        }
        if turns.is_empty() {
            return Err(ProviderError::Other(format!(
                "replay {} has no events",
                path.display()
            )));
        }
        Ok(Self {
            turns: Arc::new(Mutex::new(turns)),
        })
    }
}

#[async_trait]
impl Provider for RecordedProvider {
    fn name(&self) -> &str {
        "replay"
    }

    async fn stream(
        &self,
        _request: CompletionRequest,
        _cancel: CancellationToken,
    ) -> Result<BoxStream<'static, Result<ProviderEvent, ProviderError>>, ProviderError> {
        let events = self
            .turns
            .lock()
            .expect("replay provider poisoned")
            .pop_front()
            .ok_or_else(|| ProviderError::Other("replay is exhausted".to_string()))?;
        Ok(Box::pin(stream::iter(events.into_iter().map(Ok))))
    }
}

pub struct RecordingProvider {
    inner: Arc<dyn Provider>,
    sink: Arc<Mutex<BufWriter<File>>>,
}

impl RecordingProvider {
    pub fn new(inner: Arc<dyn Provider>, path: impl AsRef<Path>) -> Result<Self, ProviderError> {
        let file = File::create(path.as_ref()).map_err(|error| {
            ProviderError::Other(format!(
                "cannot create recording {}: {error}",
                path.as_ref().display()
            ))
        })?;
        Ok(Self {
            inner,
            sink: Arc::new(Mutex::new(BufWriter::new(file))),
        })
    }
}

#[async_trait]
impl Provider for RecordingProvider {
    fn name(&self) -> &str {
        self.inner.name()
    }

    async fn stream(
        &self,
        request: CompletionRequest,
        cancel: CancellationToken,
    ) -> Result<BoxStream<'static, Result<ProviderEvent, ProviderError>>, ProviderError> {
        let stream = self.inner.stream(request, cancel).await?;
        let sink = self.sink.clone();
        let recorded = stream.map(move |item| {
            if let Ok(event) = &item {
                if let Ok(line) = serde_json::to_string(event) {
                    if let Ok(mut sink) = sink.lock() {
                        let _ = writeln!(sink, "{line}");
                        let _ = sink.flush();
                    }
                }
            }
            item
        });
        Ok(Box::pin(recorded))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures_util::StreamExt;
    use tcode_core::{CompletionRequest, ProviderEvent, StopReason};

    #[tokio::test]
    async fn recorded_provider_replays_events_in_order() {
        let path = std::env::temp_dir().join(format!("tcode-replay-{}.jsonl", std::process::id()));
        let body = [
            "{\"Text\":\"hello \"}",
            "{\"Text\":\"world\"}",
            "{\"Done\":{\"stop\":\"stop\"}}",
        ]
        .join("\n");
        std::fs::write(&path, body).unwrap();
        let provider = RecordedProvider::from_path(&path).unwrap();
        let mut stream = provider
            .stream(CompletionRequest::default(), CancellationToken::new())
            .await
            .unwrap();
        let mut text = String::new();
        while let Some(event) = stream.next().await {
            match event.unwrap() {
                ProviderEvent::Text(delta) => text.push_str(&delta),
                ProviderEvent::Done { stop } => {
                    assert_eq!(stop, StopReason::Stop);
                    break;
                }
                ProviderEvent::Usage(_) | ProviderEvent::ToolCallDelta { .. } => {}
                ProviderEvent::Reasoning(_) | ProviderEvent::ReasoningItem(_) => {}
            }
        }
        assert_eq!(text, "hello world");
        let _ = std::fs::remove_file(path);
    }

    #[tokio::test]
    async fn replays_one_turn_per_request() {
        let path =
            std::env::temp_dir().join(format!("tcode-multiturn-{}.jsonl", std::process::id()));
        let body = [
            "{\"Text\":\"first\"}",
            "{\"Done\":{\"stop\":\"stop\"}}",
            "{\"Text\":\"second\"}",
            "{\"Done\":{\"stop\":\"stop\"}}",
        ]
        .join("\n");
        std::fs::write(&path, body).unwrap();
        let provider = RecordedProvider::from_path(&path).unwrap();

        for expected in ["first", "second"] {
            let mut stream = provider
                .stream(CompletionRequest::default(), CancellationToken::new())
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
            assert_eq!(text, expected);
        }
        assert!(provider
            .stream(CompletionRequest::default(), CancellationToken::new())
            .await
            .is_err());
        let _ = std::fs::remove_file(path);
    }
}
