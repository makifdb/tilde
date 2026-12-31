//! Model-facing `task` tool: launches a subagent (explorer or worker) and
//! registers it with the manager in [`crate::subagents`].

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex, Weak};
use tilde_core::{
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
use tilde_core::util::truncate_bytes;

const CHILD_ROLE: &str = "You are a read-only explorer subagent. Use only the provided read-only tools. Never modify files, run shell commands, or ask the user questions. Inspect the workspace and return concise findings with file paths and line numbers. State assumptions when the task is ambiguous.";
const WORKER_ROLE: &str = "You are a write-capable worker subagent sharing this workspace with the coordinator and other agents. Edit only files inside your assigned scope, and never modify protected project, build or CI files. If a workspace notice reports a peer change, check the current file before editing. You may run safe build, test and lint commands with bash, but never spawn more agents or ask the user questions. Return concise findings and list the files you changed.";
pub const DEFAULT_MAX_CONCURRENT_SUBAGENTS: usize = 20;
/// Soft turn budget for child agents when neither the call nor the profile
/// sets one. At the budget the child is asked to wrap up; at 1.5x it is forced
/// into a final text-only summary turn and returns a partial result.
pub const DEFAULT_SUBAGENT_TURN_BUDGET: u32 = 200;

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
            Self::Explorer => "Spawn a read-only explorer subagent (read/glob/grep/index/search) in the shared workspace. Runs in the background by default: the report arrives automatically, or pass background:false to wait. Safe in parallel; soft turn budget defaults to 200; resume with resume:<id>.",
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
        let web = shell.and_then(|shell| shell.web.clone());
        Arc::new(match self {
            Self::Explorer => crate::read_only_registry_with_web(search, web),
            Self::Worker => crate::worker_registry_with_shell_web(
                search,
                shell.and_then(|shell| shell.sandbox.clone()),
                shell.and_then(|shell| shell.jobs.clone()),
                web,
            ),
        })
    }
}

#[derive(Clone, Default)]
pub struct ShellConfig {
    pub sandbox: Option<Sandbox>,
    pub jobs: Option<Arc<JobManager>>,
    pub web: Option<Arc<crate::WebService>>,
}

#[derive(Debug, Deserialize)]
struct TaskArgs {
    prompt: String,
    #[serde(default)]
    description: Option<String>,
    #[serde(default)]
    max_turns: Option<u32>,
    #[serde(default)]
    turn_budget: Option<u32>,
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
                    "description": "Optional hard turn cap; the final turn summarizes and marks the run partial"
                },
                "turn_budget": {
                    "type": "integer",
                    "minimum": 0,
                    "description": "Optional soft turn budget (default 200): ask to wrap up at the budget and force a partial result at 1.5x; 0 disables"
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
        let prompt = args.prompt.trim().to_string();
        if prompt.is_empty() {
            return Err(ToolError::Message(
                "task prompt must not be empty".to_string(),
            ));
        }
        let background = args.background.unwrap_or(true);
        let overrides = ChildOverrides {
            model: optional_nonempty(args.model.as_deref(), "model")?,
            variant: optional_nonempty(args.variant.as_deref(), "variant")?,
            max_turns: args.max_turns,
            turn_budget: args.turn_budget,
            thinking: args.thinking,
        };
        if overrides.max_turns == Some(0) {
            return Err(ToolError::Message(
                "max_turns must be at least 1".to_string(),
            ));
        }

        let (plan, prefix) = if let Some(id) = args.resume {
            reject_resume_changes(&args)?;
            let plan = prepare_resume(
                self.launch_context(),
                id,
                prompt,
                background,
                overrides,
                cancel,
            )?;
            (plan, self.role.label_prefix().to_string())
        } else {
            let plan = self.prepare_new(ctx, &args, prompt, background, overrides, cancel)?;
            (plan, self.label_prefix())
        };

        if background {
            let (id, label) = (plan.id, plan.label.clone());
            tokio::spawn(async move {
                let _ = run_child(plan).await;
            });
            return Ok(ToolOutput::new(
                format!(
                    "started background {prefix} #{id} ({label})\nYou will receive the result automatically as an automated event when it finishes. Keep working on other tasks, or call task_result id={id} when you need it now. Do not poll."
                ),
                format!("{prefix}: background #{id} · Ctrl+B tasks"),
            ));
        }
        match run_child(plan).await {
            Ok(result) => Ok(task_result_output(result)),
            Err(failure) if matches!(failure.error, ToolError::Cancelled) => {
                Err(failure.into_error())
            }
            Err(failure) => Ok(failure.output()),
        }
    }
}

impl TaskTool {
    fn label_prefix(&self) -> String {
        self.profile
            .as_ref()
            .map(|profile| profile.name.clone())
            .unwrap_or_else(|| self.role.label_prefix().to_string())
    }

    fn launch_context(&self) -> LaunchContext {
        LaunchContext {
            role: self.role,
            provider: Arc::clone(&self.provider),
            config: lock_config(&self.config),
            manager: Arc::clone(&self.manager),
            permits: Arc::clone(&self.permits),
            profile: self.profile.clone(),
            shell: self.shell.clone(),
        }
    }

    /// Registers a new task and returns the plan that runs it.
    fn prepare_new(
        &self,
        ctx: &ToolContext,
        args: &TaskArgs,
        display_prompt: String,
        background: bool,
        mut overrides: ChildOverrides,
        cancel: CancellationToken,
    ) -> Result<ChildPlan, ToolError> {
        let isolation = parse_isolation(self.role, args.isolation.as_deref())?;
        let write_scope = match args.scope.as_deref() {
            Some(patterns) if self.role == SubagentRole::Worker => {
                Some(WriteScope::new(patterns).map_err(ToolError::Message)?)
            }
            _ => None,
        };
        let scope_patterns = write_scope
            .as_ref()
            .map(|scope| scope.patterns().to_vec())
            .unwrap_or_default();
        let mut prompt = display_prompt.clone();
        if write_scope.is_some() {
            prompt.push_str(&format!(
                "\n\nWrite scope: only workspace-relative paths matching these globs may be written or edited: {}",
                scope_patterns.join(", ")
            ));
        }
        let LaunchContext {
            role,
            provider,
            config,
            manager,
            permits,
            profile,
            shell,
        } = self.launch_context();
        if let Some(profile) = &profile {
            overrides.model = overrides.model.or_else(|| profile.model.clone());
            overrides.variant = overrides.variant.or_else(|| profile.variant.clone());
        }
        let config = build_child_config(&config, role, profile.as_ref(), &*provider, overrides);

        let seq = self.next_id.fetch_add(1, Ordering::Relaxed) + 1;
        let base_label = format!("{}-{seq}", self.label_prefix());
        let label = match args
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
                let mut child_context = ctx.child_context(label.clone());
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
        let cancel = child_cancel(background, &cancel);
        let notify_agent = ctx.agent_name().to_string();
        let (id, steering, run_token) = manager.register_scoped(
            role,
            label.clone(),
            display_prompt,
            background,
            config.model.clone(),
            config.reasoning_effort.clone(),
            cancel.clone(),
        );
        manager.attach_meta(
            id,
            TaskMeta {
                search: self.search,
                notify_agent: notify_agent.clone(),
                context_window_tokens: config.context_window_tokens,
                blob_dir: ctx.blob_dir().to_path_buf(),
                cwd: ctx.cwd().to_path_buf(),
                scope: scope_patterns,
                worktree: None,
                profile: profile.clone(),
            },
        );
        Ok(ChildPlan {
            role,
            provider,
            config,
            search: self.search,
            label,
            prompt,
            workspace,
            manager,
            id,
            background,
            permits,
            cancel,
            steering,
            notify_activity: ctx.activity_handle(),
            notify_agent,
            history: Vec::new(),
            run_token,
            profile,
            shell,
        })
    }
}

/// What a task tool contributes to every child it starts or resumes.
struct LaunchContext {
    role: SubagentRole,
    provider: Arc<dyn Provider>,
    config: AgentConfig,
    manager: Arc<SubagentManager>,
    permits: Arc<Semaphore>,
    profile: Option<AgentProfile>,
    shell: Option<ShellConfig>,
}

/// Per-call settings that take precedence over the parent's configuration.
#[derive(Default)]
struct ChildOverrides {
    max_turns: Option<u32>,
    turn_budget: Option<u32>,
    model: Option<String>,
    variant: Option<String>,
    thinking: Option<bool>,
}

fn lock_config(config: &StdMutex<AgentConfig>) -> AgentConfig {
    config
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .clone()
}

/// A background child outlives the parent turn; a foreground one ends with it.
fn child_cancel(background: bool, parent: &CancellationToken) -> CancellationToken {
    if background {
        CancellationToken::new()
    } else {
        parent.child_token()
    }
}

fn reject_resume_changes(args: &TaskArgs) -> Result<(), ToolError> {
    if args.scope.is_some() {
        return Err(ToolError::Message(
            "scope cannot be changed when resuming a task".to_string(),
        ));
    }
    match args.isolation.as_deref().map(str::trim) {
        None | Some("") | Some("shared") => Ok(()),
        Some(isolation) => Err(ToolError::Message(format!(
            "isolation cannot be changed when resuming a task ({isolation})"
        ))),
    }
}

fn parse_isolation(role: SubagentRole, value: Option<&str>) -> Result<Isolation, ToolError> {
    match value.map(str::trim) {
        None | Some("") | Some("shared") => Ok(Isolation::Shared),
        Some("worktree") if role == SubagentRole::Worker => Ok(Isolation::Worktree),
        Some("worktree") => Err(ToolError::Message(
            "worktree isolation is only supported on worker".to_string(),
        )),
        Some(other) => Err(ToolError::Message(format!(
            "unknown isolation {other:?}; use shared or worktree"
        ))),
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
        if let Some(info) = tilde_core::find_model(&provider.resolved_name(), &model) {
            config.context_window_tokens = info.context_window as usize;
        }
    }
    config.model = model;
}

fn build_child_config(
    base: &AgentConfig,
    role: SubagentRole,
    profile: Option<&AgentProfile>,
    provider: &dyn Provider,
    overrides: ChildOverrides,
) -> AgentConfig {
    let mut config = base.clone();
    config.max_turns = overrides
        .max_turns
        .or_else(|| profile.and_then(|profile| profile.max_turns))
        .unwrap_or(0);
    config.soft_turn_budget = overrides
        .turn_budget
        .or_else(|| profile.and_then(|profile| profile.turn_budget))
        .unwrap_or(DEFAULT_SUBAGENT_TURN_BUDGET);
    if let Some(model) = overrides.model {
        apply_model_override(&mut config, provider, model);
    }
    if let Some(variant) = overrides.variant {
        config.reasoning_effort = Some(variant);
    }
    if let Some(thinking) = overrides
        .thinking
        .or_else(|| profile.and_then(|profile| profile.thinking))
    {
        config.reasoning_effort = tilde_core::thinking_variant(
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
        tilde_core::base_system_prompt(parent)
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
