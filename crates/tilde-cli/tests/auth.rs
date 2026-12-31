use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::Path;
use std::process::{Command, Output, Stdio};

fn bin() -> &'static str {
    env!("CARGO_BIN_EXE_tilde")
}

fn temp_config(label: &str) -> std::path::PathBuf {
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "tilde-auth-it-{label}-{}-{stamp}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn run_with(
    config: &Path,
    args: &[&str],
    stdin: Option<&str>,
    extra_env: &[(&str, &str)],
) -> Output {
    let mut command = Command::new(bin());
    command
        .args(args)
        .env("XDG_CONFIG_HOME", config)
        .env("TILDE_AUTH_STORE", "file")
        .env_remove("DEEPSEEK_API_KEY")
        .env_remove("OPENAI_API_KEY")
        .env_remove("OPENROUTER_API_KEY")
        .env_remove("OPENGATEWAY_API_KEY")
        .env_remove("FLYROUTER_API_KEY")
        .env_remove("OPENCODE_API_KEY");
    for (key, value) in extra_env {
        command.env(key, value);
    }
    if let Some(input) = stdin {
        command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = command.spawn().expect("spawn tilde");
        child
            .stdin
            .take()
            .expect("stdin")
            .write_all(input.as_bytes())
            .unwrap();
        child.wait_with_output().expect("wait tilde")
    } else {
        command.output().expect("spawn tilde")
    }
}

fn auth_file(config: &Path) -> std::path::PathBuf {
    config.join("tilde").join("auth.json")
}

fn mock_server(
    response: &'static str,
    body: &'static str,
) -> (String, std::thread::JoinHandle<String>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let handle = std::thread::spawn(move || {
        let (mut socket, _) = listener.accept().unwrap();
        let mut request = Vec::new();
        let mut buffer = [0u8; 16384];
        loop {
            let read = socket.read(&mut buffer).unwrap_or(0);
            if read == 0 {
                break;
            }
            request.extend_from_slice(&buffer[..read]);
            let Some(header_end) = request.windows(4).position(|window| window == b"\r\n\r\n")
            else {
                continue;
            };
            let headers = String::from_utf8_lossy(&request[..header_end]);
            let content_length = headers
                .lines()
                .find_map(|line| {
                    let (name, value) = line.split_once(':')?;
                    name.eq_ignore_ascii_case("content-length")
                        .then(|| value.trim().parse::<usize>().ok())
                        .flatten()
                })
                .unwrap_or(0);
            if request.len() >= header_end + 4 + content_length {
                break;
            }
        }
        let request = String::from_utf8_lossy(&request).to_string();
        let response = format!(
            "{response}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        let _ = socket.write_all(response.as_bytes());
        let _ = socket.flush();
        // Closing with unread inbound bytes resets the connection on Windows
        // and can drop the response; the request body is drained above.
        let _ = socket.shutdown(std::net::Shutdown::Write);
        request
    });
    (format!("http://{address}/v1"), handle)
}

#[test]
fn login_with_stdin_saves_key_without_printing_it() {
    let config = temp_config("login");
    let key = "sk-test-secret-123456";
    let output = run_with(
        &config,
        &["auth", "login", "deepseek", "--with-api-key", "--no-verify"],
        Some(key),
        &[],
    );
    let stdout = String::from_utf8_lossy(&output.stdout).to_string();
    let stderr = String::from_utf8_lossy(&output.stderr).to_string();
    assert!(output.status.success(), "stderr: {stderr}");
    assert!(!stdout.contains(key), "{stdout}");
    assert!(!stderr.contains(key), "{stderr}");
    assert!(
        stdout.contains("Saved DeepSeek key") || stderr.contains("Saved DeepSeek key"),
        "stdout: {stdout}\nstderr: {stderr}"
    );

    let file = auth_file(&config);
    assert!(file.is_file(), "missing {}", file.display());
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&file).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }
    let value: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&file).unwrap()).unwrap();
    assert_eq!(value["version"], 2);
    assert_eq!(value["providers"]["deepseek"]["active"], "default");
    assert_eq!(
        value["providers"]["deepseek"]["accounts"]["default"]["type"],
        "api_key"
    );
    assert_eq!(
        value["providers"]["deepseek"]["accounts"]["default"]["key"],
        key
    );
    let _ = std::fs::remove_dir_all(config);
}

#[test]
fn status_json_exit_codes_env_override_and_logout() {
    let config = temp_config("status");

    let missing = run_with(
        &config,
        &["auth", "status", "deepseek", "--json"],
        None,
        &[],
    );
    assert_eq!(missing.status.code(), Some(1));
    let parsed: serde_json::Value = serde_json::from_slice(&missing.stdout).unwrap();
    assert_eq!(parsed["providers"][0]["provider"], "deepseek");
    assert_eq!(parsed["providers"][0]["source"], "none");
    assert_eq!(parsed["providers"][0]["env_set"], false);
    assert_eq!(parsed["providers"][0]["stored"], false);

    let all_missing = run_with(&config, &["auth", "status"], None, &[]);
    assert!(all_missing.status.success());

    let key = "sk-test-secret-abcdef";
    let login = run_with(
        &config,
        &["auth", "login", "deepseek", "--with-api-key", "--no-verify"],
        Some(key),
        &[],
    );
    assert!(
        login.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&login.stderr)
    );

    let status = run_with(
        &config,
        &["auth", "status", "deepseek", "--json"],
        None,
        &[],
    );
    assert!(status.status.success());
    let stdout = String::from_utf8_lossy(&status.stdout).to_string();
    assert!(!stdout.contains(key), "{stdout}");
    let parsed: serde_json::Value = serde_json::from_slice(&status.stdout).unwrap();
    assert_eq!(parsed["providers"][0]["source"], "stored");
    assert_eq!(parsed["providers"][0]["stored"], true);
    assert_eq!(parsed["providers"][0]["masked"], "••••cdef");

    let human = run_with(&config, &["auth", "status"], None, &[]);
    let human_out = String::from_utf8_lossy(&human.stdout).to_string();
    assert!(human_out.contains("deepseek"), "{human_out}");
    assert!(human_out.contains("stored"), "{human_out}");
    assert!(human_out.contains("••••cdef"), "{human_out}");
    assert!(!human_out.contains(key), "{human_out}");

    let env_status = run_with(
        &config,
        &["auth", "status", "deepseek", "--json"],
        None,
        &[("DEEPSEEK_API_KEY", "sk-env-secret-999999")],
    );
    assert!(env_status.status.success());
    let parsed: serde_json::Value = serde_json::from_slice(&env_status.stdout).unwrap();
    assert_eq!(parsed["providers"][0]["source"], "env");
    assert_eq!(parsed["providers"][0]["env_set"], true);
    assert_eq!(parsed["providers"][0]["overridden_stored"], true);

    let logout = run_with(&config, &["auth", "logout", "deepseek"], None, &[]);
    assert!(logout.status.success());
    let logout_out = String::from_utf8_lossy(&logout.stdout).to_string();
    assert!(
        logout_out.contains("removed stored DeepSeek credential"),
        "{logout_out}"
    );

    let removed = run_with(&config, &["auth", "status", "deepseek"], None, &[]);
    assert_eq!(removed.status.code(), Some(1));

    let again = run_with(&config, &["auth", "logout", "deepseek"], None, &[]);
    assert!(again.status.success());
    assert!(
        String::from_utf8_lossy(&again.stdout).contains("no stored credential"),
        "{}",
        String::from_utf8_lossy(&again.stdout)
    );

    let env_logout = run_with(
        &config,
        &["auth", "logout", "deepseek"],
        None,
        &[("DEEPSEEK_API_KEY", "sk-env-secret-999999")],
    );
    assert!(env_logout.status.success());
    assert!(
        String::from_utf8_lossy(&env_logout.stdout).contains("still set"),
        "{}",
        String::from_utf8_lossy(&env_logout.stdout)
    );
    let _ = std::fs::remove_dir_all(config);
}

#[test]
fn stored_key_is_sent_and_env_overrides_it() {
    let config = temp_config("resolve");
    let stored = "sk-stored-secret-123456";
    let login = run_with(
        &config,
        &["auth", "login", "deepseek", "--with-api-key", "--no-verify"],
        Some(stored),
        &[],
    );
    assert!(login.status.success());

    let (base_url, handle) = mock_server("HTTP/1.1 400 Bad Request", "nope");
    let output = run_with(
        &config,
        &[
            "--provider",
            "deepseek",
            "--model",
            "deepseek-flash",
            "--base-url",
            &base_url,
            "-p",
            "hi",
        ],
        None,
        &[],
    );
    let request = handle.join().unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr).to_string();
    assert!(stderr.contains("returned 400"), "{stderr}");
    assert!(!stderr.contains("no API key"), "{stderr}");
    assert!(
        request
            .to_lowercase()
            .contains(&format!("authorization: bearer {}", stored.to_lowercase())),
        "{request}"
    );

    let env_key = "sk-env-secret-654321";
    let (base_url, handle) = mock_server("HTTP/1.1 400 Bad Request", "nope");
    let output = run_with(
        &config,
        &[
            "--provider",
            "deepseek",
            "--model",
            "deepseek-flash",
            "--base-url",
            &base_url,
            "-p",
            "hi",
        ],
        None,
        &[("DEEPSEEK_API_KEY", env_key)],
    );
    let request = handle.join().unwrap();
    assert!(!output.status.success());
    assert!(
        request
            .to_lowercase()
            .contains(&format!("authorization: bearer {}", env_key.to_lowercase())),
        "{request}"
    );
    let _ = std::fs::remove_dir_all(config);
}

#[test]
fn login_rejects_a_401_key_without_saving_it() {
    let config = temp_config("reject");
    let (base_url, handle) = mock_server(
        "HTTP/1.1 401 Unauthorized",
        "{\"error\":{\"message\":\"invalid api key\"}}",
    );
    let output = run_with(
        &config,
        &[
            "auth",
            "login",
            "openai",
            "--with-api-key",
            "--base-url",
            &base_url,
        ],
        Some("sk-bad-key-123456"),
        &[],
    );
    let request = handle.join().unwrap();
    assert!(request.starts_with("GET /v1/models HTTP/1.1"), "{request}");
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr).to_string();
    assert!(stderr.contains("rejected"), "{stderr}");
    assert!(stderr.contains("401"), "{stderr}");
    assert!(!stderr.contains("sk-bad-key-123456"), "{stderr}");
    let file = auth_file(&config);
    assert!(
        !file.exists()
            || !std::fs::read_to_string(&file)
                .unwrap_or_default()
                .contains("sk-bad-key-123456")
    );
    let _ = std::fs::remove_dir_all(config);
}

#[test]
fn login_without_verify_skips_network_and_unknown_provider_errors() {
    let config = temp_config("misc");
    let output = run_with(
        &config,
        &[
            "auth",
            "login",
            "openrouter",
            "--with-api-key",
            "--no-verify",
        ],
        Some("sk-or-secret-123456"),
        &[],
    );
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let status = run_with(&config, &["auth", "status", "openrouter"], None, &[]);
    assert!(status.status.success());
    assert!(String::from_utf8_lossy(&status.stdout).contains("stored"));

    let unknown = run_with(
        &config,
        &["auth", "login", "nope", "--with-api-key", "--no-verify"],
        Some("k"),
        &[],
    );
    assert!(!unknown.status.success());
    let stderr = String::from_utf8_lossy(&unknown.stderr).to_string();
    assert!(stderr.contains("unknown provider"), "{stderr}");
    assert!(stderr.contains("deepseek"), "{stderr}");

    let help = run_with(&config, &["auth", "--help"], None, &[]);
    assert!(help.status.success());
    let out = String::from_utf8_lossy(&help.stdout).to_string();
    assert!(out.contains("login"), "{out}");
    assert!(out.contains("status"), "{out}");
    assert!(out.contains("logout"), "{out}");
    let _ = std::fs::remove_dir_all(config);
}

#[test]
fn labeled_accounts_can_be_saved_switched_and_removed() {
    let config = temp_config("accounts");
    for (label, key) in [
        ("work", "sk-work-secret-123456"),
        ("personal", "sk-personal-secret-9876"),
    ] {
        let output = run_with(
            &config,
            &[
                "auth",
                "login",
                "openai",
                "--with-api-key",
                "--no-verify",
                "--label",
                label,
            ],
            Some(key),
            &[],
        );
        assert!(
            output.status.success(),
            "stderr: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    let accounts = run_with(
        &config,
        &["auth", "accounts", "openai", "--json"],
        None,
        &[],
    );
    assert!(accounts.status.success());
    let parsed: serde_json::Value = serde_json::from_slice(&accounts.stdout).unwrap();
    assert_eq!(parsed[0]["provider"], "openai");
    assert_eq!(parsed[0]["active"], "personal");
    assert_eq!(parsed[0]["accounts"].as_array().unwrap().len(), 2);
    let text = String::from_utf8_lossy(&accounts.stdout);
    assert!(!text.contains("sk-work-secret-123456"), "{text}");
    assert!(!text.contains("sk-personal-secret-9876"), "{text}");

    let switched = run_with(&config, &["auth", "use", "openai", "work"], None, &[]);
    assert!(
        switched.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&switched.stderr)
    );
    let status = run_with(&config, &["auth", "status", "openai", "--json"], None, &[]);
    let parsed: serde_json::Value = serde_json::from_slice(&status.stdout).unwrap();
    assert_eq!(parsed["providers"][0]["account"], "work");
    assert_eq!(parsed["providers"][0]["accounts"], 2);
    assert_eq!(parsed["providers"][0]["masked"], "••••3456");

    let removed = run_with(
        &config,
        &["auth", "logout", "openai", "--label", "personal"],
        None,
        &[],
    );
    assert!(removed.status.success());
    assert!(
        String::from_utf8_lossy(&removed.stdout)
            .contains("removed stored OpenAI account \"personal\""),
        "{}",
        String::from_utf8_lossy(&removed.stdout)
    );
    let accounts = run_with(
        &config,
        &["auth", "accounts", "openai", "--json"],
        None,
        &[],
    );
    let parsed: serde_json::Value = serde_json::from_slice(&accounts.stdout).unwrap();
    assert_eq!(parsed[0]["accounts"].as_array().unwrap().len(), 1);
    let _ = std::fs::remove_dir_all(config);
}

#[test]
fn config_provider_model_and_api_key_helper_drive_the_session() {
    let config = temp_config("helper-config");
    let dir = config.join("tilde");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("config.toml"),
        r#"
provider = "deepseek"
model = "deepseek-flash"
auth_store = "file"
api_key_helper = "printf 'sk-helper-secret-9876'"
"#,
    )
    .unwrap();

    // A stored key must lose to the configured helper.
    let login = run_with(
        &config,
        &["auth", "login", "deepseek", "--with-api-key", "--no-verify"],
        Some("sk-stored-secret-111111"),
        &[],
    );
    assert!(login.status.success());

    let (base_url, handle) = mock_server("HTTP/1.1 400 Bad Request", "nope");
    let output = run_with(&config, &["--base-url", &base_url, "-p", "hi"], None, &[]);
    let request = handle.join().unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr).to_string();
    assert!(stderr.contains("returned 400"), "{stderr}");
    assert!(!stderr.contains("no API key"), "{stderr}");
    assert!(
        request
            .to_lowercase()
            .contains("authorization: bearer sk-helper-secret-9876"),
        "{request}"
    );
    assert!(
        !request.contains("sk-stored-secret-111111"),
        "stored key must not be used when helper is configured: {request}"
    );
    let _ = std::fs::remove_dir_all(config);
}
