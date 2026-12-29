//! Online model catalog refresh (models.dev v2 shards, OpenRouter, OpenGateway,
//! FlyRouter, OpenCode and Fireworks), with ETag/304 handling, hash verification,
//! disk cache and bundled fallback.

use crate::openrouter::{catalog_models, parse_models};
use crate::retry::{parse_retry_after, RetryPolicy};
use std::collections::BTreeMap;
use std::time::Duration;
use tcode_core::catalog::{
    apply_override_files, load_catalog_cache, load_catalog_snapshot, merge_provider_models,
    now_secs, save_catalog_cache, CatalogCache, CatalogOptions,
};
use tcode_core::util::sha256_hex;
use tcode_core::{
    bundled_models, set_catalog_snapshot, CatalogMeta, CatalogSnapshot, ModelInfo, ModelPricing,
};

/// (models.dev provider id, tcode provider kind)
const BASE_PROVIDERS: [(&str, &str); 4] = [
    ("deepseek", "deepseek"),
    ("openai", "openai"),
    ("anthropic", "anthropic"),
    ("google", "gemini"),
];
const MAX_BODY_BYTES: usize = 8 * 1024 * 1024;
/// Shards that only supply metadata for FlyRouter, which reports no limits or
/// capabilities. `alibaba` also resells others, so it goes last.
const REFERENCE_SHARDS: [&str; 5] = ["xai", "zhipuai", "moonshotai", "minimax", "alibaba"];
const REQUEST_TIMEOUT: Duration = Duration::from_secs(8);
const FIREWORKS_MAX_PAGES: usize = 20;

/// Outcome of a refresh attempt, so callers stop reconstructing the state from
/// two boolean flags.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CatalogRefreshOutcome {
    /// At least one model list changed (or a provider shard was downloaded fresh).
    Updated,
    /// The refresh was revalidated (304, or offline mode) and nothing changed.
    Unchanged,
    /// Nothing usable came back; the snapshot stays on cache/bundled data.
    Failed,
}

#[derive(Debug, Clone)]
pub struct CatalogRefreshReport {
    pub snapshot: CatalogSnapshot,
    pub outcome: CatalogRefreshOutcome,
    pub errors: Vec<String>,
}

#[derive(Debug, Clone, Deserialize)]
struct ModelsDevIndex {
    #[serde(default)]
    providers: BTreeMap<String, ModelsDevIndexEntry>,
}

#[derive(Debug, Clone, Deserialize, Default)]
struct ModelsDevIndexEntry {
    #[serde(default)]
    hash: String,
    #[serde(default)]
    bytes: u64,
    #[serde(default)]
    doc: Option<String>,
}

use serde::Deserialize;

enum GetResult {
    NotModified,
    Body {
        bytes: Vec<u8>,
        etag: Option<String>,
    },
}

enum GetError {
    Retryable {
        message: String,
        retry_after: Option<Duration>,
    },
    Terminal(String),
}

struct CatalogClient {
    client: reqwest::Client,
    timeout: Duration,
}

impl CatalogClient {
    fn new(timeout: Duration) -> Result<Self, String> {
        let client = reqwest::Client::builder()
            .user_agent(concat!("tcode/", env!("CARGO_PKG_VERSION")))
            .connect_timeout(Duration::from_secs(5))
            .build()
            .map_err(|error| error.to_string())?;
        Ok(Self { client, timeout })
    }

    async fn get(
        &self,
        url: &str,
        etag: Option<&str>,
        max_bytes: usize,
    ) -> Result<GetResult, String> {
        self.get_inner(url, etag, None, max_bytes).await
    }

    /// GET with a bearer token for account-scoped lists that send no ETag.
    async fn get_bearer(
        &self,
        url: &str,
        bearer: &str,
        max_bytes: usize,
    ) -> Result<Vec<u8>, String> {
        match self.get_inner(url, None, Some(bearer), max_bytes).await? {
            GetResult::Body { bytes, .. } => Ok(bytes),
            GetResult::NotModified => Err("unexpected 304 response".to_string()),
        }
    }

    async fn get_inner(
        &self,
        url: &str,
        etag: Option<&str>,
        bearer: Option<&str>,
        max_bytes: usize,
    ) -> Result<GetResult, String> {
        let policy = RetryPolicy {
            max_attempts: 3,
            base_delay: Duration::from_millis(250),
            max_delay: Duration::from_secs(2),
            ..RetryPolicy::default()
        };
        let mut attempt = 0;
        loop {
            attempt += 1;
            match self.get_once(url, etag, bearer, max_bytes).await {
                Ok(result) => return Ok(result),
                Err(GetError::Terminal(message)) => return Err(message),
                Err(GetError::Retryable {
                    message,
                    retry_after,
                }) => {
                    if attempt >= policy.max_attempts {
                        return Err(message);
                    }
                    let delay = policy.wait_before(attempt, retry_after);
                    tokio::time::sleep(delay).await;
                }
            }
        }
    }

    async fn get_once(
        &self,
        url: &str,
        etag: Option<&str>,
        bearer: Option<&str>,
        max_bytes: usize,
    ) -> Result<GetResult, GetError> {
        let mut request = self
            .client
            .get(url)
            .header(reqwest::header::ACCEPT, "application/json");
        if let Some(bearer) = bearer {
            request = request.bearer_auth(bearer);
        }
        if let Some(etag) = etag {
            request = request.header(reqwest::header::IF_NONE_MATCH, etag);
        }
        let timeout = self.timeout;
        let future = async {
            let response = request.send().await.map_err(|error| GetError::Retryable {
                message: format!("{url}: request failed: {error}"),
                retry_after: None,
            })?;
            let status = response.status();
            if status == reqwest::StatusCode::NOT_MODIFIED {
                return Ok(GetResult::NotModified);
            }
            if status.as_u16() == 429 || status.is_server_error() {
                let retry_after = response
                    .headers()
                    .get(reqwest::header::RETRY_AFTER)
                    .and_then(|value| value.to_str().ok())
                    .and_then(parse_retry_after);
                return Err(GetError::Retryable {
                    message: format!("{url}: HTTP {status}"),
                    retry_after,
                });
            }
            if !status.is_success() {
                return Err(GetError::Terminal(format!("{url}: HTTP {status}")));
            }
            if let Some(length) = response.content_length() {
                if length > max_bytes as u64 {
                    return Err(GetError::Terminal(format!(
                        "{url}: response too large ({length} bytes)"
                    )));
                }
            }
            let etag = response
                .headers()
                .get(reqwest::header::ETAG)
                .and_then(|value| value.to_str().ok())
                .map(str::to_string);
            let bytes = response
                .bytes()
                .await
                .map_err(|error| GetError::Retryable {
                    message: format!("{url}: cannot read body: {error}"),
                    retry_after: None,
                })?;
            if bytes.len() > max_bytes {
                return Err(GetError::Terminal(format!(
                    "{url}: response too large ({} bytes)",
                    bytes.len()
                )));
            }
            Ok(GetResult::Body {
                bytes: bytes.to_vec(),
                etag,
            })
        };
        match tokio::time::timeout(timeout, future).await {
            Ok(result) => result,
            Err(_) => Err(GetError::Retryable {
                message: format!("{url}: request timed out after {}s", timeout.as_secs()),
                retry_after: None,
            }),
        }
    }
}

fn parse_index(bytes: &[u8]) -> Result<ModelsDevIndex, String> {
    serde_json::from_slice(bytes).map_err(|error| format!("invalid JSON: {error}"))
}

fn verify_shard(provider: &str, bytes: &[u8], entry: &ModelsDevIndexEntry) -> Result<(), String> {
    if entry.hash.is_empty() {
        return Err(format!("{provider} index entry has no hash"));
    }
    if entry.bytes > 0 && bytes.len() as u64 != entry.bytes {
        return Err(format!(
            "{provider} shard size mismatch: expected {} bytes, got {}",
            entry.bytes,
            bytes.len()
        ));
    }
    let expected = entry.hash.to_ascii_lowercase();
    let actual = sha256_hex(bytes);
    if !actual.starts_with(&expected) {
        return Err(format!(
            "{provider} shard hash mismatch: expected prefix {expected}, got {actual}"
        ));
    }
    Ok(())
}

fn opt_f64(value: Option<&serde_json::Value>) -> Option<f64> {
    let value = value?;
    value
        .as_f64()
        .or_else(|| value.as_str().and_then(|text| text.parse().ok()))
}

fn model_pricing(cost: Option<&serde_json::Value>) -> ModelPricing {
    let text = cost.and_then(|cost| cost.get("text"));
    let input = text
        .and_then(|text| text.pointer("/input/price"))
        .and_then(|value| opt_f64(Some(value)))
        .unwrap_or(0.0);
    let cached_input = text
        .and_then(|text| text.pointer("/input/cache/read"))
        .and_then(|value| opt_f64(Some(value)))
        .unwrap_or(0.0);
    let output = text
        .and_then(|text| text.pointer("/output/price"))
        .and_then(|value| opt_f64(Some(value)))
        .unwrap_or(0.0);
    ModelPricing {
        input,
        cached_input,
        output,
    }
}

fn peak_pricing(cost: Option<&serde_json::Value>, off_peak: ModelPricing) -> ModelPricing {
    let factor = cost
        .and_then(|cost| cost.get("multipliers"))
        .and_then(|value| value.as_array())
        .and_then(|list| {
            list.iter()
                .find_map(|entry| entry.get("factor").and_then(|value| value.as_f64()))
        })
        .unwrap_or(1.0);
    if factor > 0.0 && (factor - 1.0).abs() > f64::EPSILON {
        off_peak.scaled(factor)
    } else {
        off_peak
    }
}

/// Parses one models.dev v2 provider shard into catalog entries.
pub fn parse_models_dev_provider(
    provider_id: &str,
    bytes: &[u8],
    fallback_doc: &str,
) -> Result<Vec<ModelInfo>, String> {
    let value: serde_json::Value =
        serde_json::from_slice(bytes).map_err(|error| format!("invalid JSON: {error}"))?;
    let doc = value
        .get("doc")
        .and_then(serde_json::Value::as_str)
        .unwrap_or(fallback_doc);
    let models = value
        .get("models")
        .and_then(serde_json::Value::as_object)
        .ok_or_else(|| "provider shard has no models object".to_string())?;
    let mut out = Vec::new();
    for (key, model) in models {
        if model.get("type").and_then(serde_json::Value::as_str) != Some("chat") {
            continue;
        }
        let id = model
            .get("id")
            .and_then(serde_json::Value::as_str)
            .unwrap_or(key)
            .to_string();
        let name = model
            .get("name")
            .and_then(serde_json::Value::as_str)
            .unwrap_or(&id)
            .to_string();
        let context_window = model
            .pointer("/limit/context")
            .and_then(serde_json::Value::as_u64)
            .or_else(|| {
                model
                    .pointer("/limit/input")
                    .and_then(serde_json::Value::as_u64)
            })
            .unwrap_or(0);
        let max_output_tokens = model
            .pointer("/limit/output")
            .and_then(serde_json::Value::as_u64)
            .unwrap_or(0);
        let modalities: Vec<&str> = model
            .pointer("/modalities/input")
            .and_then(serde_json::Value::as_array)
            .map(|list| list.iter().filter_map(serde_json::Value::as_str).collect())
            .unwrap_or_default();
        let supports_vision = modalities.iter().any(|mode| mode.starts_with("image"));
        let supports_pdf = modalities
            .iter()
            .any(|mode| *mode == "application/pdf" || *mode == "pdf");
        let supports_tools = model
            .pointer("/capabilities/tools/supported")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false);
        let reasoning = model.pointer("/capabilities/reasoning");
        let reasoning_supported = reasoning
            .and_then(|reasoning| reasoning.get("supported"))
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false);
        let effort_levels: Vec<String> = if reasoning_supported {
            reasoning
                .and_then(|reasoning| reasoning.get("effort"))
                .and_then(serde_json::Value::as_array)
                .map(|levels| {
                    levels
                        .iter()
                        .filter_map(serde_json::Value::as_str)
                        .map(str::to_string)
                        .collect()
                })
                .unwrap_or_default()
        } else {
            Vec::new()
        };
        let default_effort = if reasoning_supported {
            reasoning
                .and_then(|reasoning| reasoning.get("default"))
                .and_then(|default| default.get("value"))
                .and_then(serde_json::Value::as_str)
                .map(str::to_string)
        } else {
            None
        };
        let cost = model.get("cost");
        let off_peak = model_pricing(cost);
        let peak = peak_pricing(cost, off_peak);
        let status = model
            .get("status")
            .and_then(serde_json::Value::as_str)
            .filter(|status| !status.is_empty())
            .map(str::to_string);
        let updated = model
            .get("last_updated")
            .or_else(|| model.get("release_date"))
            .and_then(serde_json::Value::as_str)
            .unwrap_or("")
            .to_string();
        out.push(ModelInfo {
            provider: provider_id.to_string(),
            id,
            name,
            context_window,
            max_output_tokens,
            supports_tools,
            supports_vision,
            supports_pdf,
            off_peak,
            peak,
            effort_levels,
            default_effort,
            source: doc.to_string(),
            updated,
            status,
            ..ModelInfo::default()
        });
    }
    out.sort_by(|a, b| a.id.cmp(&b.id));
    Ok(out)
}

fn base_models(cached: Option<&CatalogCache>) -> Vec<ModelInfo> {
    let bundled = bundled_models();
    match cached {
        Some(cache) if !cache.models.is_empty() => {
            let providers: BTreeMap<String, ()> = cache
                .models
                .iter()
                .map(|model| (model.provider.clone(), ()))
                .collect();
            let list: Vec<String> = providers.into_keys().collect();
            merge_provider_models(&bundled, &cache.models, &list)
        }
        _ => bundled,
    }
}

fn cached_models_for(cached: Option<&CatalogCache>, provider: &str) -> Vec<ModelInfo> {
    cached
        .map(|cache| {
            cache
                .models
                .iter()
                .filter(|model| model.provider == provider)
                .cloned()
                .collect()
        })
        .unwrap_or_default()
}

enum OpenRouterFetch {
    NotModified,
    Body {
        models: Vec<ModelInfo>,
        etag: Option<String>,
    },
}

async fn fetch_openrouter(
    client: &CatalogClient,
    base_url: &str,
    etag: Option<&str>,
) -> Result<OpenRouterFetch, String> {
    let url = format!("{}/models", base_url.trim_end_matches('/'));
    match client.get(&url, etag, MAX_BODY_BYTES).await? {
        GetResult::NotModified => Ok(OpenRouterFetch::NotModified),
        GetResult::Body { bytes, etag } => {
            let text = String::from_utf8(bytes)
                .map_err(|error| format!("openrouter catalog is not UTF-8: {error}"))?;
            let remote = parse_models(&text)?;
            let models = catalog_models(&remote, base_url);
            Ok(OpenRouterFetch::Body { models, etag })
        }
    }
}

/// Downloads a gateway's list. Gateways send no `ETag`, so it is always full.
async fn fetch_gateway_list(client: &CatalogClient, url: &str) -> Result<Vec<u8>, String> {
    match client.get(url, None, MAX_BODY_BYTES).await? {
        GetResult::NotModified => Err("unexpected 304 response".to_string()),
        GetResult::Body { bytes, .. } => Ok(bytes),
    }
}

async fn fetch_opengateway(
    client: &CatalogClient,
    base_url: &str,
    reference: &[ModelInfo],
) -> Result<Vec<ModelInfo>, String> {
    let url = format!("{}/models", base_url.trim_end_matches('/'));
    let body = fetch_gateway_list(client, &url).await?;
    crate::opengateway::catalog_models(&body, base_url, reference)
}

async fn fetch_flyrouter(
    client: &CatalogClient,
    base_url: &str,
    reference: &[ModelInfo],
) -> Result<Vec<ModelInfo>, String> {
    let body = fetch_gateway_list(client, &crate::flyrouter::pricing_url(base_url)).await?;
    crate::flyrouter::catalog_models(&body, base_url, reference)
}

/// The pay-as-you-go and Go lists; a partial result would drop cached models.
async fn fetch_opencode(client: &CatalogClient, base_url: &str) -> Result<Vec<ModelInfo>, String> {
    let [balance_url, go_url] = crate::opencode::catalog_urls(base_url);
    let (balance, go) = futures_util::future::try_join(
        fetch_gateway_list(client, &balance_url),
        fetch_gateway_list(client, &go_url),
    )
    .await?;
    crate::opencode::catalog_models(&balance, &go, base_url)
}

/// Pages through the authenticated Fireworks serverless list.
async fn fetch_fireworks(
    client: &CatalogClient,
    base_url: &str,
    api_key: &str,
) -> Result<Vec<ModelInfo>, String> {
    let base = base_url.trim_end_matches('/');
    let mut rows = Vec::new();
    let mut page_token = String::new();
    let mut pages = 0;
    loop {
        if pages >= FIREWORKS_MAX_PAGES {
            return Err("too many pages".to_string());
        }
        pages += 1;
        let mut url = reqwest::Url::parse(&format!("{base}{}", crate::fireworks::CATALOG_PATH))
            .map_err(|error| format!("invalid Fireworks catalog URL: {error}"))?;
        {
            let mut query = url.query_pairs_mut();
            query.append_pair("use_cases", "coding");
            if !page_token.is_empty() {
                query.append_pair("pageToken", &page_token);
            }
        }
        let body = client
            .get_bearer(url.as_str(), api_key, MAX_BODY_BYTES)
            .await?;
        let page = crate::fireworks::parse_page(&body)?;
        rows.extend(page.data);
        match page.next_page_token.filter(|token| !token.is_empty()) {
            Some(token) => page_token = token,
            None => break,
        }
    }
    Ok(crate::fireworks::catalog_models(&rows, base))
}

/// Downloads [`REFERENCE_SHARDS`]; their models never enter the catalog.
async fn fetch_reference_models(
    client: &CatalogClient,
    base_url: &str,
    index: &ModelsDevIndex,
    errors: &mut Vec<String>,
) -> Vec<ModelInfo> {
    let fetches = REFERENCE_SHARDS.map(|shard| async move {
        let entry = index
            .providers
            .get(shard)
            .ok_or_else(|| format!("models.dev index has no {shard} provider entry"))?;
        let url = format!("{base_url}/providers/{shard}.json");
        match client.get(&url, None, MAX_BODY_BYTES).await {
            Ok(GetResult::Body { bytes, .. }) => {
                verify_shard(shard, &bytes, entry)?;
                parse_models_dev_provider(shard, &bytes, "")
                    .map_err(|error| format!("{shard} shard: {error}"))
            }
            Ok(GetResult::NotModified) => Err(format!("{shard} shard: unexpected 304 response")),
            Err(error) => Err(format!("{shard} shard: {error}")),
        }
    });
    let mut models = Vec::new();
    for result in futures_util::future::join_all(fetches).await {
        match result {
            Ok(shard) => models.extend(shard),
            Err(error) => errors.push(error),
        }
    }
    models
}

/// Fetches the latest catalog but does not install it globally.
pub async fn refresh_catalog_data(options: &CatalogOptions) -> CatalogRefreshReport {
    if options.offline {
        let mut snapshot = load_catalog_snapshot(options);
        snapshot.meta.offline = true;
        return CatalogRefreshReport {
            snapshot,
            outcome: CatalogRefreshOutcome::Unchanged,
            errors: Vec::new(),
        };
    }

    let mut errors = Vec::new();
    let cached = match load_catalog_cache(&options.cache_path) {
        Ok(cache) => cache,
        Err(error) => {
            errors.push(error);
            None
        }
    };
    let client = match CatalogClient::new(REQUEST_TIMEOUT) {
        Ok(client) => client,
        Err(error) => {
            let mut snapshot = load_catalog_snapshot(options);
            snapshot
                .meta
                .errors
                .push(format!("catalog client: {error}"));
            return CatalogRefreshReport {
                snapshot,
                outcome: CatalogRefreshOutcome::Failed,
                errors: vec![format!("catalog client: {error}")],
            };
        }
    };

    let mut refresh = CatalogRefresh::new(options, client, cached, errors);
    let index = refresh.fetch_models_dev().await;
    if let Some(base) = &options.openrouter_base_url {
        refresh.fetch_openrouter(base).await;
    }
    if let Some(base) = &options.opengateway_base_url {
        // Upstream shards fetched above fill metadata the gateway omits.
        let reference = refresh.merged_models();
        let models = fetch_opengateway(&refresh.client, base, &reference).await;
        refresh.accept(crate::opengateway::PROVIDER_ID, models);
    }
    if let Some(base) = &options.flyrouter_base_url {
        let reference = refresh.flyrouter_reference(index.as_ref()).await;
        let models = fetch_flyrouter(&refresh.client, base, &reference).await;
        refresh.accept(crate::flyrouter::PROVIDER_ID, models);
    }
    if let Some(base) = &options.opencode_base_url {
        let models = fetch_opencode(&refresh.client, base).await;
        refresh.accept(crate::opencode::PROVIDER_ID, models);
    }
    if let Some(config) = &options.fireworks {
        let models = fetch_fireworks(&refresh.client, &config.base_url, &config.api_key).await;
        refresh.accept(crate::fireworks::PROVIDER_ID, models);
    }
    refresh.finish()
}

/// Accumulates what each catalog source returned during one refresh. A failing
/// source records an error and leaves its cached models in place.
struct CatalogRefresh<'a> {
    options: &'a CatalogOptions,
    client: CatalogClient,
    cached: Option<CatalogCache>,
    errors: Vec<String>,
    fetched_providers: Vec<String>,
    fetched_models: Vec<ModelInfo>,
    index_etag: Option<String>,
    shard_etags: BTreeMap<String, String>,
    openrouter_etag: Option<String>,
    /// Some source answered.
    updated: bool,
    /// Some source returned a list that differs from the cached one.
    changed: bool,
}

impl<'a> CatalogRefresh<'a> {
    fn new(
        options: &'a CatalogOptions,
        client: CatalogClient,
        cached: Option<CatalogCache>,
        errors: Vec<String>,
    ) -> Self {
        let (index_etag, shard_etags, openrouter_etag) = cached
            .as_ref()
            .map(|cache| {
                (
                    cache.index_etag.clone(),
                    cache.shard_etags.clone(),
                    cache.openrouter_etag.clone(),
                )
            })
            .unwrap_or_default();
        Self {
            options,
            client,
            cached,
            errors,
            fetched_providers: Vec::new(),
            fetched_models: Vec::new(),
            index_etag,
            shard_etags,
            openrouter_etag,
            updated: false,
            changed: false,
        }
    }

    fn models_dev_url(&self) -> &'a str {
        self.options.models_dev_url.trim_end_matches('/')
    }

    fn cached_models(&self, provider: &str) -> Vec<ModelInfo> {
        cached_models_for(self.cached.as_ref(), provider)
    }

    /// Cached models overlaid with everything fetched so far.
    fn merged_models(&self) -> Vec<ModelInfo> {
        merge_provider_models(
            &base_models(self.cached.as_ref()),
            &self.fetched_models,
            &self.fetched_providers,
        )
    }

    fn push_models(&mut self, provider: &str, models: Vec<ModelInfo>) {
        self.fetched_providers.push(provider.to_string());
        self.fetched_models.extend(models);
    }

    /// Records the full list of a source that has no ETag support.
    fn accept(&mut self, provider: &str, result: Result<Vec<ModelInfo>, String>) {
        match result {
            Ok(models) => {
                self.changed |= self.cached_models(provider) != models;
                self.updated = true;
                self.push_models(provider, models);
            }
            Err(error) => self.errors.push(format!("{provider} catalog: {error}")),
        }
    }

    /// Refreshes the base providers. Returns the index when its body was sent.
    async fn fetch_models_dev(&mut self) -> Option<ModelsDevIndex> {
        let have_cached_base = BASE_PROVIDERS
            .iter()
            .all(|(_, local)| !self.cached_models(local).is_empty());
        // The first FlyRouter refresh needs the index body to verify its shards.
        let need_reference = self.options.flyrouter_base_url.is_some()
            && self.cached_models(crate::flyrouter::PROVIDER_ID).is_empty();
        let etag = if have_cached_base && !need_reference {
            self.index_etag.as_deref()
        } else {
            None
        };
        let url = format!("{}/index.json", self.models_dev_url());
        let (bytes, etag) = match self.client.get(&url, etag, MAX_BODY_BYTES).await {
            Ok(GetResult::NotModified) => {
                self.updated = true;
                return None;
            }
            Ok(GetResult::Body { bytes, etag }) => (bytes, etag),
            Err(error) => {
                self.errors.push(format!("models.dev index: {error}"));
                return None;
            }
        };
        if etag.is_some() {
            self.index_etag = etag;
        }
        let index = match parse_index(&bytes) {
            Ok(index) => index,
            Err(error) => {
                self.errors.push(format!("models.dev index: {error}"));
                return None;
            }
        };
        self.updated = true;
        for (remote, local) in BASE_PROVIDERS {
            let result = match index.providers.get(remote) {
                Some(entry) => self.fetch_shard(remote, local, entry).await,
                None => Err(format!("models.dev index has no {remote} provider entry")),
            };
            if let Err(error) = result {
                self.errors.push(error);
            }
        }
        Some(index)
    }

    async fn fetch_shard(
        &mut self,
        remote: &str,
        local: &str,
        entry: &ModelsDevIndexEntry,
    ) -> Result<(), String> {
        let cached = self.cached_models(local);
        let etag = if cached.is_empty() {
            None
        } else {
            self.shard_etags.get(remote).map(String::as_str)
        };
        let url = format!("{}/providers/{remote}.json", self.models_dev_url());
        match self.client.get(&url, etag, MAX_BODY_BYTES).await {
            Ok(GetResult::NotModified) if cached.is_empty() => {
                Err(format!("{remote} shard returned 304 without cached models"))
            }
            Ok(GetResult::NotModified) => {
                self.push_models(local, cached);
                Ok(())
            }
            Ok(GetResult::Body { bytes, etag }) => {
                verify_shard(remote, &bytes, entry)?;
                let doc = entry.doc.as_deref().unwrap_or("");
                let models = parse_models_dev_provider(local, &bytes, doc)
                    .map_err(|error| format!("{remote} shard: {error}"))?;
                if let Some(etag) = etag {
                    self.shard_etags.insert(remote.to_string(), etag);
                }
                self.changed = true;
                self.push_models(local, models);
                Ok(())
            }
            Err(error) => Err(format!("{remote} shard: {error}")),
        }
    }

    async fn fetch_openrouter(&mut self, base: &str) {
        let cached = self.cached_models("openrouter");
        let etag = if cached.is_empty() {
            None
        } else {
            self.openrouter_etag.as_deref()
        };
        match fetch_openrouter(&self.client, base, etag).await {
            Ok(OpenRouterFetch::NotModified) if cached.is_empty() => self
                .errors
                .push("openrouter returned 304 without cached models".to_string()),
            Ok(OpenRouterFetch::NotModified) => {
                self.updated = true;
                self.push_models("openrouter", cached);
            }
            Ok(OpenRouterFetch::Body { models, etag }) => {
                if etag.is_some() {
                    self.openrouter_etag = etag;
                }
                self.changed = true;
                self.updated = true;
                self.push_models("openrouter", models);
            }
            Err(error) => self.errors.push(format!("openrouter catalog: {error}")),
        }
    }

    /// Models that supply the metadata FlyRouter's own list omits.
    async fn flyrouter_reference(&mut self, index: Option<&ModelsDevIndex>) -> Vec<ModelInfo> {
        let provider = crate::flyrouter::PROVIDER_ID;
        let mut reference = self.merged_models();
        reference.retain(|model| model.provider != provider);
        if let Some(index) = index {
            let base_url = self.models_dev_url();
            reference.extend(
                fetch_reference_models(&self.client, base_url, index, &mut self.errors).await,
            );
        }
        // With an unchanged index the previous entries still hold the metadata.
        reference.extend(self.cached_models(provider));
        reference
    }

    /// Saves the merged catalog and reports the outcome.
    fn finish(mut self) -> CatalogRefreshReport {
        let options = self.options;
        if !self.updated {
            let mut snapshot = load_catalog_snapshot(options);
            snapshot.meta.errors.extend(self.errors.clone());
            return CatalogRefreshReport {
                snapshot,
                outcome: CatalogRefreshOutcome::Failed,
                errors: self.errors,
            };
        }
        let mut models = self.merged_models();
        let mut source = "models.dev".to_string();
        for (provider, active) in [
            ("openrouter", options.openrouter_base_url.is_some()),
            ("opengateway", options.opengateway_base_url.is_some()),
            ("flyrouter", options.flyrouter_base_url.is_some()),
            ("opencode", options.opencode_base_url.is_some()),
            ("fireworks", options.fireworks.is_some()),
        ] {
            if active || models.iter().any(|model| model.provider == provider) {
                source.push('+');
                source.push_str(provider);
            }
        }
        let now = now_secs();
        let cache = CatalogCache::new(
            now,
            self.index_etag,
            self.shard_etags,
            self.openrouter_etag,
            source.clone(),
            models.clone(),
        );
        if let Err(error) = save_catalog_cache(&options.cache_path, &cache) {
            self.errors.push(error);
        }
        let mut meta = CatalogMeta {
            source,
            fetched_at: Some(now),
            offline: false,
            stale: false,
            cache_path: Some(options.cache_path.display().to_string()),
            errors: self.errors.clone(),
            ..CatalogMeta::default()
        };
        apply_override_files(&mut models, options, &mut meta);
        models.sort_by(|a, b| a.provider.cmp(&b.provider).then_with(|| a.id.cmp(&b.id)));
        CatalogRefreshReport {
            snapshot: CatalogSnapshot { models, meta },
            // A revalidated refresh keeps the previous lists; partial errors are
            // reported through `errors` without pretending the refresh failed.
            outcome: if self.changed {
                CatalogRefreshOutcome::Updated
            } else {
                CatalogRefreshOutcome::Unchanged
            },
            errors: self.errors,
        }
    }
}

/// Fetches the latest catalog and installs it as the process-wide snapshot.
pub async fn refresh_catalog(options: &CatalogOptions) -> CatalogRefreshReport {
    let report = refresh_catalog_data(options).await;
    set_catalog_snapshot(report.snapshot.clone());
    report
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read as _, Write as _};
    use std::net::TcpListener;
    use std::path::PathBuf;
    use std::sync::Mutex;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_dir(label: &str) -> PathBuf {
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "tcode-provider-catalog-{label}-{}-{stamp}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    const DEEPSEEK_SHARD: &str = r#"{
      "id": "deepseek",
      "name": "DeepSeek",
      "doc": "https://api-docs.deepseek.com/quick_start/pricing",
      "env": ["DEEPSEEK_API_KEY"],
      "models": {
        "deepseek-flash": {
          "id": "deepseek-flash",
          "type": "chat",
          "name": "DeepSeek V4.1 Flash 1214",
          "last_updated": "2026-12-14",
          "modalities": {"input": ["text", "image/jpeg", "application/pdf"], "output": ["text"]},
          "capabilities": {
            "tools": {"supported": true},
            "reasoning": {"supported": true, "default": {"type": "effort", "value": "high"}, "toggle": true, "effort": ["low", "high", "max"]}
          },
          "limit": {"context": 1048576, "output": 393216},
          "cost": {
            "text": {
              "input": {"price": 0.15, "cache": {"read": 0.003}},
              "output": {"price": 0.6}
            },
            "multipliers": [{"when": {"utc_days": {"in": ["mon"]}}, "factor": 2}]
          }
        },
        "old-model": {
          "id": "old-model",
          "type": "chat",
          "name": "Old",
          "status": "deprecated",
          "modalities": {"input": ["text"], "output": ["text"]},
          "capabilities": {"tools": {"supported": false}},
          "limit": {"context": 128000, "output": 4096}
        },
        "embed": {
          "id": "embed",
          "type": "embedding",
          "name": "Embedding",
          "modalities": {"input": ["text"], "output": ["text"]},
          "capabilities": {"tools": {"supported": false}}
        }
      }
    }"#;

    #[test]
    fn parses_models_dev_shard_fields_and_multiplier_pricing() {
        let models =
            parse_models_dev_provider("deepseek", DEEPSEEK_SHARD.as_bytes(), "fallback").unwrap();
        assert_eq!(models.len(), 2, "embedding model is skipped");
        let flash = models.iter().find(|m| m.id == "deepseek-flash").unwrap();
        assert_eq!(flash.provider, "deepseek");
        assert_eq!(flash.name, "DeepSeek V4.1 Flash 1214");
        assert_eq!(flash.context_window, 1_048_576);
        assert_eq!(flash.max_output_tokens, 393_216);
        assert!(flash.supports_tools);
        assert!(flash.supports_vision);
        assert!(flash.supports_pdf);
        assert_eq!(flash.effort_levels, ["low", "high", "max"]);
        assert_eq!(flash.default_effort.as_deref(), Some("high"));
        assert_eq!(flash.off_peak.input, 0.15);
        assert_eq!(flash.off_peak.cached_input, 0.003);
        assert_eq!(flash.off_peak.output, 0.6);
        assert_eq!(flash.peak.input, 0.30);
        assert_eq!(flash.peak.output, 1.20);
        assert_eq!(flash.updated, "2026-12-14");
        assert_eq!(
            flash.source,
            "https://api-docs.deepseek.com/quick_start/pricing"
        );
        let old = models.iter().find(|m| m.id == "old-model").unwrap();
        assert_eq!(old.status.as_deref(), Some("deprecated"));
        assert!(!old.supports_tools);
        assert_eq!(old.off_peak.input, 0.0);
    }

    #[test]
    fn index_hash_validation_detects_size_and_digest_mismatch() {
        let bytes = DEEPSEEK_SHARD.as_bytes();
        let digest = sha256_hex(bytes);
        let entry = ModelsDevIndexEntry {
            hash: digest[..16].to_string(),
            bytes: bytes.len() as u64,
            doc: None,
        };
        assert!(verify_shard("deepseek", bytes, &entry).is_ok());
        let bad_hash = ModelsDevIndexEntry {
            hash: "0000000000000000".to_string(),
            bytes: bytes.len() as u64,
            doc: None,
        };
        assert!(verify_shard("deepseek", bytes, &bad_hash).is_err());
        let bad_size = ModelsDevIndexEntry {
            hash: digest[..16].to_string(),
            bytes: bytes.len() as u64 + 1,
            doc: None,
        };
        assert!(verify_shard("deepseek", bytes, &bad_size).is_err());
    }

    const INDEX_BODY: &str = r#"{
      "version": 1,
      "providers": {
        "deepseek": {
          "id": "deepseek",
          "name": "DeepSeek",
          "doc": "https://api-docs.deepseek.com/quick_start/pricing",
          "hash": "PLACEHOLDER_HASH",
          "bytes": PLACEHOLDER_BYTES,
          "model_count": 3,
          "types": ["chat"]
        },
        "openai": {
          "id": "openai",
          "name": "OpenAI",
          "doc": "https://platform.openai.com/docs/models",
          "hash": "PLACEHOLDER_HASH",
          "bytes": PLACEHOLDER_BYTES,
          "model_count": 3,
          "types": ["chat"]
        },
        "anthropic": {
          "id": "anthropic",
          "name": "Anthropic",
          "doc": "https://docs.anthropic.com",
          "hash": "PLACEHOLDER_HASH",
          "bytes": PLACEHOLDER_BYTES,
          "model_count": 1,
          "types": ["chat"]
        },
        "google": {
          "id": "google",
          "name": "Google",
          "doc": "https://ai.google.dev",
          "hash": "PLACEHOLDER_HASH",
          "bytes": PLACEHOLDER_BYTES,
          "model_count": 1,
          "types": ["chat"]
        }
      }
    }"#;

    type MockResponse = (u16, Vec<(&'static str, String)>, String);

    struct MockServer {
        base_url: String,
        handle: std::thread::JoinHandle<Vec<String>>,
    }

    impl MockServer {
        fn start(responses: Vec<MockResponse>, expect: usize) -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let address = listener.local_addr().unwrap();
            let responses = Mutex::new(responses.into_iter());
            let handle = std::thread::spawn(move || {
                let mut seen = Vec::new();
                for _ in 0..expect {
                    let (mut socket, _) = listener.accept().unwrap();
                    let mut buffer = [0u8; 16384];
                    let read = socket.read(&mut buffer).unwrap_or(0);
                    let request = String::from_utf8_lossy(&buffer[..read]).to_string();
                    let first_line = request.lines().next().unwrap_or("").to_string();
                    seen.push(request);
                    let (status, headers, body) = responses.lock().unwrap().next().unwrap_or((
                        404,
                        Vec::new(),
                        String::new(),
                    ));
                    let reason = match status {
                        200 => "OK",
                        304 => "Not Modified",
                        404 => "Not Found",
                        500 => "Internal Server Error",
                        _ => "Status",
                    };
                    let mut response = format!("HTTP/1.1 {status} {reason}\r\n");
                    for (name, value) in headers {
                        response.push_str(&format!("{name}: {value}\r\n"));
                    }
                    if status != 304 {
                        response.push_str(&format!("Content-Length: {}\r\n", body.len()));
                    }
                    response.push_str("Connection: close\r\n\r\n");
                    if status != 304 {
                        response.push_str(&body);
                    }
                    let _ = socket.write_all(response.as_bytes());
                    let _ = socket.flush();
                    let _ = first_line;
                }
                seen
            });
            Self {
                base_url: format!("http://{address}"),
                handle,
            }
        }
    }

    fn test_options(dir: &std::path::Path, base_url: String) -> CatalogOptions {
        CatalogOptions {
            models_dev_url: base_url,
            openrouter_base_url: None,
            opengateway_base_url: None,
            flyrouter_base_url: None,
            opencode_base_url: None,
            fireworks: None,
            ttl_secs: 60,
            offline: false,
            cache_path: dir.join("models.json"),
            override_files: vec![dir.join("overrides.json")],
        }
    }

    /// Serves `requests` connections, picking each response by request path.
    fn path_server(
        requests: usize,
        respond: impl Fn(&str) -> (u16, String) + Send + 'static,
    ) -> (String, std::thread::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base_url = format!("http://{}", listener.local_addr().unwrap());
        let handle = std::thread::spawn(move || {
            for _ in 0..requests {
                let (mut socket, _) = listener.accept().unwrap();
                let mut buffer = [0u8; 4096];
                let read = socket.read(&mut buffer).unwrap();
                let request = String::from_utf8_lossy(&buffer[..read]).to_string();
                let (status, body) = respond(request.split(' ').nth(1).unwrap());
                write!(
                    socket,
                    "HTTP/1.1 {status} X\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                )
                .unwrap();
            }
        });
        (base_url, handle)
    }

    #[tokio::test]
    async fn flyrouter_metadata_comes_from_reference_shards_and_survives_a_304_index() {
        const PRICING: &str = r#"{"data": [{"model_name": "grok-4.7", "model_ratio": 1}]}"#;
        let dir = temp_dir("flyrouter");
        let shard = r#"{"models": {"grok-4.7": {"type": "chat", "name": "Grok 4.7",
            "limit": {"context": 500000}, "capabilities": {"tools": {"supported": true}}}}}"#;
        let index = serde_json::json!({"providers": {"xai": {
            "hash": sha256_hex(shard.as_bytes()), "bytes": shard.len()
        }}})
        .to_string();
        // Index, the one listed shard, then the pricing list.
        let (base_url, handle) = path_server(3, move |path| match path {
            "/index.json" => (200, index.clone()),
            "/providers/xai.json" => (200, shard.to_string()),
            "/api/pricing" => (200, PRICING.to_string()),
            other => panic!("unexpected request {other}"),
        });
        let refresh = |base_url: String| {
            let mut options = test_options(&dir, base_url.clone());
            options.flyrouter_base_url = Some(format!("{base_url}/v1"));
            async move { refresh_catalog_data(&options).await }
        };
        let grok = |report: &CatalogRefreshReport| {
            let models = &report.snapshot.models;
            assert!(models.iter().all(|model| model.provider != "xai"));
            let model = models.iter().find(|model| model.provider == "flyrouter");
            let model = model.expect("flyrouter model");
            (model.name.clone(), model.context_window)
        };
        let report = refresh(base_url).await;
        handle.join().unwrap();
        assert_eq!(report.outcome, CatalogRefreshOutcome::Updated);
        assert!(report.snapshot.meta.source.ends_with("+flyrouter"));
        assert_eq!(grok(&report), ("Grok 4.7".to_string(), 500_000));

        let (base_url, handle) = path_server(2, |path| match path {
            "/index.json" => (304, String::new()),
            "/api/pricing" => (200, PRICING.to_string()),
            other => panic!("unexpected request {other}"),
        });
        let report = refresh(base_url).await;
        handle.join().unwrap();
        assert_eq!(grok(&report), ("Grok 4.7".to_string(), 500_000));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn refresh_fetches_verifies_caches_and_revalidates_with_etag() {
        let dir = temp_dir("refresh");
        let shard_hash = sha256_hex(DEEPSEEK_SHARD.as_bytes());
        let index_body = INDEX_BODY
            .replace("PLACEHOLDER_HASH", &shard_hash[..16])
            .replace("PLACEHOLDER_BYTES", &DEEPSEEK_SHARD.len().to_string());
        let index_etag = "\"index-etag-1\"".to_string();
        let shard_etag = "\"shard-etag-1\"".to_string();
        let server = MockServer::start(
            vec![
                (
                    200,
                    vec![
                        ("Content-Type", "application/json".to_string()),
                        ("ETag", index_etag.clone()),
                    ],
                    index_body.clone(),
                ),
                (
                    200,
                    vec![
                        ("Content-Type", "application/json".to_string()),
                        ("ETag", shard_etag.clone()),
                    ],
                    DEEPSEEK_SHARD.to_string(),
                ),
                (
                    200,
                    vec![
                        ("Content-Type", "application/json".to_string()),
                        ("ETag", shard_etag.clone()),
                    ],
                    DEEPSEEK_SHARD.to_string(),
                ),
                (
                    200,
                    vec![
                        ("Content-Type", "application/json".to_string()),
                        ("ETag", shard_etag.clone()),
                    ],
                    DEEPSEEK_SHARD.to_string(),
                ),
                (
                    200,
                    vec![
                        ("Content-Type", "application/json".to_string()),
                        ("ETag", shard_etag.clone()),
                    ],
                    DEEPSEEK_SHARD.to_string(),
                ),
            ],
            5,
        );
        let options = test_options(&dir, server.base_url.clone());
        let report = refresh_catalog_data(&options).await;
        let requests = server.handle.join().unwrap();
        assert!(
            requests[0].starts_with("GET /index.json "),
            "{}",
            requests[0]
        );
        assert!(
            requests[1].starts_with("GET /providers/deepseek.json "),
            "{}",
            requests[1]
        );
        assert!(report.errors.is_empty(), "{:?}", report.errors);
        assert_eq!(report.outcome, CatalogRefreshOutcome::Updated);
        assert_eq!(report.snapshot.meta.source, "models.dev");
        assert!(report
            .snapshot
            .models
            .iter()
            .any(|model| model.provider == "deepseek" && model.id == "deepseek-flash"));
        let cache = load_catalog_cache(&options.cache_path).unwrap().unwrap();
        assert_eq!(cache.index_etag.as_deref(), Some(index_etag.as_str()));
        assert_eq!(
            cache.shard_etags.get("deepseek").map(String::as_str),
            Some(shard_etag.as_str())
        );

        // Second refresh: index 200, shards 304 -> cached models reused, no change.
        let server = MockServer::start(
            vec![
                (
                    200,
                    vec![
                        ("Content-Type", "application/json".to_string()),
                        ("ETag", index_etag.clone()),
                    ],
                    index_body,
                ),
                (304, Vec::new(), String::new()),
                (304, Vec::new(), String::new()),
                (304, Vec::new(), String::new()),
                (304, Vec::new(), String::new()),
            ],
            5,
        );
        let options = test_options(&dir, server.base_url.clone());
        let report = refresh_catalog_data(&options).await;
        let requests = server.handle.join().unwrap();
        assert!(
            requests[1]
                .to_lowercase()
                .contains("if-none-match: \"shard-etag-1\""),
            "{}",
            requests[1]
        );
        assert!(report.errors.is_empty(), "{:?}", report.errors);
        assert_eq!(report.outcome, CatalogRefreshOutcome::Unchanged);
        assert!(report
            .snapshot
            .models
            .iter()
            .any(|model| model.id == "deepseek-flash"));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn refresh_failure_keeps_bundled_fallback() {
        let dir = temp_dir("failure");
        let server = MockServer::start(
            vec![
                (500, Vec::new(), "oops".to_string()),
                (500, Vec::new(), "oops".to_string()),
                (500, Vec::new(), "oops".to_string()),
            ],
            3,
        );
        let options = test_options(&dir, server.base_url.clone());
        let report = refresh_catalog_data(&options).await;
        let _ = server.handle.join().unwrap();
        assert!(!report.errors.is_empty());
        assert_eq!(report.outcome, CatalogRefreshOutcome::Failed);
        assert!(report
            .snapshot
            .models
            .iter()
            .any(|model| model.id == "deepseek-flash"));
        assert!(!options.cache_path.exists());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn fireworks_catalog_pages_with_bearer_auth() {
        const PAGE_1: &str = r#"{
          "data": [
            {
              "id": "accounts/fireworks/models/glm-5p3",
              "display_name": "GLM 5.3",
              "context_length": 1048576,
              "pricing": [
                {"sku": "LLM input tokens (uncached)", "amount": "1.4"},
                {"sku": "LLM output tokens", "amount": "4.4"}
              ]
            }
          ],
          "nextPageToken": "page-2"
        }"#;
        const PAGE_2: &str = r#"{
          "data": [
            {
              "id": "accounts/fireworks/models/kimi-k3",
              "display_name": "Kimi K3",
              "aliases": ["accounts/fireworks/routers/kimi-latest"],
              "input_modalities": ["text", "image"],
              "pricing": [
                {"sku": "LLM input tokens (uncached)", "amount": "3"},
                {"sku": "LLM output tokens", "amount": "15"}
              ]
            }
          ]
        }"#;
        let json = || ("Content-Type", "application/json".to_string());
        let server = MockServer::start(
            vec![
                (200, vec![json()], PAGE_1.to_string()),
                (200, vec![json()], PAGE_2.to_string()),
            ],
            2,
        );
        let client = CatalogClient::new(Duration::from_secs(5)).unwrap();
        let models = fetch_fireworks(&client, &server.base_url, "fw_test_key")
            .await
            .unwrap();
        let requests = server.handle.join().unwrap();
        assert!(
            requests[0]
                .to_lowercase()
                .contains("authorization: bearer fw_test_key"),
            "{}",
            requests[0]
        );
        assert!(requests[0].contains("use_cases=coding"), "{}", requests[0]);
        assert!(!requests[0].contains("pageToken="), "{}", requests[0]);
        assert!(requests[1].contains("pageToken=page-2"), "{}", requests[1]);
        let ids: Vec<&str> = models.iter().map(|model| model.id.as_str()).collect();
        assert_eq!(ids, ["auto", "glm-5p3", "kimi-k3", "kimi-latest"]);
        let latest = models
            .iter()
            .find(|model| model.id == "kimi-latest")
            .unwrap();
        assert!(latest.supports_vision);
        assert_eq!(latest.off_peak.output, 15.0);
        assert_eq!(
            latest.source,
            format!("{}/v1/serverless/models?use_cases=coding", server.base_url)
        );
    }

    #[tokio::test]
    async fn offline_refresh_skips_network() {
        let dir = temp_dir("offline");
        let options = CatalogOptions {
            models_dev_url: "http://127.0.0.1:1".to_string(),
            openrouter_base_url: None,
            opengateway_base_url: None,
            flyrouter_base_url: None,
            opencode_base_url: None,
            fireworks: None,
            ttl_secs: 60,
            offline: true,
            cache_path: dir.join("models.json"),
            override_files: Vec::new(),
        };
        let report = refresh_catalog_data(&options).await;
        assert_eq!(report.outcome, CatalogRefreshOutcome::Unchanged);
        assert!(report.errors.is_empty());
        assert_eq!(report.snapshot.meta.source, "bundled");
        assert!(report.snapshot.meta.offline);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn refresh_merges_openrouter_catalog_with_models_dev() {
        const OPENROUTER_BODY: &str = r#"{
          "data": [
            {
              "id": "deepseek/deepseek-flash",
              "name": "DeepSeek via OpenRouter",
              "context_length": 128000,
              "pricing": {
                "prompt": "0.0000005",
                "completion": "0.000001",
                "input_cache_read": "0.0000001"
              },
              "architecture": {"input_modalities": ["text", "image"]},
              "top_provider": {"context_length": 128000, "max_completion_tokens": 8192},
              "supported_parameters": ["tools", "tool_choice"]
            },
            {"id": "no-tools", "supported_parameters": ["temperature"]}
          ]
        }"#;
        let dir = temp_dir("openrouter");
        let shard_hash = sha256_hex(DEEPSEEK_SHARD.as_bytes());
        let index_body = INDEX_BODY
            .replace("PLACEHOLDER_HASH", &shard_hash[..16])
            .replace("PLACEHOLDER_BYTES", &DEEPSEEK_SHARD.len().to_string());
        let json = || ("Content-Type", "application/json".to_string());
        let server = MockServer::start(
            vec![
                (200, vec![json()], index_body),
                (200, vec![json()], DEEPSEEK_SHARD.to_string()),
                (200, vec![json()], DEEPSEEK_SHARD.to_string()),
                (200, vec![json()], DEEPSEEK_SHARD.to_string()),
                (200, vec![json()], DEEPSEEK_SHARD.to_string()),
                (200, vec![json()], OPENROUTER_BODY.to_string()),
            ],
            6,
        );
        let mut options = test_options(&dir, server.base_url.clone());
        options.openrouter_base_url = Some(format!("{}/openrouter", server.base_url));
        let report = refresh_catalog_data(&options).await;
        let requests = server.handle.join().unwrap();
        assert!(
            requests[5].starts_with("GET /openrouter/models "),
            "{}",
            requests[5]
        );
        assert!(report.errors.is_empty(), "{:?}", report.errors);
        assert_eq!(report.snapshot.meta.source, "models.dev+openrouter");
        let openrouter: Vec<_> = report
            .snapshot
            .models
            .iter()
            .filter(|model| model.provider == "openrouter")
            .collect();
        assert_eq!(openrouter.len(), 1);
        assert_eq!(openrouter[0].id, "deepseek/deepseek-flash");
        assert!(openrouter[0].supports_tools);
        assert!(openrouter[0].supports_vision);
        assert_eq!(openrouter[0].off_peak.input, 0.5);
        assert!(report
            .snapshot
            .models
            .iter()
            .any(|model| model.provider == "deepseek" && model.id == "deepseek-flash"));
        let cache = load_catalog_cache(&options.cache_path).unwrap().unwrap();
        assert!(cache
            .models
            .iter()
            .any(|model| model.provider == "openrouter"));
        let _ = std::fs::remove_dir_all(dir);
    }
}
