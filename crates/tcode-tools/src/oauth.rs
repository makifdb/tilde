use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use rand::RngCore;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::time::{sleep, timeout};
use url::Url;

const CALLBACK_TIMEOUT: Duration = Duration::from_secs(300);
const HTTP_TIMEOUT: Duration = Duration::from_secs(30);
const EXPIRY_SKEW: u64 = 60;
const DEVICE_DEFAULT_INTERVAL: u64 = 5;
const DEVICE_DEFAULT_EXPIRES: u64 = 600;

#[derive(Debug, Clone, Default, Deserialize)]
pub struct OAuthSettings {
    #[serde(default)]
    pub client_id: Option<String>,
    #[serde(default)]
    pub token_url: Option<String>,
    #[serde(default)]
    pub authorization_url: Option<String>,
    #[serde(default)]
    pub device_authorization_url: Option<String>,
    #[serde(default)]
    pub registration_url: Option<String>,
    #[serde(default)]
    pub resource_metadata: Option<String>,
    #[serde(default)]
    pub client_secret: Option<String>,
    #[serde(default)]
    pub scopes: Vec<String>,
    #[serde(default)]
    pub redirect_uri: Option<String>,
    #[serde(default)]
    pub token_file: Option<PathBuf>,
    /// `authorization_code` (default when available) or `device`.
    #[serde(default)]
    pub flow: Option<String>,
    /// Print the URL/code but do not open a browser (headless/test use).
    #[serde(default)]
    pub no_browser: bool,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct TokenDb {
    #[serde(default)]
    tokens: HashMap<String, StoredToken>,
    #[serde(default)]
    clients: HashMap<String, RegisteredClient>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct StoredToken {
    access_token: String,
    #[serde(default)]
    refresh_token: Option<String>,
    #[serde(default)]
    expires_at: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct RegisteredClient {
    client_id: String,
    #[serde(default)]
    client_secret: Option<String>,
    token_url: String,
    #[serde(default)]
    authorization_url: Option<String>,
    #[serde(default)]
    device_authorization_url: Option<String>,
    #[serde(default)]
    registration_url: Option<String>,
    #[serde(default)]
    scopes: Vec<String>,
}

#[derive(Debug, Deserialize)]
struct TokenResponse {
    access_token: String,
    #[serde(default)]
    refresh_token: Option<String>,
    #[serde(default)]
    expires_in: Option<u64>,
}

#[derive(Debug, Deserialize)]
struct DeviceResponse {
    device_code: String,
    user_code: String,
    #[serde(default)]
    verification_uri: String,
    #[serde(default)]
    verification_uri_complete: Option<String>,
    #[serde(default)]
    interval: Option<u64>,
    #[serde(default)]
    expires_in: Option<u64>,
}

#[derive(Debug, Clone)]
struct Resolved {
    client_id: String,
    client_secret: Option<String>,
    token_url: String,
    authorization_url: Option<String>,
    device_authorization_url: Option<String>,
    registration_url: Option<String>,
    scopes: Vec<String>,
    redirect_uri: Option<String>,
    flow: String,
    token_file: PathBuf,
    client_key: String,
    no_browser: bool,
}

#[derive(Debug, Default)]
struct Discovery {
    authorization_servers: Vec<String>,
    scopes: Vec<String>,
}

#[derive(Debug, Default)]
struct AsMetadata {
    authorization_endpoint: Option<String>,
    token_endpoint: String,
    device_authorization_endpoint: Option<String>,
    registration_endpoint: Option<String>,
    scopes_supported: Vec<String>,
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

/// Every OAuth HTTP request must be bounded: discovery, registration and
/// token polling otherwise hang forever on a stalled server.
fn http_client() -> reqwest::Client {
    reqwest::Client::builder()
        .timeout(HTTP_TIMEOUT)
        .build()
        .unwrap_or_else(|_| reqwest::Client::new())
}

fn default_token_path() -> PathBuf {
    tcode_core::auth::config_dir()
        .map(|dir| dir.join("oauth.json"))
        .unwrap_or_else(|| std::env::temp_dir().join("tcode-oauth.json"))
}

fn token_path(settings: &OAuthSettings) -> PathBuf {
    settings
        .token_file
        .clone()
        .unwrap_or_else(default_token_path)
}

fn load_db(path: &Path) -> TokenDb {
    std::fs::read(path)
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default()
}

fn save_db(path: &Path, db: &TokenDb) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|error| format!("cannot create OAuth token dir: {error}"))?;
        #[cfg(unix)]
        if matches!(
            parent.file_name().and_then(|name| name.to_str()),
            Some("tcode")
        ) {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700));
        }
    }
    if let Ok(meta) = std::fs::symlink_metadata(path) {
        if meta.file_type().is_symlink() {
            return Err(format!(
                "refusing to overwrite symlinked OAuth token file {}",
                path.display()
            ));
        }
    }
    let mut bytes = serde_json::to_vec_pretty(db).map_err(|error| error.to_string())?;
    bytes.push(b'\n');
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("oauth.json");
    let tmp = path.with_file_name(format!(".{file_name}.tmp-{}-{stamp}", std::process::id()));
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut handle = options
        .open(&tmp)
        .map_err(|error| format!("cannot write OAuth token file: {error}"))?;
    let write_result = handle
        .write_all(&bytes)
        .and_then(|_| handle.sync_all())
        .map_err(|error| error.to_string());
    drop(handle);
    if let Err(error) = write_result {
        let _ = std::fs::remove_file(&tmp);
        return Err(format!("cannot write OAuth token file: {error}"));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600));
    }
    if let Err(error) = std::fs::rename(&tmp, path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(format!("cannot install OAuth token file: {error}"));
    }
    Ok(())
}

fn random_bytes(len: usize) -> Vec<u8> {
    let mut bytes = vec![0u8; len];
    rand::thread_rng().fill_bytes(&mut bytes);
    bytes
}

fn challenge(verifier: &str) -> String {
    URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()))
}

fn token_is_current(token: &StoredToken) -> bool {
    token.expires_at == 0 || token.expires_at > now().saturating_add(EXPIRY_SKEW)
}

fn parse_error(text: &str) -> String {
    serde_json::from_str::<Value>(text)
        .ok()
        .and_then(|value| {
            value
                .get("error")
                .and_then(Value::as_str)
                .map(ToString::to_string)
        })
        .unwrap_or_else(|| text.to_string())
}

async fn discover(resource: &str, settings: &OAuthSettings) -> Result<Discovery, String> {
    let mut metadata_url = settings.resource_metadata.clone();
    if metadata_url.is_none() {
        if let Ok(response) = http_client()
            .post(resource)
            .header("Content-Type", "application/json")
            .header("Accept", "application/json, text/event-stream")
            .body("{}")
            .send()
            .await
        {
            if let Some(header) = response.headers().get("www-authenticate") {
                if let Ok(header) = header.to_str() {
                    metadata_url = header_value(header, "resource_metadata");
                }
            }
        }
    }
    let resource_url = Url::parse(resource).map_err(|error| format!("invalid MCP URL: {error}"))?;
    let origin = format!(
        "{}://{}",
        resource_url.scheme(),
        resource_url.host_str().unwrap_or("")
    );
    if metadata_url.is_none() {
        let candidates = [
            format!("{origin}/.well-known/oauth-protected-resource"),
            format!(
                "{origin}/.well-known/oauth-protected-resource{}",
                resource_url.path()
            ),
        ];
        for candidate in candidates {
            if let Ok(value) = get_json(&candidate).await {
                return discovery_from_value(value);
            }
        }
        return Err("OAuth discovery: no protected resource metadata found".to_string());
    }
    let value = get_json(metadata_url.as_deref().unwrap()).await?;
    discovery_from_value(value)
}

fn discovery_from_value(value: Value) -> Result<Discovery, String> {
    let discovery = Discovery {
        authorization_servers: value
            .get("authorization_servers")
            .and_then(Value::as_array)
            .map(|servers| {
                servers
                    .iter()
                    .filter_map(Value::as_str)
                    .map(ToString::to_string)
                    .collect()
            })
            .unwrap_or_default(),
        scopes: value
            .get("scopes_supported")
            .and_then(Value::as_array)
            .map(|scopes| {
                scopes
                    .iter()
                    .filter_map(Value::as_str)
                    .map(ToString::to_string)
                    .collect()
            })
            .unwrap_or_default(),
    };
    if discovery.authorization_servers.is_empty() {
        return Err("OAuth discovery: protected resource has no authorization_servers".to_string());
    }
    Ok(discovery)
}

fn header_value(header: &str, name: &str) -> Option<String> {
    let needle = format!("{name}=\"");
    if let Some(start) = header.find(&needle) {
        let rest = &header[start + needle.len()..];
        let end = rest.find('"')?;
        return Some(rest[..end].to_string());
    }
    let needle = format!("{name}=");
    let start = header.find(&needle)?;
    let rest = &header[start + needle.len()..];
    let end = rest.find([',', ' ']).unwrap_or(rest.len());
    Some(rest[..end].trim_matches('"').to_string())
}

async fn get_json(url: &str) -> Result<Value, String> {
    let response = http_client()
        .get(url)
        .header("Accept", "application/json")
        .send()
        .await
        .map_err(|error| format!("OAuth discovery request failed: {error}"))?;
    let status = response.status();
    let text = response.text().await.map_err(|error| error.to_string())?;
    if !status.is_success() {
        return Err(format!("OAuth discovery {status}: {text}"));
    }
    serde_json::from_str(&text).map_err(|error| format!("invalid OAuth discovery JSON: {error}"))
}

async fn authorization_metadata(issuer: &str) -> Result<AsMetadata, String> {
    let base = issuer.trim_end_matches('/');
    let candidates = [
        format!("{base}/.well-known/oauth-authorization-server"),
        format!("{base}/.well-known/openid-configuration"),
    ];
    let mut last_error = String::new();
    for candidate in candidates {
        match get_json(&candidate).await {
            Ok(value) => {
                let token_endpoint = value
                    .get("token_endpoint")
                    .and_then(Value::as_str)
                    .ok_or_else(|| "OAuth AS metadata missing token_endpoint".to_string())?
                    .to_string();
                return Ok(AsMetadata {
                    authorization_endpoint: value
                        .get("authorization_endpoint")
                        .and_then(Value::as_str)
                        .map(ToString::to_string),
                    token_endpoint,
                    device_authorization_endpoint: value
                        .get("device_authorization_endpoint")
                        .and_then(Value::as_str)
                        .map(ToString::to_string),
                    registration_endpoint: value
                        .get("registration_endpoint")
                        .and_then(Value::as_str)
                        .map(ToString::to_string),
                    scopes_supported: value
                        .get("scopes_supported")
                        .and_then(Value::as_array)
                        .map(|values| {
                            values
                                .iter()
                                .filter_map(Value::as_str)
                                .map(ToString::to_string)
                                .collect()
                        })
                        .unwrap_or_default(),
                });
            }
            Err(error) => last_error = error,
        }
    }
    Err(format!("OAuth AS metadata unavailable: {last_error}"))
}

async fn dynamic_register(
    endpoint: &str,
    redirect_uri: Option<&str>,
) -> Result<(String, Option<String>), String> {
    let mut body = json!({
        "client_name": "tcode",
        "grant_types": [
            "authorization_code",
            "refresh_token",
            "urn:ietf:params:oauth:grant-type:device_code"
        ],
        "response_types": ["code"],
        "token_endpoint_auth_method": "none"
    });
    if let Some(redirect) = redirect_uri {
        body["redirect_uris"] = json!([redirect]);
    }
    let response = http_client()
        .post(endpoint)
        .json(&body)
        .send()
        .await
        .map_err(|error| format!("OAuth dynamic registration failed: {error}"))?;
    let status = response.status();
    let text = response.text().await.map_err(|error| error.to_string())?;
    if !status.is_success() {
        return Err(format!("OAuth dynamic registration {status}: {text}"));
    }
    let value: Value = serde_json::from_str(&text)
        .map_err(|error| format!("invalid OAuth registration JSON: {error}"))?;
    let client_id = value
        .get("client_id")
        .and_then(Value::as_str)
        .ok_or_else(|| "OAuth registration missing client_id".to_string())?
        .to_string();
    Ok((
        client_id,
        value
            .get("client_secret")
            .and_then(Value::as_str)
            .map(ToString::to_string),
    ))
}

async fn resolve(
    server: &str,
    resource: &str,
    settings: &OAuthSettings,
    db: &mut TokenDb,
) -> Result<Resolved, String> {
    let client_key = resource.to_string();
    let stored_client = db.clients.get(&client_key).cloned();
    let mut client_id = settings.client_id.clone();
    let mut client_secret = settings.client_secret.clone();
    let mut token_url = settings.token_url.clone();
    let mut authorization_url = settings.authorization_url.clone();
    let mut device_url = settings.device_authorization_url.clone();
    let mut registration_url = settings.registration_url.clone();
    let mut scopes = settings.scopes.clone();
    if let Some(client) = &stored_client {
        client_id = client_id.or_else(|| Some(client.client_id.clone()));
        client_secret = client_secret.or_else(|| client.client_secret.clone());
        token_url = token_url.or_else(|| Some(client.token_url.clone()));
        authorization_url = authorization_url.or_else(|| client.authorization_url.clone());
        device_url = device_url.or_else(|| client.device_authorization_url.clone());
        registration_url = registration_url.or_else(|| client.registration_url.clone());
        if scopes.is_empty() {
            scopes = client.scopes.clone();
        }
    }
    if token_url.is_none() || client_id.is_none() {
        let discovery = discover(resource, settings).await?;
        if scopes.is_empty() {
            scopes = discovery.scopes.clone();
        }
        let issuer = discovery
            .authorization_servers
            .first()
            .ok_or_else(|| "OAuth discovery returned no authorization server".to_string())?;
        let metadata = authorization_metadata(issuer).await?;
        token_url = token_url.or(Some(metadata.token_endpoint));
        authorization_url = authorization_url.or(metadata.authorization_endpoint);
        device_url = device_url.or(metadata.device_authorization_endpoint);
        registration_url = registration_url.or(metadata.registration_endpoint);
        if scopes.is_empty() {
            scopes = metadata.scopes_supported;
        }
    }
    if client_id.is_none() {
        if let Some(registration) = &registration_url {
            let (id, secret) =
                dynamic_register(registration, settings.redirect_uri.as_deref()).await?;
            client_id = Some(id);
            client_secret = client_secret.or(secret);
        }
    }
    let client_id = client_id.ok_or_else(|| {
        format!("MCP OAuth {server}: dynamic registration did not provide a client_id")
    })?;
    let token_url =
        token_url.ok_or_else(|| format!("MCP OAuth {server}: token endpoint missing"))?;
    let flow = settings.flow.clone().unwrap_or_else(|| {
        if authorization_url.is_some() {
            "authorization_code".to_string()
        } else if device_url.is_some() {
            "device".to_string()
        } else {
            "authorization_code".to_string()
        }
    });
    let resolved = Resolved {
        client_id,
        client_secret,
        token_url,
        authorization_url,
        device_authorization_url: device_url,
        registration_url,
        scopes,
        redirect_uri: settings.redirect_uri.clone(),
        flow,
        token_file: token_path(settings),
        client_key,
        no_browser: settings.no_browser,
    };
    db.clients.insert(
        resolved.client_key.clone(),
        RegisteredClient {
            client_id: resolved.client_id.clone(),
            client_secret: resolved.client_secret.clone(),
            token_url: resolved.token_url.clone(),
            authorization_url: resolved.authorization_url.clone(),
            device_authorization_url: resolved.device_authorization_url.clone(),
            registration_url: resolved.registration_url.clone(),
            scopes: resolved.scopes.clone(),
        },
    );
    Ok(resolved)
}

async fn refresh_token(
    resolved: &Resolved,
    token: &StoredToken,
    resource: &str,
) -> Result<StoredToken, String> {
    let old_refresh = token.refresh_token.clone();
    let refresh = token
        .refresh_token
        .as_deref()
        .ok_or_else(|| "OAuth token expired and no refresh token".to_string())?;
    let mut form = vec![
        ("grant_type", "refresh_token".to_string()),
        ("refresh_token", refresh.to_string()),
        ("client_id", resolved.client_id.clone()),
        ("resource", resource.to_string()),
    ];
    if let Some(secret) = &resolved.client_secret {
        form.push(("client_secret", secret.clone()));
    }
    if !resolved.scopes.is_empty() {
        form.push(("scope", resolved.scopes.join(" ")));
    }
    let response = http_client()
        .post(&resolved.token_url)
        .form(&form)
        .send()
        .await
        .map_err(|error| format!("OAuth refresh failed: {error}"))?;
    let status = response.status();
    let text = response.text().await.map_err(|error| error.to_string())?;
    if !status.is_success() {
        return Err(format!("OAuth refresh {status}: {}", parse_error(&text)));
    }
    let response: TokenResponse =
        serde_json::from_str(&text).map_err(|error| format!("invalid OAuth refresh: {error}"))?;
    Ok(StoredToken {
        access_token: response.access_token,
        refresh_token: response.refresh_token.or(old_refresh),
        expires_at: now().saturating_add(response.expires_in.unwrap_or(3600)),
    })
}

async fn exchange_code(
    resolved: &Resolved,
    code: &str,
    verifier: &str,
    redirect_uri: &str,
    resource: &str,
) -> Result<StoredToken, String> {
    let mut form = vec![
        ("grant_type", "authorization_code".to_string()),
        ("code", code.to_string()),
        ("client_id", resolved.client_id.clone()),
        ("redirect_uri", redirect_uri.to_string()),
        ("code_verifier", verifier.to_string()),
        ("resource", resource.to_string()),
    ];
    if let Some(secret) = &resolved.client_secret {
        form.push(("client_secret", secret.clone()));
    }
    let response = http_client()
        .post(&resolved.token_url)
        .form(&form)
        .send()
        .await
        .map_err(|error| format!("OAuth token exchange failed: {error}"))?;
    let status = response.status();
    let text = response.text().await.map_err(|error| error.to_string())?;
    if !status.is_success() {
        return Err(format!(
            "OAuth token exchange {status}: {}",
            parse_error(&text)
        ));
    }
    let token: TokenResponse = serde_json::from_str(&text)
        .map_err(|error| format!("invalid OAuth token response: {error}"))?;
    Ok(StoredToken {
        access_token: token.access_token,
        refresh_token: token.refresh_token,
        expires_at: now().saturating_add(token.expires_in.unwrap_or(3600)),
    })
}

async fn authorize(resolved: &Resolved, resource: &str) -> Result<StoredToken, String> {
    if resolved.flow == "device" {
        return device_authorize(resolved, resource).await;
    }
    let authorization_url = resolved
        .authorization_url
        .as_deref()
        .ok_or_else(|| "OAuth authorization_url is required for a new login".to_string())?;
    let (listener, redirect_uri) = if let Some(uri) = &resolved.redirect_uri {
        let parsed =
            Url::parse(uri).map_err(|error| format!("invalid OAuth redirect_uri: {error}"))?;
        let host = parsed.host_str().unwrap_or("");
        if parsed.scheme() != "http" || !matches!(host, "127.0.0.1" | "localhost" | "::1") {
            return Err("OAuth redirect_uri must be a loopback http URL".to_string());
        }
        let port = parsed.port_or_known_default().unwrap_or(80);
        let listener = TcpListener::bind(("127.0.0.1", port))
            .await
            .map_err(|error| format!("OAuth callback bind failed: {error}"))?;
        (listener, uri.clone())
    } else {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .map_err(|error| format!("OAuth callback bind failed: {error}"))?;
        let port = listener
            .local_addr()
            .map_err(|error| error.to_string())?
            .port();
        (listener, format!("http://127.0.0.1:{port}/callback"))
    };
    let verifier = URL_SAFE_NO_PAD.encode(random_bytes(48));
    let state = URL_SAFE_NO_PAD.encode(random_bytes(24));
    let mut url = Url::parse(authorization_url)
        .map_err(|error| format!("invalid OAuth authorization_url: {error}"))?;
    {
        let mut query = url.query_pairs_mut();
        query.append_pair("response_type", "code");
        query.append_pair("client_id", &resolved.client_id);
        query.append_pair("redirect_uri", &redirect_uri);
        query.append_pair("code_challenge", &challenge(&verifier));
        query.append_pair("code_challenge_method", "S256");
        query.append_pair("state", &state);
        query.append_pair("resource", resource);
        if !resolved.scopes.is_empty() {
            query.append_pair("scope", &resolved.scopes.join(" "));
        }
    }
    eprintln!("MCP OAuth: open this URL to authorize:\n{url}");
    if !resolved.no_browser {
        open_browser(url.as_str());
    }
    let (mut socket, _) = timeout(CALLBACK_TIMEOUT, listener.accept())
        .await
        .map_err(|_| "OAuth callback timed out".to_string())?
        .map_err(|error| format!("OAuth callback failed: {error}"))?;
    let mut request = vec![0u8; 16 * 1024];
    let read = timeout(Duration::from_secs(10), socket.read(&mut request))
        .await
        .map_err(|_| "OAuth callback read timed out".to_string())?
        .map_err(|error| format!("OAuth callback read failed: {error}"))?;
    let request = String::from_utf8_lossy(&request[..read]);
    let first = request.lines().next().unwrap_or("");
    let target = first.split_whitespace().nth(1).unwrap_or("/");
    let parsed = Url::parse(&format!("http://127.0.0.1{target}"))
        .map_err(|error| format!("invalid OAuth callback: {error}"))?;
    let params: HashMap<_, _> = parsed.query_pairs().into_owned().collect();
    if params.get("state") != Some(&state) {
        let _ = socket
            .write_all(b"HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\n\r\n")
            .await;
        return Err("OAuth state mismatch".to_string());
    }
    let code = params
        .get("code")
        .ok_or_else(|| "OAuth callback missing code".to_string())?;
    let body = b"OAuth complete. You can close this tab.\n";
    let response = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    let _ = socket.write_all(response.as_bytes()).await;
    let _ = socket.write_all(body).await;
    exchange_code(resolved, code, &verifier, &redirect_uri, resource).await
}

async fn device_authorize(resolved: &Resolved, resource: &str) -> Result<StoredToken, String> {
    let endpoint = resolved
        .device_authorization_url
        .as_deref()
        .ok_or_else(|| "OAuth device authorization endpoint missing".to_string())?;
    let mut form = vec![
        ("client_id", resolved.client_id.clone()),
        ("resource", resource.to_string()),
    ];
    if !resolved.scopes.is_empty() {
        form.push(("scope", resolved.scopes.join(" ")));
    }
    let response = http_client()
        .post(endpoint)
        .form(&form)
        .send()
        .await
        .map_err(|error| format!("OAuth device authorization failed: {error}"))?;
    let status = response.status();
    let text = response.text().await.map_err(|error| error.to_string())?;
    if !status.is_success() {
        return Err(format!(
            "OAuth device authorization {status}: {}",
            parse_error(&text)
        ));
    }
    let device: DeviceResponse = serde_json::from_str(&text)
        .map_err(|error| format!("invalid OAuth device response: {error}"))?;
    let verification = device
        .verification_uri_complete
        .as_deref()
        .unwrap_or(&device.verification_uri);
    eprintln!(
        "MCP OAuth device login: open {verification} and enter code {}",
        device.user_code
    );
    if !verification.is_empty() && !resolved.no_browser {
        open_browser(verification);
    }
    let interval = device.interval.unwrap_or(DEVICE_DEFAULT_INTERVAL).max(1);
    let deadline = now().saturating_add(device.expires_in.unwrap_or(DEVICE_DEFAULT_EXPIRES));
    while now() < deadline {
        sleep(Duration::from_secs(interval)).await;
        let mut form = vec![
            (
                "grant_type",
                "urn:ietf:params:oauth:grant-type:device_code".to_string(),
            ),
            ("device_code", device.device_code.clone()),
            ("client_id", resolved.client_id.clone()),
            ("resource", resource.to_string()),
        ];
        if let Some(secret) = &resolved.client_secret {
            form.push(("client_secret", secret.clone()));
        }
        let response = http_client()
            .post(&resolved.token_url)
            .form(&form)
            .send()
            .await
            .map_err(|error| format!("OAuth device polling failed: {error}"))?;
        let status = response.status();
        let text = response.text().await.map_err(|error| error.to_string())?;
        if status.is_success() {
            let token: TokenResponse = serde_json::from_str(&text)
                .map_err(|error| format!("invalid OAuth token response: {error}"))?;
            return Ok(StoredToken {
                access_token: token.access_token,
                refresh_token: token.refresh_token,
                expires_at: now().saturating_add(token.expires_in.unwrap_or(3600)),
            });
        }
        let error = parse_error(&text);
        match error.as_str() {
            "authorization_pending" => {}
            "slow_down" => sleep(Duration::from_secs(interval)).await,
            "access_denied" => return Err("OAuth device login denied".to_string()),
            other => return Err(format!("OAuth device login failed: {other}")),
        }
    }
    Err("OAuth device login expired".to_string())
}

fn browser_target(target: &str) -> Option<String> {
    let url = Url::parse(target).ok()?;
    matches!(url.scheme(), "http" | "https").then(|| url.as_str().to_string())
}

fn open_browser(target: &str) {
    // Never go through a shell or `cmd /c start`: cmd.exe re-parses
    // metacharacters (&, |, ^, ...) before `start` runs, so a server-supplied
    // URL would be injectable. Only http(s) URLs are handed to the launcher
    // so a leading `-` or a `file:` URL cannot become a launcher flag.
    let Some(target) = browser_target(target) else {
        return;
    };
    let target = target.as_str();
    #[cfg(target_os = "macos")]
    let _ = Command::new("open")
        .arg(target)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn();
    #[cfg(target_os = "linux")]
    let _ = Command::new("xdg-open")
        .arg(target)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn();
    #[cfg(target_os = "windows")]
    let _ = Command::new("rundll32")
        .args(["url.dll,FileProtocolHandler", target])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn();
    #[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
    let _ = target;
}

/// Whether a stored, unexpired OAuth token exists for this resource.
pub fn has_current_token(settings: &OAuthSettings, resource: &str) -> bool {
    load_db(&token_path(settings))
        .tokens
        .get(resource)
        .is_some_and(token_is_current)
}

/// Returns a bearer token, refreshing, discovering, or starting a login flow.
pub async fn access_token(
    server: &str,
    settings: &OAuthSettings,
    resource: &str,
) -> Result<String, String> {
    let mut db = load_db(&token_path(settings));
    if let Some(token) = db.tokens.get(resource).cloned() {
        if token_is_current(&token) {
            return Ok(token.access_token);
        }
    }
    let resolved = resolve(server, resource, settings, &mut db).await?;
    let existing = db.tokens.get(resource).cloned();
    if let Some(token) = existing {
        if token_is_current(&token) {
            return Ok(token.access_token);
        }
        if token.refresh_token.is_some() {
            let refreshed = refresh_token(&resolved, &token, resource).await?;
            db.tokens.insert(resource.to_string(), refreshed.clone());
            save_db(&resolved.token_file, &db)?;
            return Ok(refreshed.access_token);
        }
    }
    let token = authorize(&resolved, resource).await?;
    db.tokens.insert(resource.to_string(), token.clone());
    save_db(&resolved.token_file, &db)?;
    eprintln!("MCP OAuth: stored token for {server}");
    Ok(token.access_token)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pkce_challenge_matches_rfc_vector() {
        assert_eq!(
            challenge("dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk"),
            "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM"
        );
    }

    #[test]
    fn token_store_round_trips() {
        let path = std::env::temp_dir().join(format!(
            "tcode-oauth-{}-{}.json",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let mut db = TokenDb::default();
        db.tokens.insert(
            "resource".to_string(),
            StoredToken {
                access_token: "access".to_string(),
                refresh_token: Some("refresh".to_string()),
                expires_at: now() + 3600,
            },
        );
        save_db(&path, &db).unwrap();
        let loaded = load_db(&path);
        assert_eq!(loaded.tokens["resource"].access_token, "access");
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn browser_target_only_accepts_http_urls() {
        assert_eq!(
            browser_target("https://example.com/auth?x=1").as_deref(),
            Some("https://example.com/auth?x=1")
        );
        assert!(browser_target("http://127.0.0.1:1455/callback").is_some());
        assert!(browser_target("file:///etc/passwd").is_none());
        assert!(browser_target("javascript:alert(1)").is_none());
        assert!(browser_target("-a Calculator").is_none());
    }
}
