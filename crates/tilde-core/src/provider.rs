use crate::message::{Message, StopReason, Usage};
use crate::tool::ToolSpec;
use async_trait::async_trait;
use futures_util::stream::{BoxStream, StreamExt};
use serde::{Deserialize, Serialize};
use std::sync::{Arc, RwLock};
use std::time::Duration;
use tokio_util::sync::CancellationToken;

#[derive(Debug, Clone, Default)]
pub struct CompletionRequest {
    pub model: String,
    pub system: Option<String>,
    pub messages: Vec<Message>,
    pub tools: Vec<ToolSpec>,
    pub max_tokens: Option<u32>,
    pub temperature: Option<f32>,
    /// Requested thinking level (`off` disables thinking where supported).
    pub reasoning_effort: Option<String>,
    /// Ask OpenAI-compatible providers for a JSON object response. Used by the
    /// auto-mode reviewer; agent turns leave it off.
    pub json_mode: bool,
    /// Stable session/thread key for provider prompt-cache routing.
    pub prompt_cache_key: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum ProviderEvent {
    Text(Arc<str>),
    /// Chain-of-thought delta. Stored for providers that require replay, not
    /// shown as assistant text.
    Reasoning(Arc<str>),
    /// Complete signed or encrypted reasoning item (JSON) to send back verbatim
    /// at the same position in the history.
    ReasoningItem(Arc<str>),
    ToolCallDelta {
        index: usize,
        id: Option<Arc<str>>,
        name: Option<Arc<str>>,
        arguments: Arc<str>,
    },
    Usage(Usage),
    Done {
        stop: StopReason,
    },
}

/// Server-advised retry deadline captured once when the response arrived, so
/// passing the error between callers does not restart the timer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RetryAfter(tokio::time::Instant);

impl RetryAfter {
    /// Captures an interval measured from the moment the server advice arrived.
    pub fn from_delay(delay: Duration) -> Option<Self> {
        tokio::time::Instant::now().checked_add(delay).map(Self)
    }

    /// The earliest moment a follow-up request should be made.
    pub fn deadline(self) -> tokio::time::Instant {
        self.0
    }

    /// Remaining wait, or zero once the deadline has passed.
    pub fn remaining_delay(self) -> Duration {
        self.0
            .saturating_duration_since(tokio::time::Instant::now())
    }
}

#[derive(Debug, thiserror::Error)]
pub enum ProviderError {
    /// Transport failure: connection reset, truncated body, DNS, TLS.
    #[error("http error: {0}")]
    Http(String),
    /// The provider answered with a non-success status.
    #[error("provider returned {status}: {message}")]
    Status {
        status: u16,
        message: String,
        retry_after: Option<RetryAfter>,
    },
    /// No bytes arrived for the configured idle window.
    #[error("provider stream stalled for {0:?}")]
    Idle(Duration),
    /// The stream closed before the provider's terminal event arrived.
    #[error("stream ended without a terminal event")]
    StreamIncomplete,
    #[error("sse error: {0}")]
    Sse(String),
    #[error("json error: {0}")]
    Json(String),
    #[error("cancelled")]
    Cancelled,
    #[error("provider error: {0}")]
    Other(String),
}

impl ProviderError {
    /// Status code of an HTTP failure, when the provider answered at all.
    pub fn status(&self) -> Option<u16> {
        match self {
            Self::Status { status, .. } => Some(*status),
            _ => None,
        }
    }

    /// Server-advised wait before retrying (remaining until the captured deadline).
    pub fn retry_after(&self) -> Option<Duration> {
        self.retry_after_deadline()
            .map(|deadline| deadline.saturating_duration_since(tokio::time::Instant::now()))
    }

    /// Absolute server-advised retry deadline, captured when the response arrived.
    pub fn retry_after_deadline(&self) -> Option<tokio::time::Instant> {
        match self {
            Self::Status { retry_after, .. } => retry_after.map(RetryAfter::deadline),
            _ => None,
        }
    }

    /// Whether another attempt can succeed without changing the request.
    pub fn is_retryable(&self) -> bool {
        match self {
            Self::Http(_) | Self::Idle(_) | Self::StreamIncomplete => true,
            Self::Status { status, .. } => *status == 429 || (500..=599).contains(status),
            _ => false,
        }
    }

    /// Whether the request exceeded the model's context window.
    pub fn is_context_overflow(&self) -> bool {
        let message = match self {
            Self::Status {
                status: 400 | 411 | 413 | 422,
                message,
                ..
            } => message.as_str(),
            Self::Other(message) => message.as_str(),
            _ => return false,
        };
        let lower = message.to_ascii_lowercase();
        let mentions_context = lower.contains("context")
            || lower.contains("prompt is too long")
            || lower.contains("maximum tokens")
            || lower.contains("too many tokens");
        let mentions_overflow = lower.contains("length")
            || lower.contains("too long")
            || lower.contains("too large")
            || lower.contains("exceed")
            || lower.contains("maximum")
            || lower.contains("limit");
        mentions_context && mentions_overflow
    }

    /// Short, actionable next step for the user.
    pub fn action_hint(&self) -> Option<&'static str> {
        match self {
            Self::Status {
                status: 401 | 403, ..
            } => Some(
                "check the API key with `tilde auth login <provider>` (or /auth in the TUI); /doctor shows which key is used",
            ),
            Self::Status { status: 402, .. } => Some("the provider account is out of credit"),
            Self::Status { status: 404, .. } => Some("check --model and --base-url"),
            Self::Status { status: 429, .. } => {
                Some("rate limited; retry shortly or switch model/provider")
            }
            Self::Idle(_) => Some("the stream stalled; retry the turn"),
            Self::StreamIncomplete => Some("the stream ended early; retry the turn"),
            Self::Http(_) => Some("network failure; retry the turn"),
            _ => None,
        }
    }
}

#[async_trait]
pub trait Provider: Send + Sync {
    fn name(&self) -> &str;

    /// Current provider name. Wrappers that can swap implementations override
    /// this so prompt identity, pricing, and diagnostics follow the active
    /// provider rather than its initial name.
    fn resolved_name(&self) -> String {
        self.name().to_string()
    }

    async fn stream(
        &self,
        request: CompletionRequest,
        cancel: CancellationToken,
    ) -> Result<BoxStream<'static, Result<ProviderEvent, ProviderError>>, ProviderError>;
}

/// A provider handle whose inner implementation can be swapped at runtime.
///
/// All consumers (`Agent`, `ModelReviewer`, `TaskTool`, the host) hold clones
/// of the same slot, so replacing the provider after `/auth login` or a model
/// switch takes effect for the next turn everywhere. `name()` keeps the
/// initial name for compatibility; `resolved_name()` follows replacements.
#[derive(Clone)]
pub struct ProviderSlot {
    inner: Arc<RwLock<Arc<dyn Provider>>>,
    name: String,
}

impl ProviderSlot {
    pub fn new(provider: Arc<dyn Provider>) -> Self {
        Self {
            name: provider.name().to_string(),
            inner: Arc::new(RwLock::new(provider)),
        }
    }

    pub fn replace(&self, provider: Arc<dyn Provider>) {
        let mut inner = self
            .inner
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *inner = provider;
    }

    pub fn current(&self) -> Arc<dyn Provider> {
        self.inner
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    pub fn current_name(&self) -> String {
        self.current().resolved_name()
    }
}

#[async_trait]
impl Provider for ProviderSlot {
    fn name(&self) -> &str {
        &self.name
    }

    fn resolved_name(&self) -> String {
        self.current_name()
    }

    async fn stream(
        &self,
        request: CompletionRequest,
        cancel: CancellationToken,
    ) -> Result<BoxStream<'static, Result<ProviderEvent, ProviderError>>, ProviderError> {
        let provider = self.current();
        provider.stream(request, cancel).await
    }
}

/// Collects a single provider response. Used by bounded secondary calls such as
/// the auto-mode reviewer; the main agent loop still streams.
pub async fn collect_text(
    provider: &dyn Provider,
    request: CompletionRequest,
    cancel: CancellationToken,
) -> Result<(String, Usage), ProviderError> {
    let mut stream = provider.stream(request, cancel.clone()).await?;
    let mut text = String::new();
    let mut usage = Usage::default();
    loop {
        tokio::select! {
            _ = cancel.cancelled() => return Err(ProviderError::Cancelled),
            item = stream.next() => match item {
                Some(Ok(ProviderEvent::Text(delta))) => text.push_str(&delta),
                Some(Ok(ProviderEvent::Usage(next))) => usage = next,
                Some(Ok(ProviderEvent::Done { .. })) | None => break,
                Some(Ok(ProviderEvent::ToolCallDelta { .. })) => {}
                Some(Ok(ProviderEvent::Reasoning(_) | ProviderEvent::ReasoningItem(_))) => {}
                Some(Err(error)) => return Err(error),
            }
        }
    }
    Ok((text, usage))
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures_util::stream::empty;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct CountingProvider {
        name: &'static str,
        calls: Arc<AtomicUsize>,
    }

    #[async_trait]
    impl Provider for CountingProvider {
        fn name(&self) -> &str {
            self.name
        }

        async fn stream(
            &self,
            _request: CompletionRequest,
            _cancel: CancellationToken,
        ) -> Result<BoxStream<'static, Result<ProviderEvent, ProviderError>>, ProviderError>
        {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Ok(empty().boxed())
        }
    }

    #[tokio::test]
    async fn provider_slot_swaps_for_every_holder() {
        let first_calls = Arc::new(AtomicUsize::new(0));
        let second_calls = Arc::new(AtomicUsize::new(0));
        let slot = ProviderSlot::new(Arc::new(CountingProvider {
            name: "openai",
            calls: first_calls.clone(),
        }));
        let shared: Arc<dyn Provider> = Arc::new(slot.clone());
        let other_holder = shared.clone();

        let request = || CompletionRequest::default();
        let _ = shared
            .stream(request(), CancellationToken::new())
            .await
            .unwrap();
        let _ = other_holder
            .stream(request(), CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(first_calls.load(Ordering::SeqCst), 2);
        assert_eq!(second_calls.load(Ordering::SeqCst), 0);

        slot.replace(Arc::new(CountingProvider {
            name: "openai",
            calls: second_calls.clone(),
        }));
        let _ = shared
            .stream(request(), CancellationToken::new())
            .await
            .unwrap();
        let _ = other_holder
            .stream(request(), CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(first_calls.load(Ordering::SeqCst), 2);
        assert_eq!(second_calls.load(Ordering::SeqCst), 2);
        assert_eq!(slot.name(), "openai");
        assert_eq!(shared.name(), "openai");
    }

    #[tokio::test]
    async fn provider_slot_resolved_name_follows_replacement() {
        let calls = Arc::new(AtomicUsize::new(0));
        let slot = ProviderSlot::new(Arc::new(CountingProvider {
            name: "openai",
            calls: calls.clone(),
        }));
        let shared: Arc<dyn Provider> = Arc::new(slot.clone());
        assert_eq!(shared.resolved_name(), "openai");

        slot.replace(Arc::new(CountingProvider {
            name: "deepseek",
            calls,
        }));
        assert_eq!(slot.resolved_name(), "deepseek");
        assert_eq!(shared.resolved_name(), "deepseek");
    }

    #[test]
    fn classifies_retryable_failures() {
        assert!(ProviderError::Http("reset".into()).is_retryable());
        assert!(ProviderError::Idle(Duration::from_secs(1)).is_retryable());
        assert!(ProviderError::StreamIncomplete.is_retryable());
        assert!(ProviderError::Status {
            status: 429,
            message: String::new(),
            retry_after: None
        }
        .is_retryable());
        assert!(ProviderError::Status {
            status: 503,
            message: String::new(),
            retry_after: None
        }
        .is_retryable());
        assert!(!ProviderError::Status {
            status: 400,
            message: String::new(),
            retry_after: None
        }
        .is_retryable());
        assert!(!ProviderError::Cancelled.is_retryable());
        assert!(!ProviderError::Json("bad".into()).is_retryable());
    }

    #[test]
    fn detects_context_overflow_text() {
        let overflow = ProviderError::Status {
            status: 400,
            message: "This model's maximum context length is 128000 tokens".to_string(),
            retry_after: None,
        };
        assert!(overflow.is_context_overflow());
        let auth = ProviderError::Status {
            status: 401,
            message: "maximum context length".to_string(),
            retry_after: None,
        };
        assert!(!auth.is_context_overflow());
        let other = ProviderError::Status {
            status: 400,
            message: "invalid tool schema".to_string(),
            retry_after: None,
        };
        assert!(!other.is_context_overflow());
    }

    #[test]
    fn hints_point_at_the_next_action() {
        let error = ProviderError::Status {
            status: 401,
            message: String::new(),
            retry_after: None,
        };
        assert!(error.action_hint().unwrap().contains("API key"));
        assert!(error.action_hint().unwrap().contains("auth login"));
        assert!(ProviderError::Json("bad".into()).action_hint().is_none());
        assert!(ProviderError::StreamIncomplete.action_hint().is_some());
    }

    #[test]
    fn retry_after_deadline_is_captured_at_error_creation() {
        let first = RetryAfter::from_delay(Duration::from_millis(120)).unwrap();
        let error = ProviderError::Status {
            status: 429,
            message: String::new(),
            retry_after: Some(first),
        };
        assert_eq!(error.retry_after_deadline(), Some(first.deadline()));
        std::thread::sleep(Duration::from_millis(20));
        let remaining = error.retry_after().unwrap();
        assert!(remaining < Duration::from_millis(120));
        assert!(remaining > Duration::from_millis(50));
        assert!(first.remaining_delay() < Duration::from_millis(120));
        assert!(
            RetryAfter::from_delay(Duration::ZERO)
                .unwrap()
                .remaining_delay()
                == Duration::ZERO
        );
    }
}
