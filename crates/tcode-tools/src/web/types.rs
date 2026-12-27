use std::fmt;
use std::time::Duration;

#[derive(Debug, Clone, Default)]
pub(crate) struct SearchResult {
    pub(crate) title: String,
    pub(crate) url: String,
    pub(crate) snippet: String,
    pub(crate) summary: String,
    pub(crate) content: String,
    pub(crate) site_name: Option<String>,
    pub(crate) date: Option<String>,
    pub(crate) rerank_score: Option<f64>,
    pub(crate) authority: Option<i32>,
}

#[derive(Debug, Clone, Default)]
pub(crate) struct SearchResponse {
    pub(crate) provider: String,
    pub(crate) results: Vec<SearchResult>,
}

#[derive(Debug, Clone)]
pub(crate) struct SearchQuery {
    pub(crate) query: String,
    pub(crate) count: u32,
    pub(crate) need_content: bool,
    pub(crate) timeout: Duration,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SearchErrorKind {
    Auth,
    PaymentRequired,
    RateLimited,
    Timeout,
    BadResponse,
    Unavailable,
    Cancelled,
}

#[derive(Debug, Clone)]
pub(crate) struct SearchError {
    pub(crate) provider: String,
    pub(crate) kind: SearchErrorKind,
    pub(crate) message: String,
    pub(crate) retry_after: Option<Duration>,
}

impl SearchError {
    pub(crate) fn new(
        provider: impl Into<String>,
        kind: SearchErrorKind,
        message: impl Into<String>,
    ) -> Self {
        Self {
            provider: provider.into(),
            kind,
            message: message.into(),
            retry_after: None,
        }
    }

    pub(crate) fn auth(provider: impl Into<String>, message: impl Into<String>) -> Self {
        Self::new(provider, SearchErrorKind::Auth, message)
    }

    pub(crate) fn timeout(provider: impl Into<String>, message: impl Into<String>) -> Self {
        Self::new(provider, SearchErrorKind::Timeout, message)
    }

    pub(crate) fn bad_response(provider: impl Into<String>, message: impl Into<String>) -> Self {
        Self::new(provider, SearchErrorKind::BadResponse, message)
    }

    pub(crate) fn unavailable(provider: impl Into<String>, message: impl Into<String>) -> Self {
        Self::new(provider, SearchErrorKind::Unavailable, message)
    }

    pub(crate) fn cancelled(provider: impl Into<String>) -> Self {
        Self::new(provider, SearchErrorKind::Cancelled, "cancelled")
    }

    pub(crate) fn from_http(
        provider: impl Into<String>,
        status: u16,
        retry_after: Option<Duration>,
        detail: impl Into<String>,
    ) -> Self {
        let provider = provider.into();
        let detail = detail.into();
        let kind = match status {
            401 | 403 => SearchErrorKind::Auth,
            402 | 432 => SearchErrorKind::PaymentRequired,
            429 => SearchErrorKind::RateLimited,
            _ => SearchErrorKind::BadResponse,
        };
        let message = format!("HTTP {status}: {detail}");
        let mut error = Self::new(provider, kind, message);
        if kind == SearchErrorKind::RateLimited {
            error.retry_after = retry_after;
        }
        error
    }

    pub(crate) fn cooldown(&self) -> Option<Duration> {
        match self.kind {
            SearchErrorKind::Cancelled => None,
            SearchErrorKind::RateLimited => Some(
                self.retry_after
                    .unwrap_or(Duration::from_secs(60))
                    .clamp(Duration::from_secs(1), Duration::from_secs(900)),
            ),
            SearchErrorKind::Auth | SearchErrorKind::PaymentRequired => {
                Some(Duration::from_secs(900))
            }
            SearchErrorKind::Timeout
            | SearchErrorKind::BadResponse
            | SearchErrorKind::Unavailable => Some(Duration::from_secs(60)),
        }
    }

    pub(crate) fn all_failed(errors: &[Self]) -> Self {
        if let [single] = errors {
            return single.clone();
        }
        let message = errors
            .iter()
            .map(|error| error.to_string())
            .collect::<Vec<_>>()
            .join("; ");
        Self::new(
            "none",
            SearchErrorKind::Unavailable,
            format!("all web search providers failed: {message}"),
        )
    }
}

impl fmt::Display for SearchError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.provider.is_empty() || self.provider == "none" {
            f.write_str(&self.message)
        } else {
            write!(f, "{}: {}", self.provider, self.message)
        }
    }
}

impl std::error::Error for SearchError {}
