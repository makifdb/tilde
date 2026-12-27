use async_trait::async_trait;
use serde::Deserialize;
use tokio_util::sync::CancellationToken;

use crate::web::config::env_nonempty;
use crate::web::search::http::send_request;
use crate::web::search::provider::{Availability, SearchProvider};
use crate::web::types::{SearchError, SearchQuery, SearchResult};

const ENDPOINT_ENV: &str = "SEARXNG_ENDPOINT";

pub(crate) struct SearxngSearchProvider {
    endpoint: Option<String>,
}

impl SearxngSearchProvider {
    pub(crate) fn new() -> Self {
        Self {
            endpoint: env_nonempty(ENDPOINT_ENV),
        }
    }

    #[cfg(test)]
    pub(crate) fn with_endpoint(endpoint: Option<String>) -> Self {
        Self { endpoint }
    }
}

#[derive(Debug, Deserialize)]
struct SearxngResponse {
    #[serde(default)]
    results: Vec<SearxngResult>,
}

#[derive(Debug, Deserialize)]
struct SearxngResult {
    #[serde(default)]
    title: String,
    #[serde(default)]
    url: String,
    #[serde(default)]
    content: String,
    #[serde(default)]
    engine: Option<String>,
    #[serde(default, rename = "publishedDate")]
    published_date: Option<String>,
}

#[async_trait]
impl SearchProvider for SearxngSearchProvider {
    fn id(&self) -> &'static str {
        "searxng"
    }

    fn availability(&self) -> Availability {
        if self.endpoint.is_some() {
            Availability::Configured
        } else {
            Availability::Unavailable
        }
    }

    async fn search(
        &self,
        query: &SearchQuery,
        cancel: &CancellationToken,
    ) -> Result<Vec<SearchResult>, SearchError> {
        let endpoint = self.endpoint.as_deref().ok_or_else(|| {
            SearchError::unavailable(
                "searxng",
                format!("no SearXNG endpoint configured: set {ENDPOINT_ENV}"),
            )
        })?;
        let url = format!("{}/search", endpoint.trim_end_matches('/'));
        let request = crate::web::http_client()
            .get(url)
            .query(&[("format", "json"), ("q", query.query.as_str())]);
        let text = send_request(request, "searxng", cancel, query.timeout).await?;
        let response: SearxngResponse = serde_json::from_str(&text).map_err(|error| {
            SearchError::bad_response("searxng", format!("response schema: {error}"))
        })?;
        Ok(response
            .results
            .into_iter()
            .filter(|result| !result.url.is_empty())
            .take(query.count as usize)
            .map(|result| SearchResult {
                title: result.title,
                url: result.url,
                summary: result.content,
                site_name: result.engine,
                date: result.published_date,
                ..SearchResult::default()
            })
            .collect())
    }
}
