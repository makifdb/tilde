//! Provider authentication metadata, key verification and provider factory.

use async_trait::async_trait;
use futures_util::stream::BoxStream;
use std::sync::Arc;
use std::time::Duration;
use tilde_core::auth::{mask_key, AuthStoreMode, CredentialStore};
use tilde_core::provider::{CompletionRequest, Provider, ProviderError, ProviderEvent};
use tilde_core::util::{env_flag, truncate_chars};
use tokio_util::sync::CancellationToken;

use crate::anthropic::AnthropicProvider;
use crate::flyrouter::FlyRouterProvider;
use crate::gemini::GeminiProvider;
use crate::openai::OpenAiProvider;
use crate::opencode::OpenCodeProvider;
use crate::opengateway::OpenGatewayProvider;
use crate::responses::OpenAiResponsesProvider;

pub const VERIFY_TIMEOUT: Duration = Duration::from_secs(8);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProviderAuthSpec {
    pub id: &'static str,
    pub display_name: &'static str,
    pub env_var: &'static str,
    pub default_base_url: &'static str,
    pub key_url: &'static str,
    /// Path appended to the base URL for a cheap authenticated GET that
    /// verifies the key. The `/models` lists of OpenRouter and
    /// OpenGateway are public, so they use `/key` and `/credits`.
    pub verify_path: &'static str,
}

pub const PROVIDER_AUTH_SPECS: &[ProviderAuthSpec] = &[
    ProviderAuthSpec {
        id: "deepseek",
        display_name: "DeepSeek",
        env_var: "DEEPSEEK_API_KEY",
        default_base_url: "https://api.deepseek.com/v1",
        key_url: "https://platform.deepseek.com/api_keys",
        verify_path: "/models",
    },
    ProviderAuthSpec {
        id: "openai",
        display_name: "OpenAI",
        env_var: "OPENAI_API_KEY",
        default_base_url: "https://api.openai.com/v1",
        key_url: "https://platform.openai.com/api-keys",
        verify_path: "/models",
    },
    ProviderAuthSpec {
        id: "openrouter",
        display_name: "OpenRouter",
        env_var: "OPENROUTER_API_KEY",
        default_base_url: "https://openrouter.ai/api/v1",
        key_url: "https://openrouter.ai/keys",
        verify_path: "/key",
    },
    ProviderAuthSpec {
        id: "opengateway",
        display_name: "OpenGateway",
        env_var: "OPENGATEWAY_API_KEY",
        default_base_url: "https://apis.opengateway.ai/v1",
        key_url: "https://opengateway.ai/api-keys",
        verify_path: "/credits",
    },
    // `/models` is public but still rejects an invalid key with 401.
    ProviderAuthSpec {
        id: "flyrouter",
        display_name: "FlyRouter",
        env_var: "FLYROUTER_API_KEY",
        default_base_url: "https://api.flyrouter.ai/v1",
        key_url: "https://flyrouter.ai/console/keys",
        verify_path: "/models",
    },
    // `/v1/models` is public but still rejects an invalid key with 401.
    ProviderAuthSpec {
        id: "opencode",
        display_name: "OpenCode",
        env_var: "OPENCODE_API_KEY",
        default_base_url: "https://opencode.ai/inference",
        key_url: "https://opencode.ai/console",
        verify_path: "/v1/models",
    },
    ProviderAuthSpec {
        id: crate::fireworks::PROVIDER_ID,
        display_name: "Fireworks",
        env_var: crate::fireworks::ENV_VAR,
        default_base_url: crate::fireworks::DEFAULT_BASE_URL,
        key_url: "https://nexus.fireworks.ai/settings/api-keys",
        // Verification calls the gateway's identity endpoint at its origin.
        verify_path: "/verifyApiKey",
    },
    ProviderAuthSpec {
        id: "anthropic",
        display_name: "Anthropic",
        env_var: "ANTHROPIC_API_KEY",
        default_base_url: "https://api.anthropic.com/v1",
        key_url: "https://console.anthropic.com/settings/keys",
        verify_path: "/models",
    },
    ProviderAuthSpec {
        id: "gemini",
        display_name: "Google Gemini",
        env_var: "GEMINI_API_KEY",
        default_base_url: "https://generativelanguage.googleapis.com/v1beta",
        key_url: "https://aistudio.google.com/app/apikey",
        verify_path: "/models",
    },
    ProviderAuthSpec {
        id: "openai-responses",
        display_name: "OpenAI (Responses API)",
        env_var: "OPENAI_API_KEY",
        default_base_url: "https://api.openai.com/v1",
        key_url: "https://platform.openai.com/api-keys",
        verify_path: "/models",
    },
];

pub fn auth_spec(provider: &str) -> Option<&'static ProviderAuthSpec> {
    PROVIDER_AUTH_SPECS.iter().find(|spec| spec.id == provider)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VerifyOutcome {
    Verified { status: u16 },
    Rejected { status: u16, message: String },
    Unverified { reason: String },
}

fn error_message(body: &str, status: u16) -> String {
    let trimmed = body.trim();
    if trimmed.is_empty() {
        return format!("HTTP {status}");
    }
    if let Ok(value) = serde_json::from_str::<serde_json::Value>(trimmed) {
        for key in ["error", "message", "detail"] {
            if let Some(text) = value.get(key) {
                if let Some(text) = text.as_str() {
                    return truncate_chars(text, 200);
                }
                if let Some(text) = text.get("message").and_then(serde_json::Value::as_str) {
                    return truncate_chars(text, 200);
                }
            }
        }
    }
    truncate_chars(trimmed, 200)
}

/// URL used for the cheap authenticated GET that verifies a key.
pub fn verify_url(spec: &ProviderAuthSpec, base_url: &str) -> Result<String, String> {
    if spec.id == crate::fireworks::PROVIDER_ID {
        // The Fireworks key identity endpoint lives at the gateway origin, not
        // under the inference base path.
        let mut origin =
            reqwest::Url::parse(base_url).map_err(|error| format!("invalid base URL: {error}"))?;
        origin.set_path(spec.verify_path);
        origin.set_query(None);
        Ok(origin.to_string())
    } else {
        Ok(format!(
            "{}{}",
            base_url.trim_end_matches('/'),
            spec.verify_path
        ))
    }
}

/// Best-effort verification of an API key against the provider's base URL.
/// Only 401/403 is treated as a definitive rejection; network errors, timeouts
/// and unexpected statuses return `Unverified` so callers can save with a
/// warning instead of blocking an offline login.
pub async fn verify_api_key(
    spec: &ProviderAuthSpec,
    base_url: &str,
    api_key: &str,
) -> VerifyOutcome {
    let url = match verify_url(spec, base_url) {
        Ok(url) => url,
        Err(error) => return VerifyOutcome::Unverified { reason: error },
    };
    let client = match reqwest::Client::builder()
        .user_agent(concat!("tilde/", env!("CARGO_PKG_VERSION")))
        .redirect(reqwest::redirect::Policy::none())
        .build()
    {
        Ok(client) => client,
        Err(error) => {
            return VerifyOutcome::Unverified {
                reason: format!("cannot build HTTP client: {error}"),
            }
        }
    };
    let request = match spec.id {
        "anthropic" => client
            .get(&url)
            .header("x-api-key", api_key)
            .header("anthropic-version", "2023-06-01"),
        "gemini" => client.get(&url).header("x-goog-api-key", api_key),
        _ => client.get(&url).bearer_auth(api_key),
    };
    let response = match tokio::time::timeout(VERIFY_TIMEOUT, request.send()).await {
        Err(_) => {
            return VerifyOutcome::Unverified {
                reason: format!("verification timed out after {}s", VERIFY_TIMEOUT.as_secs()),
            }
        }
        Ok(Err(error)) => {
            return VerifyOutcome::Unverified {
                reason: format!("request failed: {error}"),
            }
        }
        Ok(Ok(response)) => response,
    };
    let status = response.status().as_u16();
    if response.status().is_success() {
        return VerifyOutcome::Verified { status };
    }
    let body = tokio::time::timeout(Duration::from_secs(2), response.text())
        .await
        .ok()
        .and_then(Result::ok)
        .unwrap_or_default();
    if status == 401 || status == 403 {
        VerifyOutcome::Rejected {
            status,
            message: error_message(&body, status),
        }
    } else {
        VerifyOutcome::Unverified {
            reason: format!("verification returned HTTP {status}"),
        }
    }
}

/// Builds the runtime provider for an API-key provider kind.
pub fn build_api_key_provider(
    kind: &str,
    base_url: &str,
    api_key: &str,
) -> Result<Arc<dyn Provider>, String> {
    match kind {
        "openai" | "deepseek" | "openrouter" => {
            let provider = OpenAiProvider::new(base_url.to_string(), api_key.to_string())
                .map_err(|error| error.to_string())?
                .with_thinking_controls(kind == "deepseek")
                .with_provider_kind(kind)
                .with_assistant_after_tool_result(env_flag("TILDE_ASSISTANT_AFTER_TOOL_RESULT"));
            Ok(Arc::new(provider))
        }
        "opengateway" => Ok(Arc::new(
            OpenGatewayProvider::new(base_url, api_key).map_err(|error| error.to_string())?,
        )),
        "flyrouter" => Ok(Arc::new(
            FlyRouterProvider::new(base_url, api_key).map_err(|error| error.to_string())?,
        )),
        "opencode" => Ok(Arc::new(
            OpenCodeProvider::new(base_url, api_key).map_err(|error| error.to_string())?,
        )),
        "fireworks" => Ok(Arc::new(
            crate::fireworks::provider(base_url, api_key).map_err(|error| error.to_string())?,
        )),
        "openai-responses" => Ok(Arc::new(
            OpenAiResponsesProvider::new(base_url.to_string(), api_key.to_string())
                .map_err(|error| error.to_string())?
                .with_catalog_replay("openai-responses"),
        )),
        "anthropic" => Ok(Arc::new(
            AnthropicProvider::new(base_url.to_string(), api_key.to_string())
                .map_err(|error| error.to_string())?,
        )),
        "gemini" => Ok(Arc::new(
            GeminiProvider::new(base_url.to_string(), api_key.to_string())
                .map_err(|error| error.to_string())?,
        )),
        other => Err(format!("provider {other:?} does not support API-key auth")),
    }
}

/// Placeholder provider used when the TUI starts without a configured key.
/// The first turn fails with an actionable message until `/auth login` swaps
/// in a real provider.
pub struct UnconfiguredProvider {
    kind: String,
}

impl UnconfiguredProvider {
    pub fn new(kind: &str) -> Self {
        Self {
            kind: kind.to_string(),
        }
    }
}

#[async_trait]
impl Provider for UnconfiguredProvider {
    fn name(&self) -> &str {
        &self.kind
    }

    async fn stream(
        &self,
        _request: CompletionRequest,
        _cancel: CancellationToken,
    ) -> Result<BoxStream<'static, Result<ProviderEvent, ProviderError>>, ProviderError> {
        Err(ProviderError::Other(format!(
            "no API key for {}: run `tilde auth login {}` or `/auth login {}` in the TUI",
            self.kind, self.kind, self.kind
        )))
    }
}

pub fn unconfigured_provider(kind: &str) -> Arc<dyn Provider> {
    Arc::new(UnconfiguredProvider::new(kind))
}

/// Opens a URL in the user's default browser. Errors are ignored; callers
/// always print the URL too. Never goes through `cmd /c start`: cmd.exe
/// re-parses metacharacters before `start` runs, so a server-supplied URL would
/// be injectable (pi-mono `utils/open-browser.ts`). Only http(s) URLs are handed
/// to the launcher so a leading `-` cannot become a launcher flag.
pub fn open_browser(url: &str) {
    let Ok(parsed) = url::Url::parse(url) else {
        return;
    };
    if !matches!(parsed.scheme(), "http" | "https") {
        return;
    }
    let url = parsed.as_str();
    #[cfg(target_os = "macos")]
    let _ = std::process::Command::new("open")
        .arg(url)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn();
    #[cfg(target_os = "linux")]
    let _ = std::process::Command::new("xdg-open")
        .arg(url)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn();
    #[cfg(target_os = "windows")]
    let _ = std::process::Command::new("rundll32")
        .args(["url.dll,FileProtocolHandler", url])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn();
    #[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
    let _ = url;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuthSource {
    None,
    Env,
    Helper,
    Stored,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderStatus {
    pub spec: &'static ProviderAuthSpec,
    /// Environment variable checked for this provider (may be overridden for
    /// the current session via `--api-key-env`).
    pub env_var: String,
    pub env_set: bool,
    /// True when an `api_key_helper` command is configured.
    pub helper_set: bool,
    pub stored: bool,
    pub stored_masked: Option<String>,
    /// Active saved account label and total saved accounts for this provider.
    pub stored_account: Option<String>,
    pub stored_account_count: usize,
    pub source: AuthSource,
    /// True when the env var or helper shadows a stored key.
    pub overridden_stored: bool,
}

impl ProviderStatus {
    pub fn is_authenticated(&self) -> bool {
        self.source != AuthSource::None
    }

    pub fn source_label(&self) -> &'static str {
        match self.source {
            AuthSource::None => "none",
            AuthSource::Env => "env",
            AuthSource::Helper => "helper",
            AuthSource::Stored => "stored",
        }
    }
}

fn provider_statuses_with_store(
    store: &CredentialStore,
    specs: &[&'static ProviderAuthSpec],
    current_provider: Option<&str>,
    env_override: Option<&str>,
    helper: Option<&str>,
) -> Result<Vec<ProviderStatus>, String> {
    let helper_set = helper.is_some_and(|helper| !helper.trim().is_empty());
    // Every OS keyring lookup is a separate subprocess on macOS, so the
    // per-provider reads run in parallel instead of serially.
    let ids: Vec<&str> = specs.iter().map(|spec| spec.id).collect();
    let accounts = store.accounts_many(&ids);
    let mut out = Vec::with_capacity(specs.len());
    for spec in specs {
        let env_var = if current_provider == Some(spec.id) {
            env_override.unwrap_or(spec.env_var).to_string()
        } else {
            spec.env_var.to_string()
        };
        let env_set = !env_var.is_empty()
            && std::env::var(&env_var)
                .map(|value| !value.trim().is_empty())
                .unwrap_or(false);
        let accounts = accounts.get(spec.id).cloned().flatten();
        let stored_key = accounts
            .as_ref()
            .and_then(|accounts| accounts.active_key().map(str::to_string));
        let stored = accounts.is_some();
        let stored_masked = stored_key.as_deref().map(mask_key);
        let stored_account = accounts.as_ref().map(|accounts| accounts.active.clone());
        let stored_account_count = accounts
            .as_ref()
            .map(|accounts| accounts.accounts.len())
            .unwrap_or(0);
        let source = if env_set {
            AuthSource::Env
        } else if helper_set {
            AuthSource::Helper
        } else if stored {
            AuthSource::Stored
        } else {
            AuthSource::None
        };
        out.push(ProviderStatus {
            spec,
            env_var,
            env_set,
            helper_set,
            stored,
            stored_masked,
            stored_account,
            stored_account_count,
            source,
            overridden_stored: (env_set || helper_set) && stored,
        });
    }
    Ok(out)
}

/// Status for every API-key provider, reading the configured credential store,
/// environment and helper. `current_provider` + `env_override` reflect a
/// session's `--api-key-env`.
pub fn provider_statuses_configured(
    current_provider: Option<&str>,
    env_override: Option<&str>,
    mode: AuthStoreMode,
    helper: Option<&str>,
) -> Result<Vec<ProviderStatus>, String> {
    let store = CredentialStore::load_default_with(mode)?;
    let specs: Vec<&'static ProviderAuthSpec> = PROVIDER_AUTH_SPECS.iter().collect();
    provider_statuses_with_store(&store, &specs, current_provider, env_override, helper)
}

/// Status for the named providers only, so a single-provider query does not
/// read every provider's OS keyring entry.
pub fn provider_statuses_for_configured(
    providers: &[&str],
    current_provider: Option<&str>,
    env_override: Option<&str>,
    mode: AuthStoreMode,
    helper: Option<&str>,
) -> Result<Vec<ProviderStatus>, String> {
    let store = CredentialStore::load_default_with(mode)?;
    let specs: Vec<&'static ProviderAuthSpec> = providers
        .iter()
        .filter_map(|provider| auth_spec(provider))
        .collect();
    provider_statuses_with_store(&store, &specs, current_provider, env_override, helper)
}

/// Providers whose model catalog fetch needs a credential: the gateway lists
/// are public but only fetched for an authenticated provider, and the
/// Fireworks list is account-scoped and needs the key itself.
const CATALOG_AUTH_PROVIDERS: &[&str] = &[
    "openrouter",
    "opengateway",
    "flyrouter",
    "opencode",
    crate::fireworks::PROVIDER_ID,
];

/// Credentials the model catalog refresh needs.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct CatalogAuth {
    pub openrouter: bool,
    pub opengateway: bool,
    pub flyrouter: bool,
    pub opencode: bool,
    pub fireworks: Option<String>,
}

impl std::fmt::Debug for CatalogAuth {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CatalogAuth")
            .field("openrouter", &self.openrouter)
            .field("opengateway", &self.opengateway)
            .field("flyrouter", &self.flyrouter)
            .field("opencode", &self.opencode)
            .field("fireworks", &self.fireworks.as_ref().map(|_| "[redacted]"))
            .finish()
    }
}

impl CatalogAuth {
    pub fn is_authenticated(&self, provider: &str) -> bool {
        match provider {
            "openrouter" => self.openrouter,
            "opengateway" => self.opengateway,
            "flyrouter" => self.flyrouter,
            "opencode" => self.opencode,
            crate::fireworks::PROVIDER_ID => self.fireworks.is_some(),
            _ => false,
        }
    }

    fn mark(&mut self, provider: &str) {
        match provider {
            "openrouter" => self.openrouter = true,
            "opengateway" => self.opengateway = true,
            "flyrouter" => self.flyrouter = true,
            "opencode" => self.opencode = true,
            _ => {}
        }
    }
}

fn env_value(env_var: &str) -> Option<String> {
    if env_var.is_empty() {
        return None;
    }
    std::env::var(env_var)
        .ok()
        .filter(|value| !value.trim().is_empty())
}

fn catalog_auth_with_store(
    store: &CredentialStore,
    current_provider: Option<&str>,
    env_override: Option<&str>,
    mode: AuthStoreMode,
    helper: Option<&str>,
) -> CatalogAuth {
    let helper_set = helper.is_some_and(|helper| !helper.trim().is_empty());
    let mut auth = CatalogAuth::default();
    // A provider already covered by the environment or `api_key_helper` is
    // settled without touching the OS keyring; only the rest are read.
    let mut keyring_specs: Vec<&'static ProviderAuthSpec> = Vec::new();
    for provider in CATALOG_AUTH_PROVIDERS {
        let Some(spec) = auth_spec(provider) else {
            continue;
        };
        let env_var = if current_provider == Some(spec.id) {
            env_override.unwrap_or(spec.env_var)
        } else {
            spec.env_var
        };
        let env_key = env_value(env_var);
        let covered = env_key.is_some() || helper_set;
        if covered {
            auth.mark(spec.id);
        }
        if spec.id == crate::fireworks::PROVIDER_ID {
            // The Fireworks catalog needs the key itself; when the environment
            // or a helper covers it, never fall back to the keyring.
            if env_key.is_some() || helper_set {
                auth.fireworks = match env_key {
                    Some(key) => Some(key),
                    None => tilde_core::resolve_api_key_configured(spec.id, env_var, mode, helper)
                        .ok()
                        .flatten()
                        .map(|resolved| resolved.key),
                };
                continue;
            }
        } else if covered {
            continue;
        }
        keyring_specs.push(spec);
    }
    if keyring_specs.is_empty() {
        return auth;
    }
    let ids: Vec<&str> = keyring_specs.iter().map(|spec| spec.id).collect();
    let accounts = store.accounts_many(&ids);
    for spec in keyring_specs {
        let accounts = accounts.get(spec.id).cloned().flatten();
        if spec.id == crate::fireworks::PROVIDER_ID {
            auth.fireworks =
                accounts.and_then(|accounts| accounts.active_key().map(str::to_string));
        } else if accounts.is_some() {
            auth.mark(spec.id);
        }
    }
    auth
}

/// Resolves the credentials the model catalog refresh needs. Only the catalog
/// providers are consulted, and a provider already covered by the environment
/// or `api_key_helper` never touches the OS keyring.
pub fn catalog_auth(
    current_provider: Option<&str>,
    env_override: Option<&str>,
    mode: AuthStoreMode,
    helper: Option<&str>,
) -> Result<CatalogAuth, String> {
    let store = CredentialStore::load_default_with(mode)?;
    Ok(catalog_auth_with_store(
        &store,
        current_provider,
        env_override,
        mode,
        helper,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;

    fn mock_server(
        status_line: &'static str,
        extra_headers: &'static str,
        body: &'static str,
    ) -> (String, std::thread::JoinHandle<String>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let handle = std::thread::spawn(move || {
            let (mut socket, _) = listener.accept().unwrap();
            let mut buffer = [0u8; 8192];
            let read = socket.read(&mut buffer).unwrap_or(0);
            let request = String::from_utf8_lossy(&buffer[..read]).to_string();
            let response = format!(
                "{status_line}\r\n{extra_headers}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = socket.write_all(response.as_bytes());
            let _ = socket.flush();
            request
        });
        (format!("http://{address}/v1"), handle)
    }

    #[test]
    fn specs_cover_the_supported_providers() {
        let ids: Vec<&str> = PROVIDER_AUTH_SPECS.iter().map(|spec| spec.id).collect();
        assert_eq!(
            ids,
            [
                "deepseek",
                "openai",
                "openrouter",
                "opengateway",
                "flyrouter",
                "opencode",
                "fireworks",
                "anthropic",
                "gemini",
                "openai-responses"
            ]
        );
        assert_eq!(auth_spec("deepseek").unwrap().env_var, "DEEPSEEK_API_KEY");
        assert_eq!(
            auth_spec("deepseek").unwrap().key_url,
            "https://platform.deepseek.com/api_keys"
        );
        assert_eq!(auth_spec("openrouter").unwrap().verify_path, "/key");
        assert_eq!(auth_spec("openai").unwrap().verify_path, "/models");
        assert!(auth_spec("mock").is_none());
    }

    #[test]
    fn provider_identity_follows_the_configured_kind() {
        for kind in [
            "openai",
            "deepseek",
            "openrouter",
            "opengateway",
            "flyrouter",
            "opencode",
            "fireworks",
        ] {
            let provider =
                build_api_key_provider(kind, "https://example.invalid/v1", "key").unwrap();
            assert_eq!(provider.name(), kind);
            assert_eq!(provider.resolved_name(), kind);
        }
        assert_eq!(unconfigured_provider("deepseek").name(), "deepseek");
        assert_eq!(unconfigured_provider("openrouter").name(), "openrouter");
    }

    #[tokio::test]
    async fn verify_uses_provider_specific_auth_headers() {
        for (id, header) in [
            ("anthropic", "x-api-key: test-key"),
            ("gemini", "x-goog-api-key: test-key"),
        ] {
            let (base, handle) = mock_server("HTTP/1.1 200 OK", "", "{}");
            let spec = auth_spec(id).unwrap();
            let outcome = verify_api_key(spec, &base, "test-key").await;
            assert!(
                matches!(outcome, VerifyOutcome::Verified { .. }),
                "{id}: {outcome:?}"
            );
            let request = handle.join().unwrap().to_lowercase();
            assert!(request.contains(header), "{id}: {request}");
            assert!(
                !request.contains("authorization: bearer"),
                "{id}: {request}"
            );
            if id == "anthropic" {
                assert!(request.contains("anthropic-version: 2023-06-01"));
            }
        }
    }

    #[tokio::test]
    async fn verify_accepts_2xx_and_sends_bearer_token() {
        let (base_url, handle) = mock_server("HTTP/1.1 200 OK", "", "{\"data\":[]}");
        let spec = auth_spec("deepseek").unwrap();
        let outcome = verify_api_key(spec, &base_url, "sk-test-key").await;
        assert_eq!(outcome, VerifyOutcome::Verified { status: 200 });
        let request = handle.join().unwrap();
        assert!(request.starts_with("GET /v1/models HTTP/1.1"), "{request}");
        assert!(
            request
                .to_lowercase()
                .contains("authorization: bearer sk-test-key"),
            "{request}"
        );
    }

    #[tokio::test]
    async fn verify_openrouter_uses_the_authenticated_key_endpoint() {
        let (base_url, handle) = mock_server("HTTP/1.1 200 OK", "", "{}");
        let spec = auth_spec("openrouter").unwrap();
        let outcome = verify_api_key(spec, &base_url, "sk-or-test").await;
        assert_eq!(outcome, VerifyOutcome::Verified { status: 200 });
        let request = handle.join().unwrap();
        assert!(request.starts_with("GET /v1/key HTTP/1.1"), "{request}");
    }

    #[tokio::test]
    async fn verify_fireworks_uses_the_gateway_identity_endpoint() {
        let (base_url, handle) = mock_server("HTTP/1.1 200 OK", "", "");
        let spec = auth_spec("fireworks").unwrap();
        let outcome = verify_api_key(spec, &base_url, "fw_test_key").await;
        assert_eq!(outcome, VerifyOutcome::Verified { status: 200 });
        let request = handle.join().unwrap();
        assert!(
            request.starts_with("GET /verifyApiKey HTTP/1.1"),
            "{request}"
        );
        assert!(
            request
                .to_lowercase()
                .contains("authorization: bearer fw_test_key"),
            "{request}"
        );
    }

    #[tokio::test]
    async fn verify_opengateway_uses_the_authenticated_credits_endpoint() {
        let (base_url, handle) = mock_server("HTTP/1.1 200 OK", "", "{}");
        let spec = auth_spec("opengateway").unwrap();
        let outcome = verify_api_key(spec, &base_url, "og-test").await;
        assert_eq!(outcome, VerifyOutcome::Verified { status: 200 });
        let request = handle.join().unwrap().to_lowercase();
        assert!(request.starts_with("get /v1/credits http/1.1"), "{request}");
        assert!(
            request.contains("authorization: bearer og-test"),
            "{request}"
        );
    }

    #[tokio::test]
    async fn verify_rejects_401_and_403() {
        let spec = auth_spec("openai").unwrap();
        let (base_url, handle) = mock_server(
            "HTTP/1.1 401 Unauthorized",
            "",
            "{\"error\":{\"message\":\"invalid api key\"}}",
        );
        let outcome = verify_api_key(spec, &base_url, "bad").await;
        match outcome {
            VerifyOutcome::Rejected { status, message } => {
                assert_eq!(status, 401);
                assert!(message.contains("invalid api key"), "{message}");
            }
            other => panic!("expected rejection, got {other:?}"),
        }
        handle.join().unwrap();

        let (base_url, handle) = mock_server("HTTP/1.1 403 Forbidden", "", "");
        let outcome = verify_api_key(spec, &base_url, "bad").await;
        assert!(matches!(
            outcome,
            VerifyOutcome::Rejected { status: 403, .. }
        ));
        handle.join().unwrap();
    }

    #[tokio::test]
    async fn verify_marks_server_errors_and_redirects_unverified() {
        let spec = auth_spec("deepseek").unwrap();
        let (base_url, handle) = mock_server("HTTP/1.1 500 Internal Server Error", "", "oops");
        let outcome = verify_api_key(spec, &base_url, "sk-test").await;
        assert!(matches!(outcome, VerifyOutcome::Unverified { .. }));
        handle.join().unwrap();

        let (base_url, handle) = mock_server(
            "HTTP/1.1 302 Found",
            "Location: http://127.0.0.1:9/\r\n",
            "",
        );
        let outcome = verify_api_key(spec, &base_url, "sk-test").await;
        assert!(matches!(outcome, VerifyOutcome::Unverified { .. }));
        let request = handle.join().unwrap();
        assert!(request.starts_with("GET /v1/models HTTP/1.1"), "{request}");
    }

    #[tokio::test]
    async fn unconfigured_provider_points_at_auth_login() {
        let provider = unconfigured_provider("deepseek");
        let error = provider
            .stream(CompletionRequest::default(), CancellationToken::new())
            .await
            .err()
            .unwrap();
        let text = error.to_string();
        assert!(text.contains("no API key for deepseek"), "{text}");
        assert!(text.contains("/auth login deepseek"), "{text}");
    }

    #[test]
    fn statuses_group_env_and_stored_credentials() {
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "tilde-provider-status-{}-{stamp}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("auth.json");
        let mut store = CredentialStore::load(&path).unwrap();
        store
            .set_api_key("deepseek", "sk-deepseek-secret-1234")
            .unwrap();

        let env_name = format!("TILDE_PROVIDER_STATUS_ENV_{}_{}", std::process::id(), stamp);
        std::env::remove_var("DEEPSEEK_API_KEY");
        std::env::remove_var("OPENAI_API_KEY");
        std::env::remove_var("OPENROUTER_API_KEY");
        std::env::set_var(&env_name, "sk-env-secret-567890");

        let store = CredentialStore::load(&path).unwrap();
        let specs: Vec<&'static ProviderAuthSpec> = PROVIDER_AUTH_SPECS.iter().collect();
        let statuses =
            provider_statuses_with_store(&store, &specs, Some("openai"), Some(&env_name), None)
                .unwrap();
        let deepseek = statuses.iter().find(|s| s.spec.id == "deepseek").unwrap();
        assert_eq!(deepseek.source, AuthSource::Stored);
        assert_eq!(deepseek.stored_masked.as_deref(), Some("••••1234"));
        assert!(!deepseek.helper_set);

        let openai = statuses.iter().find(|s| s.spec.id == "openai").unwrap();
        assert_eq!(openai.env_var, env_name);
        assert_eq!(openai.source, AuthSource::Env);
        assert!(!openai.stored);
        assert!(!openai.overridden_stored);

        let helper_statuses = provider_statuses_with_store(
            &store,
            &specs,
            Some("openai"),
            Some(&env_name),
            Some("true"),
        )
        .unwrap();
        let openrouter = helper_statuses
            .iter()
            .find(|s| s.spec.id == "openrouter")
            .unwrap();
        assert_eq!(openrouter.source, AuthSource::Helper);
        assert!(openrouter.helper_set);
        let openai = helper_statuses
            .iter()
            .find(|s| s.spec.id == "openai")
            .unwrap();
        assert_eq!(openai.source, AuthSource::Env);

        let openrouter = statuses.iter().find(|s| s.spec.id == "openrouter").unwrap();
        assert_eq!(openrouter.source, AuthSource::None);
        assert!(!openrouter.is_authenticated());

        std::env::remove_var(&env_name);
        let _ = std::fs::remove_dir_all(dir);
    }
}

#[cfg(test)]
mod catalog_auth_tests {
    use super::*;
    use std::sync::Mutex;

    static ENV_LOCK: Mutex<()> = Mutex::new(());

    fn temp_auth_path(label: &str) -> std::path::PathBuf {
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "tilde-catalog-auth-{label}-{}-{stamp}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir.join("auth.json")
    }

    #[test]
    fn catalog_auth_reads_only_the_catalog_providers_from_the_store() {
        let _guard = ENV_LOCK.lock().unwrap();
        let path = temp_auth_path("stored");
        let mut store = CredentialStore::load(&path).unwrap();
        store
            .set_api_key("openrouter", "sk-openrouter-secret-1234")
            .unwrap();
        store
            .set_api_key("deepseek", "sk-deepseek-secret-1234")
            .unwrap();
        store
            .set_api_key("fireworks", "sk-fireworks-secret-1234")
            .unwrap();
        let auth = catalog_auth_with_store(
            &store,
            Some("deepseek"),
            Some("DEEPSEEK_API_KEY"),
            AuthStoreMode::File,
            None,
        );
        assert!(auth.openrouter);
        assert!(!auth.opengateway);
        assert!(!auth.flyrouter);
        assert!(!auth.opencode);
        assert_eq!(auth.fireworks.as_deref(), Some("sk-fireworks-secret-1234"));
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn catalog_auth_takes_the_environment_key_without_the_store() {
        let _guard = ENV_LOCK.lock().unwrap();
        let path = temp_auth_path("env");
        let store = CredentialStore::load(&path).unwrap();
        let env_name = format!("TILDE_CATALOG_ENV_{}", std::process::id());
        std::env::set_var(&env_name, "sk-env-catalog-key");
        let auth = catalog_auth_with_store(
            &store,
            Some("openrouter"),
            Some(&env_name),
            AuthStoreMode::Keyring,
            None,
        );
        assert!(auth.openrouter);
        std::env::remove_var(&env_name);
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }
}
