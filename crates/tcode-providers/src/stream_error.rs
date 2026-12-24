use serde_json::Value;
use tcode_core::ProviderError;

/// Converts a provider's in-stream `error` object into a typed `ProviderError`.
///
/// Known error classes map to the equivalent HTTP status so retry decisions and
/// action hints behave the same as if the provider had answered with that
/// status. Unknown classes stay `Other` and are not retried.
pub(crate) fn from_stream_error(error: &Value, fallback: &str) -> ProviderError {
    let message = error
        .get("message")
        .and_then(Value::as_str)
        .or_else(|| error.as_str())
        .unwrap_or(fallback)
        .to_string();
    let status = error
        .get("code")
        .and_then(Value::as_u64)
        .and_then(|code| u16::try_from(code).ok())
        .filter(|code| (400..=599).contains(code))
        .or_else(|| {
            ["code", "type", "status"]
                .iter()
                .filter_map(|key| error.get(*key).and_then(Value::as_str))
                .find_map(stream_status)
        });
    match status {
        Some(status) => ProviderError::Status {
            status,
            message,
            retry_after: None,
        },
        None => ProviderError::Other(message),
    }
}

fn stream_status(kind: &str) -> Option<u16> {
    match kind.to_ascii_lowercase().as_str() {
        "rate_limit_exceeded" | "rate_limit_error" | "too_many_requests" | "resource_exhausted" => {
            Some(429)
        }
        "overloaded_error" | "overloaded" => Some(529),
        "api_error" | "server_error" | "internal_error" | "internal_server_error" | "internal" => {
            Some(500)
        }
        "service_unavailable" | "unavailable" => Some(503),
        "deadline_exceeded" => Some(504),
        "invalid_request_error" | "invalid_argument" => Some(400),
        "authentication_error" | "invalid_api_key" | "unauthenticated" => Some(401),
        "permission_error" | "permission_denied" => Some(403),
        "not_found_error" | "not_found" => Some(404),
        "insufficient_quota" | "budget_exceeded" => Some(402),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_known_error_classes_to_statuses() {
        let overloaded = from_stream_error(
            &serde_json::json!({
                "type": "overloaded_error",
                "message": "Overloaded"
            }),
            "fallback",
        );
        assert_eq!(overloaded.status(), Some(529));
        assert!(overloaded.is_retryable());

        let rate_limit = from_stream_error(
            &serde_json::json!({
                "type": "error",
                "code": "rate_limit_exceeded",
                "message": "slow down"
            }),
            "fallback",
        );
        assert_eq!(rate_limit.status(), Some(429));
        assert!(rate_limit.is_retryable());

        let unknown = from_stream_error(
            &serde_json::json!({
                "type": "error",
                "code": "something_new",
                "message": "bad schema"
            }),
            "fallback",
        );
        assert_eq!(unknown.status(), None);
        assert!(!unknown.is_retryable());
        assert!(unknown.to_string().contains("bad schema"));

        let string_error = from_stream_error(&Value::String("plain".into()), "fallback");
        assert!(string_error.to_string().contains("plain"));
    }
}
