use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{json, Value};
use tokio_util::sync::CancellationToken;

use crate::web::config::env_nonempty;
use crate::web::search::mcp;
use crate::web::search::provider::{Availability, SearchProvider};
use crate::web::types::{SearchError, SearchQuery, SearchResult};

const ENDPOINT: &str = "https://mcp.parallel.ai/mcp";
const API_KEY_ENV: &str = "PARALLEL_API_KEY";

pub(crate) struct ParallelSearchProvider {
    endpoint: String,
    api_key: Option<String>,
}

impl ParallelSearchProvider {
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
struct ParallelPayload {
    #[serde(default)]
    results: Vec<ParallelResult>,
}

#[derive(Debug, Deserialize)]
struct ParallelResult {
    #[serde(default)]
    url: String,
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    publish_date: Option<String>,
    #[serde(default)]
    excerpts: Vec<String>,
}

#[async_trait]
impl SearchProvider for ParallelSearchProvider {
    fn id(&self) -> &'static str {
        "parallel"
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
        let mut headers = Vec::new();
        if let Some(key) = &self.api_key {
            headers.push(("Authorization".to_string(), format!("Bearer {key}")));
        }
        let result = mcp::call_tool(
            &crate::web::http_client(),
            &self.endpoint,
            "web_search",
            json!({
                "objective": query.query,
                "search_queries": [query.query],
            }),
            headers,
            "parallel",
            query,
            cancel,
        )
        .await?;
        let payload = if let Some(structured) = result.get("structuredContent") {
            structured.clone()
        } else {
            let text = mcp::result_text(&result).unwrap_or_default();
            serde_json::from_str::<Value>(&text).map_err(|error| {
                SearchError::bad_response("parallel", format!("response schema: {error}"))
            })?
        };
        let payload: ParallelPayload = serde_json::from_value(payload).map_err(|error| {
            SearchError::bad_response("parallel", format!("response schema: {error}"))
        })?;
        Ok(payload
            .results
            .into_iter()
            .filter(|result| !result.url.is_empty())
            .map(|result| SearchResult {
                title: result.title.unwrap_or_default(),
                url: result.url,
                summary: result.excerpts.join("\n\n"),
                date: result.publish_date,
                ..SearchResult::default()
            })
            .collect())
    }
}
