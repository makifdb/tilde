use std::time::Duration;
use tilde_core::auth::{auth_store_mode_from_env, resolve_api_key_configured, AuthStoreMode};
use tilde_core::WebConfig as CoreWebConfig;

pub(crate) const DEFAULT_BASE_URL: &str = "https://api.deepseek.com/v1";
pub(crate) const DEFAULT_API_KEY_ENV: &str = "DEEPSEEK_API_KEY";
pub(crate) const BASE_URL_ENV: &str = "TILDE_SEARCH_BASE_URL";
pub(crate) const API_KEY_ENV_ENV: &str = "TILDE_SEARCH_API_KEY_ENV";
pub(crate) const API_KEY_ENV: &str = "TILDE_SEARCH_API_KEY";

const PROVIDER_ENV: &str = "TILDE_SEARCH_PROVIDER";
const PROVIDERS_ENV: &str = "TILDE_SEARCH_PROVIDERS";
const KEYLESS_ENV: &str = "TILDE_SEARCH_KEYLESS";
const SEARCH_TIMEOUT_ENV: &str = "TILDE_SEARCH_TIMEOUT_SECS";
const FETCH_BACKEND_ENV: &str = "TILDE_WEB_FETCH_BACKEND";
const FETCH_TIMEOUT_ENV: &str = "TILDE_WEB_FETCH_TIMEOUT_SECS";

pub(crate) const DEFAULT_SEARCH_PROVIDER: &str = "auto";
pub(crate) const DEFAULT_SEARCH_CHAIN: &[&str] =
    &["parallel", "exa", "firecrawl", "searxng", "deepseek"];
const DEFAULT_SEARCH_TIMEOUT_SECS: u64 = 15;
const MIN_SEARCH_TIMEOUT_SECS: u64 = 1;
const MAX_SEARCH_TIMEOUT_SECS: u64 = 120;
const DEFAULT_MAX_RESULTS: u32 = 8;
const DEFAULT_FETCH_TIMEOUT_SECS: u64 = 45;
const MIN_FETCH_TIMEOUT_SECS: u64 = 1;
const MAX_FETCH_TIMEOUT_SECS: u64 = 300;

#[derive(Clone, Default)]
pub(crate) struct DeepSeekEndpoint {
    pub(crate) base_url: Option<String>,
    pub(crate) api_key_env: Option<String>,
    pub(crate) api_key: Option<String>,
    /// Disabled in tests so a stored credential cannot leak into a missing-key
    /// case.
    pub(crate) use_store: Option<bool>,
}

impl DeepSeekEndpoint {
    pub(crate) fn base_url(&self) -> String {
        self.base_url
            .clone()
            .or_else(|| env_nonempty(BASE_URL_ENV))
            .unwrap_or_else(|| DEFAULT_BASE_URL.to_string())
            .trim_end_matches('/')
            .to_string()
    }

    pub(crate) fn api_key_env(&self) -> String {
        self.api_key_env
            .clone()
            .or_else(|| env_nonempty(API_KEY_ENV_ENV))
            .unwrap_or_else(|| DEFAULT_API_KEY_ENV.to_string())
    }

    pub(crate) fn resolve_api_key(&self) -> Result<Option<String>, String> {
        if let Some(key) = &self.api_key {
            return Ok(Some(key.clone()));
        }
        if let Some(key) = env_nonempty(API_KEY_ENV) {
            return Ok(Some(key));
        }
        let env_var = self.api_key_env();
        if let Some(key) = env_nonempty(&env_var) {
            return Ok(Some(key));
        }
        if self.use_store == Some(false) {
            return Ok(None);
        }
        let mode = auth_store_mode_from_env()?.unwrap_or(AuthStoreMode::Auto);
        let helper = env_nonempty("TILDE_API_KEY_HELPER");
        let resolved = resolve_api_key_configured("deepseek", &env_var, mode, helper.as_deref())?;
        Ok(resolved.map(|key| key.key))
    }

    pub(crate) fn missing_key(&self, tool: &str) -> String {
        let env_var = self.api_key_env();
        format!(
            "no DeepSeek API key for {tool}: set {env_var} (or {API_KEY_ENV}) or run `tilde auth login deepseek`"
        )
    }
}

#[derive(Clone, Debug)]
pub(crate) struct SearchRuntimeConfig {
    pub(crate) provider: String,
    pub(crate) providers: Vec<String>,
    pub(crate) keyless: bool,
    pub(crate) timeout: Duration,
    pub(crate) max_results: u32,
}

impl Default for SearchRuntimeConfig {
    fn default() -> Self {
        Self {
            provider: DEFAULT_SEARCH_PROVIDER.to_string(),
            providers: DEFAULT_SEARCH_CHAIN
                .iter()
                .map(|id| (*id).to_string())
                .collect(),
            keyless: true,
            timeout: Duration::from_secs(DEFAULT_SEARCH_TIMEOUT_SECS),
            max_results: DEFAULT_MAX_RESULTS,
        }
    }
}

impl SearchRuntimeConfig {
    pub(crate) fn from_core(core: &CoreWebConfig) -> Self {
        let provider = env_nonempty(PROVIDER_ENV)
            .or_else(|| core.search.provider.clone())
            .map(|provider| provider.trim().to_ascii_lowercase())
            .filter(|provider| !provider.is_empty())
            .unwrap_or_else(|| DEFAULT_SEARCH_PROVIDER.to_string());
        let providers = env_nonempty(PROVIDERS_ENV)
            .map(|list| split_provider_list(&list))
            .or_else(|| {
                (!core.search.providers.is_empty())
                    .then(|| split_provider_list(&core.search.providers.join(",")))
            })
            .filter(|providers| !providers.is_empty())
            .unwrap_or_else(|| {
                DEFAULT_SEARCH_CHAIN
                    .iter()
                    .map(|id| (*id).to_string())
                    .collect()
            });
        let keyless = env_bool(KEYLESS_ENV)
            .or(core.search.keyless)
            .unwrap_or(true);
        let timeout_secs = env_u64(SEARCH_TIMEOUT_ENV)
            .or(core.search.timeout_secs)
            .unwrap_or(DEFAULT_SEARCH_TIMEOUT_SECS)
            .clamp(MIN_SEARCH_TIMEOUT_SECS, MAX_SEARCH_TIMEOUT_SECS);
        let max_results = core
            .search
            .max_results
            .unwrap_or(DEFAULT_MAX_RESULTS)
            .clamp(1, 50);
        Self {
            provider,
            providers,
            keyless,
            timeout: Duration::from_secs(timeout_secs),
            max_results,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum FetchBackend {
    Direct,
    DeepSeek,
    Firecrawl,
}

impl FetchBackend {
    fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "direct" => Some(Self::Direct),
            "deepseek" => Some(Self::DeepSeek),
            "firecrawl" => Some(Self::Firecrawl),
            _ => None,
        }
    }
}

#[derive(Clone, Debug)]
pub(crate) struct FetchRuntimeConfig {
    pub(crate) backend: FetchBackend,
    pub(crate) timeout: Duration,
    pub(crate) allow_private: bool,
}

impl Default for FetchRuntimeConfig {
    fn default() -> Self {
        Self {
            backend: FetchBackend::Direct,
            timeout: Duration::from_secs(DEFAULT_FETCH_TIMEOUT_SECS),
            allow_private: false,
        }
    }
}

impl FetchRuntimeConfig {
    pub(crate) fn from_core(core: &CoreWebConfig) -> Self {
        let backend = env_nonempty(FETCH_BACKEND_ENV)
            .or_else(|| core.fetch.backend.clone())
            .and_then(|value| FetchBackend::parse(&value))
            .unwrap_or(FetchBackend::Direct);
        let timeout_secs = env_u64(FETCH_TIMEOUT_ENV)
            .or(core.fetch.timeout_secs)
            .unwrap_or(DEFAULT_FETCH_TIMEOUT_SECS)
            .clamp(MIN_FETCH_TIMEOUT_SECS, MAX_FETCH_TIMEOUT_SECS);
        Self {
            backend,
            timeout: Duration::from_secs(timeout_secs),
            allow_private: false,
        }
    }
}

fn split_provider_list(raw: &str) -> Vec<String> {
    let mut providers = Vec::new();
    for provider in raw.split(',') {
        let provider = provider.trim().to_ascii_lowercase();
        if provider.is_empty() || providers.contains(&provider) {
            continue;
        }
        providers.push(provider);
    }
    providers
}

pub(crate) fn env_nonempty(name: &str) -> Option<String> {
    std::env::var(name)
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

fn env_bool(name: &str) -> Option<bool> {
    env_nonempty(name).and_then(|value| match value.to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" | "on" => Some(true),
        "0" | "false" | "no" | "off" => Some(false),
        _ => None,
    })
}

fn env_u64(name: &str) -> Option<u64> {
    env_nonempty(name).and_then(|value| value.parse::<u64>().ok())
}
