use sha2::{Digest, Sha256};
use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::PathBuf;
use std::process::Command;

fn bin() -> &'static str {
    env!("CARGO_BIN_EXE_tilde")
}

fn temp_dir(label: &str) -> PathBuf {
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "tilde-catalog-it-{label}-{}-{stamp}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

const PROVIDER_SHARD: &str = r#"{
  "id": "deepseek",
  "name": "DeepSeek",
  "doc": "https://api-docs.deepseek.com/quick_start/pricing",
  "env": ["DEEPSEEK_API_KEY"],
  "models": {
    "deepseek-flash": {
      "id": "deepseek-flash",
      "type": "chat",
      "name": "DeepSeek V4.1 Flash 1214",
      "last_updated": "2026-12-14",
      "modalities": {"input": ["text", "image/png"], "output": ["text"]},
      "capabilities": {
        "tools": {"supported": true},
        "reasoning": {
          "supported": true,
          "default": {"type": "effort", "value": "high"},
          "effort": ["low", "high", "max"]
        }
      },
      "limit": {"context": 1048576, "output": 393216},
      "cost": {
        "text": {
          "input": {"price": 0.15, "cache": {"read": 0.003}},
          "output": {"price": 0.6}
        },
        "multipliers": [{"when": {"utc_days": {"in": ["mon"]}}, "factor": 2}]
      }
    }
  }
}"#;

fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut out = String::new();
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{byte:02x}");
    }
    out
}

fn index_body() -> String {
    let hash = sha256_hex(PROVIDER_SHARD.as_bytes());
    let bytes = PROVIDER_SHARD.len();
    format!(
        r#"{{
  "version": 1,
  "providers": {{
    "deepseek": {{"id":"deepseek","name":"DeepSeek","doc":"https://api-docs.deepseek.com/quick_start/pricing","hash":"{}","bytes":{},"model_count":1,"types":["chat"]}},
    "openai": {{"id":"openai","name":"OpenAI","doc":"https://platform.openai.com/docs/models","hash":"{}","bytes":{},"model_count":1,"types":["chat"]}}
  }}
}}"#,
        &hash[..16],
        bytes,
        &hash[..16],
        bytes
    )
}

fn start_server() -> (String, std::thread::JoinHandle<Vec<String>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let handle = std::thread::spawn(move || {
        let mut paths = Vec::new();
        for _ in 0..3 {
            let (mut socket, _) = listener.accept().unwrap();
            let mut buffer = [0u8; 16384];
            let read = socket.read(&mut buffer).unwrap_or(0);
            let request = String::from_utf8_lossy(&buffer[..read]).to_string();
            let path = request
                .lines()
                .next()
                .and_then(|line| line.split_whitespace().nth(1))
                .unwrap_or("")
                .to_string();
            paths.push(path.clone());
            let body = if path == "/index.json" {
                index_body()
            } else {
                PROVIDER_SHARD.to_string()
            };
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            let _ = socket.write_all(response.as_bytes());
            let _ = socket.flush();
        }
        paths
    });
    (format!("http://{address}"), handle)
}

#[test]
fn list_models_refreshes_online_caches_and_uses_offline_overrides() {
    let config = temp_dir("config");
    let cache = temp_dir("cache");
    let (base_url, server) = start_server();
    let output = Command::new(bin())
        .args([
            "--provider",
            "deepseek",
            "--list-models",
            "--model-catalog-url",
            &base_url,
        ])
        .env("XDG_CONFIG_HOME", &config)
        .env("XDG_CACHE_HOME", &cache)
        .env("TILDE_AUTH_STORE", "file")
        .env_remove("DEEPSEEK_API_KEY")
        .env_remove("OPENROUTER_API_KEY")
        .env_remove("OPENGATEWAY_API_KEY")
        .env_remove("FLYROUTER_API_KEY")
        .env_remove("OPENCODE_API_KEY")
        .output()
        .expect("spawn tilde --list-models");
    let paths = server.join().unwrap();
    assert_eq!(
        paths,
        [
            "/index.json",
            "/providers/deepseek.json",
            "/providers/openai.json"
        ]
    );
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout).to_string();
    assert!(stdout.contains("catalog: models.dev"), "{stdout}");
    assert!(stdout.contains("DeepSeek V4.1 Flash 1214"), "{stdout}");
    assert!(stdout.contains("off-peak"), "{stdout}");
    assert!(stdout.contains("$0.15"), "{stdout}");
    let cache_file = cache.join("tilde").join("models.json");
    assert!(cache_file.is_file(), "missing {}", cache_file.display());
    let cache_value: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&cache_file).unwrap()).unwrap();
    assert_eq!(cache_value["version"], 1);
    assert_eq!(cache_value["source"], "models.dev");

    // Second run offline uses the cached online catalog.
    let offline = Command::new(bin())
        .args(["--provider", "deepseek", "--list-models", "--offline"])
        .env("XDG_CONFIG_HOME", &config)
        .env("XDG_CACHE_HOME", &cache)
        .env("TILDE_AUTH_STORE", "file")
        .env_remove("DEEPSEEK_API_KEY")
        .env_remove("OPENROUTER_API_KEY")
        .env_remove("OPENGATEWAY_API_KEY")
        .env_remove("FLYROUTER_API_KEY")
        .env_remove("OPENCODE_API_KEY")
        .output()
        .expect("spawn offline list models");
    assert!(
        offline.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&offline.stderr)
    );
    let stdout = String::from_utf8_lossy(&offline.stdout).to_string();
    assert!(stdout.contains("catalog: cache (models.dev)"), "{stdout}");
    assert!(stdout.contains("DeepSeek V4.1 Flash 1214"), "{stdout}");

    // Local override adds a model offline without touching the network.
    let override_file = cache.join("override-models.json");
    std::fs::write(
        &override_file,
        r#"{
  "models": [
    {
      "provider": "deepseek",
      "id": "deepseek-custom",
      "name": "Custom DeepSeek",
      "context_window": 32000,
      "supports_tools": true,
      "off_peak": {"input": 0.1, "cached_input": 0.01, "output": 0.2}
    }
  ]
}"#,
    )
    .unwrap();
    let overridden = Command::new(bin())
        .args([
            "--provider",
            "deepseek",
            "--list-models",
            "--offline",
            "--model-catalog-file",
            override_file.to_str().unwrap(),
        ])
        .env("XDG_CONFIG_HOME", &config)
        .env("XDG_CACHE_HOME", &cache)
        .env("TILDE_AUTH_STORE", "file")
        .env_remove("DEEPSEEK_API_KEY")
        .env_remove("OPENROUTER_API_KEY")
        .env_remove("OPENGATEWAY_API_KEY")
        .env_remove("FLYROUTER_API_KEY")
        .env_remove("OPENCODE_API_KEY")
        .output()
        .expect("spawn overridden list models");
    assert!(
        overridden.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&overridden.stderr)
    );
    let stdout = String::from_utf8_lossy(&overridden.stdout).to_string();
    assert!(stdout.contains("Custom DeepSeek"), "{stdout}");
    assert!(stdout.contains("deepseek-custom"), "{stdout}");
    let _ = std::fs::remove_dir_all(config);
    let _ = std::fs::remove_dir_all(cache);
}
