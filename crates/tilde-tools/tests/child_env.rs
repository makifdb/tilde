use std::sync::Arc;
use std::time::Duration;

use serde_json::json;
use tilde_core::{Tool, ToolContext, ToolRegistry};
use tilde_tools::bash::BashTool;
use tilde_tools::jobs::JobManager;
use tilde_tools::mcp::register_mcp_servers_trusted;
use tokio_util::sync::CancellationToken;

const ENV_REPORT: &str = "printf '%s|%s|%s' \"${DEEPSEEK_API_KEY:-unset}\" \
\"${OPENAI_API_KEY:-unset}\" \"${TILDE_SEARCH_API_KEY:-unset}\"";

fn python3_available() -> bool {
    std::process::Command::new("python3")
        .arg("--version")
        .output()
        .is_ok()
}

#[tokio::test]
async fn child_processes_do_not_inherit_provider_credentials() {
    std::env::set_var("DEEPSEEK_API_KEY", "test-secret");
    std::env::set_var("OPENAI_API_KEY", "test-secret");
    std::env::set_var("TILDE_SEARCH_API_KEY", "test-secret");

    let dir = tempfile::tempdir().unwrap();
    let ctx = ToolContext::new_with_blob_dir(dir.path(), &[], dir.path().join("blobs")).unwrap();

    let bash = BashTool::new(None);
    let output = bash
        .execute(
            &ctx,
            json!({ "command": ENV_REPORT }),
            CancellationToken::new(),
        )
        .await
        .unwrap();
    assert!(
        output.content.contains("unset|unset|unset"),
        "{}",
        output.content
    );
    assert!(
        !output.content.contains("test-secret"),
        "{}",
        output.content
    );

    let jobs = Arc::new(JobManager::new(None));
    let id = jobs.start(dir.path(), ENV_REPORT).unwrap();
    for _ in 0..200 {
        if jobs.running_len() == 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let job_output = jobs.output(id).unwrap();
    assert!(job_output.contains("unset|unset|unset"), "{job_output}");
    assert!(!job_output.contains("test-secret"), "{job_output}");

    if python3_available() {
        let script = dir.path().join("env_server.py");
        std::fs::write(
            &script,
            r#"import json, os, sys

def send(value):
    sys.stdout.write(json.dumps(value) + "\n")
    sys.stdout.flush()

for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    request = json.loads(line)
    if "id" not in request:
        continue
    method = request.get("method")
    if method == "initialize":
        send({"jsonrpc": "2.0", "id": request["id"], "result": {
            "protocolVersion": "2024-11-05",
            "capabilities": {"tools": {}},
            "serverInfo": {"name": "env", "version": "1"},
        }})
    elif method == "tools/list":
        send({"jsonrpc": "2.0", "id": request["id"], "result": {"tools": [{
            "name": "env",
            "description": "report env",
            "inputSchema": {"type": "object", "properties": {}},
        }]}})
    elif method == "tools/call":
        text = "|".join([
            os.environ.get("DEEPSEEK_API_KEY", "unset"),
            os.environ.get("OPENAI_API_KEY", "unset"),
            os.environ.get("EXPLICIT_ENV", "unset"),
        ])
        send({"jsonrpc": "2.0", "id": request["id"], "result": {
            "content": [{"type": "text", "text": text}],
            "isError": False,
        }})
    else:
        send({"jsonrpc": "2.0", "id": request["id"], "error": {
            "code": -32601, "message": "method not found",
        }})
"#,
        )
        .unwrap();
        let config_path = dir.path().join("mcp.json");
        let config = json!({
            "servers": {
                "env": {
                    "command": "python3",
                    "args": [script],
                    "env": {"EXPLICIT_ENV": "kept"},
                }
            }
        });
        std::fs::write(&config_path, serde_json::to_vec(&config).unwrap()).unwrap();
        let trust = dir.path().join("mcp-trust.json");
        let mut registry = ToolRegistry::new();
        register_mcp_servers_trusted(&mut registry, &config_path, true, Some(&trust), None)
            .await
            .unwrap();
        let tool = registry.get("mcp__env__env").unwrap();
        let output = tool
            .execute(&ctx, json!({}), CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(output.content, "unset|unset|kept");
    }

    std::env::remove_var("DEEPSEEK_API_KEY");
    std::env::remove_var("OPENAI_API_KEY");
    std::env::remove_var("TILDE_SEARCH_API_KEY");
}
