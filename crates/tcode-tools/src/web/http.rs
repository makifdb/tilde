use reqwest::header::HeaderMap;
use std::time::Duration;
use tcode_core::util::truncate_bytes;
use tokio_util::sync::CancellationToken;

use crate::helpers::lossy;

pub(crate) enum ReadBodyError {
    Cancelled,
    Failed(String),
}

/// Streams a response body while enforcing a running byte budget. Reads at
/// most `limit + 1` bytes so callers can distinguish an exact-limit body from
/// a larger one without buffering the rest.
pub(crate) async fn read_body_capped(
    mut response: reqwest::Response,
    limit: usize,
    cancel: &CancellationToken,
    tool: &str,
) -> Result<(Vec<u8>, bool), ReadBodyError> {
    let cap = limit.saturating_add(1);
    let mut body = Vec::new();
    loop {
        if body.len() >= cap {
            break;
        }
        let next = tokio::select! {
            _ = cancel.cancelled() => return Err(ReadBodyError::Cancelled),
            next = response.chunk() => next.map_err(|error| {
                ReadBodyError::Failed(format!("{tool} response read failed: {error}"))
            })?,
        };
        let Some(chunk) = next else { break };
        let remaining = cap - body.len();
        body.extend_from_slice(&chunk[..chunk.len().min(remaining)]);
    }
    let exceeded = body.len() > limit;
    if exceeded {
        body.truncate(limit);
    }
    Ok((body, exceeded))
}

pub(crate) fn api_error_message(body: &str) -> String {
    if let Ok(value) = serde_json::from_str::<serde_json::Value>(body.trim()) {
        for key in ["error", "message", "detail"] {
            if let Some(field) = value.get(key) {
                if let Some(text) = field.as_str() {
                    return truncate_bytes(text, 240);
                }
                if let Some(text) = field.get("message").and_then(serde_json::Value::as_str) {
                    return truncate_bytes(text, 240);
                }
            }
        }
    }
    truncate_bytes(body.trim(), 240)
}

pub(crate) fn retry_after(headers: &HeaderMap) -> Option<Duration> {
    let value = headers
        .get(reqwest::header::RETRY_AFTER)?
        .to_str()
        .ok()?
        .trim();
    let seconds = value.parse::<f64>().ok()?;
    if !seconds.is_finite() || seconds < 0.0 {
        return None;
    }
    Some(Duration::from_secs_f64(seconds))
}

pub(crate) fn body_text(bytes: &[u8]) -> String {
    lossy(bytes)
}
