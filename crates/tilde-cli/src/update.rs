//! Update checks and release metadata shared by `tilde update` and startup
//! notices.

use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

pub(crate) const NO_UPDATE_CHECK_ENV: &str = "TILDE_NO_UPDATE_CHECK";
const REPO_ENV: &str = "TILDE_REPO";
const DEFAULT_REPO: &str = "makifdb/tilde";
const CHECK_TTL_SECS: u64 = 24 * 60 * 60;
const USER_AGENT: &str = concat!("tilde/", env!("CARGO_PKG_VERSION"));

pub(crate) struct ReleaseAsset {
    pub(crate) name: String,
    pub(crate) url: String,
}

pub(crate) struct Release {
    pub(crate) version: String,
    pub(crate) assets: Vec<ReleaseAsset>,
}

impl Release {
    pub(crate) fn asset(&self, name: &str) -> Option<&ReleaseAsset> {
        self.assets.iter().find(|asset| asset.name == name)
    }
}

pub(crate) fn current_version() -> &'static str {
    env!("CARGO_PKG_VERSION")
}

pub(crate) fn repo() -> String {
    std::env::var(REPO_ENV)
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| DEFAULT_REPO.to_string())
}

fn parse_version(text: &str) -> Option<(u64, u64, u64)> {
    let core = text.trim().trim_start_matches('v');
    let core = core.split(['-', '+']).next()?;
    let mut parts = core.split('.');
    let major = parts.next()?.parse().ok()?;
    let minor = parts.next()?.parse().ok()?;
    let patch = parts.next().unwrap_or("0").parse().ok()?;
    if parts.next().is_some() {
        return None;
    }
    Some((major, minor, patch))
}

pub(crate) fn is_newer(latest: &str, current: &str) -> bool {
    match (parse_version(latest), parse_version(current)) {
        (Some(latest), Some(current)) => latest > current,
        _ => false,
    }
}

pub(crate) fn release_target() -> Option<&'static str> {
    if cfg!(all(target_os = "macos", target_arch = "aarch64")) {
        Some("aarch64-apple-darwin")
    } else if cfg!(all(target_os = "macos", target_arch = "x86_64")) {
        Some("x86_64-apple-darwin")
    } else if cfg!(all(target_os = "linux", target_arch = "x86_64")) {
        Some("x86_64-unknown-linux-gnu")
    } else if cfg!(all(target_os = "windows", target_arch = "x86_64")) {
        Some("x86_64-pc-windows-msvc")
    } else {
        None
    }
}

pub(crate) fn archive_name(version: &str, target: &str) -> String {
    let extension = if target.contains("windows") {
        "zip"
    } else {
        "tar.gz"
    };
    format!("tilde-{version}-{target}.{extension}")
}

pub(crate) fn http_client(timeout: Duration) -> Result<reqwest::Client, String> {
    reqwest::Client::builder()
        .timeout(timeout)
        .build()
        .map_err(|error| format!("http client: {error}"))
}

pub(crate) async fn fetch_latest(client: &reqwest::Client) -> Result<Release, String> {
    let url = format!("https://api.github.com/repos/{}/releases/latest", repo());
    let response = client
        .get(&url)
        .header("User-Agent", USER_AGENT)
        .header("Accept", "application/vnd.github+json")
        .send()
        .await
        .map_err(|error| format!("cannot reach GitHub releases: {error}"))?;
    if !response.status().is_success() {
        return Err(format!("GitHub releases returned {}", response.status()));
    }
    let body = response
        .text()
        .await
        .map_err(|error| format!("cannot read release response: {error}"))?;
    parse_release(&body)
}

pub(crate) fn parse_release(body: &str) -> Result<Release, String> {
    let value: serde_json::Value =
        serde_json::from_str(body).map_err(|error| format!("invalid release JSON: {error}"))?;
    let tag = value
        .get("tag_name")
        .and_then(serde_json::Value::as_str)
        .ok_or_else(|| "release has no tag_name".to_string())?;
    let version = tag.strip_prefix('v').unwrap_or(tag).to_string();
    let assets = value
        .get("assets")
        .and_then(serde_json::Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(|item| {
                    let name = item.get("name")?.as_str()?.to_string();
                    let url = item.get("browser_download_url")?.as_str()?.to_string();
                    Some(ReleaseAsset { name, url })
                })
                .collect()
        })
        .unwrap_or_default();
    Ok(Release { version, assets })
}

async fn download(client: &reqwest::Client, url: &str) -> Result<reqwest::Response, String> {
    let response = client
        .get(url)
        .header("User-Agent", USER_AGENT)
        .send()
        .await
        .map_err(|error| format!("download failed: {error}"))?;
    if !response.status().is_success() {
        return Err(format!("download returned {}", response.status()));
    }
    Ok(response)
}

pub(crate) async fn download_text(client: &reqwest::Client, url: &str) -> Result<String, String> {
    download(client, url)
        .await?
        .text()
        .await
        .map_err(|error| format!("cannot read download: {error}"))
}

pub(crate) async fn download_bytes(client: &reqwest::Client, url: &str) -> Result<Vec<u8>, String> {
    download(client, url)
        .await?
        .bytes()
        .await
        .map(|bytes| bytes.to_vec())
        .map_err(|error| format!("cannot read download: {error}"))
}

pub(crate) fn sha256_hex(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(bytes);
    let mut hex = String::with_capacity(digest.len() * 2);
    for byte in digest {
        hex.push_str(&format!("{byte:02x}"));
    }
    hex
}

/// Verifies downloaded bytes against a `sha256sum`-style line (`<hex>  <file>`).
pub(crate) fn verify_sha256(bytes: &[u8], checksum: &str) -> Result<(), String> {
    let expected = checksum
        .split_whitespace()
        .next()
        .unwrap_or("")
        .to_ascii_lowercase();
    if expected.is_empty() {
        return Err("checksum file is empty".to_string());
    }
    let actual = sha256_hex(bytes);
    if actual != expected {
        return Err(format!(
            "checksum mismatch: expected {expected}, got {actual}"
        ));
    }
    Ok(())
}

fn state_base() -> Option<PathBuf> {
    if let Some(base) = std::env::var_os("XDG_STATE_HOME").filter(|value| !value.is_empty()) {
        return Some(PathBuf::from(base));
    }
    let home = std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .filter(|value| !value.is_empty())?;
    Some(PathBuf::from(home).join(".local").join("state"))
}

pub(crate) fn cache_path_in(base: &Path) -> PathBuf {
    base.join("tilde").join("update-check.json")
}

fn cache_path() -> Option<PathBuf> {
    state_base().map(|base| cache_path_in(&base))
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0)
}

fn read_cache(path: &Path) -> Option<(String, u64)> {
    let text = std::fs::read_to_string(path).ok()?;
    let value: serde_json::Value = serde_json::from_str(&text).ok()?;
    let latest = value.get("latest")?.as_str()?.to_string();
    let checked_at = value.get("checked_at")?.as_u64()?;
    Some((latest, checked_at))
}

pub(crate) fn cache_is_stale(path: &Path, now: u64) -> bool {
    match read_cache(path) {
        Some((_, checked_at)) => now.saturating_sub(checked_at) >= CHECK_TTL_SECS,
        None => true,
    }
}

fn write_cache(path: &Path, latest: &str) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|error| format!("{}: {error}", parent.display()))?;
    }
    let body = serde_json::json!({ "latest": latest, "checked_at": unix_now() });
    let body = serde_json::to_string(&body).map_err(|error| error.to_string())?;
    std::fs::write(path, body).map_err(|error| format!("{}: {error}", path.display()))
}

pub(crate) fn update_check_enabled() -> bool {
    std::env::var_os(NO_UPDATE_CHECK_ENV).is_none()
}

/// One-line notice when the cached release check found a newer version.
pub(crate) fn notice_from_cache() -> Option<String> {
    if !update_check_enabled() {
        return None;
    }
    let path = cache_path()?;
    let (latest, _) = read_cache(&path)?;
    if is_newer(&latest, current_version()) {
        Some(format!(
            "tilde {latest} is available ({} installed); run `tilde update` or `/update` in the TUI",
            current_version()
        ))
    } else {
        None
    }
}

/// Records the latest release version in the cache after a successful check.
pub(crate) fn record_checked_version(latest: &str) {
    if !update_check_enabled() {
        return;
    }
    if let Some(path) = cache_path() {
        let _ = write_cache(&path, latest);
    }
}

/// Fetches the latest release when the cache is missing or older than a day.
/// Errors are logged and ignored: update checks never disrupt a run.
pub(crate) async fn refresh_cache_if_stale() {
    if !update_check_enabled() {
        return;
    }
    let Some(path) = cache_path() else {
        return;
    };
    if !cache_is_stale(&path, unix_now()) {
        return;
    }
    let Ok(client) = http_client(Duration::from_secs(10)) else {
        return;
    };
    match fetch_latest(&client).await {
        Ok(release) => {
            if let Err(error) = write_cache(&path, &release.version) {
                tilde_core::logging::debug(
                    "update",
                    "cannot write update cache",
                    serde_json::json!({ "error": error }),
                );
            }
        }
        Err(error) => {
            tilde_core::logging::debug(
                "update",
                "update check failed",
                serde_json::json!({ "error": error }),
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn version_comparison_handles_tags_and_parts() {
        assert!(is_newer("0.2.0", "0.1.0"));
        assert!(is_newer("v0.2.0", "0.1.9"));
        assert!(is_newer("0.1.10", "0.1.9"));
        assert!(is_newer("1.0", "0.9.9"));
        assert!(!is_newer("0.1.0", "0.1.0"));
        assert!(!is_newer("0.1.0", "0.2.0"));
        assert!(!is_newer("not-a-version", "0.1.0"));
        assert!(!is_newer("0.2.0", "garbage"));
    }

    #[test]
    fn archive_names_follow_the_platform() {
        assert_eq!(
            archive_name("0.2.0", "aarch64-apple-darwin"),
            "tilde-0.2.0-aarch64-apple-darwin.tar.gz"
        );
        assert_eq!(
            archive_name("0.2.0", "x86_64-unknown-linux-gnu"),
            "tilde-0.2.0-x86_64-unknown-linux-gnu.tar.gz"
        );
        assert_eq!(
            archive_name("0.2.0", "x86_64-pc-windows-msvc"),
            "tilde-0.2.0-x86_64-pc-windows-msvc.zip"
        );
    }

    #[test]
    fn release_json_is_parsed_with_assets() {
        let body = r#"{
            "tag_name": "v0.2.0",
            "assets": [
                {"name": "tilde-0.2.0-x86_64-unknown-linux-gnu.tar.gz", "browser_download_url": "https://example.test/a.tar.gz"},
                {"name": "tilde-0.2.0-x86_64-unknown-linux-gnu.tar.gz.sha256", "browser_download_url": "https://example.test/a.sha256"}
            ]
        }"#;
        let release = parse_release(body).unwrap();
        assert_eq!(release.version, "0.2.0");
        assert_eq!(release.assets.len(), 2);
        assert_eq!(
            release
                .asset("tilde-0.2.0-x86_64-unknown-linux-gnu.tar.gz.sha256")
                .unwrap()
                .url,
            "https://example.test/a.sha256"
        );
        assert!(release.asset("missing").is_none());
        assert!(parse_release("{}").is_err());
    }

    #[test]
    fn checksum_verification_accepts_sha256sum_output() {
        let bytes = b"hello";
        let line = format!("{}  tilde-0.2.0.tar.gz\n", sha256_hex(bytes));
        verify_sha256(bytes, &line).unwrap();
        assert!(verify_sha256(b"other", &line).is_err());
        assert!(verify_sha256(bytes, "").is_err());
    }

    #[test]
    fn cache_roundtrip_and_staleness() {
        let dir =
            std::env::temp_dir().join(format!("tilde-update-cache-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = cache_path_in(&dir);
        assert!(cache_is_stale(&path, unix_now()));
        write_cache(&path, "0.9.0").unwrap();
        assert!(!cache_is_stale(&path, unix_now()));
        assert_eq!(read_cache(&path).unwrap().0, "0.9.0");
        std::fs::write(&path, r#"{"latest":"0.9.0","checked_at":1}"#).unwrap();
        assert!(cache_is_stale(&path, CHECK_TTL_SECS + 2));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
