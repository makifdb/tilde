//! Provider credential storage and resolution.
//!
//! Credentials live in `$XDG_CONFIG_HOME/tilde/auth.json` (falling back to
//! `~/.config/tilde/auth.json`) with mode 0600 and an owner-only directory,
//! or in the OS credential store when `auth_store` selects `keyring`/`auto`.
//! Environment variables take precedence over stored keys, and an optional
//! `api_key_helper` command can supply short-lived keys.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fmt;
use std::io::{Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::OnceLock;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

pub const AUTH_VERSION: u32 = 2;
pub const DEFAULT_ACCOUNT: &str = "default";
pub const AUTH_STORE_ENV: &str = "TILDE_AUTH_STORE";

/// Environment variables that hold built-in provider or web-search
/// credentials. Model-invoked child processes (bash, stdio MCP servers) must
/// not inherit them.
pub const CHILD_SCRUBBED_ENV_VARS: &[&str] = &[
    "DEEPSEEK_API_KEY",
    "OPENAI_API_KEY",
    "OPENROUTER_API_KEY",
    "OPENGATEWAY_API_KEY",
    "FLYROUTER_API_KEY",
    "OPENCODE_API_KEY",
    "FIREWORKS_API_KEY",
    "ANTHROPIC_API_KEY",
    "GEMINI_API_KEY",
    "TILDE_SEARCH_API_KEY",
];

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Where provider credentials are stored.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AuthStoreMode {
    /// Use the OS credential store when available; fall back to `auth.json`.
    Auto,
    /// Use `auth.json` (mode 0600) only.
    #[default]
    File,
    /// Use the OS credential store only; fail if it is unavailable.
    Keyring,
    /// Keep credentials in memory only for the current process.
    Ephemeral,
}

impl AuthStoreMode {
    pub fn parse(value: &str) -> Result<Self, String> {
        match value.trim().to_ascii_lowercase().as_str() {
            "auto" => Ok(Self::Auto),
            "file" => Ok(Self::File),
            "keyring" => Ok(Self::Keyring),
            "ephemeral" => Ok(Self::Ephemeral),
            other => Err(format!(
                "unknown auth_store {other:?}; use auto, file, keyring or ephemeral"
            )),
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::File => "file",
            Self::Keyring => "keyring",
            Self::Ephemeral => "ephemeral",
        }
    }
}

impl fmt::Display for AuthStoreMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.label())
    }
}

/// One stored credential. Tagged so future auth kinds (OAuth) can be added
/// without breaking existing files.
#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum StoredAuth {
    ApiKey { key: String, saved_at: u64 },
}

impl StoredAuth {
    pub fn api_key(&self) -> &str {
        match self {
            Self::ApiKey { key, .. } => key,
        }
    }

    pub fn saved_at(&self) -> u64 {
        match self {
            Self::ApiKey { saved_at, .. } => *saved_at,
        }
    }
}

impl fmt::Debug for StoredAuth {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ApiKey { saved_at, .. } => f
                .debug_struct("ApiKey")
                .field("key", &"[redacted]")
                .field("saved_at", saved_at)
                .finish(),
        }
    }
}

fn default_account_name() -> String {
    DEFAULT_ACCOUNT.to_string()
}

/// All saved accounts for one provider plus the active account label.
#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ProviderAccounts {
    #[serde(default = "default_account_name")]
    pub active: String,
    #[serde(default)]
    pub accounts: BTreeMap<String, StoredAuth>,
}

impl ProviderAccounts {
    pub fn active_auth(&self) -> Option<&StoredAuth> {
        self.accounts.get(&self.active)
    }

    pub fn active_key(&self) -> Option<&str> {
        self.active_auth()
            .map(StoredAuth::api_key)
            .filter(|key| !key.trim().is_empty())
    }

    pub fn labels(&self) -> Vec<&str> {
        self.accounts.keys().map(String::as_str).collect()
    }

    fn validate(&self, provider: &str) -> Result<(), String> {
        if self.accounts.is_empty() {
            return Err(format!("provider {provider:?} has no accounts"));
        }
        if !self.accounts.contains_key(&self.active) {
            return Err(format!(
                "provider {provider:?} active account {:?} is missing",
                self.active
            ));
        }
        Ok(())
    }
}

impl fmt::Debug for ProviderAccounts {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let labels: Vec<&str> = self.accounts.keys().map(String::as_str).collect();
        f.debug_struct("ProviderAccounts")
            .field("active", &self.active)
            .field("accounts", &labels)
            .finish()
    }
}

#[derive(Clone, Serialize, Deserialize)]
struct AuthFile {
    version: u32,
    providers: BTreeMap<String, ProviderAccounts>,
}

impl Default for AuthFile {
    fn default() -> Self {
        Self {
            version: AUTH_VERSION,
            providers: BTreeMap::new(),
        }
    }
}

impl fmt::Debug for AuthFile {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AuthFile")
            .field("version", &self.version)
            .field("providers", &self.providers)
            .finish()
    }
}

#[derive(Deserialize)]
struct LegacyAuthFile {
    providers: BTreeMap<String, StoredAuth>,
}

impl LegacyAuthFile {
    fn into_current(self) -> AuthFile {
        let mut providers = BTreeMap::new();
        for (provider, auth) in self.providers {
            let mut accounts = BTreeMap::new();
            accounts.insert(DEFAULT_ACCOUNT.to_string(), auth);
            providers.insert(
                provider,
                ProviderAccounts {
                    active: DEFAULT_ACCOUNT.to_string(),
                    accounts,
                },
            );
        }
        AuthFile {
            version: AUTH_VERSION,
            providers,
        }
    }
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

/// `$XDG_CONFIG_HOME/tilde`, or `~/.config/tilde`.
pub fn config_dir() -> Option<PathBuf> {
    let base =
        if let Some(base) = std::env::var_os("XDG_CONFIG_HOME").filter(|value| !value.is_empty()) {
            PathBuf::from(base)
        } else {
            let home = std::env::var_os("HOME")
                .or_else(|| std::env::var_os("USERPROFILE"))
                .filter(|value| !value.is_empty())?;
            PathBuf::from(home).join(".config")
        };
    Some(base.join("tilde"))
}

/// Project state directory: `<cwd>/.tilde`.
pub fn project_dir(cwd: &Path) -> PathBuf {
    cwd.join(".tilde")
}

/// Path of the provider credential file.
pub fn auth_file_path() -> Option<PathBuf> {
    config_dir().map(|dir| dir.join("auth.json"))
}

/// Reads `TILDE_AUTH_STORE` when set.
pub fn auth_store_mode_from_env() -> Result<Option<AuthStoreMode>, String> {
    match std::env::var(AUTH_STORE_ENV) {
        Ok(value) if !value.trim().is_empty() => AuthStoreMode::parse(&value).map(Some),
        _ => Ok(None),
    }
}

/// Parses a credential file, migrating the legacy v1 map schema on read.
fn parse_auth_file(bytes: &[u8]) -> Result<AuthFile, String> {
    let value: serde_json::Value = serde_json::from_slice(bytes)
        .map_err(|error| format!("invalid credential file (fix or remove it): {error}"))?;
    let version = value
        .get("version")
        .and_then(serde_json::Value::as_u64)
        .ok_or_else(|| "invalid credential file: missing version".to_string())?;
    let file = match version {
        1 => {
            let legacy: LegacyAuthFile = serde_json::from_value(value)
                .map_err(|error| format!("invalid credential file: {error}"))?;
            legacy.into_current()
        }
        2 => {
            let file: AuthFile = serde_json::from_value(value)
                .map_err(|error| format!("invalid credential file: {error}"))?;
            for (provider, accounts) in &file.providers {
                accounts.validate(provider)?;
            }
            file
        }
        other => {
            return Err(format!("unsupported credential file version {other}"));
        }
    };
    Ok(file)
}

const KEYRING_ACCOUNT_PREFIX: &str = "auth:";
const COMMAND_TIMEOUT: Duration = Duration::from_secs(10);
#[cfg(any(target_os = "macos", target_os = "linux"))]
const KEYRING_SERVICE: &str = "tilde";
#[cfg(any(target_os = "macos", target_os = "linux"))]
const KEYRING_TIMEOUT: Duration = Duration::from_secs(2);

trait KeyringBackend: Send + Sync {
    fn available(&self) -> bool;
    fn get(&self, account: &str) -> Result<Option<String>, String>;
    fn set(&self, account: &str, value: &str) -> Result<(), String>;
    fn delete(&self, account: &str) -> Result<(), String>;
}

struct UnsupportedKeyring;

impl KeyringBackend for UnsupportedKeyring {
    fn available(&self) -> bool {
        false
    }

    fn get(&self, _account: &str) -> Result<Option<String>, String> {
        Err("OS keyring is not supported on this platform".to_string())
    }

    fn set(&self, _account: &str, _value: &str) -> Result<(), String> {
        Err("OS keyring is not supported on this platform".to_string())
    }

    fn delete(&self, _account: &str) -> Result<(), String> {
        Err("OS keyring is not supported on this platform".to_string())
    }
}

struct SystemKeyring;

impl SystemKeyring {
    #[cfg(target_os = "macos")]
    fn security_command(args: &[&str], stdin: Option<&str>) -> Result<CommandOutput, String> {
        let mut command = Command::new("security");
        command.args(args);
        run_command_timeout(command, stdin.map(str::as_bytes), KEYRING_TIMEOUT)
    }

    #[cfg(target_os = "linux")]
    fn secret_tool_command(args: &[&str], stdin: Option<&str>) -> Result<CommandOutput, String> {
        let mut command = Command::new("secret-tool");
        command.args(args);
        run_command_timeout(command, stdin.map(str::as_bytes), KEYRING_TIMEOUT)
    }
}

#[cfg(target_os = "linux")]
fn secret_tool_installed() -> bool {
    let Some(paths) = std::env::var_os("PATH") else {
        return false;
    };
    std::env::split_paths(&paths).any(|dir| {
        let candidate = dir.join("secret-tool");
        candidate.is_file()
    })
}

#[cfg(target_os = "linux")]
fn is_wsl() -> bool {
    ["WSL_DISTRO_NAME", "WSLENV", "WSL_INTEROP"]
        .iter()
        .any(|name| std::env::var_os(name).is_some())
}

fn system_keyring_available() -> bool {
    #[cfg(target_os = "macos")]
    {
        match SystemKeyring::security_command(&["default-keychain"], None) {
            Ok(output) => {
                output.success && !String::from_utf8_lossy(&output.stdout).trim().is_empty()
            }
            Err(_) => false,
        }
    }
    #[cfg(target_os = "linux")]
    {
        !is_wsl() && secret_tool_installed()
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        false
    }
}

impl KeyringBackend for SystemKeyring {
    fn available(&self) -> bool {
        // Probing the OS store costs a subprocess on macOS; the answer cannot
        // change within one process.
        static AVAILABLE: OnceLock<bool> = OnceLock::new();
        *AVAILABLE.get_or_init(system_keyring_available)
    }

    fn get(&self, account: &str) -> Result<Option<String>, String> {
        #[cfg(target_os = "macos")]
        {
            let output = Self::security_command(
                &[
                    "find-generic-password",
                    "-s",
                    KEYRING_SERVICE,
                    "-a",
                    account,
                    "-w",
                ],
                None,
            )?;
            if output.success {
                return Ok(Some(
                    String::from_utf8_lossy(&output.stdout).trim().to_string(),
                ));
            }
            if output.status == Some(44) {
                return Ok(None);
            }
            Err(format!(
                "OS keyring read failed: {}",
                truncate_stderr(&output.stderr)
            ))
        }
        #[cfg(target_os = "linux")]
        {
            let output = Self::secret_tool_command(
                &["lookup", "service", KEYRING_SERVICE, "account", account],
                None,
            )?;
            if output.success {
                return Ok(Some(
                    String::from_utf8_lossy(&output.stdout).trim().to_string(),
                ));
            }
            if output.stderr.is_empty() {
                return Ok(None);
            }
            Err(format!(
                "OS keyring read failed: {}",
                truncate_stderr(&output.stderr)
            ))
        }
        #[cfg(not(any(target_os = "macos", target_os = "linux")))]
        {
            let _ = account;
            Err("OS keyring is not supported on this platform".to_string())
        }
    }

    fn set(&self, account: &str, value: &str) -> Result<(), String> {
        #[cfg(target_os = "macos")]
        {
            let output = Self::security_command(
                &[
                    "add-generic-password",
                    "-U",
                    "-s",
                    KEYRING_SERVICE,
                    "-a",
                    account,
                    "-w",
                    value,
                ],
                None,
            )?;
            if output.success {
                return Ok(());
            }
            Err(format!(
                "OS keyring write failed: {}",
                truncate_stderr(&output.stderr)
            ))
        }
        #[cfg(target_os = "linux")]
        {
            let output = Self::secret_tool_command(
                &[
                    "store",
                    "--label=tilde",
                    "service",
                    KEYRING_SERVICE,
                    "account",
                    account,
                ],
                Some(value),
            )?;
            if output.success {
                return Ok(());
            }
            Err(format!(
                "OS keyring write failed: {}",
                truncate_stderr(&output.stderr)
            ))
        }
        #[cfg(not(any(target_os = "macos", target_os = "linux")))]
        {
            let _ = (account, value);
            Err("OS keyring is not supported on this platform".to_string())
        }
    }

    fn delete(&self, account: &str) -> Result<(), String> {
        #[cfg(target_os = "macos")]
        {
            let output = Self::security_command(
                &[
                    "delete-generic-password",
                    "-s",
                    KEYRING_SERVICE,
                    "-a",
                    account,
                ],
                None,
            )?;
            if output.success || output.status == Some(44) {
                return Ok(());
            }
            Err(format!(
                "OS keyring delete failed: {}",
                truncate_stderr(&output.stderr)
            ))
        }
        #[cfg(target_os = "linux")]
        {
            let output = Self::secret_tool_command(
                &["clear", "service", KEYRING_SERVICE, "account", account],
                None,
            )?;
            if output.success || (output.status == Some(1) && output.stderr.is_empty()) {
                return Ok(());
            }
            Err(format!(
                "OS keyring delete failed: {}",
                truncate_stderr(&output.stderr)
            ))
        }
        #[cfg(not(any(target_os = "macos", target_os = "linux")))]
        {
            let _ = account;
            Err("OS keyring is not supported on this platform".to_string())
        }
    }
}

struct CommandOutput {
    status: Option<i32>,
    success: bool,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
}

fn truncate_stderr(stderr: &[u8]) -> String {
    let text = String::from_utf8_lossy(stderr);
    let trimmed = text.trim();
    if trimmed.is_empty() {
        "no error output".to_string()
    } else {
        trimmed.chars().take(240).collect()
    }
}

/// Runs a command with a bounded deadline and captured stdout/stderr.
fn run_command_timeout(
    mut command: Command,
    stdin_data: Option<&[u8]>,
    timeout: Duration,
) -> Result<CommandOutput, String> {
    command
        .stdin(if stdin_data.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = command.spawn().map_err(|error| {
        format!(
            "cannot run {}: {error}",
            command.get_program().to_string_lossy()
        )
    })?;
    if let Some(data) = stdin_data {
        if let Some(mut stdin) = child.stdin.take() {
            stdin
                .write_all(data)
                .map_err(|error| format!("cannot write command stdin: {error}"))?;
        }
    }
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let out_reader = std::thread::spawn(move || {
        let mut buffer = Vec::new();
        if let Some(mut handle) = stdout {
            let _ = handle.read_to_end(&mut buffer);
        }
        buffer
    });
    let err_reader = std::thread::spawn(move || {
        let mut buffer = Vec::new();
        if let Some(mut handle) = stderr {
            let _ = handle.read_to_end(&mut buffer);
        }
        buffer
    });
    let started = Instant::now();
    let mut timed_out = false;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) => {
                if started.elapsed() >= timeout {
                    let _ = child.kill();
                    let _ = child.wait();
                    timed_out = true;
                    break None;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(error) => {
                let _ = child.kill();
                let _ = child.wait();
                let _ = out_reader.join();
                let _ = err_reader.join();
                return Err(format!("cannot wait for command: {error}"));
            }
        }
    };
    let stdout = out_reader.join().unwrap_or_default();
    let stderr = err_reader.join().unwrap_or_default();
    if timed_out {
        return Err(format!("command timed out after {}s", timeout.as_secs()));
    }
    let status = status.expect("status present when not timed out");
    Ok(CommandOutput {
        status: status.code(),
        success: status.success(),
        stdout,
        stderr,
    })
}

fn validate_account_label(label: &str) -> Result<(), String> {
    if label.is_empty() || label.len() > 32 {
        return Err("account label must be 1-32 characters".to_string());
    }
    if !label
        .chars()
        .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '-'))
    {
        return Err("account label may only contain letters, digits, '.', '_' or '-'".to_string());
    }
    Ok(())
}

fn validate_api_key(key: &str) -> Result<String, String> {
    let key = key.trim();
    if key.is_empty() {
        return Err("API key is empty".to_string());
    }
    if key.chars().any(char::is_whitespace) {
        return Err("API key must not contain whitespace".to_string());
    }
    Ok(key.to_string())
}

/// Loaded credential store with a file/keyring/ephemeral backend.
pub struct CredentialStore {
    path: PathBuf,
    mode: AuthStoreMode,
    file: AuthFile,
    keyring: Box<dyn KeyringBackend>,
    keyring_available: bool,
}

impl fmt::Debug for CredentialStore {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CredentialStore")
            .field("path", &self.path)
            .field("mode", &self.mode)
            .field("keyring_available", &self.keyring_available)
            .field("providers", &self.file.providers.keys().collect::<Vec<_>>())
            .finish()
    }
}

impl CredentialStore {
    /// Loads the file at `path`; a missing file is an empty store. A malformed
    /// file is an error instead of being silently replaced.
    pub fn load(path: impl Into<PathBuf>) -> Result<Self, String> {
        let path = path.into();
        Self::open(path, AuthStoreMode::File, Box::new(UnsupportedKeyring))
    }

    pub fn load_default() -> Result<Self, String> {
        Self::load_default_with(AuthStoreMode::File)
    }

    /// Loads the default credential store using the selected backend.
    pub fn load_default_with(mode: AuthStoreMode) -> Result<Self, String> {
        let path = match mode {
            AuthStoreMode::Ephemeral => {
                auth_file_path().unwrap_or_else(|| PathBuf::from("<ephemeral>"))
            }
            _ => auth_file_path().ok_or_else(|| {
                "cannot determine config directory (set XDG_CONFIG_HOME or HOME)".to_string()
            })?,
        };
        Self::open(path, mode, Box::new(SystemKeyring))
    }

    fn open(
        path: PathBuf,
        mode: AuthStoreMode,
        keyring: Box<dyn KeyringBackend>,
    ) -> Result<Self, String> {
        let keyring_available = match mode {
            AuthStoreMode::Auto | AuthStoreMode::Keyring => keyring.available(),
            _ => false,
        };
        if mode == AuthStoreMode::Keyring && !keyring_available {
            return Err(
                "OS keyring is unavailable; install a keyring backend or set auth_store = \"file\""
                    .to_string(),
            );
        }
        let file = match mode {
            AuthStoreMode::Ephemeral => AuthFile::default(),
            AuthStoreMode::Keyring => AuthFile::default(),
            AuthStoreMode::File | AuthStoreMode::Auto => load_auth_file(&path)?,
        };
        Ok(Self {
            path,
            mode,
            file,
            keyring,
            keyring_available,
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn mode(&self) -> AuthStoreMode {
        self.mode
    }

    pub fn backend_label(&self) -> &'static str {
        match self.mode {
            AuthStoreMode::File => "file",
            AuthStoreMode::Ephemeral => "ephemeral",
            AuthStoreMode::Keyring => "keyring",
            AuthStoreMode::Auto => {
                if self.keyring_available {
                    "auto (keyring)"
                } else {
                    "auto (file fallback)"
                }
            }
        }
    }

    pub fn keyring_available(&self) -> bool {
        self.keyring_available
    }

    /// True when reads go through the OS credential store.
    fn uses_keyring(&self) -> bool {
        match self.mode {
            AuthStoreMode::Keyring => true,
            AuthStoreMode::Auto => self.keyring_available,
            AuthStoreMode::File | AuthStoreMode::Ephemeral => false,
        }
    }

    /// Returns the active account metadata for a provider.
    pub fn get(&self, provider: &str) -> Option<StoredAuth> {
        self.read_provider(provider)
            .ok()
            .flatten()
            .and_then(|accounts| accounts.active_auth().cloned())
    }

    pub fn get_api_key(&self, provider: &str) -> Option<String> {
        self.read_provider(provider)
            .ok()
            .flatten()
            .and_then(|accounts| accounts.active_key().map(str::to_string))
            .filter(|key| !key.trim().is_empty())
    }

    /// Returns the provider's saved accounts and active label.
    pub fn accounts(&self, provider: &str) -> Result<Option<ProviderAccounts>, String> {
        self.read_provider(provider)
    }

    /// Reads several providers at once. Keyring lookups run in parallel threads
    /// because each one is a separate OS subprocess; file reads stay inline.
    pub fn accounts_many(&self, providers: &[&str]) -> BTreeMap<String, Option<ProviderAccounts>> {
        if !self.uses_keyring() {
            return providers
                .iter()
                .map(|provider| {
                    (
                        (*provider).to_string(),
                        self.file.providers.get(*provider).cloned(),
                    )
                })
                .collect();
        }
        std::thread::scope(|scope| {
            let handles: Vec<_> = providers
                .iter()
                .map(|provider| {
                    scope.spawn(move || {
                        (
                            (*provider).to_string(),
                            self.read_provider(provider).unwrap_or(None),
                        )
                    })
                })
                .collect();
            handles
                .into_iter()
                .filter_map(|handle| handle.join().ok())
                .collect()
        })
    }

    /// Replaces the default account and makes it active.
    pub fn set_api_key(&mut self, provider: &str, key: &str) -> Result<(), String> {
        self.set_account_key(provider, DEFAULT_ACCOUNT, key, true)
    }

    /// Saves an API key under `label`; optionally activates it.
    pub fn set_account_key(
        &mut self,
        provider: &str,
        label: &str,
        key: &str,
        activate: bool,
    ) -> Result<(), String> {
        validate_account_label(label)?;
        let key = validate_api_key(key)?;
        let mut accounts = self
            .read_provider(provider)?
            .unwrap_or_else(|| ProviderAccounts {
                active: label.to_string(),
                accounts: BTreeMap::new(),
            });
        accounts.accounts.insert(
            label.to_string(),
            StoredAuth::ApiKey {
                key,
                saved_at: now(),
            },
        );
        if activate || accounts.active.is_empty() {
            accounts.active = label.to_string();
        }
        self.write_provider(provider, &accounts)
    }

    /// Switches the active account for `provider`.
    pub fn activate_account(&mut self, provider: &str, label: &str) -> Result<(), String> {
        validate_account_label(label)?;
        let mut accounts = self
            .read_provider(provider)?
            .ok_or_else(|| format!("no stored credentials for {provider}"))?;
        if !accounts.accounts.contains_key(label) {
            return Err(format!(
                "no account {label:?} for {provider}; saved: {}",
                accounts.labels().join(", ")
            ));
        }
        accounts.active = label.to_string();
        self.write_provider(provider, &accounts)
    }

    /// Removes one labeled account. Returns true when it existed.
    pub fn remove_account(&mut self, provider: &str, label: &str) -> Result<bool, String> {
        validate_account_label(label)?;
        let Some(mut accounts) = self.read_provider(provider)? else {
            return Ok(false);
        };
        if accounts.accounts.remove(label).is_none() {
            return Ok(false);
        }
        if accounts.accounts.is_empty() {
            let _ = self.delete_provider(provider)?;
            return Ok(true);
        }
        if accounts.active == label {
            if let Some(first) = accounts.accounts.keys().next().cloned() {
                accounts.active = first;
            }
        }
        self.write_provider(provider, &accounts)?;
        Ok(true)
    }

    /// Removes a stored credential (all accounts for the provider). Returns
    /// true when an entry existed.
    pub fn remove(&mut self, provider: &str) -> Result<bool, String> {
        self.delete_provider(provider)
    }

    fn keyring_account_key(provider: &str) -> String {
        format!("{KEYRING_ACCOUNT_PREFIX}{provider}")
    }

    fn read_provider(&self, provider: &str) -> Result<Option<ProviderAccounts>, String> {
        match self.mode {
            AuthStoreMode::File | AuthStoreMode::Ephemeral => {
                Ok(self.file.providers.get(provider).cloned())
            }
            AuthStoreMode::Keyring => self.read_keyring_provider(provider),
            AuthStoreMode::Auto => {
                if self.keyring_available {
                    match self.read_keyring_provider(provider) {
                        Ok(Some(accounts)) => return Ok(Some(accounts)),
                        Ok(None) => {}
                        Err(_) => {
                            // Auto mode keeps working from the file when the
                            // OS keyring is temporarily unavailable.
                        }
                    }
                }
                Ok(self.file.providers.get(provider).cloned())
            }
        }
    }

    fn read_keyring_provider(&self, provider: &str) -> Result<Option<ProviderAccounts>, String> {
        let key = Self::keyring_account_key(provider);
        let Some(value) = self.keyring.get(&key)? else {
            return Ok(None);
        };
        let accounts: ProviderAccounts = serde_json::from_str(&value).map_err(|error| {
            format!("invalid OS keyring credential payload for {provider}: {error}")
        })?;
        accounts.validate(provider)?;
        Ok(Some(accounts))
    }

    fn write_provider(
        &mut self,
        provider: &str,
        accounts: &ProviderAccounts,
    ) -> Result<(), String> {
        accounts.validate(provider)?;
        match self.mode {
            AuthStoreMode::File => self.write_file_provider(provider, Some(accounts.clone())),
            AuthStoreMode::Ephemeral => {
                self.file
                    .providers
                    .insert(provider.to_string(), accounts.clone());
                Ok(())
            }
            AuthStoreMode::Keyring => {
                let payload = serde_json::to_string(accounts).map_err(|error| error.to_string())?;
                self.keyring
                    .set(&Self::keyring_account_key(provider), &payload)
            }
            AuthStoreMode::Auto => {
                if self.keyring_available {
                    let payload =
                        serde_json::to_string(accounts).map_err(|error| error.to_string())?;
                    if self
                        .keyring
                        .set(&Self::keyring_account_key(provider), &payload)
                        .is_ok()
                    {
                        // Avoid resurrecting a stale key from auth.json if
                        // the keyring entry is later deleted.
                        return self.write_file_provider(provider, None);
                    }
                }
                self.write_file_provider(provider, Some(accounts.clone()))
            }
        }
    }

    fn write_file_provider(
        &mut self,
        provider: &str,
        accounts: Option<ProviderAccounts>,
    ) -> Result<(), String> {
        match accounts {
            Some(accounts) => {
                self.file.providers.insert(provider.to_string(), accounts);
            }
            None => {
                if self.file.providers.remove(provider).is_none() {
                    return Ok(());
                }
            }
        }
        if self.mode == AuthStoreMode::Ephemeral {
            return Ok(());
        }
        save_file(&self.path, &self.file)
    }

    fn delete_provider(&mut self, provider: &str) -> Result<bool, String> {
        let existed = self.read_provider(provider)?.is_some();
        match self.mode {
            AuthStoreMode::File | AuthStoreMode::Ephemeral => {
                if self.file.providers.remove(provider).is_some()
                    && self.mode == AuthStoreMode::File
                {
                    save_file(&self.path, &self.file)?;
                }
            }
            AuthStoreMode::Keyring => {
                self.keyring.delete(&Self::keyring_account_key(provider))?;
            }
            AuthStoreMode::Auto => {
                if self.keyring_available {
                    let _ = self.keyring.delete(&Self::keyring_account_key(provider));
                }
                if self.file.providers.remove(provider).is_some() {
                    save_file(&self.path, &self.file)?;
                }
            }
        }
        Ok(existed)
    }
}

fn load_auth_file(path: &Path) -> Result<AuthFile, String> {
    match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() => {
            return Err(format!(
                "refusing to use symlinked credential file {}",
                path.display()
            ));
        }
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(AuthFile::default());
        }
        Err(error) => {
            return Err(format!(
                "cannot inspect credential file {}: {error}",
                path.display()
            ));
        }
    }
    let bytes = std::fs::read(path)
        .map_err(|error| format!("cannot read credential file {}: {error}", path.display()))?;
    parse_auth_file(&bytes).map_err(|error| format!("{error} in {}", path.display()))
}

fn save_file(path: &Path, file: &AuthFile) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|error| {
            format!("cannot create credential dir {}: {error}", parent.display())
        })?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700));
        }
    }
    match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() => {
            return Err(format!(
                "refusing to overwrite symlinked credential file {}",
                path.display()
            ));
        }
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => {
            return Err(format!(
                "cannot inspect credential file {}: {error}",
                path.display()
            ));
        }
    }
    let mut bytes = serde_json::to_vec_pretty(file).map_err(|error| error.to_string())?;
    bytes.push(b'\n');
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("auth.json");
    let tmp = path.with_file_name(format!(
        ".{file_name}.tmp-{}-{}",
        std::process::id(),
        TEMP_COUNTER.fetch_add(1, Ordering::Relaxed)
    ));
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut handle = options.open(&tmp).map_err(|error| {
        format!(
            "cannot write credential temp file {}: {error}",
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
        return Err(format!("cannot write credential file: {error}"));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600));
    }
    if let Err(error) = std::fs::rename(&tmp, path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(format!(
            "cannot install credential file {}: {error}",
            path.display()
        ));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
    }
    Ok(())
}

/// Masks a key for display. Never returns the full key.
pub fn mask_key(key: &str) -> String {
    let chars: Vec<char> = key.chars().collect();
    if chars.len() >= 12 {
        let tail: String = chars[chars.len() - 4..].iter().collect();
        format!("••••{tail}")
    } else {
        "••••".to_string()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KeySource {
    Env(String),
    Helper,
    Stored,
}

#[derive(Clone, PartialEq, Eq)]
pub struct ResolvedKey {
    pub key: String,
    pub source: KeySource,
}

impl fmt::Debug for ResolvedKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ResolvedKey")
            .field("key", &"[redacted]")
            .field("source", &self.source)
            .finish()
    }
}

fn env_key(env_var: &str) -> Option<String> {
    if env_var.is_empty() {
        return None;
    }
    std::env::var(env_var)
        .ok()
        .filter(|value| !value.trim().is_empty())
}

fn run_api_key_helper(helper: &str, provider: &str, env_var: &str) -> Result<String, String> {
    let helper = helper.trim();
    if helper.is_empty() {
        return Err("api_key_helper is empty".to_string());
    }
    #[cfg(windows)]
    let mut command = {
        let mut command = Command::new("cmd");
        command.args(["/C", helper]);
        command
    };
    #[cfg(not(windows))]
    let mut command = {
        let mut command = Command::new("sh");
        command.args(["-c", helper]);
        command
    };
    command.env("TILDE_PROVIDER", provider);
    if !env_var.is_empty() {
        command.env("TILDE_API_KEY_ENV", env_var);
    }
    let output = run_command_timeout(command, None, COMMAND_TIMEOUT)
        .map_err(|error| format!("api_key_helper failed: {error}"))?;
    if !output.success {
        return Err(format!(
            "api_key_helper exited with status {}: {}",
            output
                .status
                .map(|code| code.to_string())
                .unwrap_or_else(|| "signal".to_string()),
            truncate_stderr(&output.stderr)
        ));
    }
    let text = String::from_utf8_lossy(&output.stdout);
    let key = validate_api_key(&text).map_err(|error| format!("api_key_helper: {error}"))?;
    Ok(key)
}

/// Resolves the effective key for `provider`: environment, then helper, then
/// the configured credential store.
pub fn resolve_api_key_configured(
    provider: &str,
    env_var: &str,
    mode: AuthStoreMode,
    helper: Option<&str>,
) -> Result<Option<ResolvedKey>, String> {
    if let Some(key) = env_key(env_var) {
        return Ok(Some(ResolvedKey {
            key,
            source: KeySource::Env(env_var.to_string()),
        }));
    }
    if let Some(helper) = helper.filter(|value| !value.trim().is_empty()) {
        let key = run_api_key_helper(helper, provider, env_var)?;
        return Ok(Some(ResolvedKey {
            key,
            source: KeySource::Helper,
        }));
    }
    let store = CredentialStore::load_default_with(mode)?;
    Ok(store.get_api_key(provider).map(|key| ResolvedKey {
        key,
        source: KeySource::Stored,
    }))
}

/// Resolves the effective key for `provider`: a non-empty environment variable
/// named `env_var` wins, then `auth.json`. `path` overrides the default file
/// location (used by tests); `None` disables the stored lookup.
pub fn resolve_api_key_at(
    provider: &str,
    env_var: &str,
    path: Option<&Path>,
) -> Result<Option<ResolvedKey>, String> {
    if let Some(key) = env_key(env_var) {
        return Ok(Some(ResolvedKey {
            key,
            source: KeySource::Env(env_var.to_string()),
        }));
    }
    let Some(path) = path else {
        return Ok(None);
    };
    let store = CredentialStore::load(path)?;
    Ok(store.get_api_key(provider).map(|key| ResolvedKey {
        key,
        source: KeySource::Stored,
    }))
}

/// Resolves the effective key for `provider` using the default auth file.
pub fn resolve_api_key(provider: &str, env_var: &str) -> Result<Option<ResolvedKey>, String> {
    resolve_api_key_configured(provider, env_var, AuthStoreMode::File, None)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    fn temp_dir(label: &str) -> PathBuf {
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let dir =
            std::env::temp_dir().join(format!("tilde-auth-{label}-{}-{stamp}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn project_dir_is_dot_tilde() {
        let cwd = temp_dir("project-dir");
        assert_eq!(project_dir(&cwd), cwd.join(".tilde"));
        std::fs::create_dir_all(cwd.join(".t-agent")).unwrap();
        assert_eq!(project_dir(&cwd), cwd.join(".tilde"));
        let _ = std::fs::remove_dir_all(cwd);
    }

    fn fake_store(path: &Path, mode: AuthStoreMode, keyring: FakeKeyring) -> CredentialStore {
        CredentialStore::open(path.to_path_buf(), mode, Box::new(keyring)).unwrap()
    }

    struct FakeKeyring {
        available: bool,
        fail_get: bool,
        items: Mutex<BTreeMap<String, String>>,
    }

    impl FakeKeyring {
        fn available() -> Self {
            Self {
                available: true,
                fail_get: false,
                items: Mutex::new(BTreeMap::new()),
            }
        }

        fn unavailable() -> Self {
            Self {
                available: false,
                fail_get: false,
                items: Mutex::new(BTreeMap::new()),
            }
        }
    }

    impl KeyringBackend for FakeKeyring {
        fn available(&self) -> bool {
            self.available
        }

        fn get(&self, account: &str) -> Result<Option<String>, String> {
            if self.fail_get {
                return Err("keyring unavailable".to_string());
            }
            Ok(self.items.lock().unwrap().get(account).cloned())
        }

        fn set(&self, account: &str, value: &str) -> Result<(), String> {
            self.items
                .lock()
                .unwrap()
                .insert(account.to_string(), value.to_string());
            Ok(())
        }

        fn delete(&self, account: &str) -> Result<(), String> {
            self.items.lock().unwrap().remove(account);
            Ok(())
        }
    }

    #[test]
    fn store_round_trips_and_tightens_permissions() {
        let dir = temp_dir("roundtrip");
        let path = dir.join("auth.json");
        let mut store = CredentialStore::load(&path).unwrap();
        store
            .set_api_key("deepseek", "sk-test-secret-123456")
            .unwrap();
        store.set_api_key("openai", "sk-openai-secret").unwrap();

        let loaded = CredentialStore::load(&path).unwrap();
        assert_eq!(
            loaded.get_api_key("deepseek").as_deref(),
            Some("sk-test-secret-123456")
        );
        assert_eq!(
            loaded.get_api_key("openai").as_deref(),
            Some("sk-openai-secret")
        );

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
            let dir_mode = std::fs::metadata(&dir).unwrap().permissions().mode() & 0o777;
            assert_eq!(dir_mode, 0o700);
        }

        let mut loaded = loaded;
        assert!(loaded.remove("openai").unwrap());
        assert!(!loaded.remove("openai").unwrap());
        let reloaded = CredentialStore::load(&path).unwrap();
        assert!(reloaded.get("openai").is_none());
        assert!(reloaded.get_api_key("deepseek").is_some());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn raw_json_uses_versioned_accounts_schema() {
        let dir = temp_dir("schema");
        let path = dir.join("auth.json");
        let mut store = CredentialStore::load(&path).unwrap();
        store
            .set_api_key("deepseek", "sk-test-secret-123456")
            .unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        let value: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(value["version"], 2);
        let provider = &value["providers"]["deepseek"];
        assert_eq!(provider["active"], "default");
        assert_eq!(provider["accounts"]["default"]["type"], "api_key");
        assert_eq!(
            provider["accounts"]["default"]["key"],
            "sk-test-secret-123456"
        );
        assert!(provider["accounts"]["default"]["saved_at"]
            .as_u64()
            .is_some());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn legacy_v1_file_is_migrated_on_read() {
        let dir = temp_dir("legacy");
        let path = dir.join("auth.json");
        std::fs::write(
            &path,
            br#"{"version":1,"providers":{"deepseek":{"type":"api_key","key":"sk-legacy-secret-1234","saved_at":5}}}"#,
        )
        .unwrap();
        let store = CredentialStore::load(&path).unwrap();
        assert_eq!(
            store.get_api_key("deepseek").as_deref(),
            Some("sk-legacy-secret-1234")
        );
        let accounts = store.accounts("deepseek").unwrap().unwrap();
        assert_eq!(accounts.active, "default");
        assert_eq!(accounts.labels(), ["default"]);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn corrupt_or_unsupported_file_is_an_error_not_reset() {
        let dir = temp_dir("corrupt");
        let path = dir.join("auth.json");
        std::fs::write(&path, b"{ not json").unwrap();
        assert!(CredentialStore::load(&path).is_err());
        assert_eq!(std::fs::read(&path).unwrap(), b"{ not json");

        std::fs::write(&path, br#"{"providers":{}}"#).unwrap();
        assert!(CredentialStore::load(&path).is_err());
        std::fs::write(&path, br#"{"version":2}"#).unwrap();
        assert!(CredentialStore::load(&path).is_err());
        std::fs::write(&path, br#"{"version":3,"providers":{}}"#).unwrap();
        let error = CredentialStore::load(&path).err().unwrap();
        assert!(error.contains("unsupported"), "{error}");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[cfg(unix)]
    #[test]
    fn refuses_symlink_credential_file() {
        let dir = temp_dir("symlink");
        let target = dir.join("target.json");
        std::fs::write(&target, b"{}").unwrap();
        let link = dir.join("auth.json");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        assert!(CredentialStore::load(&link).is_err());
        // A store constructed without loading must refuse to overwrite the link.
        let mut store = CredentialStore {
            path: link.clone(),
            mode: AuthStoreMode::File,
            file: AuthFile::default(),
            keyring: Box::new(FakeKeyring::unavailable()),
            keyring_available: false,
        };
        assert!(store
            .set_api_key("deepseek", "sk-test-secret-123456")
            .is_err());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn accounts_many_reads_every_provider_and_skips_keyring_for_file_stores() {
        let dir = temp_dir("accounts-many");
        let path = dir.join("auth.json");
        let mut store = CredentialStore::load(&path).unwrap();
        store
            .set_api_key("openai", "sk-openai-secret-123456")
            .unwrap();
        store
            .set_api_key("deepseek", "sk-deepseek-secret-1234")
            .unwrap();

        let loaded = store.accounts_many(&["openai", "deepseek", "gemini"]);
        assert_eq!(loaded.len(), 3);
        assert!(loaded["openai"].is_some());
        assert!(loaded["deepseek"].is_some());
        assert!(loaded["gemini"].is_none());

        let keyring = FakeKeyring::available();
        let mut keyring_store = fake_store(&path, AuthStoreMode::Keyring, keyring);
        keyring_store
            .set_api_key("openai", "sk-keyring-secret-1234")
            .unwrap();
        let loaded = keyring_store.accounts_many(&["openai", "gemini"]);
        assert_eq!(
            loaded["openai"]
                .as_ref()
                .and_then(|accounts| accounts.active_key()),
            Some("sk-keyring-secret-1234")
        );
        assert!(loaded["gemini"].is_none());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn accounts_can_be_added_switched_and_removed() {
        let dir = temp_dir("accounts");
        let path = dir.join("auth.json");
        let mut store = CredentialStore::load(&path).unwrap();
        store
            .set_account_key("openai", "work", "sk-work-secret-123456", true)
            .unwrap();
        store
            .set_account_key("openai", "personal", "sk-personal-secret-1234", false)
            .unwrap();
        assert_eq!(
            store.get_api_key("openai").as_deref(),
            Some("sk-work-secret-123456")
        );
        store.activate_account("openai", "personal").unwrap();
        assert_eq!(
            store.get_api_key("openai").as_deref(),
            Some("sk-personal-secret-1234")
        );
        assert!(store.remove_account("openai", "personal").unwrap());
        assert_eq!(
            store.get_api_key("openai").as_deref(),
            Some("sk-work-secret-123456")
        );
        assert!(!store.remove_account("openai", "missing").unwrap());
        assert!(store.remove_account("openai", "work").unwrap());
        assert!(store.get_api_key("openai").is_none());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn ephemeral_store_never_writes_a_file() {
        let dir = temp_dir("ephemeral");
        let path = dir.join("auth.json");
        let mut store = fake_store(&path, AuthStoreMode::Ephemeral, FakeKeyring::unavailable());
        store
            .set_api_key("deepseek", "sk-ephemeral-secret-123")
            .unwrap();
        assert_eq!(
            store.get_api_key("deepseek").as_deref(),
            Some("sk-ephemeral-secret-123")
        );
        assert!(!path.exists());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn auto_mode_prefers_keyring_and_falls_back_to_file() {
        let dir = temp_dir("auto");
        let path = dir.join("auth.json");
        // Seed a legacy file key so auto can fall back to it.
        let mut file_store = CredentialStore::load(&path).unwrap();
        file_store
            .set_api_key("deepseek", "sk-file-secret-123456")
            .unwrap();

        let keyring = FakeKeyring::available();
        let mut store = fake_store(&path, AuthStoreMode::Auto, keyring);
        assert!(store.keyring_available());
        assert_eq!(
            store.get_api_key("deepseek").as_deref(),
            Some("sk-file-secret-123456")
        );
        store
            .set_api_key("deepseek", "sk-keyring-secret-12345")
            .unwrap();
        assert_eq!(
            store.get_api_key("deepseek").as_deref(),
            Some("sk-keyring-secret-12345")
        );
        // The file copy was removed to prevent stale resurrection.
        let file_value: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert!(file_value["providers"].get("deepseek").is_none());
        let _ = std::fs::remove_dir_all(dir);

        let dir = temp_dir("auto-fallback");
        let path = dir.join("auth.json");
        let mut store = fake_store(&path, AuthStoreMode::Auto, FakeKeyring::unavailable());
        store
            .set_api_key("deepseek", "sk-file-secret-654321")
            .unwrap();
        assert!(path.exists());
        assert_eq!(
            store.get_api_key("deepseek").as_deref(),
            Some("sk-file-secret-654321")
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn auto_mode_reads_file_when_keyring_read_fails() {
        let dir = temp_dir("auto-read-fail");
        let path = dir.join("auth.json");
        let mut file_store = CredentialStore::load(&path).unwrap();
        file_store
            .set_api_key("deepseek", "sk-file-secret-111111")
            .unwrap();
        let mut keyring = FakeKeyring::available();
        keyring.fail_get = true;
        let store = fake_store(&path, AuthStoreMode::Auto, keyring);
        assert_eq!(
            store.get_api_key("deepseek").as_deref(),
            Some("sk-file-secret-111111")
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn keyring_mode_fails_when_unavailable() {
        let dir = temp_dir("keyring-unavailable");
        let path = dir.join("auth.json");
        let result = CredentialStore::open(
            path,
            AuthStoreMode::Keyring,
            Box::new(FakeKeyring::unavailable()),
        );
        assert!(result.is_err());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn resolve_prefers_env_then_store() {
        let dir = temp_dir("resolve");
        let path = dir.join("auth.json");
        let mut store = CredentialStore::load(&path).unwrap();
        store
            .set_api_key("deepseek", "sk-stored-secret-1234")
            .unwrap();

        let env_name = format!(
            "TILDE_AUTH_TEST_ENV_{}_{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        );
        std::env::remove_var(&env_name);
        let stored = resolve_api_key_at("deepseek", &env_name, Some(&path))
            .unwrap()
            .unwrap();
        assert_eq!(stored.key, "sk-stored-secret-1234");
        assert_eq!(stored.source, KeySource::Stored);

        std::env::set_var(&env_name, "sk-env-secret-567890");
        let from_env = resolve_api_key_at("deepseek", &env_name, Some(&path))
            .unwrap()
            .unwrap();
        assert_eq!(from_env.key, "sk-env-secret-567890");
        assert_eq!(from_env.source, KeySource::Env(env_name.clone()));

        std::env::set_var(&env_name, "   ");
        let blank_env = resolve_api_key_at("deepseek", &env_name, Some(&path))
            .unwrap()
            .unwrap();
        assert_eq!(blank_env.source, KeySource::Stored);
        std::env::remove_var(&env_name);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn helper_validation_and_env_precedence() {
        assert_eq!(
            validate_api_key("  sk-helper-secret-9999 \n").unwrap(),
            "sk-helper-secret-9999"
        );
        let error = validate_api_key("two tokens").unwrap_err();
        assert!(error.contains("whitespace"), "{error}");
        assert!(validate_api_key("   ").is_err());

        let env_name = format!(
            "TILDE_AUTH_HELPER_ENV_{}_{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        );
        std::env::set_var(&env_name, "sk-env-secret-111111");
        // The helper would run only after the env var; env must win first.
        let resolved =
            resolve_api_key_configured("deepseek", &env_name, AuthStoreMode::File, Some("exit 1"))
                .unwrap()
                .unwrap();
        assert_eq!(resolved.key, "sk-env-secret-111111");
        assert_eq!(resolved.source, KeySource::Env(env_name.clone()));
        std::env::remove_var(&env_name);
    }

    #[test]
    fn resolve_errors_on_corrupt_store() {
        let dir = temp_dir("resolve-corrupt");
        let path = dir.join("auth.json");
        std::fs::write(&path, b"{ broken").unwrap();
        assert!(resolve_api_key_at("deepseek", "", Some(&path)).is_err());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn mask_and_debug_never_reveal_the_key() {
        let key = "sk-test-secret-123456";
        let masked = mask_key(key);
        assert!(!masked.contains(key));
        assert_eq!(masked, "••••3456");
        assert_eq!(mask_key("short"), "••••");

        let entry = StoredAuth::ApiKey {
            key: key.to_string(),
            saved_at: 7,
        };
        let debug = format!("{entry:?}");
        assert!(!debug.contains(key), "{debug}");
        assert!(debug.contains("redacted"), "{debug}");
        let resolved = ResolvedKey {
            key: key.to_string(),
            source: KeySource::Stored,
        };
        assert!(!format!("{resolved:?}").contains(key));

        let mut accounts = BTreeMap::new();
        accounts.insert("default".to_string(), entry);
        let provider = ProviderAccounts {
            active: "default".to_string(),
            accounts,
        };
        let debug = format!("{provider:?}");
        assert!(!debug.contains(key), "{debug}");
    }
}
