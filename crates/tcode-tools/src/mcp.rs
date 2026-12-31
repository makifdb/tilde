use crate::oauth::{self, OAuthSettings};
use crate::sandbox::Sandbox;
use async_trait::async_trait;
use base64::Engine as _;
use reqwest::header::{HeaderName, HeaderValue, ACCEPT, CONTENT_TYPE};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};
use tcode_core::util::sha256_hex;
use tcode_core::{
    AttachmentBlock, RiskLevel, Tool, ToolContext, ToolError, ToolOutput, ToolRegistry, ToolReview,
    ToolTier,
};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tokio::sync::Mutex;
use tokio::time::{timeout, Duration};
use tokio_util::sync::CancellationToken;

const INIT_TIMEOUT: Duration = Duration::from_secs(15);
const CALL_TIMEOUT: Duration = Duration::from_secs(60);
const PROTOCOL_VERSION: &str = "2024-11-05";
/// Maximum bytes accepted for one JSON-RPC line from a stdio server.
const MAX_MCP_STDIO_LINE_BYTES: usize = 8 * 1024 * 1024;
/// Maximum HTTP response body accepted from a remote MCP server.
const MAX_MCP_HTTP_BODY_BYTES: usize = 8 * 1024 * 1024;
/// Upper bound on `tools/list` cursor pagination.
const MAX_MCP_TOOL_PAGES: usize = 100;

/// Rejects non-loopback plain HTTP and URLs with credentials. Loopback HTTP is
/// allowed because local MCP servers commonly use it.
fn validate_mcp_http_url(name: &str, url: &str) -> Result<(), String> {
    let parsed = reqwest::Url::parse(url)
        .map_err(|error| format!("mcp server {name}: invalid url: {error}"))?;
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err(format!(
            "mcp server {name}: url must not embed credentials; use headers or oauth"
        ));
    }
    let host = parsed
        .host_str()
        .ok_or_else(|| format!("mcp server {name}: url has no host"))?;
    let loopback = host.eq_ignore_ascii_case("localhost")
        || host
            .parse::<std::net::IpAddr>()
            .is_ok_and(|address| address.is_loopback());
    match parsed.scheme() {
        "https" => Ok(()),
        "http" if loopback => Ok(()),
        "http" => Err(format!(
            "mcp server {name}: non-loopback MCP endpoints must use https"
        )),
        other => Err(format!("mcp server {name}: unsupported url scheme {other}")),
    }
}

#[derive(Debug, Deserialize)]
struct ConfigFile {
    servers: BTreeMap<String, ServerConfig>,
}

#[derive(Debug, Clone, Deserialize)]
struct ServerConfig {
    #[serde(default)]
    command: Option<String>,
    #[serde(default)]
    args: Vec<String>,
    #[serde(default)]
    env: HashMap<String, String>,
    #[serde(default)]
    cwd: Option<PathBuf>,
    #[serde(default)]
    url: Option<String>,
    #[serde(default)]
    headers: HashMap<String, String>,
    #[serde(default)]
    oauth: Option<OAuthSettings>,
}

#[derive(Debug, Deserialize)]
struct ToolDefinition {
    name: String,
    #[serde(default)]
    description: String,
    #[serde(rename = "inputSchema", default = "default_schema")]
    input_schema: Value,
}

fn default_schema() -> Value {
    json!({"type": "object", "properties": {}})
}

struct StdioClient {
    child: Child,
    pid: Option<u32>,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    next_id: u64,
    closed: bool,
}

impl Drop for StdioClient {
    fn drop(&mut self) {
        kill_process_group(self.pid);
    }
}

fn kill_process_group(pid: Option<u32>) {
    #[cfg(unix)]
    if let Some(pid) = pid {
        unsafe {
            libc::kill(-(pid as i32), libc::SIGKILL);
        }
    }
    #[cfg(windows)]
    if let Some(pid) = pid {
        let _ = std::process::Command::new("taskkill")
            .args(["/T", "/F", "/PID", &pid.to_string()])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
    #[cfg(not(any(unix, windows)))]
    let _ = pid;
}

impl StdioClient {
    async fn connect(
        name: &str,
        config: &ServerConfig,
        cwd: &Path,
        sandbox: Option<&Sandbox>,
    ) -> Result<Self, String> {
        let command = config
            .command
            .as_deref()
            .ok_or_else(|| format!("mcp server {name}: missing command or url"))?;
        let (program, args) = match sandbox {
            Some(sandbox) => sandbox.wrap(Path::new(command), &config.args),
            None => (PathBuf::from(command), config.args.clone()),
        };
        let mut process = Command::new(program);
        // Scrub inherited credentials before applying explicit server env so a
        // configured variable can still be passed on purpose.
        crate::helpers::scrub_child_credentials(&mut process);
        process
            .args(&args)
            .envs(&config.env)
            .current_dir(config.cwd.as_deref().unwrap_or(cwd))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        #[cfg(unix)]
        crate::helpers::detach_from_terminal(&mut process);
        let mut child = process
            .spawn()
            .map_err(|error| format!("mcp server {name}: spawn failed: {error}"))?;
        let pid = child.id();
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| format!("mcp server {name}: no stdin"))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| format!("mcp server {name}: no stdout"))?;
        Ok(Self {
            child,
            pid,
            stdin,
            stdout: BufReader::new(stdout),
            next_id: 1,
            closed: false,
        })
    }

    async fn notify(&mut self, method: &str, params: Value) -> Result<(), String> {
        let message = json!({"jsonrpc": "2.0", "method": method, "params": params});
        self.write(&message).await
    }

    async fn request(&mut self, method: &str, params: Value) -> Result<Value, String> {
        if self.closed {
            return Err(format!("mcp transport closed during {method}"));
        }
        let id = self.next_id;
        self.next_id = self.next_id.saturating_add(1);
        let message = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params
        });
        self.write(&message).await?;
        loop {
            let read = timeout(CALL_TIMEOUT, read_stdio_line(&mut self.stdout))
                .await
                .map_err(|_| format!("mcp request {method} timed out"))?;
            let line = match read {
                Ok(Some(line)) => line,
                Ok(None) => return Err(format!("mcp server closed during {method}")),
                Err(error) => {
                    self.closed = true;
                    let _ = self.child.start_kill();
                    return Err(error);
                }
            };
            if line.trim().is_empty() {
                continue;
            }
            let value: Value = serde_json::from_str(&line)
                .map_err(|error| format!("mcp invalid JSON: {error}"))?;
            if value.get("id").and_then(Value::as_u64) != Some(id) {
                continue;
            }
            if let Some(error) = value.get("error") {
                return Err(format!("mcp error: {error}"));
            }
            return value
                .get("result")
                .cloned()
                .ok_or_else(|| "mcp response missing result".to_string());
        }
    }

    async fn write(&mut self, value: &Value) -> Result<(), String> {
        if self.closed {
            return Err("mcp transport is closed".to_string());
        }
        let mut bytes = serde_json::to_vec(value).map_err(|error| error.to_string())?;
        bytes.push(b'\n');
        self.stdin
            .write_all(&bytes)
            .await
            .map_err(|error| format!("mcp write failed: {error}"))?;
        self.stdin
            .flush()
            .await
            .map_err(|error| format!("mcp flush failed: {error}"))
    }
}

/// Reads one newline-terminated JSON-RPC line with a hard byte cap. An
/// oversized line returns an error so the caller can close the transport
/// instead of growing memory with the rest of the line.
async fn read_stdio_line(reader: &mut BufReader<ChildStdout>) -> Result<Option<String>, String> {
    let mut line = Vec::new();
    loop {
        let available = reader
            .fill_buf()
            .await
            .map_err(|error| format!("mcp read failed: {error}"))?;
        if available.is_empty() {
            if line.is_empty() {
                return Ok(None);
            }
            break;
        }
        let newline = available.iter().position(|&byte| byte == b'\n');
        let content_len = newline.unwrap_or(available.len());
        if content_len > MAX_MCP_STDIO_LINE_BYTES.saturating_sub(line.len()) {
            return Err(format!(
                "mcp stdio line exceeds {MAX_MCP_STDIO_LINE_BYTES} bytes; closing transport"
            ));
        }
        line.extend_from_slice(&available[..content_len]);
        let consumed = content_len + usize::from(newline.is_some());
        reader.consume(consumed);
        if newline.is_some() {
            break;
        }
    }
    if line.last() == Some(&b'\r') {
        line.pop();
    }
    String::from_utf8(line)
        .map(Some)
        .map_err(|error| format!("mcp invalid UTF-8: {error}"))
}

struct HttpClient {
    client: reqwest::Client,
    url: String,
    headers: HashMap<String, String>,
    bearer: Option<String>,
    session_id: Option<String>,
    next_id: u64,
}

impl HttpClient {
    async fn new(name: &str, config: &ServerConfig) -> Result<Self, String> {
        let url = config
            .url
            .clone()
            .ok_or_else(|| format!("mcp server {name}: missing url"))?;
        // Non-loopback MCP endpoints must use HTTPS and redirects must not be
        // followed, so a remote server cannot redirect the client onto a
        // private or link-local address (codex uses the same policy for its
        // remote MCP connections).
        validate_mcp_http_url(name, &url)?;
        let bearer = if let Some(oauth) = &config.oauth {
            Some(oauth::access_token(name, oauth, &url).await?)
        } else {
            None
        };
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|error| format!("mcp http client: {error}"))?;
        Ok(Self {
            client,
            url,
            headers: config.headers.clone(),
            bearer,
            session_id: None,
            next_id: 1,
        })
    }

    async fn notify(&mut self, method: &str, params: Value) -> Result<(), String> {
        self.post(json!({"jsonrpc": "2.0", "method": method, "params": params}))
            .await?;
        Ok(())
    }

    async fn request(&mut self, method: &str, params: Value) -> Result<Value, String> {
        let id = self.next_id;
        self.next_id = self.next_id.saturating_add(1);
        let body = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params
        });
        let (value, _) = self.post_with_response(body, Some(id)).await?;
        value.ok_or_else(|| format!("mcp {method} returned no response"))
    }

    async fn post(&mut self, body: Value) -> Result<Option<Value>, String> {
        self.post_with_response(body, None)
            .await
            .map(|(value, _)| value)
    }

    async fn post_with_response(
        &mut self,
        body: Value,
        expected_id: Option<u64>,
    ) -> Result<(Option<Value>, Option<String>), String> {
        let mut request = self
            .client
            .post(&self.url)
            .header(ACCEPT, "application/json, text/event-stream")
            .header(CONTENT_TYPE, "application/json")
            .json(&body);
        if let Some(bearer) = &self.bearer {
            request = request.header("Authorization", format!("Bearer {bearer}"));
        }
        for (name, value) in &self.headers {
            let name = HeaderName::from_bytes(name.as_bytes())
                .map_err(|error| format!("invalid mcp header {name}: {error}"))?;
            let value = HeaderValue::from_str(value)
                .map_err(|error| format!("invalid mcp header value: {error}"))?;
            request = request.header(name, value);
        }
        if let Some(session) = &self.session_id {
            request = request.header("Mcp-Session-Id", session);
        }
        let response = timeout(CALL_TIMEOUT, request.send())
            .await
            .map_err(|_| "mcp http request timed out".to_string())?
            .map_err(|error| format!("mcp http request failed: {error}"))?;
        if let Some(session) = response
            .headers()
            .get("mcp-session-id")
            .and_then(|value| value.to_str().ok())
        {
            self.session_id = Some(session.to_string());
        }
        let status = response.status();
        let content_type = response
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .unwrap_or("")
            .to_string();
        if response
            .content_length()
            .is_some_and(|len| len > MAX_MCP_HTTP_BODY_BYTES as u64)
        {
            return Err(format!(
                "mcp http body exceeds {MAX_MCP_HTTP_BODY_BYTES} bytes"
            ));
        }
        let text = read_bounded_http_body(response, MAX_MCP_HTTP_BODY_BYTES)
            .await
            .map_err(|error| format!("mcp http body failed: {error}"))?;
        if let Some(id) = expected_id {
            if !status.is_success() {
                return Err(format!("mcp http {status}: {text}"));
            }
            if content_type.contains("text/event-stream") {
                return Ok((Some(parse_sse(&text, id)?), None));
            }
            let value: Value = serde_json::from_str(&text)
                .map_err(|error| format!("mcp invalid http JSON: {error}"))?;
            if let Some(error) = value.get("error") {
                return Err(format!("mcp error: {error}"));
            }
            return Ok((
                Some(
                    value
                        .get("result")
                        .cloned()
                        .ok_or_else(|| "mcp response missing result".to_string())?,
                ),
                None,
            ));
        }
        Ok((None, None))
    }
}

/// Reads a response body while enforcing a byte cap, so a hostile or broken
/// MCP server cannot exhaust memory.
async fn read_bounded_http_body(
    mut response: reqwest::Response,
    limit: usize,
) -> Result<String, String> {
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|error| error.to_string())? {
        if body.len().saturating_add(chunk.len()) > limit {
            return Err(format!("mcp http body exceeds {limit} bytes"));
        }
        body.extend_from_slice(&chunk);
    }
    Ok(String::from_utf8_lossy(&body).into_owned())
}

fn parse_sse(text: &str, id: u64) -> Result<Value, String> {
    for event in text.split("\n\n") {
        let data = event
            .lines()
            .filter_map(|line| line.strip_prefix("data:"))
            .map(str::trim)
            .collect::<Vec<_>>()
            .join("\n");
        if data.is_empty() || data == "[DONE]" {
            continue;
        }
        let Ok(value) = serde_json::from_str::<Value>(&data) else {
            continue;
        };
        if value.get("id").and_then(Value::as_u64) != Some(id) {
            continue;
        }
        if let Some(error) = value.get("error") {
            return Err(format!("mcp error: {error}"));
        }
        return value
            .get("result")
            .cloned()
            .ok_or_else(|| "mcp response missing result".to_string());
    }
    Err("mcp SSE response missing matching id".to_string())
}

enum McpClient {
    Stdio(Box<StdioClient>),
    Http(HttpClient),
}

impl McpClient {
    async fn connect(
        name: &str,
        config: &ServerConfig,
        cwd: &Path,
        sandbox: Option<&Sandbox>,
    ) -> Result<Self, String> {
        if config.command.is_some() && config.url.is_some() {
            return Err(format!("mcp server {name}: use command or url, not both"));
        }
        let mut client = if config.url.is_some() {
            Self::Http(HttpClient::new(name, config).await?)
        } else if config.command.is_some() {
            Self::Stdio(Box::new(
                StdioClient::connect(name, config, cwd, sandbox).await?,
            ))
        } else {
            return Err(format!("mcp server {name}: missing command or url"));
        };
        let init = timeout(
            INIT_TIMEOUT,
            client.request(
                "initialize",
                json!({
                    "protocolVersion": PROTOCOL_VERSION,
                    "capabilities": {},
                    "clientInfo": { "name": "tcode", "version": env!("CARGO_PKG_VERSION") }
                }),
            ),
        )
        .await
        .map_err(|_| format!("mcp server {name}: initialize timed out"))?
        .map_err(|error| format!("mcp server {name}: initialize failed: {error}"))?;
        if init.get("protocolVersion").is_none() {
            return Err(format!("mcp server {name}: invalid initialize result"));
        }
        client
            .notify("notifications/initialized", json!({}))
            .await
            .map_err(|error| {
                format!("mcp server {name}: initialized notification failed: {error}")
            })?;
        Ok(client)
    }

    async fn request(&mut self, method: &str, params: Value) -> Result<Value, String> {
        match self {
            Self::Stdio(client) => client.request(method, params).await,
            Self::Http(client) => client.request(method, params).await,
        }
    }

    async fn notify(&mut self, method: &str, params: Value) -> Result<(), String> {
        match self {
            Self::Stdio(client) => client.notify(method, params).await,
            Self::Http(client) => client.notify(method, params).await,
        }
    }

    async fn list_tools(&mut self) -> Result<Vec<ToolDefinition>, String> {
        let mut cursor: Option<String> = None;
        let mut seen_cursors = std::collections::HashSet::new();
        let mut pages = 0usize;
        let mut tools = Vec::new();
        loop {
            if pages >= MAX_MCP_TOOL_PAGES {
                return Err(format!(
                    "mcp tools/list exceeded {MAX_MCP_TOOL_PAGES} pages"
                ));
            }
            pages += 1;
            let result = self
                .request(
                    "tools/list",
                    cursor
                        .as_ref()
                        .map(|cursor| json!({"cursor": cursor}))
                        .unwrap_or_else(|| json!({})),
                )
                .await?;
            if let Some(items) = result.get("tools").and_then(Value::as_array) {
                for item in items {
                    let definition: ToolDefinition = serde_json::from_value(item.clone())
                        .map_err(|error| format!("invalid mcp tool definition: {error}"))?;
                    tools.push(definition);
                }
            }
            cursor = result
                .get("nextCursor")
                .and_then(Value::as_str)
                .map(ToString::to_string);
            if let Some(next) = &cursor {
                if !seen_cursors.insert(next.clone()) {
                    return Err(format!(
                        "mcp tools/list pagination repeated cursor {next:?}"
                    ));
                }
            }
            if cursor.is_none() {
                break;
            }
        }
        Ok(tools)
    }

    async fn call_tool(&mut self, name: &str, arguments: Value) -> Result<Value, String> {
        self.request("tools/call", json!({"name": name, "arguments": arguments}))
            .await
    }
}

struct McpTool {
    name: String,
    server: String,
    tool: String,
    description: String,
    schema: Value,
    client: Arc<Mutex<McpClient>>,
}

fn sanitize(value: &str) -> String {
    value
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || ch == '_' || ch == '-' {
                ch
            } else {
                '_'
            }
        })
        .collect()
}

/// Upper bound on images forwarded from one MCP tool result. Matches the
/// per-request image budget in the provider attachment planner.
const MAX_MCP_IMAGES: usize = 16;

fn image_attachment(data: &str, name: Option<&str>) -> Option<AttachmentBlock> {
    let data = data.trim();
    let payload = match data.split_once("base64,") {
        Some((prefix, rest)) if prefix.starts_with("data:") => rest,
        _ => data,
    };
    if payload.len() > tcode_media::MAX_INPUT_BYTES as usize * 2 {
        return None;
    }
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(payload)
        .ok()?;
    let name = name.and_then(|name| {
        let trimmed = name.rsplit('/').next().unwrap_or(name).trim();
        (!trimmed.is_empty()).then_some(trimmed)
    });
    tcode_media::normalize_image(&bytes, name)
        .ok()
        .map(|normalized| normalized.block)
}

/// Converts an MCP `tools/call` result into model-facing text plus any image
/// attachments. Image blocks (and embedded image resources) are normalized
/// through `tcode-media` so MCP screenshot servers reach vision models just
/// like the built-in `read` tool.
fn content_parts(result: &Value) -> (String, Vec<AttachmentBlock>) {
    let mut parts = Vec::new();
    let mut attachments = Vec::new();
    if let Some(items) = result.get("content").and_then(Value::as_array) {
        for item in items {
            match item.get("type").and_then(Value::as_str) {
                Some("text") => parts.push(
                    item.get("text")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string(),
                ),
                Some("image") => {
                    if attachments.len() >= MAX_MCP_IMAGES {
                        parts.push("[image omitted: attachment limit reached]".to_string());
                        continue;
                    }
                    let data = item.get("data").and_then(Value::as_str).unwrap_or("");
                    let name = item.get("name").and_then(Value::as_str);
                    match image_attachment(data, name) {
                        Some(block) => {
                            parts.push(format!("[image: {}]", block.card_label()));
                            attachments.push(block);
                        }
                        None => parts
                            .push("[image omitted: unsupported or invalid image data]".to_string()),
                    }
                }
                Some("resource") => {
                    let Some(resource) = item.get("resource") else {
                        parts.push("[resource]".to_string());
                        continue;
                    };
                    if let Some(text) = resource.get("text").and_then(Value::as_str) {
                        parts.push(text.to_string());
                    } else if let Some(blob) = resource.get("blob").and_then(Value::as_str) {
                        let mime = resource
                            .get("mimeType")
                            .and_then(Value::as_str)
                            .unwrap_or("");
                        if mime.starts_with("image/") {
                            if attachments.len() >= MAX_MCP_IMAGES {
                                parts.push("[image omitted: attachment limit reached]".to_string());
                                continue;
                            }
                            let uri = resource.get("uri").and_then(Value::as_str);
                            match image_attachment(blob, uri) {
                                Some(block) => {
                                    parts.push(format!("[image: {}]", block.card_label()));
                                    attachments.push(block);
                                }
                                None => parts.push(
                                    "[image omitted: unsupported or invalid image data]"
                                        .to_string(),
                                ),
                            }
                        } else {
                            parts.push(format!(
                                "[binary resource: {}]",
                                resource
                                    .get("uri")
                                    .and_then(Value::as_str)
                                    .unwrap_or("resource")
                            ));
                        }
                    } else {
                        parts.push(format!(
                            "[resource: {}]",
                            resource
                                .get("uri")
                                .and_then(Value::as_str)
                                .unwrap_or("resource")
                        ));
                    }
                }
                Some(kind) => parts.push(format!("[{kind}]")),
                None => {}
            }
        }
    }
    let text = if parts.is_empty() {
        result.to_string()
    } else {
        parts.join("\n")
    };
    (text, attachments)
}

#[async_trait]
impl Tool for McpTool {
    fn name(&self) -> &str {
        &self.name
    }

    fn description(&self) -> &str {
        &self.description
    }

    fn schema(&self) -> Value {
        self.schema.clone()
    }

    fn tier(&self) -> ToolTier {
        ToolTier::Exec
    }

    fn lazy(&self) -> bool {
        true
    }

    fn review(&self, args: &Value) -> Result<ToolReview, ToolError> {
        let summary = format!("MCP {}: {} {}", self.server, self.tool, args);
        Ok(ToolReview::new(
            summary.chars().take(240).collect::<String>(),
            RiskLevel::Confirm,
        ))
    }

    async fn execute(
        &self,
        _ctx: &ToolContext,
        args: Value,
        cancel: CancellationToken,
    ) -> Result<ToolOutput, ToolError> {
        let mut client = self.client.lock().await;
        let result = tokio::select! {
            _ = cancel.cancelled() => return Err(ToolError::Cancelled),
            result = timeout(CALL_TIMEOUT, client.call_tool(&self.tool, args)) => {
                result.map_err(|_| ToolError::Message("mcp tool call timed out".to_string()))?
                    .map_err(ToolError::Message)?
            }
        };
        let (text, attachments) = content_parts(&result);
        let is_error = result
            .get("isError")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let summary = format!("MCP {}/{}", self.server, self.tool);
        let output = if is_error {
            ToolOutput::error(text, summary)
        } else {
            ToolOutput::new(text, summary)
        };
        Ok(output.with_attachments(attachments))
    }
}

pub const MCP_TRUST_FILE_ENV: &str = "TCODE_MCP_TRUST_FILE";

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct McpTrustFile {
    #[serde(default = "trust_version")]
    version: u32,
    #[serde(default)]
    configs: BTreeMap<String, McpTrustEntry>,
}

fn trust_version() -> u32 {
    1
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct McpTrustEntry {
    pub sha256: String,
    pub approved_at: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct McpTrustRecord {
    pub path: String,
    pub sha256: String,
    pub approved_at: u64,
}

fn config_dir_fallback() -> PathBuf {
    tcode_core::auth::config_dir()
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".config/tcode")))
        .unwrap_or_else(|| std::env::temp_dir().join("tcode-config"))
}

pub fn default_mcp_trust_file() -> PathBuf {
    if let Some(path) = std::env::var_os(MCP_TRUST_FILE_ENV).filter(|value| !value.is_empty()) {
        return PathBuf::from(path);
    }
    config_dir_fallback().join("mcp-trust.json")
}

fn load_trust_file(path: &Path) -> Result<McpTrustFile, String> {
    match std::fs::read(path) {
        Ok(bytes) => serde_json::from_slice(&bytes)
            .map_err(|error| format!("invalid MCP trust store {}: {error}", path.display())),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(McpTrustFile {
            version: trust_version(),
            configs: BTreeMap::new(),
        }),
        Err(error) => Err(format!(
            "cannot read MCP trust store {}: {error}",
            path.display()
        )),
    }
}

static TRUST_TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

fn save_trust_file(path: &Path, store: &McpTrustFile) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|error| {
            format!(
                "cannot create MCP trust directory {}: {error}",
                parent.display()
            )
        })?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700));
        }
    }
    let mut bytes = serde_json::to_vec_pretty(store).map_err(|error| error.to_string())?;
    bytes.push(b'\n');
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let seq = TRUST_TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let tmp = path.with_file_name(format!(
        ".mcp-trust.tmp-{}-{stamp}-{seq}",
        std::process::id()
    ));
    let mut options = std::fs::OpenOptions::new();
    options.create_new(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options
        .open(&tmp)
        .map_err(|error| format!("cannot write MCP trust store: {error}"))?;
    let write = file
        .write_all(&bytes)
        .and_then(|_| file.sync_all())
        .map_err(|error| error.to_string());
    drop(file);
    if let Err(error) = write {
        let _ = std::fs::remove_file(&tmp);
        return Err(format!("cannot write MCP trust store: {error}"));
    }
    if let Err(error) = std::fs::rename(&tmp, path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(format!("cannot install MCP trust store: {error}"));
    }
    Ok(())
}

fn canonical_config_path(path: &Path) -> Result<PathBuf, String> {
    path.canonicalize()
        .map_err(|error| format!("cannot resolve MCP config {}: {error}", path.display()))
}

/// Verifies a MCP config against the pinned hash store. With `allow_new` the
/// current hash is recorded (first use or explicit re-trust).
pub fn verify_mcp_config_trust(
    path: &Path,
    allow_new: bool,
    trust_file: Option<&Path>,
) -> Result<McpTrustRecord, String> {
    let (record, _) = verify_mcp_config_bytes(path, allow_new, trust_file)?;
    Ok(record)
}

/// Reads the config once, verifies or pins its hash, and returns the exact
/// bytes that were verified so the caller parses and runs the same content.
/// Re-reading the file after verification let a swap between the two reads
/// execute an unverified config.
fn verify_mcp_config_bytes(
    path: &Path,
    allow_new: bool,
    trust_file: Option<&Path>,
) -> Result<(McpTrustRecord, Vec<u8>), String> {
    let canonical = canonical_config_path(path)?;
    let key = canonical.to_string_lossy().to_string();
    let bytes = std::fs::read(&canonical)
        .map_err(|error| format!("cannot read MCP config {}: {error}", canonical.display()))?;
    let hash = sha256_hex(&bytes);
    let store_path = trust_file
        .map(PathBuf::from)
        .unwrap_or_else(default_mcp_trust_file);
    let mut store = load_trust_file(&store_path)?;
    match store.configs.get(&key) {
        Some(entry) if entry.sha256 == hash => Ok((
            McpTrustRecord {
                path: key,
                sha256: hash,
                approved_at: entry.approved_at,
            },
            bytes,
        )),
        Some(entry) => {
            if !allow_new {
                return Err(format!(
                    "MCP config {} changed since it was trusted ({} -> {}); review it and run `tcode mcp trust {}` or pass --trust-mcp",
                    canonical.display(),
                    &entry.sha256[..12.min(entry.sha256.len())],
                    &hash[..12.min(hash.len())],
                    canonical.display()
                ));
            }
            let now = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs();
            store.configs.insert(
                key.clone(),
                McpTrustEntry {
                    sha256: hash.clone(),
                    approved_at: now,
                },
            );
            save_trust_file(&store_path, &store)?;
            Ok((
                McpTrustRecord {
                    path: key,
                    sha256: hash,
                    approved_at: now,
                },
                bytes,
            ))
        }
        None => {
            if !allow_new {
                return Err(format!(
                    "MCP config {} is not trusted; review it and run `tcode mcp trust {}` or pass --trust-mcp",
                    canonical.display(),
                    canonical.display()
                ));
            }
            let now = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs();
            store.configs.insert(
                key.clone(),
                McpTrustEntry {
                    sha256: hash.clone(),
                    approved_at: now,
                },
            );
            save_trust_file(&store_path, &store)?;
            Ok((
                McpTrustRecord {
                    path: key,
                    sha256: hash,
                    approved_at: now,
                },
                bytes,
            ))
        }
    }
}

/// Explicitly trusts (or re-trusts) a MCP config file.
pub fn trust_mcp_config(path: &Path, trust_file: Option<&Path>) -> Result<McpTrustRecord, String> {
    verify_mcp_config_trust(path, true, trust_file)
}

pub fn list_mcp_trust(trust_file: Option<&Path>) -> Result<Vec<McpTrustRecord>, String> {
    let path = trust_file
        .map(PathBuf::from)
        .unwrap_or_else(default_mcp_trust_file);
    let store = load_trust_file(&path)?;
    Ok(store
        .configs
        .into_iter()
        .map(|(path, entry)| McpTrustRecord {
            path,
            sha256: entry.sha256,
            approved_at: entry.approved_at,
        })
        .collect())
}

fn verify_or_trust(
    path: &Path,
    allow_new: bool,
    trust_file: Option<&Path>,
) -> Result<Vec<u8>, String> {
    verify_mcp_config_bytes(path, allow_new, trust_file).map(|(_, bytes)| bytes)
}

/// Trust-checked MCP registration. When `allow_new` is true, a new or changed
/// config hash is pinned before connecting. The config is read once and the
/// verified bytes are parsed, so a swap after verification cannot execute an
/// unverified config.
pub async fn register_mcp_servers_trusted(
    registry: &mut ToolRegistry,
    path: &Path,
    allow_new: bool,
    trust_file: Option<&Path>,
    sandbox: Option<&Sandbox>,
) -> Result<usize, String> {
    let bytes = verify_or_trust(path, allow_new, trust_file)?;
    let config: ConfigFile = serde_json::from_slice(&bytes)
        .map_err(|error| format!("invalid MCP config {}: {error}", path.display()))?;
    let cwd = std::env::current_dir().map_err(|error| error.to_string())?;
    let mut count = 0;
    for (server_name, server) in config.servers {
        let mut client = McpClient::connect(&server_name, &server, &cwd, sandbox).await?;
        let tools = client.list_tools().await?;
        let client = Arc::new(Mutex::new(client));
        for tool in tools {
            let name = format!("mcp__{}__{}", sanitize(&server_name), sanitize(&tool.name));
            let description = if tool.description.is_empty() {
                format!("MCP tool {} from {}", tool.name, server_name)
            } else {
                format!("[MCP:{}] {}", server_name, tool.description)
            };
            registry.register(McpTool {
                name,
                server: server_name.clone(),
                tool: tool.name,
                description,
                schema: tool.input_schema,
                client: client.clone(),
            });
            count += 1;
        }
    }
    Ok(count)
}

/// User-level MCP config path (`$XDG_CONFIG_HOME/tcode/mcp.json`).
pub fn default_user_mcp_config_path() -> PathBuf {
    config_dir_fallback().join("mcp.json")
}

/// Project-level MCP config path (`.mcp.json` in the working directory).
pub fn project_mcp_config_path(cwd: &Path) -> PathBuf {
    cwd.join(".mcp.json")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum McpConfigSource {
    Explicit,
    User,
    Project,
}

/// Sanitized snapshot of one configured MCP server for `/mcp` and diagnostics.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct McpServerInfo {
    pub name: String,
    pub source: String,
    pub transport: String,
    pub trusted: bool,
    pub oauth: bool,
    pub oauth_authenticated: bool,
    pub tools: Vec<String>,
    pub error: Option<String>,
}

/// Snapshot returned by [`McpRuntime::snapshot`].
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct McpSnapshot {
    pub servers: Vec<McpServerInfo>,
    pub warnings: Vec<String>,
}

struct McpRuntimeServer {
    info: McpServerInfo,
    config: Option<ServerConfig>,
    cwd: PathBuf,
    sandbox: Option<Sandbox>,
    client: Option<Arc<Mutex<McpClient>>>,
}

struct ReconnectTarget {
    server_name: String,
    config: ServerConfig,
    cwd: PathBuf,
    sandbox: Option<Sandbox>,
    client: Option<Arc<Mutex<McpClient>>>,
}

/// Live MCP server state shared by the tool registry and the TUI `/mcp`
/// command. Server clients are shared with the registered MCP tools, so a
/// successful reconnect replaces the transport under the same tool entries.
pub struct McpRuntime {
    servers: std::sync::Mutex<Vec<McpRuntimeServer>>,
    warnings: std::sync::Mutex<Vec<String>>,
}

impl Default for McpRuntime {
    fn default() -> Self {
        Self::new()
    }
}

impl McpRuntime {
    pub fn new() -> Self {
        Self {
            servers: std::sync::Mutex::new(Vec::new()),
            warnings: std::sync::Mutex::new(Vec::new()),
        }
    }

    fn push_warning(&self, warning: String) {
        let mut warnings = self
            .warnings
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        warnings.push(warning);
    }

    fn push_server(&self, server: McpRuntimeServer) {
        let mut servers = self
            .servers
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        servers.push(server);
    }

    /// Current server list, trust/OAuth state and warnings.
    pub fn snapshot(&self) -> McpSnapshot {
        let servers = self
            .servers
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let warnings = self
            .warnings
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        McpSnapshot {
            servers: servers.iter().map(|server| server.info.clone()).collect(),
            warnings: warnings.clone(),
        }
    }

    /// Reconnects every trusted configured server, or one named server.
    /// Returns a one-line summary; individual failures are reported in it.
    pub async fn reconnect(&self, name: Option<&str>) -> Result<String, String> {
        let targets: Vec<ReconnectTarget> = {
            let servers = self
                .servers
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            servers
                .iter()
                .filter(|server| {
                    name.is_none_or(|wanted| server.info.name == wanted)
                        && server.info.trusted
                        && server.config.is_some()
                })
                .map(|server| ReconnectTarget {
                    server_name: server.info.name.clone(),
                    config: server.config.clone().expect("checked above"),
                    cwd: server.cwd.clone(),
                    sandbox: server.sandbox.clone(),
                    client: server.client.clone(),
                })
                .collect()
        };
        if targets.is_empty() {
            return Err(match name {
                Some(name) => format!("no trusted MCP server named {name}"),
                None => "no trusted MCP servers configured".to_string(),
            });
        }
        let mut reconnected = Vec::new();
        let mut failed = Vec::new();
        for ReconnectTarget {
            server_name,
            config,
            cwd,
            sandbox,
            client: existing_client,
        } in targets
        {
            match McpClient::connect(&server_name, &config, &cwd, sandbox.as_ref()).await {
                Ok(mut client) => match client.list_tools().await {
                    Ok(tools) => {
                        let tool_names: Vec<String> =
                            tools.into_iter().map(|tool| tool.name).collect();
                        if let Some(existing) = existing_client {
                            let mut guard = existing.lock().await;
                            *guard = client;
                            let mut servers = self
                                .servers
                                .lock()
                                .unwrap_or_else(|poisoned| poisoned.into_inner());
                            if let Some(entry) = servers
                                .iter_mut()
                                .find(|entry| entry.info.name == server_name)
                            {
                                entry.info.tools = tool_names;
                                entry.info.error = None;
                            }
                            reconnected.push(server_name);
                        } else {
                            let mut servers = self
                                .servers
                                .lock()
                                .unwrap_or_else(|poisoned| poisoned.into_inner());
                            if let Some(entry) = servers
                                .iter_mut()
                                .find(|entry| entry.info.name == server_name)
                            {
                                entry.info.tools = tool_names;
                                entry.info.error = Some(
                                    "reconnected; restart tcode to register its tools".to_string(),
                                );
                            }
                            failed.push(format!(
                                "{server_name}: reconnected, restart tcode to load its tools"
                            ));
                        }
                    }
                    Err(error) => {
                        self.record_error(&server_name, &error);
                        failed.push(format!("{server_name}: {error}"));
                    }
                },
                Err(error) => {
                    self.record_error(&server_name, &error);
                    failed.push(format!("{server_name}: {error}"));
                }
            }
        }
        let mut parts = Vec::new();
        if !reconnected.is_empty() {
            parts.push(format!("reconnected {}", reconnected.join(", ")));
        }
        if !failed.is_empty() {
            parts.push(format!("failed: {}", failed.join("; ")));
        }
        Ok(format!("mcp: {}", parts.join(" · ")))
    }

    fn record_error(&self, server_name: &str, error: &str) {
        let mut servers = self
            .servers
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(entry) = servers
            .iter_mut()
            .find(|entry| entry.info.name == server_name)
        {
            entry.info.error = Some(error.to_string());
        }
    }
}

/// Result of loading explicit and auto-discovered MCP configs.
pub struct McpLoadOutcome {
    pub runtime: Arc<McpRuntime>,
    pub tools: usize,
    pub warnings: Vec<String>,
}

struct ConfigSourceOptions<'a> {
    trust_new: bool,
    trust_file: Option<&'a Path>,
    sandbox: Option<&'a Sandbox>,
    cwd: &'a Path,
}

async fn register_config_source(
    registry: &mut ToolRegistry,
    runtime: &Arc<McpRuntime>,
    path: &Path,
    source: McpConfigSource,
    options: &ConfigSourceOptions<'_>,
    seen_servers: &mut std::collections::HashSet<String>,
) -> Result<usize, String> {
    let ConfigSourceOptions {
        trust_new,
        trust_file,
        sandbox,
        cwd,
    } = *options;
    let strict = source == McpConfigSource::Explicit;
    if !path.is_file() {
        if strict {
            return Err(format!(
                "cannot read MCP config {}: file not found",
                path.display()
            ));
        }
        return Ok(0);
    }
    let (bytes, trusted, trust_note) = match source {
        McpConfigSource::Explicit => (verify_or_trust(path, trust_new, trust_file)?, true, None),
        McpConfigSource::User => (
            std::fs::read(path)
                .map_err(|error| format!("cannot read MCP config {}: {error}", path.display()))?,
            true,
            None,
        ),
        McpConfigSource::Project => match verify_or_trust(path, trust_new, trust_file) {
            Ok(bytes) => (bytes, true, None),
            Err(error) => {
                let bytes = std::fs::read(path).unwrap_or_default();
                (bytes, false, Some(error))
            }
        },
    };
    let config: ConfigFile = match serde_json::from_slice(&bytes) {
        Ok(config) => config,
        Err(error) => {
            let message = format!("invalid MCP config {}: {error}", path.display());
            if strict {
                return Err(message);
            }
            runtime.push_warning(message);
            return Ok(0);
        }
    };
    let mut count = 0;
    for (server_name, server) in config.servers {
        if !seen_servers.insert(server_name.clone()) {
            runtime.push_warning(format!(
                "mcp server {server_name} from {} ignored: duplicate server name",
                path.display()
            ));
            continue;
        }
        let transport = if server.url.is_some() {
            "http"
        } else {
            "stdio"
        };
        let oauth_configured = server.oauth.is_some();
        let oauth_authenticated = server
            .oauth
            .as_ref()
            .zip(server.url.as_deref())
            .is_some_and(|(settings, url)| oauth::has_current_token(settings, url));
        let mut info = McpServerInfo {
            name: server_name.clone(),
            source: path.display().to_string(),
            transport: transport.to_string(),
            trusted,
            oauth: oauth_configured,
            oauth_authenticated,
            tools: Vec::new(),
            error: None,
        };
        if !trusted {
            let error = trust_note.clone().unwrap_or_else(|| {
                format!(
                    "MCP config {} is not trusted; run `tcode mcp trust {}` or pass --trust-mcp",
                    path.display(),
                    path.display()
                )
            });
            info.error = Some(error.clone());
            runtime.push_warning(format!("mcp server {server_name} skipped: {error}"));
            runtime.push_server(McpRuntimeServer {
                info,
                config: Some(server),
                cwd: cwd.to_path_buf(),
                sandbox: sandbox.cloned(),
                client: None,
            });
            continue;
        }
        let mut client = match McpClient::connect(&server_name, &server, cwd, sandbox).await {
            Ok(client) => client,
            Err(error) => {
                if strict {
                    return Err(error);
                }
                info.error = Some(error.clone());
                runtime.push_warning(format!("mcp server {server_name}: {error}"));
                runtime.push_server(McpRuntimeServer {
                    info,
                    config: Some(server),
                    cwd: cwd.to_path_buf(),
                    sandbox: sandbox.cloned(),
                    client: None,
                });
                continue;
            }
        };
        let tools = match client.list_tools().await {
            Ok(tools) => tools,
            Err(error) => {
                if strict {
                    return Err(error);
                }
                info.error = Some(error.clone());
                runtime.push_warning(format!("mcp server {server_name}: {error}"));
                runtime.push_server(McpRuntimeServer {
                    info,
                    config: Some(server),
                    cwd: cwd.to_path_buf(),
                    sandbox: sandbox.cloned(),
                    client: None,
                });
                continue;
            }
        };
        let client = Arc::new(Mutex::new(client));
        for tool in tools {
            info.tools.push(tool.name.clone());
            let name = format!("mcp__{}__{}", sanitize(&server_name), sanitize(&tool.name));
            let description = if tool.description.is_empty() {
                format!("MCP tool {} from {}", tool.name, server_name)
            } else {
                format!("[MCP:{}] {}", server_name, tool.description)
            };
            registry.register(McpTool {
                name,
                server: server_name.clone(),
                tool: tool.name,
                description,
                schema: tool.input_schema,
                client: client.clone(),
            });
            count += 1;
        }
        runtime.push_server(McpRuntimeServer {
            info,
            config: Some(server),
            cwd: cwd.to_path_buf(),
            sandbox: sandbox.cloned(),
            client: Some(client),
        });
    }
    Ok(count)
}

/// Loads the explicit `--mcp-config` (if any), the user `mcp.json`, and the
/// project `.mcp.json` (trust-gated). Explicit configs keep strict error
/// handling; auto-discovered configs record per-server errors and warnings in
/// the returned [`McpLoadOutcome`].
pub async fn register_mcp_servers_from_configs(
    registry: &mut ToolRegistry,
    explicit: Option<&Path>,
    trust_new: bool,
    trust_file: Option<&Path>,
    sandbox: Option<&Sandbox>,
    cwd: &Path,
) -> Result<McpLoadOutcome, String> {
    let runtime = Arc::new(McpRuntime::new());
    let mut seen_servers = std::collections::HashSet::new();
    let mut seen_paths = std::collections::HashSet::new();
    let mut sources: Vec<(PathBuf, McpConfigSource)> = Vec::new();
    let mut add_source = |path: PathBuf, source: McpConfigSource| {
        let key = path.canonicalize().unwrap_or_else(|_| path.clone());
        if seen_paths.insert(key) {
            sources.push((path, source));
        }
    };
    if let Some(explicit) = explicit {
        add_source(explicit.to_path_buf(), McpConfigSource::Explicit);
    }
    let user_path = default_user_mcp_config_path();
    if user_path.is_file() {
        add_source(user_path, McpConfigSource::User);
    }
    let project_path = project_mcp_config_path(cwd);
    if project_path.is_file() {
        add_source(project_path, McpConfigSource::Project);
    }
    let options = ConfigSourceOptions {
        trust_new,
        trust_file,
        sandbox,
        cwd,
    };
    let mut tools = 0usize;
    for (path, source) in sources {
        tools += register_config_source(
            registry,
            &runtime,
            &path,
            source,
            &options,
            &mut seen_servers,
        )
        .await?;
    }
    let warnings = runtime.snapshot().warnings;
    Ok(McpLoadOutcome {
        runtime,
        tools,
        warnings,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn registers_and_calls_stdio_echo() {
        if std::process::Command::new("python3")
            .arg("--version")
            .output()
            .is_err()
        {
            return;
        }
        let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/mcp_echo.py");
        let config = serde_json::json!({
            "servers": {
                "echo": {
                    "command": "python3",
                    "args": [fixture]
                }
            }
        });
        let path = std::env::temp_dir().join(format!(
            "tcode-mcp-{}-{}.json",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let trust = path.with_extension("trust.json");
        std::fs::write(&path, serde_json::to_vec(&config).unwrap()).unwrap();
        let mut registry = ToolRegistry::new();
        let count = register_mcp_servers_trusted(&mut registry, &path, true, Some(&trust), None)
            .await
            .unwrap();
        assert_eq!(count, 1);
        let tool = registry.get("mcp__echo__echo").unwrap();
        let ctx = ToolContext::new(std::env::temp_dir(), &[]).unwrap();
        let output = tool
            .execute(&ctx, json!({"text": "hello-mcp"}), CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(output.content, "hello-mcp");
        let _ = std::fs::remove_file(path);
        let _ = std::fs::remove_file(trust);
    }

    #[test]
    fn trust_pins_hash_and_rejects_changes() {
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let dir =
            std::env::temp_dir().join(format!("tcode-mcp-trust-{}-{stamp}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let config = dir.join("mcp.json");
        let trust = dir.join("trust.json");
        std::fs::write(&config, r#"{"servers":{}}"#).unwrap();
        let error = verify_mcp_config_trust(&config, false, Some(&trust)).unwrap_err();
        assert!(error.contains("not trusted"), "{error}");
        let record = trust_mcp_config(&config, Some(&trust)).unwrap();
        assert_eq!(record.sha256.len(), 64);
        assert!(verify_mcp_config_trust(&config, false, Some(&trust)).is_ok());
        std::fs::write(&config, r#"{"servers":{"x":{}}}"#).unwrap();
        let error = verify_mcp_config_trust(&config, false, Some(&trust)).unwrap_err();
        assert!(error.contains("changed since it was trusted"), "{error}");
        assert!(verify_mcp_config_trust(&config, true, Some(&trust)).is_ok());
        assert_eq!(list_mcp_trust(Some(&trust)).unwrap().len(), 1);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn verified_config_bytes_are_the_bytes_that_are_parsed() {
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "tcode-mcp-verified-bytes-{}-{stamp}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let config = dir.join("mcp.json");
        let trust = dir.join("trust.json");
        let body = r#"{"servers":{"echo":{"command":"echo"}}}"#;
        std::fs::write(&config, body).unwrap();
        trust_mcp_config(&config, Some(&trust)).unwrap();
        let (_, bytes) = verify_mcp_config_bytes(&config, false, Some(&trust)).unwrap();
        assert_eq!(bytes, body.as_bytes());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn http_urls_require_https_off_loopback_and_no_credentials() {
        assert!(validate_mcp_http_url("local", "http://127.0.0.1:8080/mcp").is_ok());
        assert!(validate_mcp_http_url("local", "http://localhost:8080/mcp").is_ok());
        assert!(validate_mcp_http_url("remote", "https://example.com/mcp").is_ok());
        assert!(validate_mcp_http_url("remote", "http://example.com/mcp")
            .unwrap_err()
            .contains("must use https"));
        assert!(
            validate_mcp_http_url("remote", "https://user:pass@example.com/mcp")
                .unwrap_err()
                .contains("credentials")
        );
        assert!(validate_mcp_http_url("remote", "ftp://example.com/mcp")
            .unwrap_err()
            .contains("unsupported url scheme"));
    }

    #[test]
    fn parses_sse_responses() {
        let body =
            "event: message\ndata: {\"jsonrpc\":\"2.0\",\"id\":4,\"result\":{\"tools\":[]}}\n\n";
        assert_eq!(parse_sse(body, 4).unwrap(), json!({"tools": []}));
    }

    fn stdio_config(script: &str) -> ServerConfig {
        ServerConfig {
            command: Some("python3".to_string()),
            args: vec!["-c".to_string(), script.to_string()],
            env: Default::default(),
            cwd: None,
            url: None,
            headers: Default::default(),
            oauth: None,
        }
    }

    fn python3_available() -> bool {
        std::process::Command::new("python3")
            .arg("--version")
            .output()
            .is_ok()
    }

    #[test]
    fn content_parts_converts_images_and_keeps_text() {
        let png = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=";
        let result = json!({
            "content": [
                {"type": "text", "text": "screenshot attached"},
                {"type": "image", "data": png, "mimeType": "image/png"},
                {"type": "image", "data": "not-base64", "mimeType": "image/png"},
                {"type": "resource", "resource": {
                    "uri": "mcp://shot.png",
                    "mimeType": "image/png",
                    "blob": png
                }}
            ]
        });
        let (text, attachments) = content_parts(&result);
        assert!(text.contains("screenshot attached"), "{text}");
        assert!(text.contains("[image:"), "{text}");
        assert!(text.contains("image omitted"), "{text}");
        assert_eq!(attachments.len(), 2);
        assert!(attachments
            .iter()
            .all(|block| block.mime.as_ref() == "image/png"));
    }

    #[tokio::test]
    async fn project_mcp_config_requires_trust_before_connecting() {
        if std::process::Command::new("python3")
            .arg("--version")
            .output()
            .is_err()
        {
            return;
        }
        let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/mcp_echo.py");
        let dir = std::env::temp_dir().join(format!(
            "tcode-mcp-project-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let config = dir.join(".mcp.json");
        std::fs::write(
            &config,
            serde_json::to_vec(&json!({
                "servers": {"echo": {"command": "python3", "args": [fixture]}}
            }))
            .unwrap(),
        )
        .unwrap();
        let trust = dir.join("mcp-trust.json");
        let mut registry = ToolRegistry::new();
        let runtime = Arc::new(McpRuntime::new());
        let mut seen = std::collections::HashSet::new();
        let untrusted = register_config_source(
            &mut registry,
            &runtime,
            &config,
            McpConfigSource::Project,
            &ConfigSourceOptions {
                trust_new: false,
                trust_file: Some(&trust),
                sandbox: None,
                cwd: &dir,
            },
            &mut seen,
        )
        .await
        .unwrap();
        assert_eq!(untrusted, 0);
        let snapshot = runtime.snapshot();
        assert_eq!(snapshot.servers.len(), 1);
        assert!(!snapshot.servers[0].trusted);
        assert!(snapshot.servers[0]
            .error
            .as_deref()
            .is_some_and(|error| error.contains("not trusted")));
        assert!(registry.get("mcp__echo__echo").is_none());

        let mut registry = ToolRegistry::new();
        let runtime = Arc::new(McpRuntime::new());
        let mut seen = std::collections::HashSet::new();
        let trusted = register_config_source(
            &mut registry,
            &runtime,
            &config,
            McpConfigSource::Project,
            &ConfigSourceOptions {
                trust_new: true,
                trust_file: Some(&trust),
                sandbox: None,
                cwd: &dir,
            },
            &mut seen,
        )
        .await
        .unwrap();
        assert_eq!(trusted, 1);
        let snapshot = runtime.snapshot();
        assert!(snapshot.servers[0].trusted);
        assert_eq!(snapshot.servers[0].tools, vec!["echo".to_string()]);
        assert!(registry.get("mcp__echo__echo").is_some());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn stdio_line_over_cap_closes_transport() {
        if !python3_available() {
            return;
        }
        let script = r#"
import sys
sys.stdin.readline()
sys.stdout.write('{"jsonrpc":"2.0","id":1,"result":{"pad":"' + 'a' * (9 * 1024 * 1024) + '"}}\n')
sys.stdout.flush()
"#;
        let config = stdio_config(script);
        let mut client = StdioClient::connect("bounded", &config, &std::env::temp_dir(), None)
            .await
            .unwrap();
        let error = client
            .request("initialize", json!({}))
            .await
            .expect_err("oversized stdio line must fail");
        assert!(error.contains("exceeds"), "{error}");
        assert!(client.closed);
        let error = client
            .request("initialize", json!({}))
            .await
            .expect_err("closed transport must reject further requests");
        assert!(error.contains("closed"), "{error}");
    }

    #[tokio::test]
    async fn tools_list_pagination_rejects_repeated_cursor() {
        if !python3_available() {
            return;
        }
        let script = r#"
import json, sys
for line in sys.stdin:
    request = json.loads(line)
    if "id" not in request:
        continue
    sys.stdout.write(json.dumps({"jsonrpc":"2.0","id":request["id"],"result":{"tools":[],"nextCursor":"again"}}) + "\n")
    sys.stdout.flush()
"#;
        let config = stdio_config(script);
        let client = StdioClient::connect("paged", &config, &std::env::temp_dir(), None)
            .await
            .unwrap();
        let mut client = McpClient::Stdio(Box::new(client));
        let error = client
            .list_tools()
            .await
            .expect_err("looping cursor must stop");
        assert!(error.contains("pagination"), "{error}");
    }
}

#[cfg(test)]
mod http_tests {
    use super::*;
    use std::io::{BufRead, BufReader};
    use std::process::{Command as StdCommand, Stdio};

    #[tokio::test]
    async fn registers_and_calls_http_echo() {
        let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/mcp_http_echo.py");
        let mut child = match StdCommand::new("python3")
            .arg(fixture)
            .stdout(Stdio::piped())
            .spawn()
        {
            Ok(child) => child,
            Err(_) => return,
        };
        let stdout = child.stdout.take().unwrap();
        let mut line = String::new();
        BufReader::new(stdout).read_line(&mut line).unwrap();
        let port = line.trim();
        let config = serde_json::json!({
            "servers": {
                "http_echo": {
                    "url": format!("http://127.0.0.1:{port}/mcp"),
                    "headers": {"x-test": "1"}
                }
            }
        });
        let path = std::env::temp_dir().join(format!(
            "tcode-mcp-http-{}-{}.json",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let trust = path.with_extension("trust.json");
        std::fs::write(&path, serde_json::to_vec(&config).unwrap()).unwrap();
        let mut registry = ToolRegistry::new();
        let count = register_mcp_servers_trusted(&mut registry, &path, true, Some(&trust), None)
            .await
            .unwrap();
        assert_eq!(count, 1);
        let tool = registry.get("mcp__http_echo__echo").unwrap();
        let ctx = ToolContext::new(std::env::temp_dir(), &[]).unwrap();
        let output = tool
            .execute(
                &ctx,
                json!({"text": "hello-http-mcp"}),
                CancellationToken::new(),
            )
            .await
            .unwrap();
        assert_eq!(output.content, "hello-http-mcp");
        let _ = child.kill();
        let _ = child.wait();
        let _ = std::fs::remove_file(path);
        let _ = std::fs::remove_file(trust);
    }
}

#[cfg(test)]
mod oauth_http_tests {
    use super::*;
    use std::io::{BufRead, BufReader};
    use std::process::{Command as StdCommand, Stdio};

    #[tokio::test]
    async fn refreshes_oauth_token_and_calls_http_mcp() {
        let fixture =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/mcp_http_oauth_echo.py");
        let mut child = match StdCommand::new("python3")
            .arg(fixture)
            .stdout(Stdio::piped())
            .spawn()
        {
            Ok(child) => child,
            Err(_) => return,
        };
        let stdout = child.stdout.take().unwrap();
        let mut line = String::new();
        BufReader::new(stdout).read_line(&mut line).unwrap();
        let port = line.trim();
        let url = format!("http://127.0.0.1:{port}/mcp");
        let token_url = format!("http://127.0.0.1:{port}/token");
        let token_file = std::env::temp_dir().join(format!(
            "tcode-oauth-test-{}-{}.json",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let store = serde_json::json!({
            "tokens": {
                url.clone(): {
                    "access_token": "old-token",
                    "refresh_token": "refresh-1",
                    "expires_at": 1
                }
            }
        });
        std::fs::write(&token_file, serde_json::to_vec(&store).unwrap()).unwrap();
        let config = serde_json::json!({
            "servers": {
                "oauth_echo": {
                    "url": url,
                    "oauth": {
                        "client_id": "test-client",
                        "token_url": token_url,
                        "token_file": token_file
                    }
                }
            }
        });
        let path = std::env::temp_dir().join(format!(
            "tcode-mcp-oauth-{}-{}.json",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let trust = path.with_extension("trust.json");
        std::fs::write(&path, serde_json::to_vec(&config).unwrap()).unwrap();
        let mut registry = ToolRegistry::new();
        let count = register_mcp_servers_trusted(&mut registry, &path, true, Some(&trust), None)
            .await
            .unwrap();
        assert_eq!(count, 1);
        let tool = registry.get("mcp__oauth_echo__echo").unwrap();
        let ctx = ToolContext::new(std::env::temp_dir(), &[]).unwrap();
        let output = tool
            .execute(&ctx, json!({"text": "oauth-ok"}), CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(output.content, "oauth-ok");
        let stored = std::fs::read_to_string(&token_file).unwrap();
        assert!(stored.contains("refreshed-token"));
        let _ = child.kill();
        let _ = child.wait();
        let _ = std::fs::remove_file(path);
        let _ = std::fs::remove_file(token_file);
        let _ = std::fs::remove_file(trust);
    }
}

#[cfg(test)]
mod oauth_device_tests {
    use super::*;
    use std::io::{BufRead, BufReader};
    use std::process::{Command as StdCommand, Stdio};

    #[tokio::test]
    async fn discovers_registers_and_uses_device_code() {
        let fixture =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/mcp_http_oauth_device.py");
        let mut child = match StdCommand::new("python3")
            .arg(fixture)
            .stdout(Stdio::piped())
            .spawn()
        {
            Ok(child) => child,
            Err(_) => return,
        };
        let stdout = child.stdout.take().unwrap();
        let mut line = String::new();
        BufReader::new(stdout).read_line(&mut line).unwrap();
        let port = line.trim();
        let url = format!("http://127.0.0.1:{port}/mcp");
        let token_file = std::env::temp_dir().join(format!(
            "tcode-oauth-device-{}-{}.json",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let config = serde_json::json!({
            "servers": {
                "device_echo": {
                    "url": url,
                    "oauth": {
                        "flow": "device",
                        "no_browser": true,
                        "token_file": token_file
                    }
                }
            }
        });
        let path = std::env::temp_dir().join(format!(
            "tcode-mcp-device-{}-{}.json",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let trust = path.with_extension("trust.json");
        std::fs::write(&path, serde_json::to_vec(&config).unwrap()).unwrap();
        let mut registry = ToolRegistry::new();
        let count = register_mcp_servers_trusted(&mut registry, &path, true, Some(&trust), None)
            .await
            .unwrap();
        assert_eq!(count, 1);
        let tool = registry.get("mcp__device_echo__echo").unwrap();
        let ctx = ToolContext::new(std::env::temp_dir(), &[]).unwrap();
        let output = tool
            .execute(&ctx, json!({"text": "device-ok"}), CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(output.content, "device-ok");
        let stored = std::fs::read_to_string(&token_file).unwrap();
        assert!(stored.contains("device-token"));
        assert!(stored.contains("dcr-client"));
        let _ = child.kill();
        let _ = child.wait();
        let _ = std::fs::remove_file(path);
        let _ = std::fs::remove_file(token_file);
        let _ = std::fs::remove_file(trust);
    }
}
