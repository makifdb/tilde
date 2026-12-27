use async_trait::async_trait;
use tokio_util::sync::CancellationToken;

use crate::web::types::{SearchError, SearchQuery, SearchResult};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Availability {
    /// Ready to run with a configured key or endpoint.
    Configured,
    /// Ready to run without a credential, but calls a third-party service.
    Keyless,
    /// Missing required configuration; skipped in auto mode.
    Unavailable,
}

#[async_trait]
pub(crate) trait SearchProvider: Send + Sync {
    fn id(&self) -> &'static str;

    fn availability(&self) -> Availability;

    async fn search(
        &self,
        query: &SearchQuery,
        cancel: &CancellationToken,
    ) -> Result<Vec<SearchResult>, SearchError>;
}
