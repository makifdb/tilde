//! Online model catalog support: disk cache, local overrides and snapshot
//! assembly. Network fetching lives in `tcode-providers::catalog`.

use crate::auth::{config_dir, project_dir};
use crate::models::{bundled_models, CatalogMeta, CatalogSnapshot, ModelInfo, ModelPricing};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::fmt;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

pub const CATALOG_CACHE_VERSION: u32 = 1;
pub const CATALOG_CACHE_ENV: &str = "TCODE_MODEL_CATALOG_CACHE";
pub const CATALOG_URL_ENV: &str = "TCODE_MODEL_CATALOG_URL";
pub const CATALOG_TTL_ENV: &str = "TCODE_MODEL_CATALOG_TTL_SECS";
pub const OFFLINE_ENV: &str = "TCODE_OFFLINE";
pub const FIREWORKS_CATALOG_URL: &str = "https://api.fireworks.ai";

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Credentials for the authenticated Fireworks serverless model list.
///
/// Kept separate from the public gateway URLs because the Fireworks listing
/// is account-scoped: the key is sent only to this origin and never cached.
#[derive(Clone)]
pub struct FireworksCatalogConfig {
    pub base_url: String,
    pub api_key: String,
}

impl FireworksCatalogConfig {
    pub fn new(api_key: impl Into<String>) -> Self {
        Self::with_base_url(FIREWORKS_CATALOG_URL, api_key)
    }

    pub fn with_base_url(base_url: impl Into<String>, api_key: impl Into<String>) -> Self {
        Self {
            base_url: base_url.into(),
            api_key: api_key.into(),
        }
    }
}

impl fmt::Debug for FireworksCatalogConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FireworksCatalogConfig")
            .field("base_url", &self.base_url)
            .field("api_key", &"[redacted]")
            .finish()
    }
}

#[derive(Debug, Clone)]
pub struct CatalogOptions {
    pub models_dev_url: String,
    pub openrouter_base_url: Option<String>,
    pub opengateway_base_url: Option<String>,
    pub flyrouter_base_url: Option<String>,
    pub opencode_base_url: Option<String>,
    pub fireworks: Option<FireworksCatalogConfig>,
    pub ttl_secs: u64,
    pub offline: bool,
    pub cache_path: PathBuf,
    pub override_files: Vec<PathBuf>,
}

impl Default for CatalogOptions {
    fn default() -> Self {
        Self {
            models_dev_url: crate::config::CATALOG_DEFAULT_URL.to_string(),
            openrouter_base_url: None,
            opengateway_base_url: None,
            flyrouter_base_url: None,
            opencode_base_url: None,
            fireworks: None,
            ttl_secs: crate::config::CATALOG_DEFAULT_TTL_SECS,
            offline: false,
            cache_path: default_catalog_cache_path(),
            override_files: Vec::new(),
        }
    }
}

pub fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

/// `$XDG_CACHE_HOME/tcode/models.json` with a temp fallback.
pub fn default_catalog_cache_path() -> PathBuf {
    if let Some(path) = std::env::var_os(CATALOG_CACHE_ENV).filter(|value| !value.is_empty()) {
        return PathBuf::from(path);
    }
    let base =
        if let Some(base) = std::env::var_os("XDG_CACHE_HOME").filter(|value| !value.is_empty()) {
            PathBuf::from(base)
        } else if let Some(home) = std::env::var_os("HOME")
            .or_else(|| std::env::var_os("USERPROFILE"))
            .filter(|value| !value.is_empty())
        {
            PathBuf::from(home).join(".cache")
        } else {
            return std::env::temp_dir().join("tcode-models.json");
        };
    base.join("tcode").join("models.json")
}

pub fn default_override_paths(cwd: &Path) -> Vec<PathBuf> {
    let mut paths = Vec::new();
    if let Some(dir) = config_dir() {
        paths.push(dir.join("models.json"));
    }
    paths.push(project_dir(cwd).join("models.json"));
    paths
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CatalogCache {
    pub version: u32,
    pub fetched_at: u64,
    #[serde(default)]
    pub index_etag: Option<String>,
    #[serde(default)]
    pub shard_etags: std::collections::BTreeMap<String, String>,
    #[serde(default)]
    pub openrouter_etag: Option<String>,
    #[serde(default)]
    pub source: String,
    #[serde(default)]
    pub models: Vec<ModelInfo>,
}

impl CatalogCache {
    pub fn new(
        fetched_at: u64,
        index_etag: Option<String>,
        shard_etags: std::collections::BTreeMap<String, String>,
        openrouter_etag: Option<String>,
        source: String,
        models: Vec<ModelInfo>,
    ) -> Self {
        Self {
            version: CATALOG_CACHE_VERSION,
            fetched_at,
            index_etag,
            shard_etags,
            openrouter_etag,
            source,
            models,
        }
    }
}

pub fn load_catalog_cache(path: &Path) -> Result<Option<CatalogCache>, String> {
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(format!(
                "cannot read catalog cache {}: {error}",
                path.display()
            ))
        }
    };
    let cache: CatalogCache = serde_json::from_str(&text)
        .map_err(|error| format!("invalid catalog cache {}: {error}", path.display()))?;
    if cache.version != CATALOG_CACHE_VERSION {
        return Err(format!(
            "unsupported catalog cache version {} in {}",
            cache.version,
            path.display()
        ));
    }
    Ok(Some(cache))
}

pub fn save_catalog_cache(path: &Path, cache: &CatalogCache) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|error| {
            format!(
                "cannot create catalog cache dir {}: {error}",
                parent.display()
            )
        })?;
    }
    let mut bytes = serde_json::to_vec_pretty(cache).map_err(|error| error.to_string())?;
    bytes.push(b'\n');
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("models.json");
    let tmp = path.with_file_name(format!(
        ".{file_name}.tmp-{}-{}",
        std::process::id(),
        TEMP_COUNTER.fetch_add(1, Ordering::Relaxed)
    ));
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    let mut handle = options.open(&tmp).map_err(|error| {
        format!(
            "cannot write catalog cache temp file {}: {error}",
            tmp.display()
        )
    })?;
    let write_result = handle
        .write_all(&bytes)
        .and_then(|_| handle.sync_all())
        .map_err(|error| error.to_string());
    drop(handle);
    if let Err(error) = write_result {
        let _ = std::fs::remove_file(&tmp);
        return Err(format!("cannot write catalog cache: {error}"));
    }
    if let Err(error) = std::fs::rename(&tmp, path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(format!(
            "cannot install catalog cache {}: {error}",
            path.display()
        ));
    }
    Ok(())
}

pub fn cache_is_stale(cache: &CatalogCache, now: u64, ttl_secs: u64) -> bool {
    ttl_secs == 0 || cache.fetched_at.saturating_add(ttl_secs) <= now
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct ModelOverrideFile {
    #[serde(default)]
    pub models: Vec<ModelOverride>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModelOverride {
    pub provider: String,
    pub id: String,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub context_window: Option<u64>,
    #[serde(default)]
    pub max_output_tokens: Option<u64>,
    #[serde(default)]
    pub supports_tools: Option<bool>,
    #[serde(default)]
    pub supports_vision: Option<bool>,
    #[serde(default)]
    pub supports_pdf: Option<bool>,
    #[serde(default)]
    pub off_peak: Option<ModelPricing>,
    #[serde(default)]
    pub peak: Option<ModelPricing>,
    #[serde(default)]
    pub effort_levels: Option<Vec<String>>,
    #[serde(default)]
    pub default_effort: Option<String>,
    #[serde(default)]
    pub source: Option<String>,
    #[serde(default)]
    pub updated: Option<String>,
    #[serde(default)]
    pub status: Option<String>,
    #[serde(default)]
    pub disabled: Option<bool>,
}

pub fn load_override_file(path: &Path) -> Result<Option<ModelOverrideFile>, String> {
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(format!(
                "cannot read model override file {}: {error}",
                path.display()
            ))
        }
    };
    let file: ModelOverrideFile = serde_json::from_str(&text)
        .map_err(|error| format!("invalid model override file {}: {error}", path.display()))?;
    Ok(Some(file))
}

/// Applies local model overrides (replace/add/disable) and returns how many
/// entries were applied.
pub fn apply_overrides(models: &mut Vec<ModelInfo>, overrides: &[ModelOverride]) -> usize {
    let mut applied = 0;
    for patch in overrides {
        let index = models
            .iter()
            .position(|model| model.provider == patch.provider && model.id == patch.id);
        if patch.disabled == Some(true) {
            if let Some(index) = index {
                models.remove(index);
                applied += 1;
            }
            continue;
        }
        if let Some(index) = index {
            let model = &mut models[index];
            if let Some(value) = &patch.name {
                model.name = value.clone();
            }
            if let Some(value) = patch.context_window {
                model.context_window = value;
            }
            if let Some(value) = patch.max_output_tokens {
                model.max_output_tokens = value;
            }
            if let Some(value) = patch.supports_tools {
                model.supports_tools = value;
            }
            if let Some(value) = patch.supports_vision {
                model.supports_vision = value;
            }
            if let Some(value) = patch.supports_pdf {
                model.supports_pdf = value;
            }
            if let Some(value) = patch.off_peak {
                model.off_peak = value;
                if patch.peak.is_none() {
                    model.peak = value;
                }
            }
            if let Some(value) = patch.peak {
                model.peak = value;
            }
            if let Some(value) = &patch.effort_levels {
                model.effort_levels = value.clone();
            }
            if let Some(value) = &patch.default_effort {
                model.default_effort = Some(value.clone());
            }
            if let Some(value) = &patch.source {
                model.source = value.clone();
            }
            if let Some(value) = &patch.updated {
                model.updated = value.clone();
            }
            if let Some(value) = &patch.status {
                model.status = Some(value.clone());
            }
            applied += 1;
        } else {
            let off_peak = patch.off_peak.unwrap_or_default();
            models.push(ModelInfo {
                provider: patch.provider.clone(),
                id: patch.id.clone(),
                name: patch.name.clone().unwrap_or_else(|| patch.id.clone()),
                context_window: patch.context_window.unwrap_or(0),
                max_output_tokens: patch.max_output_tokens.unwrap_or(0),
                supports_tools: patch.supports_tools.unwrap_or(true),
                supports_vision: patch.supports_vision.unwrap_or(false),
                supports_pdf: patch.supports_pdf.unwrap_or(false),
                off_peak,
                peak: patch.peak.unwrap_or(off_peak),
                effort_levels: patch.effort_levels.clone().unwrap_or_default(),
                default_effort: patch.default_effort.clone(),
                source: patch
                    .source
                    .clone()
                    .unwrap_or_else(|| "local override".to_string()),
                updated: patch.updated.clone().unwrap_or_default(),
                status: patch.status.clone(),
                ..ModelInfo::default()
            });
            applied += 1;
        }
    }
    models.sort_by(|a, b| a.provider.cmp(&b.provider).then_with(|| a.id.cmp(&b.id)));
    applied
}

/// Applies configured override files, recording successful loads and errors in
/// `meta`. Missing files are ignored.
pub fn apply_override_files(
    models: &mut Vec<ModelInfo>,
    options: &CatalogOptions,
    meta: &mut CatalogMeta,
) {
    let mut combined = Vec::new();
    for path in &options.override_files {
        match load_override_file(path) {
            Ok(Some(file)) => {
                meta.override_files.push(path.display().to_string());
                combined.extend(file.models);
            }
            Ok(None) => {}
            Err(error) => meta.errors.push(error),
        }
    }
    if !combined.is_empty() {
        let applied = apply_overrides(models, &combined);
        meta.overridden_models = meta.overridden_models.saturating_add(applied);
    }
}

pub fn merge_provider_models(
    base: &[ModelInfo],
    refreshed: &[ModelInfo],
    fetched_providers: &[String],
) -> Vec<ModelInfo> {
    let replaced: BTreeSet<&str> = fetched_providers.iter().map(String::as_str).collect();
    let mut models: Vec<ModelInfo> = base
        .iter()
        .filter(|model| !replaced.contains(model.provider.as_str()))
        .cloned()
        .collect();
    models.extend(refreshed.iter().cloned());
    models.sort_by(|a, b| a.provider.cmp(&b.provider).then_with(|| a.id.cmp(&b.id)));
    models
}

/// Loads the best available snapshot without network: disk cache, bundled
/// fallback, then local overrides.
pub fn load_catalog_snapshot(options: &CatalogOptions) -> CatalogSnapshot {
    let now = now_secs();
    let mut meta = CatalogMeta {
        offline: options.offline,
        cache_path: Some(options.cache_path.display().to_string()),
        ..CatalogMeta::default()
    };
    let mut models = bundled_models();
    match load_catalog_cache(&options.cache_path) {
        Ok(Some(cache)) => {
            if cache.models.is_empty() {
                meta.source = "bundled".to_string();
                meta.stale = true;
            } else {
                let providers: BTreeSet<String> = cache
                    .models
                    .iter()
                    .map(|model| model.provider.clone())
                    .collect();
                let provider_list: Vec<String> = providers.into_iter().collect();
                models = merge_provider_models(&models, &cache.models, &provider_list);
                meta.source = if cache.source.is_empty() {
                    "cache".to_string()
                } else {
                    format!("cache ({})", cache.source)
                };
                meta.fetched_at = Some(cache.fetched_at);
                meta.stale = cache_is_stale(&cache, now, options.ttl_secs);
            }
        }
        Ok(None) => {
            meta.source = "bundled".to_string();
            meta.stale = true;
        }
        Err(error) => {
            meta.source = "bundled".to_string();
            meta.stale = true;
            meta.errors.push(error);
        }
    }
    apply_override_files(&mut models, options, &mut meta);
    models.sort_by(|a, b| a.provider.cmp(&b.provider).then_with(|| a.id.cmp(&b.id)));
    CatalogSnapshot { models, meta }
}

/// One-line catalog provenance: `source · fetched age · N model(s)` plus
/// `stale` / `offline` markers when they apply.
pub fn catalog_status_line(snapshot: &CatalogSnapshot) -> String {
    let age = catalog_age_label(snapshot.meta.fetched_at, now_secs());
    let mut line = format!(
        "{} · fetched {age} · {} model(s)",
        snapshot.meta.source,
        snapshot.models.len()
    );
    if snapshot.meta.stale {
        line.push_str(" · stale");
    }
    if snapshot.meta.offline {
        line.push_str(" · offline");
    }
    line
}

/// Human-readable age label for catalog metadata.
pub fn catalog_age_label(fetched_at: Option<u64>, now: u64) -> String {
    let Some(fetched_at) = fetched_at else {
        return "never".to_string();
    };
    let delta = now.saturating_sub(fetched_at);
    if delta < 60 {
        "just now".to_string()
    } else if delta < 3600 {
        format!("{}m ago", delta / 60)
    } else if delta < 86_400 {
        format!("{}h ago", delta / 3600)
    } else {
        format!("{}d ago", delta / 86_400)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_dir(label: &str) -> PathBuf {
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "tcode-catalog-{label}-{}-{stamp}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn sample_model(provider: &str, id: &str) -> ModelInfo {
        ModelInfo {
            provider: provider.to_string(),
            id: id.to_string(),
            name: id.to_string(),
            context_window: 100_000,
            max_output_tokens: 8_000,
            supports_tools: true,
            supports_vision: false,
            supports_pdf: false,
            off_peak: ModelPricing {
                input: 1.0,
                cached_input: 0.1,
                output: 2.0,
            },
            peak: ModelPricing {
                input: 2.0,
                cached_input: 0.2,
                output: 4.0,
            },
            effort_levels: vec!["low".to_string(), "high".to_string()],
            default_effort: Some("low".to_string()),
            source: "test".to_string(),
            updated: "2026-12-15".to_string(),
            status: None,
            ..ModelInfo::default()
        }
    }

    fn options(dir: &Path) -> CatalogOptions {
        CatalogOptions {
            models_dev_url: "http://127.0.0.1:1".to_string(),
            openrouter_base_url: None,
            opengateway_base_url: None,
            flyrouter_base_url: None,
            opencode_base_url: None,
            fireworks: None,
            ttl_secs: 60,
            offline: false,
            cache_path: dir.join("cache/models.json"),
            override_files: vec![dir.join("models.json")],
        }
    }

    #[test]
    fn missing_cache_and_overrides_fall_back_to_bundled() {
        let dir = temp_dir("bundled");
        let snapshot = load_catalog_snapshot(&options(&dir));
        assert_eq!(snapshot.meta.source, "bundled");
        assert!(snapshot.meta.stale);
        assert!(snapshot
            .models
            .iter()
            .any(|model| model.provider == "deepseek" && model.id == "deepseek-flash"));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn cache_round_trips_and_reports_staleness() {
        let dir = temp_dir("cache");
        let path = dir.join("cache/models.json");
        let cache = CatalogCache::new(
            100,
            Some("idx".to_string()),
            [("openai".to_string(), "shard".to_string())]
                .into_iter()
                .collect(),
            Some("or-etag".to_string()),
            "models.dev".to_string(),
            vec![sample_model("openai", "gpt-test")],
        );
        save_catalog_cache(&path, &cache).unwrap();
        let loaded = load_catalog_cache(&path).unwrap().unwrap();
        assert_eq!(loaded.version, CATALOG_CACHE_VERSION);
        assert_eq!(loaded.models.len(), 1);
        assert_eq!(loaded.index_etag.as_deref(), Some("idx"));
        assert!(cache_is_stale(&loaded, 160, 60));
        assert!(!cache_is_stale(&loaded, 159, 60));
        assert!(!cache_is_stale(&loaded, 159, 61));

        let mut opts = options(&dir);
        opts.cache_path = path.clone();
        // Replace fetched_at with a current timestamp so the snapshot is fresh.
        let mut fresh = loaded.clone();
        fresh.fetched_at = now_secs();
        save_catalog_cache(&path, &fresh).unwrap();
        let snapshot = load_catalog_snapshot(&opts);
        assert!(
            snapshot.meta.source.starts_with("cache"),
            "{:?}",
            snapshot.meta
        );
        assert!(!snapshot.meta.stale);
        assert!(snapshot
            .models
            .iter()
            .any(|model| model.provider == "openai" && model.id == "gpt-test"));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn overrides_add_patch_and_disable_models() {
        let dir = temp_dir("override");
        let override_path = dir.join("models.json");
        std::fs::write(
            &override_path,
            r#"{
  "models": [
    {
      "provider": "deepseek",
      "id": "deepseek-flash",
      "context_window": 2048,
      "supports_pdf": true
    },
    {
      "provider": "local",
      "id": "llama",
      "name": "Local Llama",
      "context_window": 32000,
      "off_peak": {"input": 0.0, "cached_input": 0.0, "output": 0.0}
    },
    {
      "provider": "deepseek",
      "id": "deepseek-v4-pro",
      "disabled": true
    }
  ]
}"#,
        )
        .unwrap();
        let snapshot = load_catalog_snapshot(&options(&dir));
        assert_eq!(snapshot.meta.override_files.len(), 1);
        assert_eq!(snapshot.meta.overridden_models, 3);
        let flash = snapshot
            .models
            .iter()
            .find(|model| model.id == "deepseek-flash")
            .unwrap();
        assert_eq!(flash.context_window, 2048);
        assert!(flash.supports_pdf);
        assert!(!snapshot
            .models
            .iter()
            .any(|model| model.id == "deepseek-v4-pro"));
        let local = snapshot
            .models
            .iter()
            .find(|model| model.id == "llama")
            .unwrap();
        assert_eq!(local.provider, "local");
        assert_eq!(local.name, "Local Llama");
        assert_eq!(local.source, "local override");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn bad_override_file_records_error_and_keeps_base() {
        let dir = temp_dir("bad-override");
        std::fs::write(dir.join("models.json"), "{ not json").unwrap();
        let snapshot = load_catalog_snapshot(&options(&dir));
        assert_eq!(snapshot.meta.source, "bundled");
        assert_eq!(snapshot.meta.errors.len(), 1);
        assert!(snapshot.meta.errors[0].contains("override file"));
        assert!(snapshot
            .models
            .iter()
            .any(|model| model.id == "deepseek-flash"));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn merge_replaces_only_fetched_providers() {
        let base = vec![sample_model("deepseek", "a"), sample_model("openai", "b")];
        let refreshed = vec![sample_model("openai", "c")];
        let merged = merge_provider_models(&base, &refreshed, &["openai".to_string()]);
        assert_eq!(merged.len(), 2);
        assert!(merged.iter().any(|model| model.id == "a"));
        assert!(merged.iter().any(|model| model.id == "c"));
        assert!(!merged.iter().any(|model| model.id == "b"));
    }
}
