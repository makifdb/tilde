use async_trait::async_trait;
use serde::Deserialize;
use serde_json::json;
use tokio_util::sync::CancellationToken;

use crate::web::config::DeepSeekEndpoint;
use crate::web::search::http::send_request;
use crate::web::search::provider::{Availability, SearchProvider};
use crate::web::types::{SearchError, SearchQuery, SearchResult};

pub(crate) struct DeepSeekSearchProvider {
    endpoint: DeepSeekEndpoint,
}

impl DeepSeekSearchProvider {
    pub(crate) fn new(endpoint: DeepSeekEndpoint) -> Self {
        Self { endpoint }
    }
}

#[derive(Debug, Deserialize)]
struct DeepSeekResponse {
    #[serde(default)]
    results: Vec<DeepSeekResult>,
}

#[derive(Debug, Deserialize)]
struct DeepSeekResult {
    #[serde(default)]
    title: String,
    #[serde(default)]
    url: String,
    #[serde(default)]
    snippet: String,
    #[serde(default)]
    summary: String,
    #[serde(default)]
    content: String,
    #[serde(default)]
    site_name: Option<String>,
    #[serde(default)]
    date: Option<String>,
    #[serde(default)]
    rerank_score: Option<f64>,
    #[serde(default)]
    authority: Option<i32>,
}

impl From<DeepSeekResult> for SearchResult {
    fn from(result: DeepSeekResult) -> Self {
        Self {
            title: result.title,
            url: result.url,
            snippet: result.snippet,
            summary: result.summary,
            content: result.content,
            site_name: result.site_name,
            date: result.date,
            rerank_score: result.rerank_score,
            authority: result.authority,
        }
    }
}

#[async_trait]
impl SearchProvider for DeepSeekSearchProvider {
    fn id(&self) -> &'static str {
        "deepseek"
    }

    fn availability(&self) -> Availability {
        match self.endpoint.resolve_api_key() {
            Ok(Some(_)) => Availability::Configured,
            _ => Availability::Unavailable,
        }
    }

    async fn search(
        &self,
        query: &SearchQuery,
        cancel: &CancellationToken,
    ) -> Result<Vec<SearchResult>, SearchError> {
        let api_key = self
            .endpoint
            .resolve_api_key()
            .map_err(|error| SearchError::auth("deepseek", error))?
            .ok_or_else(|| {
                SearchError::auth("deepseek", self.endpoint.missing_key("web_search"))
            })?;
        let endpoint = format!("{}/tools/search", self.endpoint.base_url());
        let body = json!({
            "query": query.query,
            "count": query.count,
            "need_content": query.need_content,
        });
        let request = self
            .client()
            .post(endpoint)
            .bearer_auth(api_key)
            .json(&body);
        let text = send_request(request, "deepseek", cancel, query.timeout).await?;
        let response: DeepSeekResponse = serde_json::from_str(&text).map_err(|error| {
            SearchError::bad_response("deepseek", format!("response schema: {error}"))
        })?;
        Ok(response
            .results
            .into_iter()
            .map(SearchResult::from)
            .collect())
    }
}

impl DeepSeekSearchProvider {
    fn client(&self) -> reqwest::Client {
        crate::web::http_client()
    }
}
