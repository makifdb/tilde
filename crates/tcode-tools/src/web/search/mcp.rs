use serde_json::{json, Value};
use tokio_util::sync::CancellationToken;

use crate::web::search::http::send_request;
use crate::web::types::{SearchError, SearchQuery};

/// Calls a JSON-RPC MCP tool over HTTP and returns its `result` object.
/// Servers may answer with a plain JSON body or an SSE `data:` stream.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn call_tool(
    client: &reqwest::Client,
    url: &str,
    tool: &str,
    arguments: Value,
    headers: Vec<(String, String)>,
    provider: &str,
    query: &SearchQuery,
    cancel: &CancellationToken,
) -> Result<Value, SearchError> {
    let body = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "tools/call",
        "params": { "name": tool, "arguments": arguments },
    });
    let mut request = client
        .post(url)
        .header(
            reqwest::header::ACCEPT,
            "application/json, text/event-stream",
        )
        .header(reqwest::header::CONTENT_TYPE, "application/json");
    for (name, value) in headers {
        request = request.header(name, value);
    }
    let text = send_request(request.json(&body), provider, cancel, query.timeout).await?;
    let result = extract_result(&text).map_err(|message| {
        SearchError::bad_response(provider, format!("invalid MCP response: {message}"))
    })?;
    if result
        .get("isError")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        let message = result_text(&result).unwrap_or_else(|| format!("{tool} returned an error"));
        return Err(SearchError::bad_response(provider, message));
    }
    Ok(result)
}

pub(crate) fn result_text(result: &Value) -> Option<String> {
    let content = result.get("content")?.as_array()?;
    let parts: Vec<&str> = content
        .iter()
        .filter_map(|item| item.get("text").and_then(Value::as_str))
        .collect();
    (!parts.is_empty()).then(|| parts.join("\n"))
}

fn extract_result(body: &str) -> Result<Value, String> {
    if let Ok(value) = serde_json::from_str::<Value>(body.trim()) {
        if let Some(message) = rpc_message(&value) {
            return message;
        }
    }
    for line in body.lines() {
        let line = line.trim();
        let Some(data) = line.strip_prefix("data:") else {
            continue;
        };
        let Ok(value) = serde_json::from_str::<Value>(data.trim()) else {
            continue;
        };
        if let Some(message) = rpc_message(&value) {
            return message;
        }
    }
    Err("missing JSON-RPC result".to_string())
}

fn rpc_message(value: &Value) -> Option<Result<Value, String>> {
    if let Some(error) = value.get("error") {
        let message = error
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("MCP request failed");
        return Some(Err(message.to_string()));
    }
    value.get("result").cloned().map(Ok)
}
