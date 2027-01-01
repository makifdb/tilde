//! Provider/model defaults, variant and reasoning resolution, auth mode, catalog options and provider construction.

use super::*;
use tilde_core::util::env_flag;

#[derive(Debug, Clone)]
pub(crate) struct ProviderSettings {
    pub(crate) kind: String,
    pub(crate) model: String,
    pub(crate) variant: Option<String>,
    pub(crate) base_url: String,
    pub(crate) api_key_env: String,
}

pub(crate) fn variant_supported(provider: &str, model: &str, variant: &str) -> bool {
    match tilde_core::lookup_model(provider, model) {
        tilde_core::ModelLookup::Found(info) => {
            tilde_core::variant_levels(&info).contains(&variant)
        }
        // A retired model has no variant list; a provider outside the catalog
        // gets no validation from us, so let the request through.
        tilde_core::ModelLookup::Missing => false,
        tilde_core::ModelLookup::UnknownProvider => true,
    }
}

pub(crate) fn validate_variant(provider: &str, model: &str, variant: &str) -> Result<(), String> {
    let tilde_core::ModelLookup::Found(info) = tilde_core::lookup_model(provider, model) else {
        return Ok(());
    };
    let levels = tilde_core::variant_levels(&info);
    if levels.contains(&variant) {
        return Ok(());
    }
    Err(format!(
        "unknown variant {variant:?} for {model}; use {}",
        levels.join(", ")
    ))
}

pub(crate) fn configured_thinking(
    args: &Args,
    config: &LoadedConfig,
    provider: &str,
) -> Option<bool> {
    if args.thinking.is_none() && args.variant.is_some() {
        return None;
    }
    config.thinking(args.thinking, provider)
}

pub(crate) fn resolve_initial_mode(
    args: &Args,
    config: &LoadedConfig,
) -> (&'static str, ApprovalMode) {
    if args.plan {
        return ("plan", ApprovalMode::Plan);
    }
    if args.yes {
        return ("yolo", ApprovalMode::Yolo);
    }
    if args.auto {
        return ("auto", ApprovalMode::Auto);
    }
    if args.manual {
        return ("manual", ApprovalMode::Manual);
    }
    if !args.tui {
        return ("manual", ApprovalMode::Manual);
    }
    match config.mode() {
        Some("plan") => ("plan", ApprovalMode::Plan),
        Some("yolo") => ("yolo", ApprovalMode::Yolo),
        Some("manual") => ("manual", ApprovalMode::Manual),
        _ => ("auto", ApprovalMode::Auto),
    }
}

pub(crate) struct ReasoningSelection {
    pub(crate) effort: Option<String>,
    /// Last non-off level so the TUI can restore it when thinking is re-enabled.
    pub(crate) last_level: Option<String>,
}

pub(crate) fn resolve_reasoning(
    provider: &str,
    model: &str,
    configured: Option<String>,
    cli_variant: bool,
    session_variant: Option<String>,
    thinking: Option<bool>,
) -> Result<ReasoningSelection, String> {
    let session_variant =
        session_variant.filter(|variant| variant_supported(provider, model, variant));
    let mut last_level = None;
    let variant = match configured {
        Some(variant) => match validate_variant(provider, model, &variant) {
            Ok(()) => {
                if variant != tilde_core::VARIANT_OFF {
                    last_level = Some(variant.clone());
                }
                Some(variant)
            }
            Err(error) if cli_variant => return Err(error),
            Err(error) => {
                eprintln!("tilde: config: {error}; ignoring configured variant");
                session_variant.clone()
            }
        },
        None => session_variant.clone(),
    };
    if last_level.is_none() {
        last_level = variant
            .as_deref()
            .filter(|variant| *variant != tilde_core::VARIANT_OFF)
            .map(str::to_string);
    }
    let effort = match thinking {
        Some(false) => Some(tilde_core::VARIANT_OFF.to_string()),
        Some(true) if variant.as_deref() == Some(tilde_core::VARIANT_OFF) => session_variant
            .clone()
            .filter(|variant| variant != tilde_core::VARIANT_OFF)
            .or_else(|| match tilde_core::lookup_model(provider, model) {
                tilde_core::ModelLookup::Found(info) => info
                    .default_effort
                    .clone()
                    .or_else(|| info.effort_levels.first().cloned()),
                tilde_core::ModelLookup::Missing | tilde_core::ModelLookup::UnknownProvider => None,
            }),
        _ => variant,
    };
    if last_level.is_none() {
        last_level = effort
            .as_deref()
            .filter(|variant| *variant != tilde_core::VARIANT_OFF)
            .map(str::to_string)
            .or_else(|| session_variant.filter(|variant| variant != tilde_core::VARIANT_OFF));
    }
    Ok(ReasoningSelection { effort, last_level })
}

pub(crate) fn resolve_auth_mode(
    args: &Args,
    config: &LoadedConfig,
) -> Result<AuthStoreMode, String> {
    if let Some(value) = &args.auth_store {
        return AuthStoreMode::parse(value);
    }
    if let Some(mode) = auth_store_mode_from_env()? {
        return Ok(mode);
    }
    Ok(config.auth_store().unwrap_or(AuthStoreMode::Auto))
}

pub(crate) fn resolve_api_key_helper(config: &LoadedConfig) -> Option<String> {
    if let Ok(value) = std::env::var("TILDE_API_KEY_HELPER") {
        if !value.trim().is_empty() {
            return Some(value);
        }
    }
    config.api_key_helper().map(str::to_string)
}

/// Base URL for a provider whose catalog is fetched from its own public list,
/// when that provider is active or has a credential.
fn remote_catalog_base_url(
    provider: &str,
    settings: &ProviderSettings,
    statuses: &[tilde_providers::ProviderStatus],
) -> Option<String> {
    if settings.kind == provider {
        return Some(settings.base_url.clone());
    }
    statuses
        .iter()
        .find(|status| status.spec.id == provider && status.is_authenticated())
        .map(|status| status.spec.default_base_url.to_string())
}

/// Credentials for the account-scoped Fireworks serverless catalog, when the
/// provider is active or has a credential. Failures are ignored: the catalog
/// must never block a run that can still use the credential environment.
fn fireworks_catalog_config(
    settings: &ProviderSettings,
    statuses: &[tilde_providers::ProviderStatus],
    auth_mode: AuthStoreMode,
    api_key_helper: Option<&str>,
) -> Option<tilde_core::FireworksCatalogConfig> {
    let authenticated = statuses
        .iter()
        .any(|status| status.spec.id == "fireworks" && status.is_authenticated());
    if !authenticated {
        return None;
    }
    let env_var = if settings.kind == "fireworks" {
        settings.api_key_env.as_str()
    } else {
        tilde_providers::auth::auth_spec("fireworks")
            .map(|spec| spec.env_var)
            .unwrap_or("FIREWORKS_API_KEY")
    };
    match tilde_core::resolve_api_key_configured("fireworks", env_var, auth_mode, api_key_helper) {
        Ok(Some(resolved)) if !resolved.key.trim().is_empty() => {
            Some(tilde_core::FireworksCatalogConfig::new(resolved.key))
        }
        _ => None,
    }
}

pub(crate) fn resolve_catalog_options(
    args: &Args,
    config: &LoadedConfig,
    settings: &ProviderSettings,
    cwd: &std::path::Path,
    auth_mode: AuthStoreMode,
    api_key_helper: Option<&str>,
) -> Result<CatalogOptions, String> {
    let models_dev_url = args
        .model_catalog_url
        .clone()
        .or_else(|| {
            std::env::var(CATALOG_URL_ENV)
                .ok()
                .filter(|value| !value.trim().is_empty())
        })
        .unwrap_or_else(|| config.catalog_url().to_string());
    let ttl_secs = match std::env::var(CATALOG_TTL_ENV) {
        Ok(value) if !value.trim().is_empty() => value
            .trim()
            .parse::<u64>()
            .map_err(|_| format!("invalid {CATALOG_TTL_ENV}: {value:?}"))?,
        _ => config.catalog_ttl_secs(),
    };
    let deterministic = !args.list_models
        && (settings.kind == "mock" || args.replay.is_some() || args.record.is_some());
    let offline =
        args.offline || env_flag(OFFLINE_ENV) || config.catalog_offline() || deterministic;
    let mut override_files = default_override_paths(cwd);
    override_files.extend(args.model_catalog_file.iter().cloned());
    // Offline and deterministic sessions never refresh the catalog, so the
    // per-provider credentials that gate remote catalogs are not needed.
    let (statuses, fireworks) = if offline {
        (Vec::new(), None)
    } else {
        let statuses = tilde_providers::auth::provider_statuses_configured(
            Some(&settings.kind),
            Some(&settings.api_key_env),
            auth_mode,
            api_key_helper,
        )
        .unwrap_or_default();
        let fireworks = fireworks_catalog_config(settings, &statuses, auth_mode, api_key_helper);
        (statuses, fireworks)
    };
    let remote_base_url = |provider| remote_catalog_base_url(provider, settings, &statuses);
    Ok(CatalogOptions {
        models_dev_url,
        openrouter_base_url: remote_base_url("openrouter"),
        opengateway_base_url: remote_base_url("opengateway"),
        flyrouter_base_url: remote_base_url("flyrouter"),
        opencode_base_url: remote_base_url("opencode"),
        fireworks,
        ttl_secs,
        offline,
        cache_path: default_catalog_cache_path(),
        override_files,
    })
}

pub(crate) fn provider_defaults(args: &Args, kind: &str) -> (String, String) {
    let spec = tilde_providers::auth::auth_spec(kind).expect("known provider auth spec");
    (
        args.base_url
            .clone()
            .unwrap_or_else(|| spec.default_base_url.to_string()),
        args.api_key_env
            .clone()
            .unwrap_or_else(|| spec.env_var.to_string()),
    )
}

pub(crate) fn provider_settings(
    args: &Args,
    config: &LoadedConfig,
    provider: &str,
    model: Option<&str>,
) -> Result<ProviderSettings, String> {
    let variant = config.variant(args.variant.as_deref(), provider);
    match provider {
        "mock" => Ok(ProviderSettings {
            kind: "mock".to_string(),
            model: model.unwrap_or("mock-model").to_string(),
            variant,
            base_url: String::new(),
            api_key_env: String::new(),
        }),
        "openai" | "openai-responses" | "anthropic" | "gemini" => {
            let Some(model) = model else {
                if args.list_models {
                    let (base_url, api_key_env) = provider_defaults(args, provider);
                    return Ok(ProviderSettings {
                        kind: provider.to_string(),
                        model: "mock-model".to_string(),
                        variant,
                        base_url,
                        api_key_env,
                    });
                }
                return Err(format!("--model is required with --provider {provider}"));
            };
            let (base_url, api_key_env) = provider_defaults(args, provider);
            Ok(ProviderSettings {
                kind: provider.to_string(),
                model: model.to_string(),
                variant,
                base_url,
                api_key_env,
            })
        }
        "fireworks" => {
            let (base_url, api_key_env) = provider_defaults(args, "fireworks");
            Ok(ProviderSettings {
                kind: "fireworks".to_string(),
                model: model
                    .unwrap_or(tilde_providers::fireworks::DEFAULT_MODEL)
                    .to_string(),
                variant,
                base_url,
                api_key_env,
            })
        }
        "openrouter" | "opengateway" | "flyrouter" | "opencode" => {
            let Some(model) = model else {
                if args.list_models {
                    let (base_url, api_key_env) = provider_defaults(args, provider);
                    return Ok(ProviderSettings {
                        kind: provider.to_string(),
                        model: "mock-model".to_string(),
                        variant,
                        base_url,
                        api_key_env,
                    });
                }
                return Err(format!(
                    "--model is required with --provider {provider} (see --list-models)"
                ));
            };
            let (base_url, api_key_env) = provider_defaults(args, provider);
            Ok(ProviderSettings {
                kind: provider.to_string(),
                model: model.to_string(),
                variant,
                base_url,
                api_key_env,
            })
        }
        "deepseek" => {
            let (base_url, api_key_env) = provider_defaults(args, "deepseek");
            Ok(ProviderSettings {
                kind: "deepseek".to_string(),
                model: model.unwrap_or("deepseek-flash").to_string(),
                variant,
                base_url,
                api_key_env,
            })
        }
        other => Err(format!("unknown provider: {other}")),
    }
}

pub(crate) async fn model_catalog(
    args: &Args,
    settings: &ProviderSettings,
    options: &CatalogOptions,
) -> Result<String, String> {
    if !options.offline {
        let report = tilde_providers::refresh_catalog(options).await;
        for error in &report.errors {
            eprintln!("tilde: catalog: {error}");
        }
    }
    let snapshot = tilde_core::catalog_snapshot();
    let models: Vec<ModelInfo> = if settings.kind == "mock" {
        snapshot.models.clone()
    } else {
        let catalog_provider = tilde_core::catalog_provider(&settings.kind);
        snapshot
            .models
            .iter()
            .filter(|model| model.provider == catalog_provider)
            .cloned()
            .collect()
    };
    if args.json {
        return serde_json::to_string_pretty(&models).map_err(|error| error.to_string());
    }
    let mut out = format!("catalog: {}\n", catalog_status_line(&snapshot));
    if models.is_empty() {
        let hint = tilde_core::catalog_hint(&settings.kind)
            .map(|hint| format!("{hint}\n"))
            .unwrap_or_default();
        out.push_str(&format!(
            "no model catalog for provider {:?}\n{hint}",
            settings.kind
        ));
        return Ok(out);
    }
    for model in &models {
        out.push_str(&format!("{}  ({})\n", model.id, model.name));
        out.push_str(&format!(
            "  context {} · output {} · tools {} · vision {} · pdf {} · effort {}\n",
            model.context_label(),
            model.max_output_label(),
            if model.supports_tools { "yes" } else { "no" },
            if model.supports_vision { "yes" } else { "no" },
            if model.supports_pdf { "yes" } else { "no" },
            model.effort_levels.join("/")
        ));
        if let Some(default_effort) = model.default_effort.as_deref() {
            out.push_str(&format!("  default effort {default_effort}\n"));
        }
        if let Some(status) = model.status.as_deref() {
            out.push_str(&format!("  status {status}\n"));
        }
        out.push_str(&format!("  off-peak  {}\n", model.off_peak_label()));
        out.push_str(&format!("  peak      {}\n", model.peak_label()));
    }
    out.push_str(tilde_core::pricing_note());
    out.push('\n');
    Ok(out)
}

pub(crate) fn build_provider(
    args: &Args,
    settings: &ProviderSettings,
    auth_mode: AuthStoreMode,
    helper: Option<&str>,
) -> Result<Arc<dyn Provider>, String> {
    let provider: Arc<dyn Provider> = if let Some(path) = &args.replay {
        Arc::new(RecordedProvider::from_path(path).map_err(|error| error.to_string())?)
    } else {
        match settings.kind.as_str() {
            "mock" => Arc::new(MockProvider::new(MOCK_RESPONSE)),
            "openai" | "deepseek" | "openrouter" | "opengateway" | "flyrouter" | "opencode"
            | "fireworks" | "anthropic" | "gemini" | "openai-responses" => {
                match resolve_api_key_configured(
                    &settings.kind,
                    &settings.api_key_env,
                    auth_mode,
                    helper,
                )
                .map_err(|error| format!("auth store: {error}"))?
                {
                    Some(resolved) => {
                        build_api_key_provider(&settings.kind, &settings.base_url, &resolved.key)?
                    }
                    None if args.tui => unconfigured_provider(&settings.kind),
                    None => {
                        return Err(format!(
                        "no API key for {}: run `tilde auth login {}` or set {} in the environment",
                        settings.kind, settings.kind, settings.api_key_env
                    ))
                    }
                }
            }
            other => return Err(format!("unknown provider: {other}")),
        }
    };

    if let Some(path) = &args.record {
        let recording =
            RecordingProvider::new(provider, path).map_err(|error| error.to_string())?;
        Ok(Arc::new(recording))
    } else {
        Ok(provider)
    }
}
