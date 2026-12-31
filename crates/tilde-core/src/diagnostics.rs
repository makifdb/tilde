//! Lightweight LSP diagnostics for post-edit feedback.
//!
//! The client is deliberately one-shot: for a single file it spawns the
//! configured language server, performs `initialize`, opens the saved file,
//! waits briefly for `textDocument/publishDiagnostics`, and shuts the server
//! down. This keeps the tool path simple and avoids a long-lived process per
//! language server. Servers are opt-in via `[lsp.<name>]` in `config.toml`.

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::{ChildStdin, ChildStdout, Command};

const INIT_TIMEOUT: Duration = Duration::from_secs(5);
const DIAGNOSTIC_TIMEOUT: Duration = Duration::from_millis(2500);

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LspServerConfig {
    pub command: String,
    #[serde(default)]
    pub args: Vec<String>,
    /// File extensions without the dot; empty matches every file.
    #[serde(default)]
    pub extensions: Vec<String>,
    /// LSP languageId; inferred from the extension when omitted.
    #[serde(default)]
    pub language_id: Option<String>,
    /// Optional working directory override.
    #[serde(default)]
    pub cwd: Option<String>,
}

impl LspServerConfig {
    pub fn matches(&self, path: &Path) -> bool {
        if self.extensions.is_empty() {
            return true;
        }
        let Some(extension) = path
            .extension()
            .and_then(|extension| extension.to_str())
            .map(|extension| extension.trim_start_matches('.').to_ascii_lowercase())
        else {
            return false;
        };
        self.extensions
            .iter()
            .any(|item| item.trim_start_matches('.').to_ascii_lowercase() == extension)
    }

    pub fn language_id(&self, path: &Path) -> String {
        if let Some(id) = &self.language_id {
            return id.clone();
        }
        match path
            .extension()
            .and_then(|extension| extension.to_str())
            .unwrap_or("")
            .to_ascii_lowercase()
            .as_str()
        {
            "rs" => "rust",
            "ts" | "mts" | "cts" => "typescript",
            "tsx" => "typescriptreact",
            "js" | "mjs" | "cjs" => "javascript",
            "jsx" => "javascriptreact",
            "py" | "pyi" => "python",
            "go" => "go",
            "json" => "json",
            "toml" => "toml",
            "yaml" | "yml" => "yaml",
            "md" | "markdown" => "markdown",
            "c" | "h" => "c",
            "cc" | "cpp" | "cxx" | "hpp" => "cpp",
            "java" => "java",
            "rb" => "ruby",
            "sh" | "bash" => "shellscript",
            _ => "plaintext",
        }
        .to_string()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Diagnostic {
    pub line: u32,
    pub column: u32,
    /// `error`, `warning`, `info` or `hint`.
    pub severity: String,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code: Option<String>,
}

impl Diagnostic {
    pub fn label(&self) -> String {
        let location = format!("line {}, col {}", self.line + 1, self.column + 1);
        let origin = match (&self.source, &self.code) {
            (Some(source), Some(code)) => format!(" [{source}/{code}]"),
            (Some(source), None) => format!(" [{source}]"),
            (None, Some(code)) => format!(" [{code}]"),
            (None, None) => String::new(),
        };
        format!("{} {location}{origin}: {}", self.severity, self.message)
    }
}

/// Formats diagnostics for a tool result trailer. Errors and warnings are kept
/// ahead of informational hints and the whole block is bounded.
pub fn format_diagnostics(server: &str, diagnostics: &[Diagnostic], limit: usize) -> String {
    if diagnostics.is_empty() {
        return String::new();
    }
    let mut ordered = diagnostics.to_vec();
    ordered.sort_by_key(|diagnostic| match diagnostic.severity.as_str() {
        "error" => 0,
        "warning" => 1,
        "info" => 2,
        _ => 3,
    });
    let total = ordered.len();
    let mut out = format!("LSP diagnostics ({server}): {total} issue(s)\n");
    for diagnostic in ordered.iter().take(limit) {
        out.push_str("- ");
        out.push_str(&diagnostic.label());
        out.push('\n');
    }
    if total > limit {
        out.push_str(&format!("… +{} more\n", total - limit));
    }
    out.trim_end().to_string()
}

/// Runs the first matching LSP server for `path` and returns its diagnostics.
/// A server error is returned as `Err` so callers can append a short note
/// without failing the edit itself.
pub async fn diagnostics_for(
    path: &Path,
    text: &str,
    workspace_root: &Path,
    servers: &[(String, LspServerConfig)],
) -> Result<Option<(String, Vec<Diagnostic>)>, String> {
    let Some((name, config)) = servers.iter().find(|(_, config)| config.matches(path)) else {
        return Ok(None);
    };
    let diagnostics = run_server(name, config, path, text, workspace_root).await?;
    Ok(Some((name.clone(), diagnostics)))
}

async fn run_server(
    name: &str,
    config: &LspServerConfig,
    path: &Path,
    text: &str,
    workspace_root: &Path,
) -> Result<Vec<Diagnostic>, String> {
    let cwd = config
        .cwd
        .as_deref()
        .map(|cwd| {
            let cwd = Path::new(cwd);
            if cwd.is_absolute() {
                cwd.to_path_buf()
            } else {
                workspace_root.join(cwd)
            }
        })
        .unwrap_or_else(|| workspace_root.to_path_buf());
    let mut command = Command::new(&config.command);
    command
        .args(&config.args)
        .current_dir(&cwd)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    let mut child = command
        .spawn()
        .map_err(|error| format!("cannot spawn {name} ({}): {error}", config.command))?;
    let mut stdin = child
        .stdin
        .take()
        .ok_or_else(|| format!("{name}: missing stdin"))?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| format!("{name}: missing stdout"))?;
    let mut reader = BufReader::new(stdout);
    let root_uri = path_to_uri(workspace_root);
    let file_uri = path_to_uri(path);

    let initialize = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "processId": serde_json::Value::Null,
            "rootUri": root_uri,
            "workspaceFolders": [{"uri": root_uri, "name": "workspace"}],
            "capabilities": {
                "textDocument": {
                    "publishDiagnostics": {
                        "relatedInformation": false,
                        "versionSupport": false
                    }
                }
            }
        }
    });
    write_message(&mut stdin, &initialize).await?;

    let mut deadline = tokio::time::Instant::now() + INIT_TIMEOUT;
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            return Err(format!("{name}: initialize timed out"));
        }
        match tokio::time::timeout(remaining, read_message(&mut reader)).await {
            Err(_) => return Err(format!("{name}: initialize timed out")),
            Ok(Err(error)) => return Err(format!("{name}: {error}")),
            Ok(Ok(message)) => {
                if message.get("id").and_then(Value::as_u64) == Some(1) {
                    if let Some(error) = message.get("error") {
                        return Err(format!("{name}: initialize error: {error}"));
                    }
                    break;
                }
            }
        }
    }
    write_message(
        &mut stdin,
        &json!({"jsonrpc": "2.0", "method": "initialized", "params": {}}),
    )
    .await?;
    let language_id = config.language_id(path);
    let did_open = json!({
        "jsonrpc": "2.0",
        "method": "textDocument/didOpen",
        "params": {
            "textDocument": {
                "uri": file_uri,
                "languageId": language_id,
                "version": 1,
                "text": text
            }
        }
    });
    write_message(&mut stdin, &did_open).await?;

    let mut diagnostics = Vec::new();
    let mut received = false;
    deadline = tokio::time::Instant::now()
        + Duration::from_millis(
            std::env::var("TILDE_LSP_TIMEOUT_MS")
                .ok()
                .and_then(|value| value.parse::<u64>().ok())
                .unwrap_or(DIAGNOSTIC_TIMEOUT.as_millis() as u64)
                .clamp(200, 10_000),
        );
    while !received {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            break;
        }
        match tokio::time::timeout(remaining, read_message(&mut reader)).await {
            Err(_) => break,
            Ok(Err(_)) => break,
            Ok(Ok(message)) => {
                if message.get("method").and_then(Value::as_str)
                    == Some("textDocument/publishDiagnostics")
                {
                    let uri = message
                        .pointer("/params/uri")
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    if uri == file_uri {
                        diagnostics = parse_diagnostics(message.pointer("/params/diagnostics"));
                        received = true;
                    }
                }
            }
        }
    }
    // Best-effort shutdown; kill_on_drop cleans up if the server ignores it.
    let _ = write_message(
        &mut stdin,
        &json!({"jsonrpc": "2.0", "id": 2, "method": "shutdown", "params": null}),
    )
    .await;
    let _ = write_message(
        &mut stdin,
        &json!({"jsonrpc": "2.0", "method": "exit", "params": null}),
    )
    .await;
    let _ = tokio::time::timeout(Duration::from_millis(200), child.wait()).await;
    let _ = child.kill().await;
    Ok(diagnostics)
}

fn parse_diagnostics(value: Option<&Value>) -> Vec<Diagnostic> {
    value
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(|item| {
                    let message = item.get("message")?.as_str()?.to_string();
                    let query_range = |pointer: &str| {
                        (
                            item.pointer(&format!("{pointer}start/line"))
                                .and_then(Value::as_u64)
                                .unwrap_or(0) as u32,
                            item.pointer(&format!("{pointer}start/character"))
                                .and_then(Value::as_u64)
                                .unwrap_or(0) as u32,
                        )
                    };
                    let (line, column) = query_range("/range/");
                    let severity = match item.get("severity").and_then(Value::as_u64) {
                        Some(1) => "error",
                        Some(2) => "warning",
                        Some(3) => "info",
                        Some(4) => "hint",
                        _ => "diagnostic",
                    }
                    .to_string();
                    let source = item
                        .get("source")
                        .and_then(Value::as_str)
                        .map(str::to_string);
                    let code = item.get("code").and_then(|code| match code {
                        Value::String(text) => Some(text.clone()),
                        Value::Number(number) => Some(number.to_string()),
                        _ => None,
                    });
                    Some(Diagnostic {
                        line,
                        column,
                        severity,
                        message,
                        source,
                        code,
                    })
                })
                .collect()
        })
        .unwrap_or_default()
}

async fn write_message(stdin: &mut ChildStdin, value: &Value) -> Result<(), String> {
    let body = serde_json::to_vec(value).map_err(|error| error.to_string())?;
    let header = format!("Content-Length: {}\r\n\r\n", body.len());
    stdin
        .write_all(header.as_bytes())
        .await
        .map_err(|error| format!("write failed: {error}"))?;
    stdin
        .write_all(&body)
        .await
        .map_err(|error| format!("write failed: {error}"))?;
    stdin
        .flush()
        .await
        .map_err(|error| format!("flush failed: {error}"))
}

async fn read_message(reader: &mut BufReader<ChildStdout>) -> Result<Value, String> {
    let mut content_length: Option<usize> = None;
    loop {
        let mut line = String::new();
        let read = reader
            .read_line(&mut line)
            .await
            .map_err(|error| format!("read failed: {error}"))?;
        if read == 0 {
            return Err("server closed stdout".to_string());
        }
        let trimmed = line.trim_end_matches(['\r', '\n']);
        if trimmed.is_empty() {
            break;
        }
        if let Some((name, value)) = trimmed.split_once(':') {
            if name.eq_ignore_ascii_case("content-length") {
                content_length = value.trim().parse::<usize>().ok();
            }
        }
    }
    let length = content_length.ok_or_else(|| "missing Content-Length".to_string())?;
    if length > 32 * 1024 * 1024 {
        return Err(format!("LSP message too large: {length} bytes"));
    }
    let mut body = vec![0u8; length];
    reader
        .read_exact(&mut body)
        .await
        .map_err(|error| format!("body read failed: {error}"))?;
    serde_json::from_slice(&body).map_err(|error| format!("invalid JSON-RPC message: {error}"))
}

fn path_to_uri(path: &Path) -> String {
    let absolute = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    let text = absolute.to_string_lossy().replace('\\', "/");
    let text = if text.starts_with('/') {
        text
    } else {
        format!("/{text}")
    };
    let mut encoded = String::from("file://");
    for byte in text.as_bytes() {
        let keep = byte.is_ascii_alphanumeric()
            || matches!(*byte, b'/' | b'-' | b'_' | b'.' | b'~' | b':');
        if keep {
            encoded.push(*byte as char);
        } else {
            encoded.push_str(&format!("%{byte:02X}"));
        }
    }
    encoded
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_matches_extensions_and_infers_language() {
        let config = LspServerConfig {
            command: "rust-analyzer".to_string(),
            args: Vec::new(),
            extensions: vec!["rs".to_string()],
            language_id: None,
            cwd: None,
        };
        assert!(config.matches(Path::new("src/lib.rs")));
        assert!(!config.matches(Path::new("main.py")));
        assert_eq!(config.language_id(Path::new("src/lib.rs")), "rust");
    }

    #[test]
    fn formats_diagnostics_errors_first() {
        let diagnostics = vec![
            Diagnostic {
                line: 1,
                column: 0,
                severity: "hint".to_string(),
                message: "hint".to_string(),
                source: None,
                code: None,
            },
            Diagnostic {
                line: 0,
                column: 4,
                severity: "error".to_string(),
                message: "unexpected token".to_string(),
                source: Some("mock".to_string()),
                code: Some("E001".to_string()),
            },
        ];
        let text = format_diagnostics("mock", &diagnostics, 10);
        assert!(text.starts_with("LSP diagnostics (mock): 2 issue(s)"));
        let error = text.find("unexpected token").unwrap();
        let hint = text.find("hint").unwrap();
        assert!(error < hint);
        assert!(text.contains("line 1, col 5"));
    }
}
