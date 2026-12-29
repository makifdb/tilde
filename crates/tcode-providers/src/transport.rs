//! Shared HTTP transport for streaming providers.
//!
//! Every provider sends one JSON request, maps non-success statuses to typed
//! `ProviderError::Status` values (honoring `Retry-After`), applies the same
//! retry policy, and reads SSE chunks under the same idle timeout.

use std::time::Duration;
use tcode_core::util::truncate_chars;

use futures_util::stream::StreamExt;
use serde_json::Value;
use tcode_core::{ProviderError, RetryAfter};
use tokio_util::sync::CancellationToken;

use crate::retry::{parse_retry_after, wait_or_cancel, RetryPolicy};

/// Upper bound for connecting and receiving response headers.
pub(crate) const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);
/// No-byte window before a stream counts as stalled.
pub(crate) const STREAM_IDLE_TIMEOUT: Duration = Duration::from_secs(120);
const RETRY_AFTER_HEADER: &str = "retry-after";
const ERROR_MESSAGE_CHARS: usize = 4000;

pub(crate) fn build_client() -> Result<reqwest::Client, ProviderError> {
    reqwest::Client::builder()
        .user_agent(concat!("tcode/", env!("CARGO_PKG_VERSION")))
        .build()
        .map_err(|error| ProviderError::Http(error.to_string()))
}

/// Adds the stable session key as `header` when the provider configured one.
pub(crate) fn with_session_header(
    request: reqwest::RequestBuilder,
    header: Option<&'static str>,
    session_key: Option<&str>,
) -> reqwest::RequestBuilder {
    match (header, session_key) {
        (Some(header), Some(key)) if !key.trim().is_empty() => request.header(header, key),
        _ => request,
    }
}

/// Sends a streaming request, retrying transport failures and retryable HTTP
/// statuses according to `policy`. Cancellation interrupts both the attempt and
/// any wait between attempts.
pub(crate) async fn send_with_retry<F>(
    policy: &RetryPolicy,
    cancel: &CancellationToken,
    mut make_request: F,
) -> Result<reqwest::Response, ProviderError>
where
    F: FnMut() -> reqwest::RequestBuilder,
{
    let mut attempt = 0u32;
    loop {
        attempt += 1;
        let attempt_result = tokio::select! {
            _ = cancel.cancelled() => return Err(ProviderError::Cancelled),
            result = tokio::time::timeout(CONNECT_TIMEOUT, make_request().send()) => result,
        };
        let response = match attempt_result {
            Err(_) => {
                if attempt < policy.max_attempts && policy.retry_transport() {
                    wait_or_cancel(policy.wait_before(attempt, None), cancel).await?;
                    continue;
                }
                return Err(ProviderError::Idle(CONNECT_TIMEOUT));
            }
            Ok(Err(error)) => {
                if attempt < policy.max_attempts && policy.retry_transport() {
                    wait_or_cancel(policy.wait_before(attempt, None), cancel).await?;
                    continue;
                }
                return Err(ProviderError::Http(error.to_string()));
            }
            Ok(Ok(response)) => response,
        };

        if response.status().is_success() {
            return Ok(response);
        }

        let mut status = response.status().as_u16();
        let retry_after = response
            .headers()
            .get(RETRY_AFTER_HEADER)
            .and_then(|value| value.to_str().ok())
            .and_then(parse_retry_after)
            .and_then(RetryAfter::from_delay);
        let message = read_error_body(response).await;
        if status == 429 && is_budget_exceeded(&message) {
            // A spending limit does not clear on retry; report it as payment.
            status = 402;
        }
        let error = ProviderError::Status {
            status,
            message: truncate_chars(&extract_error_message(&message), ERROR_MESSAGE_CHARS),
            retry_after,
        };
        if attempt < policy.max_attempts && policy.retry_status(status) {
            let wait = policy.wait_before(attempt, retry_after.map(RetryAfter::remaining_delay));
            wait_or_cancel(wait, cancel).await?;
            continue;
        }
        return Err(error);
    }
}

/// Reads an error response body with a size cap and the connect timeout, so a
/// stalled or huge error body cannot hang the request or exhaust memory
/// (goose's `read_response_body_with_limit` and codex's bounded stream do the
/// same).
const ERROR_BODY_BYTES: usize = 64 * 1024;

async fn read_error_body(mut response: reqwest::Response) -> String {
    let mut body = Vec::new();
    let read = async {
        while let Some(chunk) = response.chunk().await.transpose() {
            let Ok(chunk) = chunk else { break };
            let room = ERROR_BODY_BYTES.saturating_sub(body.len());
            if room == 0 {
                break;
            }
            body.extend_from_slice(&chunk[..chunk.len().min(room)]);
            if body.len() >= ERROR_BODY_BYTES {
                break;
            }
        }
    };
    if tokio::time::timeout(CONNECT_TIMEOUT, read).await.is_err() {
        return String::new();
    }
    String::from_utf8_lossy(&body).into_owned()
}

/// Reads the next body chunk under the stream idle timeout and cancellation.
pub(crate) async fn next_chunk<S, T, E>(
    chunks: &mut S,
    cancel: &CancellationToken,
) -> Result<Option<T>, ProviderError>
where
    S: futures_util::Stream<Item = Result<T, E>> + Unpin,
    E: std::fmt::Display,
{
    let next = tokio::select! {
        _ = cancel.cancelled() => return Err(ProviderError::Cancelled),
        next = tokio::time::timeout(STREAM_IDLE_TIMEOUT, chunks.next()) => next,
    };
    let next = next.map_err(|_| ProviderError::Idle(STREAM_IDLE_TIMEOUT))?;
    match next {
        Some(chunk) => chunk
            .map(Some)
            .map_err(|error| ProviderError::Http(error.to_string())),
        None => Ok(None),
    }
}

fn is_budget_exceeded(body: &str) -> bool {
    serde_json::from_str::<Value>(body).is_ok_and(|value| {
        ["/error/code", "/error/type"]
            .iter()
            .any(|path| value.pointer(path).and_then(Value::as_str) == Some("budget_exceeded"))
    })
}

pub(crate) fn extract_error_message(body: &str) -> String {
    if let Ok(value) = serde_json::from_str::<Value>(body) {
        if let Some(message) = value
            .pointer("/error/message")
            .and_then(Value::as_str)
            .or_else(|| value.get("message").and_then(Value::as_str))
        {
            return message.to_string();
        }
    }
    body.trim().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::retry::RetryOn;
    use serde_json::json;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::time::Instant;

    fn policy(max_attempts: u32, base_ms: u64, max_ms: u64) -> RetryPolicy {
        RetryPolicy {
            max_attempts,
            base_delay: Duration::from_millis(base_ms),
            max_delay: Duration::from_millis(max_ms),
            retry_on: RetryOn::default(),
        }
    }

    fn write_response(
        socket: &mut std::net::TcpStream,
        status: &str,
        extra_headers: &str,
        body: &str,
    ) {
        let response = format!(
            "HTTP/1.1 {status}\r\n{extra_headers}Connection: close\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        );
        let _ = socket.write_all(response.as_bytes());
        let _ = socket.flush();
    }

    #[tokio::test]
    async fn retries_rate_limit_and_honors_retry_after_over_backoff() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (mut first, _) = listener.accept().unwrap();
            let mut buffer = [0u8; 8192];
            let _ = first.read(&mut buffer);
            write_response(
                &mut first,
                "429 Too Many Requests",
                "Retry-After: 0\r\n",
                r#"{"error":{"message":"slow down"}}"#,
            );
            drop(first);

            let (mut second, _) = listener.accept().unwrap();
            let _ = second.read(&mut buffer);
            write_response(&mut second, "200 OK", "", "ok");
        });

        let client = build_client().unwrap();
        let url = format!("http://{address}/v1/chat/completions");
        let started = Instant::now();
        let response =
            send_with_retry(&policy(3, 5_000, 10_000), &CancellationToken::new(), || {
                client.post(&url).json(&json!({"ping": true}))
            })
            .await
            .unwrap();
        let text = response.text().await.unwrap();
        server.join().unwrap();
        assert_eq!(text, "ok");
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "Retry-After: 0 should replace the 5s backoff"
        );
    }

    #[tokio::test]
    async fn retries_a_transport_failure_after_the_server_closes() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (mut first, _) = listener.accept().unwrap();
            let mut buffer = [0u8; 8192];
            let _ = first.read(&mut buffer);
            drop(first);

            let (mut second, _) = listener.accept().unwrap();
            let _ = second.read(&mut buffer);
            write_response(&mut second, "200 OK", "", "ok");
        });

        let client = build_client().unwrap();
        let url = format!("http://{address}/v1/responses");
        let response = send_with_retry(&policy(2, 1, 10), &CancellationToken::new(), || {
            client.post(&url).json(&json!({"ping": true}))
        })
        .await
        .unwrap();
        assert_eq!(response.text().await.unwrap(), "ok");
        server.join().unwrap();
    }

    #[tokio::test]
    async fn cancellation_interrupts_the_retry_wait() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (mut socket, _) = listener.accept().unwrap();
            let mut buffer = [0u8; 8192];
            let _ = socket.read(&mut buffer);
            write_response(
                &mut socket,
                "429 Too Many Requests",
                "",
                r#"{"error":{"message":"slow down"}}"#,
            );
        });

        let client = build_client().unwrap();
        let url = format!("http://{address}/v1/messages");
        let cancel = CancellationToken::new();
        let cancel_task = cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(50)).await;
            cancel_task.cancel();
        });
        let started = Instant::now();
        let error = send_with_retry(&policy(3, 5_000, 10_000), &cancel, || {
            client.post(&url).json(&json!({"ping": true}))
        })
        .await
        .expect_err("cancelled retry must fail");
        assert!(matches!(error, ProviderError::Cancelled));
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "cancel should abort the 5s retry wait"
        );
        server.join().unwrap();
    }

    #[tokio::test]
    async fn spending_limit_is_not_retried_as_a_rate_limit() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (mut socket, _) = listener.accept().unwrap();
            let mut buffer = [0u8; 8192];
            let _ = socket.read(&mut buffer);
            write_response(
                &mut socket,
                "429 Too Many Requests",
                "",
                r#"{"error":{"message":"limit reached","type":"budget_exceeded","code":"budget_exceeded"}}"#,
            );
        });

        let client = build_client().unwrap();
        let url = format!("http://{address}/v1/chat/completions");
        let error = send_with_retry(&policy(3, 1, 10), &CancellationToken::new(), || {
            client.post(&url).json(&json!({"ping": true}))
        })
        .await
        .expect_err("spending limit must fail");
        server.join().unwrap();
        assert_eq!(error.status(), Some(402));
        assert!(!error.is_retryable());
    }

    #[tokio::test]
    async fn maps_error_body_and_retry_after_into_status_error() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (mut socket, _) = listener.accept().unwrap();
            let mut buffer = [0u8; 8192];
            let _ = socket.read(&mut buffer);
            write_response(
                &mut socket,
                "429 Too Many Requests",
                "Retry-After: 2\r\n",
                r#"{"error":{"message":"rate limited"}}"#,
            );
        });

        let client = build_client().unwrap();
        let url = format!("http://{address}/v1/messages");
        let error = send_with_retry(&policy(1, 1, 10), &CancellationToken::new(), || {
            client.post(&url).json(&json!({"ping": true}))
        })
        .await
        .expect_err("429 must fail without retries");
        server.join().unwrap();
        assert_eq!(error.status(), Some(429));
        assert_eq!(error.to_string(), "provider returned 429: rate limited");
        let retry_after = error.retry_after().expect("Retry-After captured");
        assert!(
            retry_after > Duration::from_secs(1) && retry_after <= Duration::from_secs(2),
            "unexpected retry_after {retry_after:?}"
        );
    }
}
