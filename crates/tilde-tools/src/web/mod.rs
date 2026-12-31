mod config;
mod fetch;
mod format;
mod http;
mod search;
mod types;

pub use fetch::WebFetchTool;
pub use search::WebSearchTool;

use std::time::Duration;

use config::{DeepSeekEndpoint, FetchRuntimeConfig, SearchRuntimeConfig};
use search::SearchChain;

pub struct WebService {
    pub(crate) client: reqwest::Client,
    pub(crate) deepseek: DeepSeekEndpoint,
    pub(crate) search: SearchRuntimeConfig,
    pub(crate) chain: SearchChain,
    pub(crate) fetch: FetchRuntimeConfig,
}

impl Default for WebService {
    fn default() -> Self {
        Self::new()
    }
}

impl WebService {
    pub fn new() -> Self {
        Self::from_config(&tilde_core::WebConfig::default())
    }

    pub fn from_config(config: &tilde_core::WebConfig) -> Self {
        Self::from_parts(config, DeepSeekEndpoint::default())
    }

    pub(crate) fn from_parts(config: &tilde_core::WebConfig, deepseek: DeepSeekEndpoint) -> Self {
        let search = SearchRuntimeConfig::from_core(config);
        let fetch = FetchRuntimeConfig::from_core(config);
        let chain = SearchChain::build(&search, &deepseek);
        Self {
            client: http_client(),
            deepseek,
            search,
            chain,
            fetch,
        }
    }
}

pub(crate) fn http_client() -> reqwest::Client {
    reqwest::Client::builder()
        .user_agent(concat!("tilde/", env!("CARGO_PKG_VERSION")))
        .connect_timeout(Duration::from_secs(10))
        .build()
        .expect("static HTTP client configuration is valid")
}

#[cfg(test)]
mod tests;
