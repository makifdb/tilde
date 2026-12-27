use std::time::Duration;
use tokio_util::sync::CancellationToken;

use crate::web::http::{api_error_message, read_body_capped, retry_after, ReadBodyError};
use crate::web::types::SearchError;

pub(crate) const MAX_RESPONSE_BYTES: usize = 2 * 1024 * 1024;

/// Sends a provider request, enforces the per-provider timeout and byte cap,
/// and classifies non-success responses for chain fallback.
pub(crate) async fn send_request(
    request: reqwest::RequestBuilder,
    provider: &str,
    cancel: &CancellationToken,
    timeout: Duration,
) -> Result<String, SearchError> {
    let request = request.timeout(timeout).send();
    let response = tokio::select! {
        _ = cancel.cancelled() => return Err(SearchError::cancelled(provider)),
        response = request => response.map_err(|error| {
            if error.is_timeout() {
                SearchError::timeout(provider, format!("request timed out after {}s", timeout.as_secs()))
            } else {
                SearchError::bad_response(provider, format!("request failed: {error}"))
            }
        })?,
    };
    let status = response.status();
    let retry_after = retry_after(response.headers());
    let (bytes, exceeded) = read_body_capped(response, MAX_RESPONSE_BYTES, cancel, provider)
        .await
        .map_err(|error| match error {
            ReadBodyError::Cancelled => SearchError::cancelled(provider),
            ReadBodyError::Failed(message) => SearchError::bad_response(provider, message),
        })?;
    let text = crate::web::http::body_text(&bytes);
    if !status.is_success() {
        return Err(SearchError::from_http(
            provider,
            status.as_u16(),
            retry_after,
            api_error_message(&text),
        ));
    }
    if exceeded {
        return Err(SearchError::bad_response(
            provider,
            format!("response exceeded {MAX_RESPONSE_BYTES} bytes"),
        ));
    }
    Ok(text)
}
