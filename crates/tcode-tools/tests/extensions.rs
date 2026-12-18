use futures_util::stream;
use serde_json::json;
use std::path::Path;
use tcode_core::{
    AgentConfig, AgentProfile, CompletionRequest, LspServerConfig, Provider, ProviderError,
    ProviderEvent, StopReason, Tool, ToolContext, ToolRegistry,
};
use tcode_tools::{
    edit::EditTool, plan::PlanTool, read::ReadTool, skills::SkillTool, task::TaskTool,
};
use tokio_util::sync::CancellationToken;

struct ScriptedProvider {
    events: Vec<ProviderEvent>,
}

#[async_trait::async_trait]
impl Provider for ScriptedProvider {
    fn name(&self) -> &str {
        "mock"
    }

    async fn stream(
        &self,
        _request: CompletionRequest,
        _cancel: CancellationToken,
    ) -> Result<
        futures_util::stream::BoxStream<'static, Result<ProviderEvent, ProviderError>>,
        ProviderError,
    > {
        let events: Vec<Result<ProviderEvent, ProviderError>> =
            self.events.iter().cloned().map(Ok).collect();
        Ok(Box::pin(stream::iter(events)))
    }
}

fn temp_dir(label: &str) -> std::path::PathBuf {
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "tcode-tools-ext-{label}-{}-{stamp}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[tokio::test]
async fn plan_tool_writes_only_under_plans_dir() {
    let dir = temp_dir("plan");
    let ctx = ToolContext::new(&dir, &[]).unwrap();
    let out = PlanTool
        .execute(
            &ctx,
            json!({"content": "# Plan\n1. Do it"}),
            CancellationToken::new(),
        )
        .await
        .unwrap();
    assert!(out.content.contains(".tcode/plans/plan.md"));
    assert!(dir.join(".tcode/plans/plan.md").is_file());
    assert_eq!(
        std::fs::read_to_string(dir.join(".tcode/plans/plan.md")).unwrap(),
        "# Plan\n1. Do it"
    );
    let named = PlanTool
        .execute(
            &ctx,
            json!({"content": "# Named", "path": "named.md"}),
            CancellationToken::new(),
        )
        .await
        .unwrap();
    assert!(named.content.contains(".tcode/plans/named.md"));
    assert_eq!(
        std::fs::read_to_string(dir.join(".tcode/plans/named.md")).unwrap(),
        "# Named"
    );
    let err = PlanTool
        .execute(
            &ctx,
            json!({"content": "nope", "path": "src/plan.md"}),
            CancellationToken::new(),
        )
        .await
        .unwrap_err();
    assert!(err.to_string().contains("plans"), "{err}");
    assert!(!dir.join("src/plan.md").exists());
    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test]
async fn skill_tool_lists_and_loads_skills() {
    let dir = temp_dir("skill");
    let skill_dir = dir.join(".tcode/skills/review");
    std::fs::create_dir_all(&skill_dir).unwrap();
    std::fs::write(
        skill_dir.join("SKILL.md"),
        "---\nname: review\ndescription: Review changes safely\n---\nRead the diff and report bugs.\n",
    )
    .unwrap();
    let ctx = ToolContext::new(&dir, &[]).unwrap();
    let listed = SkillTool
        .execute(&ctx, json!({}), CancellationToken::new())
        .await
        .unwrap();
    assert!(listed.content.contains("review"));
    assert!(listed.content.contains("Review changes safely"));
    let loaded = SkillTool
        .execute(
            &ctx,
            json!({"name": "review", "arguments": "src/lib.rs"}),
            CancellationToken::new(),
        )
        .await
        .unwrap();
    assert!(loaded.content.contains("Read the diff and report bugs."));
    assert!(loaded.content.contains("src/lib.rs"));
    let err = SkillTool
        .execute(&ctx, json!({"name": "missing"}), CancellationToken::new())
        .await
        .unwrap_err();
    assert!(err.to_string().contains("unknown skill"), "{err}");
    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test]
async fn edit_tolerates_indentation_and_runs_post_edit_diagnostics() {
    if std::process::Command::new("python3")
        .arg("--version")
        .output()
        .is_err()
    {
        return;
    }
    let dir = temp_dir("edit-lsp");
    let file = dir.join("lib.rs");
    std::fs::write(&file, "fn main() {\n    let x = 1;\n}\n").unwrap();
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/mock_lsp.py");
    let servers = vec![(
        "mock-lsp".to_string(),
        LspServerConfig {
            command: "python3".to_string(),
            args: vec![fixture.to_string_lossy().to_string()],
            extensions: vec!["rs".to_string()],
            language_id: Some("rust".to_string()),
            cwd: None,
        },
    )];
    let ctx = ToolContext::new(&dir, &[])
        .unwrap()
        .with_lsp_servers(servers);
    ReadTool
        .execute(&ctx, json!({"path": "lib.rs"}), CancellationToken::new())
        .await
        .unwrap();
    let out = EditTool
        .execute(
            &ctx,
            json!({"path": "lib.rs", "edits": [{"oldText": "\tlet x = 1;", "newText": "    let x = 2;"}]}),
            CancellationToken::new(),
        )
        .await
        .unwrap();
    assert!(
        out.content.contains("ignored indentation"),
        "{}",
        out.content
    );
    assert!(
        out.content.contains("LSP diagnostics (mock-lsp)"),
        "{}",
        out.content
    );
    assert!(out.content.contains("mock error"), "{}", out.content);
    let saved = std::fs::read_to_string(&file).unwrap();
    assert!(saved.contains("let x = 2;"), "{saved}");
    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test]
async fn custom_agent_profile_exposes_named_tool_and_runs() {
    let dir = temp_dir("custom-agent");
    let ctx = ToolContext::new(&dir, &[]).unwrap();
    let provider = std::sync::Arc::new(ScriptedProvider {
        events: vec![
            ProviderEvent::Text(std::sync::Arc::from("custom agent done")),
            ProviderEvent::Done {
                stop: StopReason::Stop,
            },
        ],
    });
    let profile = AgentProfile {
        name: "reviewer".to_string(),
        description: "Reviews code read-only".to_string(),
        system: "You are a careful reviewer.".to_string(),
        tools: vec!["read".to_string(), "grep".to_string()],
        model: None,
        variant: None,
        thinking: None,
        path: dir.join("reviewer.md"),
        scope: "project".to_string(),
    };
    let tool = TaskTool::custom(profile, provider, AgentConfig::default(), false);
    assert_eq!(tool.name(), "agent_reviewer");
    assert!(tool.description().contains("Reviews code read-only"));
    let review = tool
        .review(&json!({"prompt": "check it", "description": "review"}))
        .unwrap();
    assert!(
        review.summary.starts_with("reviewer:"),
        "{}",
        review.summary
    );
    let out = tool
        .execute(
            &ctx,
            json!({"prompt": "review the code", "background": false}),
            CancellationToken::new(),
        )
        .await
        .unwrap();
    assert!(out.content.contains("custom agent done"), "{}", out.content);
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn worker_registry_has_shell_and_profiles_filter_tools() {
    let registry = tcode_tools::worker_registry(false);
    let names: Vec<String> = registry.specs().into_iter().map(|spec| spec.name).collect();
    assert!(names.contains(&"bash".to_string()));
    assert!(!names.contains(&"task".to_string()));
    let mut profile = AgentProfile {
        name: "lite".to_string(),
        description: String::new(),
        system: "x".to_string(),
        tools: vec!["read".to_string()],
        model: None,
        variant: None,
        thinking: None,
        path: std::path::PathBuf::new(),
        scope: "user".to_string(),
    };
    assert!(profile.read_only());
    profile.tools.push("bash".to_string());
    assert!(!profile.read_only());
    let _ = ToolRegistry::new();
}
