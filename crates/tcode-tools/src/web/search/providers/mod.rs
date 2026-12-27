use std::sync::Arc;

use crate::web::config::DeepSeekEndpoint;
use crate::web::search::provider::SearchProvider;

pub(crate) mod deepseek;
pub(crate) mod exa;
pub(crate) mod firecrawl;
pub(crate) mod parallel;
pub(crate) mod searxng;

pub(crate) use deepseek::DeepSeekSearchProvider;
pub(crate) use exa::ExaSearchProvider;
pub(crate) use firecrawl::FirecrawlSearchProvider;
pub(crate) use parallel::ParallelSearchProvider;
pub(crate) use searxng::SearxngSearchProvider;

pub(crate) fn build(id: &str, deepseek: &DeepSeekEndpoint) -> Option<Arc<dyn SearchProvider>> {
    match id {
        "deepseek" => Some(Arc::new(DeepSeekSearchProvider::new(deepseek.clone()))),
        "exa" => Some(Arc::new(ExaSearchProvider::new())),
        "firecrawl" => Some(Arc::new(FirecrawlSearchProvider::new())),
        "parallel" => Some(Arc::new(ParallelSearchProvider::new())),
        "searxng" => Some(Arc::new(SearxngSearchProvider::new())),
        _ => None,
    }
}
