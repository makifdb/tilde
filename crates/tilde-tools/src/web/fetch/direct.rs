use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::time::Duration;
use tilde_core::ToolError;
use tokio_util::sync::CancellationToken;
use url::Url;

use crate::helpers::lossy;
use crate::web::format::strip_html;
use crate::web::http::{api_error_message, read_body_capped, ReadBodyError};

pub(crate) const MAX_PAGE_BYTES: usize = 2 * 1024 * 1024;
pub(crate) const MAX_URL_CHARS: usize = 8192;
const MAX_REDIRECTS: usize = 10;

pub(crate) fn validate_url(raw: &str) -> Result<Url, ToolError> {
    if raw.is_empty() {
        return Err(ToolError::Message("url must not be empty".to_string()));
    }
    if raw.chars().count() > MAX_URL_CHARS {
        return Err(ToolError::Message(format!(
            "url must be at most {MAX_URL_CHARS} characters"
        )));
    }
    let parsed =
        Url::parse(raw).map_err(|error| ToolError::Message(format!("invalid url: {error}")))?;
    validate_parsed_url(&parsed)?;
    Ok(parsed)
}

pub(crate) fn validate_parsed_url(parsed: &Url) -> Result<(), ToolError> {
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err(ToolError::Message("url must use http or https".to_string()));
    }
    if parsed.host_str().is_none() {
        return Err(ToolError::Message("url must include a host".to_string()));
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err(ToolError::Message(
            "url must not contain a username or password".to_string(),
        ));
    }
    Ok(())
}

pub(crate) fn next_redirect_url(current: &Url, location: &str) -> Result<Url, ToolError> {
    let mut next = current
        .join(location.trim())
        .map_err(|error| ToolError::Message(format!("invalid redirect location: {error}")))?;
    validate_parsed_url(&next)?;
    if next.as_str().chars().count() > MAX_URL_CHARS {
        return Err(ToolError::Message(format!(
            "redirect url must be at most {MAX_URL_CHARS} characters"
        )));
    }
    next.set_fragment(None);
    Ok(next)
}

pub(crate) fn is_blocked_v4(ip: Ipv4Addr) -> bool {
    let [a, b, c, _] = ip.octets();
    ip.is_private()
        || ip.is_loopback()
        || ip.is_link_local()
        || ip.is_broadcast()
        || ip.is_documentation()
        || ip.is_multicast()
        || ip.is_unspecified()
        || a == 0
        || (a == 100 && (b & 0xc0) == 64)
        || (a == 192 && b == 0 && c == 0)
        || (a == 198 && (b & 0xfe) == 18)
        || a >= 240
}

pub(crate) fn is_blocked_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => is_blocked_v4(ip),
        IpAddr::V6(ip) => is_blocked_v6(ip),
    }
}

pub(crate) fn is_blocked_v6(ip: Ipv6Addr) -> bool {
    if let Some(mapped) = ip.to_ipv4_mapped() {
        return is_blocked_v4(mapped);
    }
    let segments = ip.segments();
    ip.is_loopback()
        || ip.is_unspecified()
        || ip.is_multicast()
        || (segments[0] & 0xffc0) == 0xfe80
        || (segments[0] & 0xfe00) == 0xfc00
        || (segments[0] == 0x2001 && segments[1] == 0x0db8)
        || (segments[0] == 0x0100 && segments[1] == 0 && segments[2] == 0 && segments[3] == 0)
}

/// Resolves the URL host and rejects private, loopback, link-local and other
/// reserved destinations before any connection is made. The returned address is
/// pinned on the HTTP client so a second DNS answer cannot redirect the
/// connection.
pub(crate) async fn resolve_public_target(
    url: &Url,
    allow_private: bool,
) -> Result<(String, SocketAddr), ToolError> {
    let host = url
        .host_str()
        .ok_or_else(|| ToolError::Message("url must include a host".to_string()))?
        .to_string();
    let lookup = host.trim_start_matches('[').trim_end_matches(']');
    let port = url
        .port_or_known_default()
        .ok_or_else(|| ToolError::Message("url must include a port".to_string()))?;
    let addresses = if let Ok(ip) = lookup.parse::<IpAddr>() {
        vec![SocketAddr::new(ip, port)]
    } else {
        let lookup_host = lookup.to_string();
        tokio::task::spawn_blocking(move || {
            use std::net::ToSocketAddrs;
            (lookup_host.as_str(), port)
                .to_socket_addrs()
                .map(|iter| iter.collect::<Vec<SocketAddr>>())
        })
        .await
        .map_err(|error| ToolError::Message(format!("dns lookup failed: {error}")))?
        .map_err(|error| ToolError::Message(format!("cannot resolve {host}: {error}")))?
    };
    if addresses.is_empty() {
        return Err(ToolError::Message(format!(
            "cannot resolve {host}: no addresses"
        )));
    }
    if !allow_private {
        if let Some(blocked) = addresses.iter().find(|address| is_blocked_ip(address.ip())) {
            return Err(ToolError::Message(format!(
                "webfetch refused: {host} resolves to a private or reserved address ({})",
                blocked.ip()
            )));
        }
    }
    Ok((host, addresses[0]))
}

fn read_error(error: ReadBodyError) -> ToolError {
    match error {
        ReadBodyError::Cancelled => ToolError::Message("cancelled".to_string()),
        ReadBodyError::Failed(message) => ToolError::Message(message),
    }
}

pub(crate) async fn direct_fetch(
    parsed: &Url,
    cancel: &CancellationToken,
    allow_private: bool,
    timeout: Duration,
) -> Result<(String, String), ToolError> {
    let mut current = parsed.clone();
    for redirects in 0..=MAX_REDIRECTS {
        let (host, target) = resolve_public_target(&current, allow_private).await?;
        let mut builder = reqwest::Client::builder()
            .user_agent(concat!("tilde/", env!("CARGO_PKG_VERSION")))
            .timeout(timeout)
            .redirect(reqwest::redirect::Policy::none());
        if host
            .trim_start_matches('[')
            .trim_end_matches(']')
            .parse::<IpAddr>()
            .is_err()
        {
            builder = builder.resolve(&host, target);
        }
        let client = builder
            .build()
            .map_err(|error| ToolError::Message(format!("cannot build HTTP client: {error}")))?;
        let request = client
            .get(current.clone())
            .header(
                reqwest::header::ACCEPT,
                "text/markdown;q=1.0, text/plain;q=0.9, text/html;q=0.8, */*;q=0.1",
            )
            .send();
        let response = tokio::select! {
            _ = cancel.cancelled() => return Err(ToolError::Message("cancelled".to_string())),
            response = request => response.map_err(|error| {
                ToolError::Message(format!("webfetch request failed: {error}"))
            })?,
        };
        let status = response.status();
        if matches!(status.as_u16(), 301 | 302 | 303 | 307 | 308) {
            if redirects == MAX_REDIRECTS {
                return Err(ToolError::Message(format!(
                    "webfetch refused: too many redirects (more than {MAX_REDIRECTS})"
                )));
            }
            let location = response
                .headers()
                .get(reqwest::header::LOCATION)
                .and_then(|value| value.to_str().ok())
                .ok_or_else(|| {
                    ToolError::Message(format!(
                        "webfetch redirect HTTP {} without a Location header",
                        status.as_u16()
                    ))
                })?;
            current = next_redirect_url(&current, location)?;
            continue;
        }
        let content_type = response
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .unwrap_or("")
            .to_ascii_lowercase();
        if !status.is_success() {
            let (bytes, _) = read_body_capped(response, 2048, cancel, "webfetch")
                .await
                .map_err(read_error)?;
            return Err(ToolError::Message(format!(
                "webfetch returned HTTP {}: {}",
                status.as_u16(),
                api_error_message(&lossy(&bytes))
            )));
        }
        let is_html =
            content_type.contains("text/html") || content_type.contains("application/xhtml");
        let is_text = content_type.is_empty()
            || content_type.starts_with("text/")
            || content_type.contains("json")
            || content_type.contains("xml")
            || content_type.contains("javascript");
        if !is_html && !is_text {
            return Err(ToolError::Message(format!(
                "unsupported content type: {}",
                if content_type.is_empty() {
                    "unknown"
                } else {
                    content_type.as_str()
                }
            )));
        }
        let (bytes, truncated) = read_body_capped(response, MAX_PAGE_BYTES, cancel, "webfetch")
            .await
            .map_err(read_error)?;
        let text = lossy(&bytes);
        let (title, content) = if is_html {
            strip_html(&text)
        } else {
            (String::new(), text)
        };
        let mut content = content.trim().to_string();
        if truncated {
            content.push_str("\n… [page truncated at 2 MiB]");
        }
        return Ok((title, content));
    }
    Err(ToolError::Message(format!(
        "webfetch refused: too many redirects (more than {MAX_REDIRECTS})"
    )))
}
