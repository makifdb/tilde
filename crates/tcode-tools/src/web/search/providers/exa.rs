use async_trait::async_trait;
use serde_json::json;
use tokio_util::sync::CancellationToken;
use url::Url;

use crate::web::config::env_nonempty;
use crate::web::search::mcp;
use crate::web::search::provider::{Availability, SearchProvider};
use crate::web::types::{SearchError, SearchQuery, SearchResult};

const ENDPOINT: &str = "https://mcp.exa.ai/mcp";
const API_KEY_ENV: &str = "EXA_API_KEY";

pub(crate) struct ExaSearchProvider {
    endpoint: String,
    api_key: Option<String>,
}

impl ExaSearchProvider {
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

    fn url(&self) -> Result<String, SearchError> {
        let mut url = Url::parse(&self.endpoint).map_err(|error| {
            SearchError::bad_response("exa", format!("invalid endpoint: {error}"))
        })?;
        if let Some(key) = &self.api_key {
            url.query_pairs_mut().append_pair("exaApiKey", key);
        }
        Ok(url.to_string())
    }
}

#[async_trait]
impl SearchProvider for ExaSearchProvider {
    fn id(&self) -> &'static str {
        "exa"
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
        let url = self.url()?;
        let result = mcp::call_tool(
            &crate::web::http_client(),
            &url,
            "web_search_exa",
            json!({ "query": query.query, "numResults": query.count }),
            Vec::new(),
            "exa",
            query,
            cancel,
        )
        .await?;
        let text = mcp::result_text(&result).unwrap_or_default();
        Ok(parse_results(&text))
    }
}

fn parse_results(text: &str) -> Vec<SearchResult> {
    text.split("\n\n---\n\n").filter_map(parse_block).collect()
}

fn parse_block(block: &str) -> Option<SearchResult> {
    let mut title = String::new();
    let mut url = String::new();
    let mut published = None;
    let mut excerpt = String::new();
    let mut lines = block.lines();
    while let Some(line) = lines.next() {
        if let Some(value) = line.strip_prefix("Title:") {
            let value = value.trim();
            if value != "N/A" {
                title = value.to_string();
            }
        } else if let Some(value) = line.strip_prefix("URL:") {
            url = value.trim().to_string();
        } else if let Some(value) = line.strip_prefix("Published:") {
            let value = value.trim();
            if !value.is_empty() && value != "N/A" {
                published = Some(value.to_string());
            }
        } else if let Some(value) = line
            .strip_prefix("Highlights:")
            .or_else(|| line.strip_prefix("Text:"))
        {
            let mut parts = Vec::new();
            let inline = value.trim();
            if !inline.is_empty() {
                parts.push(inline.to_string());
            }
            parts.extend(lines.map(str::to_string));
            excerpt = parts.join("\n").trim().to_string();
            break;
        }
    }
    if url.is_empty() {
        return None;
    }
    Some(SearchResult {
        title,
        url,
        summary: excerpt,
        date: published,
        ..SearchResult::default()
    })
}
