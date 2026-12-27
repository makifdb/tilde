use async_trait::async_trait;
use serde::Deserialize;
use serde_json::json;
use tokio_util::sync::CancellationToken;

use crate::web::config::env_nonempty;
use crate::web::search::http::send_request;
use crate::web::search::provider::{Availability, SearchProvider};
use crate::web::types::{SearchError, SearchQuery, SearchResult};

const ENDPOINT: &str = "https://api.firecrawl.dev/v2/search";
const API_KEY_ENV: &str = "FIRECRAWL_API_KEY";

pub(crate) struct FirecrawlSearchProvider {
    endpoint: String,
    api_key: Option<String>,
}

impl FirecrawlSearchProvider {
    pub(crate) fn new() -> Self {
        Self {
            endpoint: ENDPOINT.to_string(),
            api_key: env_nonempty(API_KEY_ENV),
        }
    }

    #[cfg(test)]
    pub(crate) fn with_endpoint(endpoint: String, api_key: Option<String>) -> Self {
        Self { endpoint, api_key }
    }
}

#[derive(Debug, Deserialize)]
struct FirecrawlResponse {
    #[serde(default)]
    data: FirecrawlData,
}

#[derive(Debug, Default, Deserialize)]
struct FirecrawlData {
    #[serde(default)]
    web: Vec<FirecrawlItem>,
}

#[derive(Debug, Deserialize)]
struct FirecrawlItem {
    #[serde(default)]
    url: String,
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    description: Option<String>,
}

#[async_trait]
impl SearchProvider for FirecrawlSearchProvider {
    fn id(&self) -> &'static str {
        "firecrawl"
    }

    fn availability(&self) -> Availability {
        if self.api_key.is_some() {
            Availability::Configured
        } else {
            Availability::Keyless
        }
    }

    async fn search(
        &self,
        query: &SearchQuery,
        cancel: &CancellationToken,
    ) -> Result<Vec<SearchResult>, SearchError> {
        let mut request = crate::web::http_client()
            .post(&self.endpoint)
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .json(&json!({
                "query": query.query,
                "limit": query.count,
                "sources": [{ "type": "web" }],
            }));
        if let Some(key) = &self.api_key {
            request = request.bearer_auth(key);
        }
        let text = send_request(request, "firecrawl", cancel, query.timeout).await?;
        let response: FirecrawlResponse = serde_json::from_str(&text).map_err(|error| {
            SearchError::bad_response("firecrawl", format!("response schema: {error}"))
        })?;
        Ok(response
            .data
            .web
            .into_iter()
            .filter(|item| !item.url.is_empty())
            .map(|item| SearchResult {
                title: item.title.unwrap_or_default(),
                url: item.url,
                summary: item.description.unwrap_or_default(),
                ..SearchResult::default()
            })
            .collect())
    }
}
