use std::path::PathBuf;

fn bin() -> &'static str {
    env!("CARGO_BIN_EXE_tilde")
}

/// Spawns the CLI with host config, credentials and caches isolated so
/// user-level state cannot change test behavior. Mirrors the
/// `std::process::Command` surface used by the tests below.
mod isolated {
    use std::ffi::OsStr;
    use std::io;
    use std::path::{Path, PathBuf};
    use std::process::{Command as StdCommand, Output};
    use std::sync::OnceLock;

    fn root() -> &'static Path {
        static ROOT: OnceLock<PathBuf> = OnceLock::new();
        ROOT.get_or_init(|| {
            let stamp = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos();
            std::env::temp_dir().join(format!("tilde-cli-it-{}-{stamp}", std::process::id()))
        })
    }

    pub struct Command(StdCommand);

    impl Command {
        pub fn new(program: &str) -> Self {
            let root = root();
            let mut command = StdCommand::new(program);
            command
                .env("XDG_CONFIG_HOME", root.join("config"))
                .env("XDG_CACHE_HOME", root.join("cache"))
                .env("XDG_DATA_HOME", root.join("data"))
                .env("TILDE_AUTH_STORE", "file")
                .env_remove("TILDE_SESSION_DIR")
                .env_remove("DEEPSEEK_API_KEY")
                .env_remove("OPENAI_API_KEY")
                .env_remove("OPENROUTER_API_KEY")
                .env_remove("OPENGATEWAY_API_KEY")
                .env_remove("FLYROUTER_API_KEY")
                .env_remove("OPENCODE_API_KEY")
                .env_remove("ANTHROPIC_API_KEY")
                .env_remove("GEMINI_API_KEY")
                .env_remove("TILDE_SEARCH_API_KEY");
            Self(command)
        }

        pub fn args<I, S>(&mut self, args: I) -> &mut Self
        where
            I: IntoIterator<Item = S>,
            S: AsRef<OsStr>,
        {
            self.0.args(args);
            self
        }

        pub fn arg<S: AsRef<OsStr>>(&mut self, arg: S) -> &mut Self {
            self.0.arg(arg);
            self
        }

        pub fn env<K, V>(&mut self, key: K, value: V) -> &mut Self
        where
            K: AsRef<OsStr>,
            V: AsRef<OsStr>,
        {
            self.0.env(key, value);
            self
        }

        pub fn env_remove<K: AsRef<OsStr>>(&mut self, key: K) -> &mut Self {
            self.0.env_remove(key);
            self
        }

        pub fn current_dir(&mut self, dir: impl AsRef<Path>) -> &mut Self {
            self.0.current_dir(dir);
            self
        }

        pub fn output(&mut self) -> io::Result<Output> {
            self.0.output()
        }
    }
}

use isolated::Command;

#[test]
fn tool_output_tokens_flag_validates_minimum() {
    let output = Command::new(bin())
        .args(["--tool-output-tokens", "1", "-p", "hello"])
        .output()
        .expect("spawn tilde");
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("--tool-output-tokens must be at least 256"),
        "{stderr}"
    );
}

#[test]
fn tool_output_tokens_flag_bounds_replayed_bash_output() {
    let fixture =
        std::env::temp_dir().join(format!("tilde-budget-replay-{}.jsonl", std::process::id()));
    let command = "i=0; while [ $i -lt 100 ]; do echo \"line-$i-xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx\"; i=$((i+1)); done; echo FINAL-TAIL";
    let args = serde_json::to_string(&serde_json::json!({"command": command})).unwrap();
    let events = [
        serde_json::json!({
            "ToolCallDelta": {
                "index": 0,
                "id": "call_1",
                "name": "bash",
                "arguments": args
            }
        }),
        serde_json::json!({"Done": {"stop": "stop"}}),
        serde_json::json!({"Text": "done"}),
        serde_json::json!({"Done": {"stop": "stop"}}),
    ];
    let body: String = events.iter().map(|event| format!("{event}\n")).collect();
    std::fs::write(&fixture, body).unwrap();
    let output = Command::new(bin())
        .args([
            "--replay",
            fixture.to_str().unwrap(),
            "--yes",
            "--json",
            "--tool-output-tokens",
            "256",
            "-p",
            "run",
        ])
        .output()
        .expect("spawn tilde");
    let _ = std::fs::remove_file(&fixture);
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("tool output truncated"), "{stdout}");
    assert!(stdout.contains("line-0-"), "{stdout}");
    assert!(stdout.contains("FINAL-TAIL"), "{stdout}");
    assert!(stdout.contains("blob://"), "{stdout}");
    for line in stdout.lines().filter(|line| !line.trim().is_empty()) {
        serde_json::from_str::<serde_json::Value>(line).expect("valid JSON event line");
    }
}

#[test]
fn print_mode_uses_mock_provider_by_default() {
    let output = Command::new(bin())
        .args(["-p", "hello"])
        .output()
        .expect("spawn tilde");
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("Hello from the mock provider"), "{stdout}");
}

#[test]
fn subagent_tools_are_enabled_by_default_from_replay() {
    let dir = std::env::temp_dir().join(format!("tilde-worker-cli-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("a.txt"), "old\n").unwrap();
    let replay = dir.join("replay.jsonl");
    let worker_args = serde_json::json!({"prompt": "update a.txt", "description": "update a", "background": false})
        .to_string();
    let read_args = serde_json::json!({"path": "a.txt"}).to_string();
    let write_args = serde_json::json!({"path": "a.txt", "content": "new\n"}).to_string();
    let events = [
        serde_json::json!({"ToolCallDelta": {"index": 0, "id": "p1", "name": "worker", "arguments": worker_args}}),
        serde_json::json!({"Done": {"stop": "stop"}}),
        serde_json::json!({"ToolCallDelta": {"index": 0, "id": "c1", "name": "read", "arguments": read_args}}),
        serde_json::json!({"Done": {"stop": "stop"}}),
        serde_json::json!({"ToolCallDelta": {"index": 0, "id": "c2", "name": "write", "arguments": write_args}}),
        serde_json::json!({"Done": {"stop": "stop"}}),
        serde_json::json!({"Text": "worker done"}),
        serde_json::json!({"Done": {"stop": "stop"}}),
        serde_json::json!({"Text": "parent done"}),
        serde_json::json!({"Done": {"stop": "stop"}}),
    ];
    let body: String = events.iter().map(|event| format!("{event}\n")).collect();
    std::fs::write(&replay, body).unwrap();

    let output = Command::new(bin())
        .current_dir(&dir)
        .args([
            "--replay",
            replay.to_str().unwrap(),
            "--yes",
            "-p",
            "delegate",
        ])
        .output()
        .expect("spawn tilde");
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(std::fs::read_to_string(dir.join("a.txt")).unwrap(), "new\n");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("parent done"), "{stdout}");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("tool: worker"), "{stderr}");
    assert!(stderr.contains("tool ok: worker"), "{stderr}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn no_subagent_disables_worker_tool() {
    let dir = std::env::temp_dir().join(format!("tilde-no-subagent-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("a.txt"), "old\n").unwrap();
    let replay = dir.join("replay.jsonl");
    let worker_args = serde_json::json!({"prompt": "update a.txt", "description": "update a", "background": false})
        .to_string();
    let events = [
        serde_json::json!({"ToolCallDelta": {"index": 0, "id": "p1", "name": "worker", "arguments": worker_args}}),
        serde_json::json!({"Done": {"stop": "stop"}}),
        serde_json::json!({"Text": "parent done"}),
        serde_json::json!({"Done": {"stop": "stop"}}),
    ];
    let body: String = events.iter().map(|event| format!("{event}\n")).collect();
    std::fs::write(&replay, body).unwrap();

    let output = Command::new(bin())
        .current_dir(&dir)
        .args([
            "--no-subagent",
            "--replay",
            replay.to_str().unwrap(),
            "--yes",
            "-p",
            "delegate",
        ])
        .output()
        .expect("spawn tilde");
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(std::fs::read_to_string(dir.join("a.txt")).unwrap(), "old\n");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("unknown tool: worker"), "{stderr}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn replay_fixture_is_deterministic() {
    let fixture =
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/mock-stream.jsonl");
    let output = Command::new(bin())
        .args(["--replay", fixture.to_str().unwrap(), "-p", "hello"])
        .output()
        .expect("spawn tilde");
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        "Hello from recorded SSE.\n"
    );
}

#[test]
fn record_then_replay_round_trips() {
    let path = std::env::temp_dir().join(format!("tilde-record-{}.jsonl", std::process::id()));
    let record = Command::new(bin())
        .args(["--record", path.to_str().unwrap(), "-p", "hello"])
        .output()
        .expect("spawn record");
    assert!(record.status.success());
    assert!(path.exists());

    let replay = Command::new(bin())
        .args(["--replay", path.to_str().unwrap(), "-p", "hello"])
        .output()
        .expect("spawn replay");
    assert!(replay.status.success());
    let text = String::from_utf8_lossy(&replay.stdout);
    assert!(text.contains("Hello from the mock provider"), "{text}");

    let _ = std::fs::remove_file(path);
}

#[test]
fn json_mode_emits_typed_events() {
    let output = Command::new(bin())
        .args(["--json", "-p", "hello"])
        .output()
        .expect("spawn tilde");
    assert!(output.status.success());
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("RunStarted"), "{stdout}");
    assert!(stdout.contains("MessageDelta"), "{stdout}");
    assert!(stdout.contains("RunFinished"), "{stdout}");
    for line in stdout.lines().filter(|line| !line.trim().is_empty()) {
        serde_json::from_str::<serde_json::Value>(line).expect("valid JSON event line");
    }
}

#[test]
fn replay_tool_turn_executes_bash_with_yes() {
    let fixture =
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/mock-tool-stream.jsonl");
    let output = Command::new(bin())
        .args(["--replay", fixture.to_str().unwrap(), "--yes", "-p", "run"])
        .output()
        .expect("spawn tilde");
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&output.stdout), "done\n");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("tool: bash"), "{stderr}");
    assert!(stderr.contains("tool ok"), "{stderr}");
}

#[test]
fn auto_mode_runs_safe_tools_and_denies_risky_ones() {
    let safe =
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/mock-tool-stream.jsonl");
    let output = Command::new(bin())
        .args(["--auto", "--replay", safe.to_str().unwrap(), "-p", "run"])
        .output()
        .expect("spawn tilde");
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("tool ok"), "{stderr}");

    let risky = std::env::temp_dir().join(format!("tilde-auto-risky-{}.jsonl", std::process::id()));
    std::fs::write(
        &risky,
        concat!(
            "{\"ToolCallDelta\":{\"index\":0,\"id\":\"c\",\"name\":\"bash\",\"arguments\":\"{\\\"command\\\":\\\"git push origin main\\\"}\"}}\n",
            "{\"Done\":{\"stop\":\"stop\"}}\n",
            "{\"Text\":\"done\"}\n",
            "{\"Done\":{\"stop\":\"stop\"}}\n"
        ),
    )
    .unwrap();
    let output = Command::new(bin())
        .args(["--auto", "--replay", risky.to_str().unwrap(), "-p", "run"])
        .output()
        .expect("spawn tilde");
    let _ = std::fs::remove_file(&risky);
    assert!(output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("denied"), "{stderr}");
}

#[test]
fn plan_mode_denies_writes() {
    let fixture =
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/mock-write-stream.jsonl");
    let target = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../tui-approved.txt");
    let _ = std::fs::remove_file(&target);
    let output = Command::new(bin())
        .args(["--plan", "--replay", fixture.to_str().unwrap(), "-p", "run"])
        .output()
        .expect("spawn tilde");
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&output.stdout), "done\n");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("denied"), "{stderr}");
    assert!(!target.exists());
    let _ = std::fs::remove_file(target);
}

#[test]
fn plan_mode_allows_the_plan_tool_file() {
    let dir = std::env::temp_dir().join(format!(
        "tilde-plan-tool-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let fixture = dir.join("plan.jsonl");
    std::fs::write(
        &fixture,
        concat!(
            "{\"ToolCallDelta\":{\"index\":0,\"id\":\"p\",\"name\":\"plan\",\"arguments\":\"{\\\"content\\\":\\\"# Plan\\\\n1. Do it\\\"}\"}}\n",
            "{\"Done\":{\"stop\":\"stop\"}}\n",
            "{\"Text\":\"plan written\"}\n",
            "{\"Done\":{\"stop\":\"stop\"}}\n"
        ),
    )
    .unwrap();
    let output = Command::new(bin())
        .current_dir(&dir)
        .args([
            "--plan",
            "--replay",
            fixture.to_str().unwrap(),
            "-p",
            "plan",
        ])
        .output()
        .expect("spawn tilde");
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let plan_file = dir.join(".tilde/plans/plan.md");
    assert!(plan_file.is_file(), "plan file was not written");
    assert_eq!(
        std::fs::read_to_string(&plan_file).unwrap(),
        "# Plan\n1. Do it"
    );
    assert!(String::from_utf8_lossy(&output.stdout).contains("plan written"));
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn catastrophic_command_is_blocked_even_with_yes() {
    let fixture = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../fixtures/mock-catastrophic-stream.jsonl");
    let output = Command::new(bin())
        .args(["--yes", "--replay", fixture.to_str().unwrap(), "-p", "run"])
        .output()
        .expect("spawn tilde");
    assert!(output.status.success());
    assert_eq!(String::from_utf8_lossy(&output.stdout), "done\n");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("blocked"), "{stderr}");
    assert!(stderr.contains("tool error"), "{stderr}");
}

#[test]
fn session_file_round_trips_through_cli() {
    let path = std::env::temp_dir().join(format!("tilde-cli-session-{}.jsonl", std::process::id()));
    let _ = std::fs::remove_file(&path);
    let first = Command::new(bin())
        .args(["--session", path.to_str().unwrap(), "-p", "hello"])
        .output()
        .expect("spawn session");
    assert!(first.status.success());
    let body = std::fs::read_to_string(&path).unwrap();
    assert!(body.lines().count() >= 3, "{body}");

    let resumed = Command::new(bin())
        .args(["--resume", path.to_str().unwrap(), "-p", "again"])
        .output()
        .expect("spawn resume");
    assert!(resumed.status.success());
    let body = std::fs::read_to_string(&path).unwrap();
    assert!(body.lines().count() >= 5, "{body}");
    let _ = std::fs::remove_file(path);
}

#[test]
fn forks_a_session_and_resumes_the_branch() {
    let source = std::env::temp_dir().join(format!(
        "tilde-cli-fork-source-{}.jsonl",
        std::process::id()
    ));
    let target = std::env::temp_dir().join(format!(
        "tilde-cli-fork-target-{}.jsonl",
        std::process::id()
    ));
    let _ = std::fs::remove_file(&source);
    let _ = std::fs::remove_file(&target);

    let first = Command::new(bin())
        .args(["--session", source.to_str().unwrap(), "-p", "one"])
        .output()
        .expect("spawn source session");
    assert!(first.status.success());

    let fork = Command::new(bin())
        .args([
            "--fork",
            source.to_str().unwrap(),
            "--at",
            "2",
            "--session",
            target.to_str().unwrap(),
            "-p",
            "two",
        ])
        .output()
        .expect("spawn fork");
    assert!(
        fork.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&fork.stderr)
    );
    assert!(String::from_utf8_lossy(&fork.stderr).contains("forked session"));

    let branch = std::fs::read_to_string(&target).unwrap();
    assert!(branch.lines().count() >= 5, "{branch}");

    let resumed = Command::new(bin())
        .args(["--resume", target.to_str().unwrap(), "-p", "three"])
        .output()
        .expect("resume branch");
    assert!(resumed.status.success());
    let branch = std::fs::read_to_string(&target).unwrap();
    assert!(branch.lines().count() >= 7, "{branch}");

    let _ = std::fs::remove_file(source);
    let _ = std::fs::remove_file(target);
}

#[test]
fn gc_removes_unreferenced_session_blobs() {
    use std::sync::Arc;
    use tilde_core::{Message, Session, ToolResult};

    let path = std::env::temp_dir().join(format!("tilde-cli-gc-{}.jsonl", std::process::id()));
    let _ = std::fs::remove_file(&path);
    let (mut session, _) = Session::open(&path).unwrap();
    let blob_dir = session.blob_dir();
    std::fs::create_dir_all(&blob_dir).unwrap();
    let referenced = "c".repeat(64);
    let orphan = "d".repeat(64);
    std::fs::write(blob_dir.join(&referenced), "keep").unwrap();
    std::fs::write(blob_dir.join(&orphan), "remove").unwrap();
    session
        .append(&Message::tool(ToolResult {
            call_id: Arc::from("call"),
            content: format!("[full output: blob://{referenced}]"),
            is_error: false,
            usage: None,
            attachments: Vec::new(),
        }))
        .unwrap();
    drop(session);

    let output = Command::new(bin())
        .args(["--gc", "--session", path.to_str().unwrap()])
        .output()
        .expect("spawn gc");
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(blob_dir.join(&referenced).exists());
    assert!(!blob_dir.join(&orphan).exists());
    let _ = std::fs::remove_dir_all(blob_dir);
    let _ = std::fs::remove_file(path);
}

#[test]
fn forks_an_entry_path() {
    let source = std::env::temp_dir().join(format!(
        "tilde-cli-entry-source-{}.jsonl",
        std::process::id()
    ));
    let target = std::env::temp_dir().join(format!(
        "tilde-cli-entry-target-{}.jsonl",
        std::process::id()
    ));
    let _ = std::fs::remove_file(&source);
    let _ = std::fs::remove_file(&target);

    let first = Command::new(bin())
        .args(["--session", source.to_str().unwrap(), "-p", "one"])
        .output()
        .expect("spawn source session");
    assert!(first.status.success());

    let fork = Command::new(bin())
        .args([
            "--fork",
            source.to_str().unwrap(),
            "--entry",
            "2",
            "--session",
            target.to_str().unwrap(),
            "-p",
            "two",
        ])
        .output()
        .expect("spawn entry fork");
    assert!(
        fork.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&fork.stderr)
    );
    let body = std::fs::read_to_string(&target).unwrap();
    assert!(body.lines().count() >= 5, "{body}");
    assert!(body.contains("\"parent\":1") || body.contains("\"parent\": 1"));

    let _ = std::fs::remove_file(source);
    let _ = std::fs::remove_file(target);
}

#[test]
fn tree_and_leaf_switch_create_a_branch() {
    let path = std::env::temp_dir().join(format!("tilde-cli-tree-{}.jsonl", std::process::id()));
    let _ = std::fs::remove_file(&path);

    let first = Command::new(bin())
        .args(["--session", path.to_str().unwrap(), "-p", "one"])
        .output()
        .expect("spawn session");
    assert!(first.status.success());

    let tree = Command::new(bin())
        .args(["--tree", "--session", path.to_str().unwrap()])
        .output()
        .expect("spawn tree");
    assert!(tree.status.success());
    let tree_text = String::from_utf8_lossy(&tree.stdout);
    assert!(
        tree_text.contains("id\tparent\trole\tpreview"),
        "{tree_text}"
    );
    assert!(tree_text.contains("leaves:"), "{tree_text}");

    let branch = Command::new(bin())
        .args([
            "--leaf",
            "1",
            "--session",
            path.to_str().unwrap(),
            "-p",
            "branch",
        ])
        .output()
        .expect("spawn leaf branch");
    assert!(branch.status.success());

    let tree = Command::new(bin())
        .args(["--tree", "--session", path.to_str().unwrap()])
        .output()
        .expect("spawn tree");
    let tree_text = String::from_utf8_lossy(&tree.stdout);
    assert!(tree_text.contains("active: Some(4)"), "{tree_text}");
    assert!(tree_text.contains("branch"), "{tree_text}");

    let _ = std::fs::remove_file(path);
}

#[test]
fn deepseek_provider_uses_its_own_key_env() {
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let config =
        std::env::temp_dir().join(format!("tilde-deepseek-env-{}-{stamp}", std::process::id()));
    let output = Command::new(bin())
        .args(["--provider", "deepseek", "-p", "hi"])
        .env_remove("DEEPSEEK_API_KEY")
        .env("XDG_CONFIG_HOME", &config)
        .env("TILDE_AUTH_STORE", "file")
        .output()
        .expect("spawn deepseek");
    let _ = std::fs::remove_dir_all(&config);
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("DEEPSEEK_API_KEY"), "{stderr}");
    assert!(stderr.contains("tilde auth login deepseek"), "{stderr}");
    assert!(
        stderr.contains("deepseek-flash") || !stderr.contains("--model"),
        "{stderr}"
    );
}

#[test]
fn lists_deepseek_models_without_a_key() {
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let config =
        std::env::temp_dir().join(format!("tilde-list-config-{}-{stamp}", std::process::id()));
    let cache =
        std::env::temp_dir().join(format!("tilde-list-cache-{}-{stamp}", std::process::id()));
    let output = Command::new(bin())
        .args(["--provider", "deepseek", "--list-models"])
        .env_remove("DEEPSEEK_API_KEY")
        .env("TILDE_OFFLINE", "1")
        .env("TILDE_AUTH_STORE", "file")
        .env("XDG_CONFIG_HOME", &config)
        .env("XDG_CACHE_HOME", &cache)
        .output()
        .expect("spawn list models");
    let _ = std::fs::remove_dir_all(&config);
    let _ = std::fs::remove_dir_all(&cache);
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("deepseek-flash"), "{stdout}");
    assert!(stdout.contains("deepseek-v4-pro"), "{stdout}");
    assert!(stdout.contains("1M"), "{stdout}");
    assert!(stdout.contains("$0.15"), "{stdout}");
    assert!(stdout.contains("off-peak"), "{stdout}");
}

#[test]
fn version_is_available_without_runtime_setup() {
    let output = Command::new(bin())
        .arg("--version")
        .output()
        .expect("spawn tilde");
    assert!(output.status.success());
    assert!(String::from_utf8_lossy(&output.stdout)
        .contains(&format!("tilde {}", env!("CARGO_PKG_VERSION"))));
}

#[test]
fn auto_mode_allow_rule_permits_a_risky_command() {
    let fixture = std::env::temp_dir().join(format!(
        "tilde-auto-allow-{}-{}.jsonl",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::write(
        &fixture,
        concat!(
            "{\"ToolCallDelta\":{\"index\":0,\"id\":\"c\",\"name\":\"bash\",\"arguments\":\"{\\\"command\\\":\\\"python3 --version\\\"}\"}}\n",
            "{\"Done\":{\"stop\":\"stop\"}}\n",
            "{\"Text\":\"done\"}\n",
            "{\"Done\":{\"stop\":\"stop\"}}\n"
        ),
    )
    .unwrap();
    let config = std::env::temp_dir().join(format!("tilde-config-{}", std::process::id()));
    let output = Command::new(bin())
        .env("XDG_CONFIG_HOME", &config)
        .args([
            "--auto",
            "--allow",
            "Bash(python3:*)",
            "--replay",
            fixture.to_str().unwrap(),
            "-p",
            "run",
        ])
        .output()
        .expect("spawn tilde");
    let _ = std::fs::remove_file(&fixture);
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("tool ok"), "{stderr}");
    assert!(!stderr.contains("denied"), "{stderr}");
}

const TINY_PNG: &[u8] = &[
    0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x48, 0x44, 0x52,
    0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1f, 0x15, 0xc4,
    0x89, 0x00, 0x00, 0x00, 0x0a, 0x49, 0x44, 0x41, 0x54, 0x78, 0x9c, 0x63, 0x00, 0x01, 0x00, 0x00,
    0x05, 0x00, 0x01, 0x0d, 0x0a, 0x2d, 0xb4, 0x00, 0x00, 0x00, 0x00, 0x49, 0x45, 0x4e, 0x44, 0xae,
    0x42, 0x60, 0x82,
];

fn temp_file(name: &str, bytes: &[u8]) -> PathBuf {
    static NEXT_TEMP: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let serial = NEXT_TEMP.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "tilde-cli-attach-{}-{}-{}",
        std::process::id(),
        serial,
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join(name);
    std::fs::write(&path, bytes).unwrap();
    path
}

#[test]
fn attach_flag_loads_an_image_into_the_prompt() {
    let image = temp_file("tiny.png", TINY_PNG);
    let output = Command::new(bin())
        .args(["--attach", image.to_str().unwrap(), "-p", "describe"])
        .output()
        .expect("spawn tilde");
    let _ = std::fs::remove_file(&image);
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("Hello from the mock provider"), "{stdout}");
}

#[test]
fn attach_flag_accepts_pdf_and_rejects_unsupported_files_with_hints() {
    let text = temp_file("note.txt", b"hello\n");
    let output = Command::new(bin())
        .args(["--attach", text.to_str().unwrap(), "-p", "hi"])
        .output()
        .expect("spawn tilde");
    let _ = std::fs::remove_file(&text);
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("text/plain"), "{stderr}");
    assert!(stderr.contains("@path"), "{stderr}");

    let pdf = temp_file("spec.pdf", b"%PDF-1.7\n");
    let output = Command::new(bin())
        .args(["--attach", pdf.to_str().unwrap(), "-p", "summarize"])
        .output()
        .expect("spawn tilde");
    let _ = std::fs::remove_file(&pdf);
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let audio = temp_file("sound.wav", b"RIFF\x00\x00\x00\x00WAVEfmt ");
    let output = Command::new(bin())
        .args(["--attach", audio.to_str().unwrap(), "-p", "hi"])
        .output()
        .expect("spawn tilde");
    let _ = std::fs::remove_file(&audio);
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("audio/wav"), "{stderr}");
    assert!(stderr.contains("PDF documents"), "{stderr}");
}

#[test]
fn attach_flag_rejects_known_unsupported_modalities_before_provider_call() {
    let image = temp_file("tiny.png", TINY_PNG);
    let output = Command::new(bin())
        .args([
            "--provider",
            "deepseek",
            "--model",
            "deepseek-v4-pro",
            "--attach",
            image.to_str().unwrap(),
            "-p",
            "describe",
        ])
        .output()
        .expect("spawn tilde");
    let _ = std::fs::remove_file(&image);
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("does not accept image"), "{stderr}");

    let pdf = temp_file("spec.pdf", b"%PDF-1.7\n");
    let output = Command::new(bin())
        .args([
            "--provider",
            "deepseek",
            "--model",
            "deepseek-flash",
            "--attach",
            pdf.to_str().unwrap(),
            "-p",
            "summarize",
        ])
        .output()
        .expect("spawn tilde");
    let _ = std::fs::remove_file(&pdf);
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("does not accept document"), "{stderr}");
}

#[test]
fn attach_flag_rejects_tui_and_missing_files() {
    let image = temp_file("tiny.png", TINY_PNG);
    let output = Command::new(bin())
        .args(["--tui", "--attach", image.to_str().unwrap()])
        .output()
        .expect("spawn tilde");
    let _ = std::fs::remove_file(&image);
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("Ctrl+V or paste a file path"), "{stderr}");

    let output = Command::new(bin())
        .args(["--attach", "/definitely/missing/image.png", "-p", "hi"])
        .output()
        .expect("spawn tilde");
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("--attach"), "{stderr}");
}

#[test]
fn auto_mode_deny_rule_beats_an_allow_rule() {
    let fixture = std::env::temp_dir().join(format!(
        "tilde-auto-deny-{}-{}.jsonl",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::write(
        &fixture,
        concat!(
            "{\"ToolCallDelta\":{\"index\":0,\"id\":\"c\",\"name\":\"bash\",\"arguments\":\"{\\\"command\\\":\\\"python3 -c 'print(1)'\\\"}\"}}\n",
            "{\"Done\":{\"stop\":\"stop\"}}\n",
            "{\"Text\":\"done\"}\n",
            "{\"Done\":{\"stop\":\"stop\"}}\n"
        ),
    )
    .unwrap();
    let config = std::env::temp_dir().join(format!("tilde-config-deny-{}", std::process::id()));
    let output = Command::new(bin())
        .env("XDG_CONFIG_HOME", &config)
        .args([
            "--auto",
            "--allow",
            "Bash(python3 -c *)",
            "--deny",
            "Bash(python3 -c *)",
            "--replay",
            fixture.to_str().unwrap(),
            "-p",
            "run",
        ])
        .output()
        .expect("spawn tilde");
    let _ = std::fs::remove_file(&fixture);
    assert!(output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("denied"), "{stderr}");
}

#[test]
fn yolo_mode_still_honors_deny_rules() {
    let dir = std::env::temp_dir().join(format!(
        "tilde-yolo-deny-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let fixture = dir.join("write.jsonl");
    std::fs::write(
        &fixture,
        concat!(
            "{\"ToolCallDelta\":{\"index\":0,\"id\":\"c\",\"name\":\"write\",\"arguments\":\"{\\\"path\\\":\\\"denied.txt\\\",\\\"content\\\":\\\"x\\\"}\"}}\n",
            "{\"Done\":{\"stop\":\"stop\"}}\n",
            "{\"Text\":\"done\"}\n",
            "{\"Done\":{\"stop\":\"stop\"}}\n"
        ),
    )
    .unwrap();
    let output = Command::new(bin())
        .current_dir(&dir)
        .args([
            "--yes",
            "--deny",
            "Write(*)",
            "--replay",
            fixture.to_str().unwrap(),
            "-p",
            "run",
        ])
        .output()
        .expect("spawn tilde");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("denied by approval rule"), "{stderr}");
    assert!(
        !dir.join("denied.txt").exists(),
        "deny rule must block writes in yolo mode"
    );
    let _ = std::fs::remove_dir_all(&dir);
}
