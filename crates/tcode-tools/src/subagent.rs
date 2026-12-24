//! Model-facing `task` tool: launches a subagent (explorer or worker) and
//! registers it with the manager in [`crate::subagents`].

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex, Weak};
use tcode_core::{
    is_protected_write, Agent, AgentConfig, AgentEvent, AgentProfile, ApprovalOutcome,
    ApprovalPolicy, ApprovalRequest, Approver, Message, OutputBudget, Provider, RiskLevel, RunEnd,
    Tool, ToolContext, ToolError, ToolOutput, ToolRegistry, ToolReview, ToolTier, Usage,
    UserPrompt, WorkspaceActivity, WriteScope,
};
use tokio::sync::{mpsc, Semaphore};
use tokio_util::sync::CancellationToken;

use crate::helpers::parse_args;
use crate::jobs::JobManager;
use crate::sandbox::Sandbox;
use crate::subagents::{
    BackgroundDelivery, ResumeLauncher, ResumeState, ResumeWorktree, SubagentManager,
    SubagentResult, SubagentStatus, TaskMeta,
};
use tcode_core::util::truncate_bytes;

const CHILD_ROLE: &str = "You are a read-only explorer subagent. Use only the provided read-only tools. Never modify files, run shell commands, or ask the user questions. Inspect the workspace and return concise findings with file paths and line numbers. State assumptions when the task is ambiguous.";
const WORKER_ROLE: &str = "You are a write-capable worker subagent sharing this workspace with the coordinator and other agents. Edit only files inside your assigned scope, and never modify protected project, build or CI files. If a workspace notice reports a peer change, check the current file before editing. You may run safe build, test and lint commands with bash, but never spawn more agents or ask the user questions. Return concise findings and list the files you changed.";
pub const DEFAULT_MAX_CONCURRENT_SUBAGENTS: usize = 20;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum SubagentRole {
    Explorer,
    Worker,
}

impl SubagentRole {
    pub fn tool_name(self) -> &'static str {
        match self {
            Self::Explorer => "task",
            Self::Worker => "worker",
        }
    }

    pub fn label_prefix(self) -> &'static str {
        match self {
            Self::Explorer => "task",
            Self::Worker => "worker",
        }
    }

    fn description(self) -> &'static str {
        match self {
            Self::Explorer => "Spawn a read-only explorer subagent (read/glob/grep/index/search) in the shared workspace. Runs in the background by default: the report arrives automatically, or pass background:false to wait. Safe in parallel; no default turn cap; resume with resume:<id>.",
            Self::Worker => "Spawn a write-capable worker subagent (read/glob/grep/index/search/write/edit/bash) in the shared workspace. Runs in the background by default: the report arrives automatically, or pass background:false to wait. Parallel workers share file guards and undo snapshots; bash allows safe build/test/lint commands only; resume with resume:<id>.",
        }
    }

    fn system_role(self) -> &'static str {
        match self {
            Self::Explorer => CHILD_ROLE,
            Self::Worker => WORKER_ROLE,
        }
    }

    fn tier(self) -> ToolTier {
        match self {
            Self::Explorer => ToolTier::Read,
            Self::Worker => ToolTier::Write,
        }
    }

    fn risk(self) -> RiskLevel {
        match self {
            Self::Explorer => RiskLevel::Low,
            Self::Worker => RiskLevel::Confirm,
        }
    }

    fn approver(self) -> Arc<dyn Approver> {
        match self {
            Self::Explorer => Arc::new(ApprovalPolicy::ReadOnly),
            Self::Worker => Arc::new(WorkerApprover),
        }
    }

    fn registry_with_shell(self, search: bool, shell: Option<&ShellConfig>) -> Arc<ToolRegistry> {
        Arc::new(match self {
            Self::Explorer => crate::read_only_registry(search),
            Self::Worker => crate::worker_registry_with_shell(
                search,
                shell.and_then(|shell| shell.sandbox.clone()),
                shell.and_then(|shell| shell.jobs.clone()),
            ),
        })
    }
}

#[derive(Clone, Default)]
pub struct ShellConfig {
    pub sandbox: Option<Sandbox>,
    pub jobs: Option<Arc<JobManager>>,
}

#[derive(Debug, Deserialize)]
struct TaskArgs {
    prompt: String,
    #[serde(default)]
    description: Option<String>,
    #[serde(default)]
    max_turns: Option<u32>,
    #[serde(default)]
    scope: Option<Vec<String>>,
    #[serde(default)]
    background: Option<bool>,
    #[serde(default)]
    model: Option<String>,
    #[serde(default)]
    variant: Option<String>,
    #[serde(default)]
    thinking: Option<bool>,
    #[serde(default)]
    isolation: Option<String>,
    #[serde(default)]
    resume: Option<u64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Isolation {
    Shared,
    Worktree,
}

enum ChildWorkspace {
    Shared(ToolContext),
    Worktree(WorktreeSpec),
    WorktreeResume {
        context: ToolContext,
        info: ResumeWorktree,
    },
}

#[derive(Debug)]
struct RunFailure {
    error: ToolError,
    usage: Usage,
}

impl RunFailure {
    fn new(error: ToolError, usage: Usage) -> Self {
        Self { error, usage }
    }

    fn into_error(self) -> ToolError {
        self.error
    }

    fn output(self) -> ToolOutput {
        let content = self.error.to_string();
        ToolOutput::error(content, "task failed").with_usage(self.usage)
    }
}

pub struct TaskTool {
    role: SubagentRole,
    provider: Arc<dyn Provider>,
    config: Arc<StdMutex<AgentConfig>>,
    search: bool,
    permits: Arc<Semaphore>,
    manager: Arc<SubagentManager>,
    next_id: AtomicU64,
    profile: Option<AgentProfile>,
    custom_name: Option<String>,
    custom_description: Option<String>,
    shell: Option<ShellConfig>,
}

impl TaskTool {
    pub fn new(provider: Arc<dyn Provider>, config: AgentConfig, search: bool) -> Self {
        Self::with_role(SubagentRole::Explorer, provider, config, search)
    }

    pub fn worker(provider: Arc<dyn Provider>, config: AgentConfig, search: bool) -> Self {
        Self::with_role(SubagentRole::Worker, provider, config, search)
    }

    /// Creates a task tool for a custom Markdown agent profile. The tool is
    /// named `agent_<name>` and uses the profile's system prompt, tool list,
    /// and model defaults.
    pub fn custom(
        profile: AgentProfile,
        provider: Arc<dyn Provider>,
        config: AgentConfig,
        search: bool,
    ) -> Self {
        let role = if profile.read_only() {
            SubagentRole::Explorer
        } else {
            SubagentRole::Worker
        };
        let name = format!("agent_{}", profile.name);
        let description = format!(
            "Spawn custom subagent `{}` ({}). Tools: {}. Runs in the shared workspace; background by default.",
            profile.name,
            if profile.description.is_empty() {
                "custom profile"
            } else {
                profile.description.as_str()
            },
            profile.tools.join(", ")
        );
        let mut tool = Self::with_role(role, provider, config, search);
        tool.custom_name = Some(name);
        tool.custom_description = Some(description);
        tool.profile = Some(profile);
        tool.install_launcher();
        tool
    }

    pub fn with_shell(mut self, shell: ShellConfig) -> Self {
        if let Some(jobs) = &shell.jobs {
            self.manager.set_job_manager(Arc::clone(jobs));
        }
        self.shell = Some(shell);
        self.install_launcher();
        self
    }

    pub fn with_role(
        role: SubagentRole,
        provider: Arc<dyn Provider>,
        config: AgentConfig,
        search: bool,
    ) -> Self {
        let tool = Self {
            role,
            provider,
            config: Arc::new(StdMutex::new(config)),
            search,
            permits: Arc::new(Semaphore::new(DEFAULT_MAX_CONCURRENT_SUBAGENTS)),
            manager: Arc::new(SubagentManager::new()),
            next_id: AtomicU64::new(0),
            profile: None,
            custom_name: None,
            custom_description: None,
            shell: None,
        };
        tool.install_launcher();
        tool
    }

    fn install_launcher(&self) {
        let tool = self
            .custom_name
            .clone()
            .unwrap_or_else(|| self.role.tool_name().to_string());
        self.manager.set_launcher(
            tool,
            Arc::new(TaskLauncher {
                role: self.role,
                provider: Arc::clone(&self.provider),
                config: Arc::clone(&self.config),
                search: self.search,
                permits: Arc::clone(&self.permits),
                manager: Arc::downgrade(&self.manager),
                profile: self.profile.clone(),
                shell: self.shell.clone(),
            }),
        );
    }

    /// Shares a concurrency budget between the explorer and worker tools.
    pub fn with_permits(mut self, permits: Arc<Semaphore>) -> Self {
        self.permits = permits;
        self.install_launcher();
        self
    }

    /// Shares one task registry between the tools and the TUI `/tasks` panel.
    pub fn with_manager(mut self, manager: Arc<SubagentManager>) -> Self {
        self.manager = manager;
        self.install_launcher();
        self
    }

    pub fn role(&self) -> SubagentRole {
        self.role
    }
}

#[async_trait]
impl Tool for TaskTool {
    fn name(&self) -> &str {
        self.custom_name
            .as_deref()
            .unwrap_or_else(|| self.role.tool_name())
    }

    fn description(&self) -> &str {
        self.custom_description
            .as_deref()
            .unwrap_or_else(|| self.role.description())
    }

    fn prompt_guidelines(&self) -> &'static [&'static str] {
        if self.custom_name.is_some() {
            return &["Give the subagent a complete prompt and clear scope; avoid overlapping writes and do not duplicate its work while it runs."];
        }
        match self.role {
            SubagentRole::Explorer => &["Use task for broad read-only exploration or parallel research that would otherwise flood your context. Give a complete prompt and do not duplicate work while it runs."],
            SubagentRole::Worker => &["Use worker for self-contained implementation within a clear scope. Give a complete prompt, avoid overlapping writes, and do not duplicate work while it runs."],
        }
    }

    fn schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "prompt": {
                    "type": "string",
                    "description": "Subagent instructions"
                },
                "description": {
                    "type": "string",
                    "description": "Short label for the task card"
                },
                "max_turns": {
                    "type": "integer",
                    "minimum": 1,
                    "description": "Optional turn cap; the final turn summarizes and marks the run partial"
                },
                "scope": {
                    "type": "array",
                    "items": { "type": "string" },
                    "description": "Workspace-relative write/edit globs (worker only); reads stay unrestricted"
                },
                "background": {
                    "type": "boolean",
                    "description": "Run in background (default true); the report arrives automatically. Set false to wait inline."
                },
                "model": {
                    "type": "string",
                    "description": "Optional model override"
                },
                "variant": {
                    "type": "string",
                    "description": "Optional thinking variant override (off, low, high, max)"
                },
                "thinking": {
                    "type": "boolean",
                    "description": "Optional thinking toggle"
                },
                "isolation": {
                    "type": "string",
                    "enum": ["shared", "worktree"],
                    "description": "Worker workspace isolation: shared (default) or a detached temp worktree"
                },
                "resume": {
                    "type": "integer",
                    "minimum": 1,
                    "description": "Resume a finished or partial task by id; prompt becomes the follow-up"
                }
            },
            "required": ["prompt"],
            "additionalProperties": false
        })
    }

    fn tier(&self) -> ToolTier {
        self.role.tier()
    }

    fn parallel_safe(&self) -> bool {
        true
    }

    fn on_model_change(&self, model: &str, reasoning_effort: Option<&str>) {
        let mut config = self
            .config
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        config.model = model.to_string();
        config.reasoning_effort = reasoning_effort.map(str::to_string);
    }

    fn review(&self, args: &Value) -> Result<ToolReview, ToolError> {
        let args: TaskArgs = parse_args(args.clone())?;
        let label = args.description.as_deref().unwrap_or(&args.prompt).trim();
        let prefix = self
            .profile
            .as_ref()
            .map(|profile| profile.name.clone())
            .unwrap_or_else(|| self.role.label_prefix().to_string());
        Ok(ToolReview::new(
            format!("{}: {}", prefix, truncate_bytes(label, 100)),
            self.role.risk(),
        ))
    }

    async fn execute(
        &self,
        ctx: &ToolContext,
        args: Value,
        cancel: CancellationToken,
    ) -> Result<ToolOutput, ToolError> {
        let args: TaskArgs = parse_args(args)?;
        let display_prompt = args.prompt.trim().to_string();
        if display_prompt.is_empty() {
            return Err(ToolError::Message(
                "task prompt must not be empty".to_string(),
            ));
        }
        let background = args.background.unwrap_or(true);
        let model_override = optional_nonempty(args.model.as_deref(), "model")?;
        let variant_override = optional_nonempty(args.variant.as_deref(), "variant")?;
        let max_turns = args.max_turns;
        if matches!(max_turns, Some(0)) {
            return Err(ToolError::Message(
                "max_turns must be at least 1".to_string(),
            ));
        }

        if let Some(resume_id) = args.resume {
            if args.scope.is_some() {
                return Err(ToolError::Message(
                    "scope cannot be changed when resuming a task".to_string(),
                ));
            }
            if let Some(isolation) = args
                .isolation
                .as_deref()
                .map(str::trim)
                .filter(|value| !value.is_empty() && *value != "shared")
            {
                return Err(ToolError::Message(format!(
                    "isolation cannot be changed when resuming a task ({isolation})"
                )));
            }
            let base_config = {
                let config = self
                    .config
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                config.clone()
            };
            let plan = prepare_resume(
                self.role,
                Arc::clone(&self.provider),
                base_config,
                self.search,
                Arc::clone(&self.manager),
                Arc::clone(&self.permits),
                resume_id,
                display_prompt,
                background,
                max_turns,
                model_override,
                variant_override,
                args.thinking,
                cancel.clone(),
                self.profile.clone(),
                self.shell.clone(),
            )?;
            let label = plan.label.clone();
            if background {
                tokio::spawn(async move {
                    let _ = execute_resume_plan(plan).await;
                });
                let prefix = self.role.label_prefix();
                return Ok(ToolOutput::new(
                    format!(
                        "started background {prefix} #{resume_id} ({label})\nYou will receive the result automatically as an automated event when it finishes. Keep working on other tasks, or call task_result id={resume_id} when you need it now. Do not poll."
                    ),
                        format!("{prefix}: background #{resume_id} · Ctrl+B tasks"),
                ));
            }
            let result = execute_resume_plan(plan).await;
            return match result {
                Ok(result) => Ok(task_result_output(result)),
                Err(failure) if matches!(failure.error, ToolError::Cancelled) => {
                    Err(failure.into_error())
                }
                Err(failure) => Ok(failure.output()),
            };
        }

        let isolation = match args.isolation.as_deref().map(str::trim) {
            None | Some("") | Some("shared") => Isolation::Shared,
            Some("worktree") => {
                if self.role != SubagentRole::Worker {
                    return Err(ToolError::Message(
                        "worktree isolation is only supported on worker".to_string(),
                    ));
                }
                Isolation::Worktree
            }
            Some(other) => {
                return Err(ToolError::Message(format!(
                    "unknown isolation {other:?}; use shared or worktree"
                )));
            }
        };
        let write_scope = if self.role == SubagentRole::Worker {
            match args.scope.as_deref() {
                Some(patterns) => Some(WriteScope::new(patterns).map_err(ToolError::Message)?),
                None => None,
            }
        } else {
            None
        };
        let scope_patterns = write_scope
            .as_ref()
            .map(|scope| scope.patterns().to_vec())
            .unwrap_or_default();
        let mut child_prompt = display_prompt.clone();
        if let Some(scope) = &write_scope {
            child_prompt.push_str(&format!(
                "\n\nWrite scope: only workspace-relative paths matching these globs may be written or edited: {}",
                scope.patterns().join(", ")
            ));
        }
        let base_config = {
            let config = self
                .config
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            config.clone()
        };
        let profile_model = self
            .profile
            .as_ref()
            .and_then(|profile| profile.model.clone());
        let profile_variant = self
            .profile
            .as_ref()
            .and_then(|profile| profile.variant.clone());
        let config = build_child_config(
            &base_config,
            self.role,
            self.profile.as_ref(),
            &*self.provider,
            max_turns,
            model_override.or(profile_model),
            variant_override.or(profile_variant),
            args.thinking,
        );

        let seq = self.next_id.fetch_add(1, Ordering::Relaxed) + 1;
        let prefix_label = self
            .profile
            .as_ref()
            .map(|profile| profile.name.clone())
            .unwrap_or_else(|| self.role.label_prefix().to_string());
        let base_label = format!("{prefix_label}-{seq}");
        let agent_label = match args
            .description
            .as_deref()
            .map(str::trim)
            .filter(|description| !description.is_empty())
        {
            Some(description) => format!("{base_label} ({})", truncate_bytes(description, 32)),
            None => base_label,
        };
        let workspace = match isolation {
            Isolation::Shared => {
                let mut child_context = ctx.child_context(agent_label.clone());
                if let Some(scope) = write_scope {
                    child_context = child_context.with_write_scope(scope);
                }
                ChildWorkspace::Shared(child_context)
            }
            Isolation::Worktree => ChildWorkspace::Worktree(WorktreeSpec {
                git: git_workspace(ctx.cwd())?,
                blob_dir: ctx.blob_dir().to_path_buf(),
                output_budget: ctx.output_budget(),
                scope: write_scope,
            }),
        };
        let run_cancel = if background {
            CancellationToken::new()
        } else {
            cancel.child_token()
        };
        let notify_activity = ctx.activity_handle();
        let notify_agent = ctx.agent_name().to_string();
        let (task_id, steering, run_token) = self.manager.register_scoped(
            self.role,
            agent_label.clone(),
            display_prompt,
            background,
            config.model.clone(),
            config.reasoning_effort.clone(),
            run_cancel.clone(),
        );
        self.manager.attach_meta(
            task_id,
            TaskMeta {
                search: self.search,
                notify_agent: notify_agent.clone(),
                context_window_tokens: config.context_window_tokens,
                blob_dir: ctx.blob_dir().to_path_buf(),
                cwd: ctx.cwd().to_path_buf(),
                scope: scope_patterns,
                worktree: None,
                profile: self.profile.clone(),
            },
        );

        if background {
            let role = self.role;
            let provider = Arc::clone(&self.provider);
            let search = self.search;
            let manager = Arc::clone(&self.manager);
            let permits = Arc::clone(&self.permits);
            let profile = self.profile.clone();
            let shell = self.shell.clone();
            let label_for_task = agent_label.clone();
            tokio::spawn(async move {
                let _ = run_child(
                    role,
                    provider,
                    config,
                    search,
                    label_for_task,
                    child_prompt,
                    workspace,
                    manager,
                    task_id,
                    true,
                    permits,
                    run_cancel,
                    steering,
                    notify_activity,
                    notify_agent,
                    Vec::new(),
                    run_token,
                    profile,
                    shell,
                )
                .await;
            });
            let prefix = prefix_label;
            return Ok(ToolOutput::new(
                format!(
                        "started background {prefix} #{task_id} ({agent_label})\nYou will receive the result automatically as an automated event when it finishes. Keep working on other tasks, or call task_result id={task_id} when you need it now. Do not poll."
                ),
                format!("{prefix}: background #{task_id} · Ctrl+B tasks"),
            ));
        }

        let result = run_child(
            self.role,
            Arc::clone(&self.provider),
            config,
            self.search,
            agent_label,
            child_prompt,
            workspace,
            Arc::clone(&self.manager),
            task_id,
            false,
            Arc::clone(&self.permits),
            run_cancel,
            steering,
            notify_activity,
            notify_agent,
            Vec::new(),
            run_token,
            self.profile.clone(),
            self.shell.clone(),
        )
        .await;
        match result {
            Ok(result) => Ok(task_result_output(result)),
            Err(failure) if matches!(failure.error, ToolError::Cancelled) => {
                Err(failure.into_error())
            }
            Err(failure) => Ok(failure.output()),
        }
    }
}

fn optional_nonempty(value: Option<&str>, name: &str) -> Result<Option<String>, ToolError> {
    match value {
        None => Ok(None),
        Some(text) if text.trim().is_empty() => {
            Err(ToolError::Message(format!("{name} must not be empty")))
        }
        Some(text) => Ok(Some(text.trim().to_string())),
    }
}

fn task_result_output(result: SubagentResult) -> ToolOutput {
    let mut output = ToolOutput::new(result.content, result.summary).with_usage(result.usage);
    if !result.trailer.is_empty() {
        output = output.with_trailer(result.trailer);
    }
    output
}

fn apply_model_override(config: &mut AgentConfig, provider: &dyn Provider, model: String) {
    if !config.context_window_pinned {
        if let Some(info) = tcode_core::find_model(&provider.resolved_name(), &model) {
            config.context_window_tokens = info.context_window as usize;
        }
    }
    config.model = model;
}

#[allow(clippy::too_many_arguments)]
fn build_child_config(
    base: &AgentConfig,
    role: SubagentRole,
    profile: Option<&AgentProfile>,
    provider: &dyn Provider,
    max_turns: Option<u32>,
    model_override: Option<String>,
    variant_override: Option<String>,
    thinking_override: Option<bool>,
) -> AgentConfig {
    let mut config = base.clone();
    config.max_turns = max_turns.unwrap_or(0);
    if let Some(model) = model_override {
        apply_model_override(&mut config, provider, model);
    }
    if let Some(variant) = variant_override {
        config.reasoning_effort = Some(variant);
    }
    if let Some(thinking) =
        thinking_override.or_else(|| profile.and_then(|profile| profile.thinking))
    {
        config.reasoning_effort = tcode_core::thinking_variant(
            &provider.resolved_name(),
            &config.model,
            config.reasoning_effort.as_deref(),
            thinking,
        );
    }
    config.system = Some(child_system_with(role, profile, base.system.as_deref()));
    config.auto_title = false;
    config
}

struct WorkerApprover;

#[async_trait]
impl Approver for WorkerApprover {
    async fn approve(
        &self,
        request: ApprovalRequest,
        cancel: CancellationToken,
    ) -> ApprovalOutcome {
        if cancel.is_cancelled() {
            return ApprovalOutcome::deny("approval cancelled");
        }
        if request.tier == ToolTier::Exec {
            let allowed = request.tool == "bash"
                && request
                    .args
                    .get("command")
                    .and_then(Value::as_str)
                    .is_some_and(|command| {
                        crate::bash_review::auto_exec_allowed_in(
                            command,
                            request.context.as_ref().map(|ctx| ctx.cwd.as_path()),
                        )
                    });
            if !allowed {
                return ApprovalOutcome::deny(
                    "worker subagents may only run safe build/test/lint commands",
                );
            }
        }
        if request.protected || is_protected_write(&request.tool, &request.args) {
            return ApprovalOutcome::deny("protected path requires the coordinator to edit it");
        }
        ApprovalOutcome::allow()
    }
}

fn child_prompt(parent: Option<&str>, role_prompt: &str) -> String {
    format!(
        "{}\n\n{role_prompt}",
        tcode_core::base_system_prompt(parent)
    )
}

fn child_system(role: SubagentRole, parent: Option<&str>) -> String {
    child_prompt(parent, role.system_role())
}

fn child_system_with(
    role: SubagentRole,
    profile: Option<&AgentProfile>,
    parent: Option<&str>,
) -> String {
    let role_prompt = profile
        .map(|profile| profile.system.as_str())
        .unwrap_or_else(|| role.system_role());
    child_prompt(parent, role_prompt)
}

fn profile_registry(
    profile: &AgentProfile,
    search: bool,
    shell: Option<&ShellConfig>,
) -> ToolRegistry {
    let mut registry = ToolRegistry::new();
    if profile.allows_tool("read") {
        registry.register(crate::read::ReadTool);
    }
    if profile.allows_tool("glob") {
        registry.register(crate::glob::GlobTool);
    }
    if profile.allows_tool("grep") {
        registry.register(crate::grep::GrepTool);
    }
    if profile.allows_tool("index") {
        registry.register(crate::index::IndexTool);
    }
    if search && profile.allows_tool("search") {
        registry.register(crate::search::SearchTool::default());
    }
    if profile.allows_tool("write") {
        registry.register(crate::write::WriteTool);
    }
    if profile.allows_tool("edit") {
        registry.register(crate::edit::EditTool);
    }
    if profile.allows_tool("bash") {
        let sandbox = shell.and_then(|shell| shell.sandbox.clone());
        match shell.and_then(|shell| shell.jobs.clone()) {
            Some(jobs) => {
                registry.register(crate::bash::BashTool::with_jobs(sandbox, jobs.clone()));
                if !profile.read_only() {
                    registry.register(crate::jobs::JobTool::new(jobs));
                }
            }
            None => registry.register(crate::bash::BashTool::new(sandbox)),
        }
    }
    if profile.allows_tool("skill") {
        registry.register(crate::skills::SkillTool);
    }
    if profile.allows_tool("todo") {
        registry.register(crate::todo::TodoTool);
    }
    if profile.allows_tool("plan") {
        registry.register(crate::plan::PlanTool);
    }
    crate::tool_search::register_tool_search_if_needed(&mut registry);
    registry
}

mod resume;
mod run;
mod worktree;
use resume::*;
use run::*;
use worktree::*;

#[cfg(test)]
mod tests;
