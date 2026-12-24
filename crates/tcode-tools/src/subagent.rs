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

#[derive(Debug, Clone)]
struct GitWorkspace {
    repo_root: PathBuf,
    base_sha: String,
    main_dirty: bool,
}

struct WorktreeSpec {
    git: GitWorkspace,
    blob_dir: PathBuf,
    output_budget: OutputBudget,
    scope: Option<WriteScope>,
}

struct WorktreeSession {
    path: PathBuf,
    repo_root: PathBuf,
    base_sha: String,
    main_dirty: bool,
    finished: bool,
}

#[derive(Debug, Clone)]
struct WorktreeOutcome {
    path: Option<String>,
    trailer: Option<String>,
    changed_files: Option<Vec<String>>,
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

struct ResumePlan {
    role: SubagentRole,
    provider: Arc<dyn Provider>,
    config: AgentConfig,
    search: bool,
    label: String,
    prompt: String,
    workspace: ChildWorkspace,
    manager: Arc<SubagentManager>,
    id: u64,
    background: bool,
    permits: Arc<Semaphore>,
    cancel: CancellationToken,
    steering: Arc<StdMutex<VecDeque<UserPrompt>>>,
    notify_activity: Arc<WorkspaceActivity>,
    notify_agent: String,
    history: Vec<Message>,
    run_token: u64,
    profile: Option<AgentProfile>,
    shell: Option<ShellConfig>,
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

struct TaskLauncher {
    role: SubagentRole,
    provider: Arc<dyn Provider>,
    config: Arc<StdMutex<AgentConfig>>,
    search: bool,
    permits: Arc<Semaphore>,
    manager: Weak<SubagentManager>,
    profile: Option<AgentProfile>,
    shell: Option<ShellConfig>,
}

impl ResumeLauncher for TaskLauncher {
    fn launch(&self, id: u64, prompt: String) -> Result<(), String> {
        let manager = self
            .manager
            .upgrade()
            .ok_or_else(|| "task manager is no longer available".to_string())?;
        let config = self
            .config
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        let plan = prepare_resume(
            self.role,
            Arc::clone(&self.provider),
            config,
            self.search,
            manager,
            Arc::clone(&self.permits),
            id,
            prompt,
            true,
            None,
            None,
            None,
            None,
            CancellationToken::new(),
            self.profile.clone(),
            self.shell.clone(),
        )
        .map_err(|error| error.to_string())?;
        tokio::spawn(async move {
            let _ = execute_resume_plan(plan).await;
        });
        Ok(())
    }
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

fn fallback_partial_summary(messages: &[Message]) -> Option<String> {
    let mut parts = Vec::new();
    for message in messages.iter().rev() {
        for result in message.tool_results() {
            let text = result.content.trim();
            if !text.is_empty() {
                parts.push(truncate_bytes(text, 600));
                if parts.len() == 2 {
                    break;
                }
            }
        }
        if parts.len() == 2 {
            break;
        }
    }
    (!parts.is_empty()).then(|| {
        format!(
            "partial result (max turns reached; no final summary):\n{}",
            parts.join("\n---\n")
        )
    })
}

#[allow(clippy::too_many_arguments)]
fn prepare_resume(
    role: SubagentRole,
    provider: Arc<dyn Provider>,
    mut config: AgentConfig,
    _search: bool,
    manager: Arc<SubagentManager>,
    permits: Arc<Semaphore>,
    id: u64,
    prompt: String,
    background: bool,
    max_turns: Option<u32>,
    model_override: Option<String>,
    variant_override: Option<String>,
    thinking_override: Option<bool>,
    parent_cancel: CancellationToken,
    launcher_profile: Option<AgentProfile>,
    shell: Option<ShellConfig>,
) -> Result<ResumePlan, ToolError> {
    match manager.get(id) {
        None => {
            return Err(ToolError::Message(format!("no task #{id}")));
        }
        Some(entry) if !entry.status.is_finished() => {
            return Err(ToolError::Message(format!(
                "task #{id} is {}; send it a steering message instead of resuming",
                entry.status.label()
            )));
        }
        Some(entry) if entry.status == SubagentStatus::Cancelled => {
            return Err(ToolError::Message(format!(
                "task #{id} was cancelled and cannot be resumed"
            )));
        }
        Some(_) => {}
    }
    let snapshot = manager
        .resume_snapshot(id)
        .ok_or_else(|| ToolError::Message(format!("task #{id} has no saved history to resume")))?;
    if snapshot.role != role {
        return Err(ToolError::Message(format!(
            "task #{id} is a {} task; use `{}` with resume={id}",
            snapshot.role.label_prefix(),
            snapshot.role.tool_name()
        )));
    }
    let snapshot_profile = snapshot
        .profile
        .as_ref()
        .map(|profile| profile.name.as_str());
    let launcher_profile_name = launcher_profile
        .as_ref()
        .map(|profile| profile.name.as_str());
    if snapshot_profile != launcher_profile_name {
        let expected = snapshot_profile
            .map(|name| format!("agent_{name}"))
            .unwrap_or_else(|| snapshot.role.tool_name().to_string());
        return Err(ToolError::Message(format!(
            "task #{id} belongs to `{expected}`; use `{expected}` with resume={id}"
        )));
    }
    let profile = snapshot.profile.clone().or(launcher_profile);
    if let Some(model) = model_override {
        apply_model_override(&mut config, &*provider, model);
    } else {
        config.model = snapshot.model.clone();
        config.context_window_tokens = snapshot.context_window_tokens;
    }
    if let Some(variant) = variant_override {
        config.reasoning_effort = Some(variant);
    } else {
        config.reasoning_effort = snapshot.variant.clone();
    }
    if let Some(thinking) =
        thinking_override.or_else(|| profile.as_ref().and_then(|profile| profile.thinking))
    {
        config.reasoning_effort = tcode_core::thinking_variant(
            &provider.resolved_name(),
            &config.model,
            config.reasoning_effort.as_deref(),
            thinking,
        );
    }
    config.max_turns = max_turns.unwrap_or(0);
    config.system = Some(if let Some(profile) = profile.as_ref() {
        child_system_with(role, Some(profile), config.system.as_deref())
    } else {
        child_system(role, config.system.as_deref())
    });
    config.auto_title = false;
    let meta_scope = snapshot
        .context
        .write_scope()
        .map(|scope| scope.patterns().to_vec())
        .unwrap_or_default();
    let meta_cwd = snapshot.context.cwd().to_path_buf();
    let meta_blob_dir = snapshot.context.blob_dir().to_path_buf();
    let meta_notify_agent = snapshot.notify_agent.clone();
    let meta_search = snapshot.search;
    let meta_context_window = snapshot.context_window_tokens;
    let meta_worktree = snapshot.worktree.clone();

    let ResumeState {
        label,
        search,
        context,
        messages: history,
        notify_agent,
        worktree,
        ..
    } = snapshot;
    let notify_activity = context.activity_handle();
    let workspace = match worktree {
        Some(info) => {
            let path = context.cwd().to_path_buf();
            if !path.exists() {
                return Err(ToolError::Message(format!(
                    "worktree for task #{id} no longer exists: {}",
                    path.display()
                )));
            }
            ChildWorkspace::WorktreeResume { context, info }
        }
        None => ChildWorkspace::Shared(context),
    };
    let run_cancel = if background {
        CancellationToken::new()
    } else {
        parent_cancel.child_token()
    };
    let (steering, run_token) = manager
        .start_resume_scoped(id, background, prompt.clone(), run_cancel.clone())
        .map_err(ToolError::Message)?;
    manager.attach_meta(
        id,
        TaskMeta {
            search: meta_search,
            notify_agent: meta_notify_agent,
            context_window_tokens: meta_context_window,
            blob_dir: meta_blob_dir,
            cwd: meta_cwd,
            scope: meta_scope,
            worktree: meta_worktree,
            profile: profile.clone(),
        },
    );
    Ok(ResumePlan {
        role,
        provider,
        config,
        search,
        label,
        prompt,
        workspace,
        manager,
        id,
        background,
        permits,
        cancel: run_cancel,
        steering,
        notify_activity,
        notify_agent,
        history,
        run_token,
        profile,
        shell,
    })
}

async fn execute_resume_plan(plan: ResumePlan) -> Result<SubagentResult, RunFailure> {
    let ResumePlan {
        role,
        provider,
        config,
        search,
        label,
        prompt,
        workspace,
        manager,
        id,
        background,
        permits,
        cancel,
        steering,
        notify_activity,
        notify_agent,
        history,
        run_token,
        profile,
        shell,
    } = plan;
    run_child(
        role,
        provider,
        config,
        search,
        label,
        prompt,
        workspace,
        manager,
        id,
        background,
        permits,
        cancel,
        steering,
        notify_activity,
        notify_agent,
        history,
        run_token,
        profile,
        shell,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn run_child(
    role: SubagentRole,
    provider: Arc<dyn Provider>,
    config: AgentConfig,
    search: bool,
    label: String,
    prompt: String,
    workspace: ChildWorkspace,
    manager: Arc<SubagentManager>,
    id: u64,
    background: bool,
    permits: Arc<Semaphore>,
    cancel: CancellationToken,
    steering: Arc<StdMutex<VecDeque<UserPrompt>>>,
    notify_activity: Arc<WorkspaceActivity>,
    notify_agent: String,
    history: Vec<Message>,
    run_token: u64,
    profile: Option<AgentProfile>,
    shell: Option<ShellConfig>,
) -> Result<SubagentResult, RunFailure> {
    let prefix = role.label_prefix();
    let permit = tokio::select! {
        _ = cancel.cancelled() => {
            notify_background(
                &manager,
                run_token,
                &notify_activity,
                &notify_agent,
                background,
                delivery_cancelled(role, id, &label, "", Usage::default()),
                format!("background {prefix} #{id} ({label}) was cancelled"),
            );
            manager.mark_cancelled_for(id, run_token);
            return Err(RunFailure::new(ToolError::Cancelled, Usage::default()));
        }
        permit = permits.acquire() => match permit {
            Ok(permit) => permit,
            Err(_) => {
                let message = "subagent concurrency pool is closed".to_string();
                notify_background(
                    &manager,
                    run_token,
                    &notify_activity,
                    &notify_agent,
                    background,
                    delivery_failed(
                        role,
                        id,
                        &label,
                        SubagentStatus::Failed,
                        &message,
                        Usage::default(),
                    ),
                    format!(
                        "background {prefix} #{id} ({label}) failed: {message}; use task_result id={id} for details"
                    ),
                );
                manager.fail_for(id, run_token, message.clone());
                return Err(RunFailure::new(
                    ToolError::Message(message),
                    Usage::default(),
                ));
            }
        },
    };
    let _permit = permit;
    manager.set_running_for(id, run_token);
    let (child_context, mut worktree) = match workspace {
        ChildWorkspace::Shared(ctx) => (ctx, None),
        ChildWorkspace::Worktree(spec) => match WorktreeSession::create(spec, &label, id) {
            Ok((ctx, session)) => (ctx, Some(session)),
            Err(error) => {
                let message = error.to_string();
                notify_background(
                    &manager,
                    run_token,
                    &notify_activity,
                    &notify_agent,
                    background,
                    delivery_failed(
                        role,
                        id,
                        &label,
                        SubagentStatus::Failed,
                        &message,
                        Usage::default(),
                    ),
                    format!(
                        "background {prefix} #{id} ({label}) failed: {message}; use task_result id={id} for details"
                    ),
                );
                manager.fail_for(id, run_token, message);
                return Err(RunFailure::new(error, Usage::default()));
            }
        },
        ChildWorkspace::WorktreeResume { context, info } => {
            let path = context.cwd().to_path_buf();
            (context, Some(WorktreeSession::resume(path, info)))
        }
    };
    let resume_model = config.model.clone();
    let resume_variant = config.reasoning_effort.clone();
    let resume_context_window = config.context_window_tokens;
    let resume_worktree = worktree.as_ref().map(|session| ResumeWorktree {
        repo_root: session.repo_root.clone(),
        base_sha: session.base_sha.clone(),
        main_dirty: session.main_dirty,
    });
    let child_activity = child_context.activity_handle();
    let cleanup = ChildActivityGuard {
        activity: Arc::clone(&child_activity),
        agent: label.clone(),
    };
    if let Some(info) = resume_worktree.clone() {
        manager.set_worktree_meta_for(id, run_token, child_context.cwd().to_path_buf(), info);
    }
    let resume_template = child_context.child_context(label.clone());
    let tools = if let Some(profile) = profile.as_ref() {
        Arc::new(profile_registry(profile, search, shell.as_ref()))
    } else {
        role.registry_with_shell(search, shell.as_ref())
    };
    let approver = if profile.as_ref().is_some_and(AgentProfile::read_only) {
        Arc::new(ApprovalPolicy::ReadOnly) as Arc<dyn Approver>
    } else {
        role.approver()
    };
    let (tx, mut rx) = mpsc::unbounded_channel();
    let mut agent = Agent::new(provider, config, tools, approver, child_context, tx)
        .with_own_undo_turn(false)
        .with_steering(steering);
    if !history.is_empty() {
        agent = agent.with_messages(history);
    }
    let collector_manager = Arc::clone(&manager);
    let collector = tokio::spawn(async move {
        let mut current = String::new();
        let mut last = String::new();
        let mut usage = Usage::default();
        let mut turns = 0u32;
        let mut error = None;
        while let Some(event) = rx.recv().await {
            match event {
                AgentEvent::MessageDelta { delta } => current.push_str(&delta),
                AgentEvent::MessageCompleted { .. } => {
                    if !current.trim().is_empty() {
                        let text = std::mem::take(&mut current);
                        collector_manager.record_assistant_for(id, run_token, turns, text.clone());
                        last = text;
                    } else {
                        current.clear();
                    }
                }
                AgentEvent::Usage(next) => {
                    usage.merge(next);
                    collector_manager.add_usage_for(id, run_token, next);
                }
                AgentEvent::TurnStarted { turn } => {
                    turns = turn;
                    collector_manager.set_turn_for(id, run_token, turn);
                }
                AgentEvent::ToolStarted {
                    call_id,
                    name,
                    preview,
                } => {
                    collector_manager.record_tool_start_for(
                        id,
                        run_token,
                        turns,
                        call_id.to_string(),
                        name.to_string(),
                        preview.clone(),
                    );
                    collector_manager.set_tool_for(
                        id,
                        run_token,
                        Some(format!("{name}: {}", truncate_bytes(&preview, 60))),
                    );
                }
                AgentEvent::ToolOutput { call_id, content } => {
                    collector_manager.record_tool_output_for(id, run_token, &call_id, content);
                }
                AgentEvent::ToolFinished {
                    call_id,
                    ok,
                    summary,
                    duration_ms,
                    ..
                } => {
                    collector_manager.record_tool_finish_for(
                        id,
                        run_token,
                        turns,
                        &call_id,
                        ok,
                        summary,
                        duration_ms,
                    );
                }
                AgentEvent::Error { message, .. } => {
                    collector_manager.record_error_for(id, run_token, turns, message.clone());
                    error = Some(message);
                }
                AgentEvent::RunFinished { .. } => break,
                _ => {}
            }
        }
        ChildRun {
            text: if current.trim().is_empty() {
                last
            } else {
                current
            },
            usage,
            turns,
            error,
        }
    });

    let status = agent.run(prompt, cancel).await;
    let child_messages = agent.messages().to_vec();
    drop(agent);
    let child = match collector.await {
        Ok(child) => child,
        Err(error) => {
            let worktree_note = worktree
                .as_mut()
                .map(|session| session.finish())
                .and_then(|outcome| outcome.path)
                .map(|path| format!("; partial changes kept at {path}"))
                .unwrap_or_default();
            let message = format!("subagent join failed: {error}{worktree_note}");
            notify_background(
                &manager,
                run_token,
                &notify_activity,
                &notify_agent,
                background,
                delivery_failed(
                    role,
                    id,
                    &label,
                    SubagentStatus::Failed,
                    &message,
                    Usage::default(),
                ),
                format!(
                    "background {prefix} #{id} ({label}) failed: {message}; use task_result id={id} for details"
                ),
            );
            manager.fail_for(id, run_token, message.clone());
            drop(cleanup);
            return Err(RunFailure::new(
                ToolError::Message(message),
                Usage::default(),
            ));
        }
    };
    let activity_changed = child_activity.changed_files_by(&label);
    let worktree_outcome = worktree.as_mut().map(|session| session.finish());
    let changed_files = worktree_outcome
        .as_ref()
        .and_then(|outcome| outcome.changed_files.clone())
        .unwrap_or(activity_changed);
    let worktree_note = worktree_outcome
        .as_ref()
        .and_then(|outcome| outcome.path.as_ref())
        .map(|path| format!("; changes kept at {path}"))
        .unwrap_or_default();
    let resume_allowed = resume_worktree.is_none()
        || worktree_outcome
            .as_ref()
            .is_some_and(|outcome| outcome.path.is_some());
    let mut resume_state = resume_allowed.then(|| ResumeState {
        role,
        label: label.clone(),
        model: resume_model,
        variant: resume_variant,
        search,
        context: resume_template,
        messages: child_messages.clone(),
        notify_agent: notify_agent.clone(),
        context_window_tokens: resume_context_window,
        worktree: resume_worktree,
        profile: profile.clone(),
    });
    let partial = match status {
        Ok(RunEnd::Completed) => false,
        Ok(RunEnd::MaxTurns) => true,
        Ok(RunEnd::Aborted) => {
            notify_background(
                &manager,
                run_token,
                &notify_activity,
                &notify_agent,
                background,
                delivery_cancelled(
                    role,
                    id,
                    &label,
                    worktree_note.trim_start_matches("; "),
                    child.usage,
                ),
                format!("background {prefix} #{id} ({label}) was cancelled{worktree_note}"),
            );
            manager.mark_cancelled_for(id, run_token);
            drop(cleanup);
            return Err(RunFailure::new(ToolError::Cancelled, child.usage));
        }
        Ok(RunEnd::Budget) => {
            if let Some(state) = resume_state.take() {
                manager.save_resume_for(id, run_token, state);
            }
            let message = format!("subagent budget exceeded{worktree_note}");
            notify_background(
                &manager,
                run_token,
                &notify_activity,
                &notify_agent,
                background,
                delivery_failed(
                    role,
                    id,
                    &label,
                    SubagentStatus::Failed,
                    &message,
                    child.usage,
                ),
                format!(
                    "background {prefix} #{id} ({label}) failed: {message}; use task_result id={id} for details"
                ),
            );
            manager.fail_for(id, run_token, message.clone());
            drop(cleanup);
            return Err(RunFailure::new(ToolError::Message(message), child.usage));
        }
        Ok(RunEnd::Error) => {
            if let Some(state) = resume_state.take() {
                manager.save_resume_for(id, run_token, state);
            }
            let message = format!(
                "{}{worktree_note}",
                child.error.unwrap_or_else(|| "subagent failed".to_string())
            );
            notify_background(
                &manager,
                run_token,
                &notify_activity,
                &notify_agent,
                background,
                delivery_failed(
                    role,
                    id,
                    &label,
                    SubagentStatus::Failed,
                    &message,
                    child.usage,
                ),
                format!(
                    "background {prefix} #{id} ({label}) failed: {message}; use task_result id={id} for details"
                ),
            );
            manager.fail_for(id, run_token, message.clone());
            drop(cleanup);
            return Err(RunFailure::new(ToolError::Message(message), child.usage));
        }
        Err(error) => {
            if let Some(state) = resume_state.take() {
                manager.save_resume_for(id, run_token, state);
            }
            let message = format!("subagent failed: {error}{worktree_note}");
            notify_background(
                &manager,
                run_token,
                &notify_activity,
                &notify_agent,
                background,
                delivery_failed(
                    role,
                    id,
                    &label,
                    SubagentStatus::Failed,
                    &message,
                    child.usage,
                ),
                format!(
                    "background {prefix} #{id} ({label}) failed: {message}; use task_result id={id} for details"
                ),
            );
            manager.fail_for(id, run_token, message.clone());
            drop(cleanup);
            return Err(RunFailure::new(ToolError::Message(message), child.usage));
        }
    };

    let mut text = child.text.trim().to_string();
    if text.is_empty() && partial {
        text = fallback_partial_summary(&child_messages).unwrap_or_else(|| {
            "partial result: max turns reached before a final summary was produced".to_string()
        });
    }
    let content = if text.is_empty() {
        "subagent returned no findings".to_string()
    } else {
        text
    };
    drop(cleanup);
    let tokens = child.usage.input.saturating_add(child.usage.output);
    let summary = if partial {
        format!(
            "{prefix}: {} turns (partial) · {tokens} tokens",
            child.turns
        )
    } else {
        format!("{prefix}: {} turns · {tokens} tokens", child.turns)
    };
    let mut trailers = Vec::new();
    if role == SubagentRole::Worker {
        if changed_files.is_empty() {
            trailers.push("files changed: none".to_string());
        } else {
            trailers.push(format!("files changed: {}", changed_files.join(", ")));
        }
    }
    let worktree_path = worktree_outcome
        .as_ref()
        .and_then(|outcome| outcome.path.clone());
    if let Some(outcome) = worktree_outcome {
        if let Some(extra) = outcome.trailer {
            trailers.push(extra);
        }
    }
    if partial {
        trailers.push(format!(
            "partial: max turns reached; resume with {prefix} resume={id}"
        ));
    }
    let trailer = trailers.join("\n");
    let result = SubagentResult {
        content,
        summary,
        trailer,
        usage: child.usage,
        changed_files,
        worktree: worktree_path,
        partial,
    };
    if let Some(state) = resume_state.take() {
        manager.save_resume_for(id, run_token, state);
    }
    if partial {
        notify_background(
            &manager,
            run_token,
            &notify_activity,
            &notify_agent,
            background,
            delivery_from_result(role, id, &label, SubagentStatus::Partial, &result),
            format!(
                "background {prefix} #{id} ({label}) finished partially (max turns reached); use task_result id={id} or resume it with {prefix} resume={id}"
            ),
        );
        manager.complete_partial_for(id, run_token, result.clone());
    } else {
        notify_background(
            &manager,
            run_token,
            &notify_activity,
            &notify_agent,
            background,
            delivery_from_result(role, id, &label, SubagentStatus::Completed, &result),
            format!(
                "background {prefix} #{id} ({label}) completed; use task_result id={id} to collect its findings"
            ),
        );
        manager.complete_for(id, run_token, result.clone());
    }
    Ok(result)
}

fn delivery_failed(
    role: SubagentRole,
    id: u64,
    label: &str,
    status: SubagentStatus,
    message: &str,
    usage: Usage,
) -> BackgroundDelivery {
    BackgroundDelivery {
        id,
        role,
        label: label.to_string(),
        status,
        content: String::new(),
        summary: String::new(),
        trailer: String::new(),
        error: Some(message.to_string()),
        usage,
    }
}

fn delivery_cancelled(
    role: SubagentRole,
    id: u64,
    label: &str,
    note: &str,
    usage: Usage,
) -> BackgroundDelivery {
    BackgroundDelivery {
        id,
        role,
        label: label.to_string(),
        status: SubagentStatus::Cancelled,
        content: String::new(),
        summary: String::new(),
        trailer: String::new(),
        error: (!note.is_empty()).then(|| note.to_string()),
        usage,
    }
}

fn delivery_from_result(
    role: SubagentRole,
    id: u64,
    label: &str,
    status: SubagentStatus,
    result: &SubagentResult,
) -> BackgroundDelivery {
    BackgroundDelivery {
        id,
        role,
        label: label.to_string(),
        status,
        content: result.content.clone(),
        summary: result.summary.clone(),
        trailer: result.trailer.clone(),
        error: None,
        usage: result.usage,
    }
}

fn notify_background(
    manager: &SubagentManager,
    run_token: u64,
    activity: &WorkspaceActivity,
    agent: &str,
    background: bool,
    delivery: BackgroundDelivery,
    fallback: String,
) {
    if !background {
        return;
    }
    if manager.deliver_background_for(run_token, delivery) {
        return;
    }
    activity.push_notice(agent, fallback);
}

struct ChildActivityGuard {
    activity: Arc<WorkspaceActivity>,
    agent: String,
}

impl Drop for ChildActivityGuard {
    fn drop(&mut self) {
        self.activity.clear_agent(&self.agent);
    }
}

fn git_output(cwd: &Path, args: &[&str]) -> Result<String, String> {
    let output = std::process::Command::new("git")
        .arg("-C")
        .arg(cwd)
        .args(args)
        .output()
        .map_err(|error| format!("git failed to start: {error}"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
        return Err(if stderr.is_empty() { stdout } else { stderr });
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

fn git_workspace(cwd: &Path) -> Result<GitWorkspace, ToolError> {
    let inside = git_output(cwd, &["rev-parse", "--is-inside-work-tree"]).map_err(|error| {
        ToolError::Message(format!(
            "worktree isolation requires a git repository: {error}"
        ))
    })?;
    if inside != "true" {
        return Err(ToolError::Message(
            "worktree isolation requires a git repository".to_string(),
        ));
    }
    let repo_root = PathBuf::from(
        git_output(cwd, &["rev-parse", "--show-toplevel"])
            .map_err(|error| ToolError::Message(format!("worktree repository root: {error}")))?,
    );
    let base_sha = git_output(&repo_root, &["rev-parse", "HEAD"]).map_err(|error| {
        ToolError::Message(format!(
            "worktree isolation requires a git repository with a HEAD commit: {error}"
        ))
    })?;
    let status = git_output(&repo_root, &["status", "--porcelain"]).unwrap_or_default();
    Ok(GitWorkspace {
        repo_root,
        base_sha,
        main_dirty: !status.trim().is_empty(),
    })
}

impl WorktreeSession {
    fn resume(path: PathBuf, info: ResumeWorktree) -> Self {
        Self {
            path,
            repo_root: info.repo_root,
            base_sha: info.base_sha,
            main_dirty: info.main_dirty,
            finished: false,
        }
    }

    fn create(spec: WorktreeSpec, label: &str, id: u64) -> Result<(ToolContext, Self), ToolError> {
        let hash = blake3::hash(spec.git.repo_root.as_os_str().as_encoded_bytes()).to_hex();
        let root = std::env::temp_dir().join("tcode-worktrees");
        std::fs::create_dir_all(&root).map_err(|error| {
            ToolError::Message(format!(
                "cannot create worktree root {}: {error}",
                root.display()
            ))
        })?;
        let path = root.join(format!("{}-{}-{}", &hash[..12], std::process::id(), id));
        if path.exists() {
            let _ = std::fs::remove_dir_all(&path);
        }
        let path_text = path.to_string_lossy().to_string();
        if let Err(error) = git_output(
            &spec.git.repo_root,
            &[
                "worktree",
                "add",
                "--detach",
                &path_text,
                &spec.git.base_sha,
            ],
        ) {
            return Err(ToolError::Message(format!(
                "cannot create worktree at {}: {error}",
                path.display()
            )));
        }
        let mut context = match ToolContext::new_with_blob_dir(&path, &[], &spec.blob_dir) {
            Ok(context) => context
                .with_output_budget(spec.output_budget)
                .with_agent_name(label),
            Err(error) => {
                let _ = git_output(
                    &spec.git.repo_root,
                    &["worktree", "remove", "--force", &path_text],
                );
                return Err(ToolError::Message(format!("worktree context: {error}")));
            }
        };
        if let Some(scope) = spec.scope {
            context = context.with_write_scope(scope);
        }
        Ok((
            context,
            Self {
                path,
                repo_root: spec.git.repo_root,
                base_sha: spec.git.base_sha,
                main_dirty: spec.git.main_dirty,
                finished: false,
            },
        ))
    }

    fn finish(&mut self) -> WorktreeOutcome {
        if self.finished {
            return WorktreeOutcome {
                path: None,
                trailer: None,
                changed_files: None,
            };
        }
        self.finished = true;
        let path_text = self.path.to_string_lossy().to_string();
        match git_output(&self.path, &["status", "--porcelain"]) {
            Ok(status) if status.trim().is_empty() => {
                let _ = git_output(
                    &self.repo_root,
                    &["worktree", "remove", "--force", &path_text],
                );
                WorktreeOutcome {
                    path: None,
                    trailer: None,
                    changed_files: Some(Vec::new()),
                }
            }
            Ok(status) => {
                let changed_files = status
                    .lines()
                    .filter_map(|line| {
                        let trimmed = line.trim_start();
                        let (_, path) = trimmed.split_once(char::is_whitespace)?;
                        let path = path.trim();
                        let path = path.rsplit(" -> ").next().unwrap_or(path);
                        let path = path.trim_matches('"').to_string();
                        (!path.is_empty()).then_some(path)
                    })
                    .collect::<Vec<_>>();
                let mut lines = vec![
                    format!("worktree: {}", self.path.display()),
                    format!("base: {}", self.base_sha),
                ];
                if self.main_dirty {
                    lines.push(
                        "note: worktree branched from HEAD; uncommitted main-checkout changes were not included"
                            .to_string(),
                    );
                }
                WorktreeOutcome {
                    path: Some(self.path.display().to_string()),
                    trailer: Some(lines.join("\n")),
                    changed_files: Some(changed_files),
                }
            }
            Err(error) => WorktreeOutcome {
                path: Some(self.path.display().to_string()),
                trailer: Some(format!(
                    "worktree: {}\nbase: {}\nnote: git status failed: {error}",
                    self.path.display(),
                    self.base_sha
                )),
                changed_files: None,
            },
        }
    }
}

impl Drop for WorktreeSession {
    fn drop(&mut self) {
        if self.finished {
            return;
        }
        let path_text = self.path.to_string_lossy().to_string();
        if let Ok(status) = git_output(&self.path, &["status", "--porcelain"]) {
            if status.trim().is_empty() {
                let _ = git_output(
                    &self.repo_root,
                    &["worktree", "remove", "--force", &path_text],
                );
            }
        }
    }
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

struct ChildRun {
    text: String,
    usage: Usage,
    turns: u32,
    error: Option<String>,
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

#[cfg(test)]
mod tests {
    use super::*;
    use tcode_core::{CompletionRequest, ProviderError, ProviderEvent, StopReason};
    use tcode_providers::ScriptedProvider;

    struct NamedProvider {
        name: &'static str,
    }

    #[async_trait::async_trait]
    impl Provider for NamedProvider {
        fn name(&self) -> &str {
            self.name
        }

        async fn stream(
            &self,
            _request: CompletionRequest,
            _cancel: CancellationToken,
        ) -> Result<
            futures_util::stream::BoxStream<'static, Result<ProviderEvent, ProviderError>>,
            ProviderError,
        > {
            Ok(Box::pin(futures_util::stream::empty()))
        }
    }

    fn read_turns(count: usize) -> Vec<Vec<ProviderEvent>> {
        (0..count)
            .map(|index| scripted_tool("read", &format!("c{index}"), r#"{"path":"a.txt"}"#))
            .collect()
    }

    fn provider(response: &str) -> Arc<dyn Provider> {
        Arc::new(ScriptedProvider::new(vec![vec![
            ProviderEvent::Usage(Usage {
                input: 10,
                output: 5,
                cache_read: 2,
                cache_write: 0,
                cost_usd: None,
            }),
            ProviderEvent::Text(Arc::from(response)),
            ProviderEvent::Done {
                stop: StopReason::Stop,
            },
        ]]))
    }

    fn scripted_tool(name: &str, id: &str, args: &str) -> Vec<ProviderEvent> {
        vec![
            ProviderEvent::ToolCallDelta {
                index: 0,
                id: Some(Arc::from(id)),
                name: Some(Arc::from(name)),
                arguments: Arc::from(args),
            },
            ProviderEvent::Done {
                stop: StopReason::Stop,
            },
        ]
    }

    fn scripted_text(text: &str) -> Vec<ProviderEvent> {
        vec![
            ProviderEvent::Text(Arc::from(text)),
            ProviderEvent::Done {
                stop: StopReason::Stop,
            },
        ]
    }

    #[tokio::test]
    async fn returns_child_findings_and_usage() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("README.md"), "hello\n").unwrap();
        let ctx = ToolContext::new(dir.path(), &[]).unwrap();
        let tool = TaskTool::new(
            provider("Found it.\nREADME.md:1"),
            AgentConfig::default(),
            false,
        );
        let out = tool
            .execute(
                &ctx,
                json!({"prompt": "find the readme", "description": "readme hunt", "background": false}),
                CancellationToken::new(),
            )
            .await
            .unwrap();
        assert!(
            out.content.contains("Found it.\nREADME.md:1"),
            "{}",
            out.content
        );
        assert_eq!(out.summary, "task: 1 turns · 15 tokens");
        assert_eq!(
            out.usage,
            Some(Usage {
                input: 10,
                output: 5,
                cache_read: 2,
                cache_write: 0,
                cost_usd: None,
            })
        );
    }

    #[tokio::test]
    async fn rejects_empty_prompt() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = ToolContext::new(dir.path(), &[]).unwrap();
        let tool = TaskTool::new(provider("unused"), AgentConfig::default(), false);
        let error = tool
            .execute(&ctx, json!({"prompt": "  "}), CancellationToken::new())
            .await
            .unwrap_err();
        assert!(error.to_string().contains("prompt"));
    }

    #[test]
    fn review_uses_description() {
        let tool = TaskTool::new(provider("unused"), AgentConfig::default(), false);
        let review = tool
            .review(&json!({"prompt": "long prompt", "description": "short"}))
            .unwrap();
        assert_eq!(review.summary, "task: short");
        assert_eq!(review.risk, RiskLevel::Low);
        assert!(tool.parallel_safe());
    }

    #[test]
    fn worker_tool_metadata_and_review() {
        let tool = TaskTool::worker(provider("unused"), AgentConfig::default(), false);
        assert_eq!(tool.name(), "worker");
        assert_eq!(tool.tier(), ToolTier::Write);
        assert!(tool.parallel_safe());
        let review = tool
            .review(&json!({"prompt": "long prompt", "description": "fix parser"}))
            .unwrap();
        assert_eq!(review.summary, "worker: fix parser");
        assert_eq!(review.risk, RiskLevel::Confirm);
    }

    #[tokio::test]
    async fn worker_edits_shared_file_and_undo_restores_it() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.txt");
        std::fs::write(&path, "hello\n").unwrap();
        let ctx = ToolContext::new(dir.path(), &[]).unwrap();
        let scripted = Arc::new(ScriptedProvider::new(vec![
            scripted_tool("read", "c1", r#"{"path":"a.txt"}"#),
            scripted_tool(
                "edit",
                "c2",
                r#"{"path":"a.txt","edits":[{"oldText":"hello","newText":"world"}]}"#,
            ),
            scripted_text("edited a.txt"),
        ]));
        let provider: Arc<dyn Provider> = scripted;
        let tool = TaskTool::worker(provider, AgentConfig::default(), false);
        let out = tool
            .execute(
                &ctx,
                json!({"prompt": "edit a.txt", "description": "edit a", "background": false}),
                CancellationToken::new(),
            )
            .await
            .unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "world\n");
        assert!(out.content.contains("edited a.txt"), "{}", out.content);
        assert_eq!(out.trailer, "files changed: a.txt");
        assert_eq!(out.summary, "worker: 3 turns · 0 tokens");
        assert_eq!(ctx.snapshots().undo_last_turn(), 1);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "hello\n");
    }

    #[tokio::test]
    async fn worker_scope_is_enforced_and_passed_to_child() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("src")).unwrap();
        std::fs::write(dir.path().join("README.md"), "hello\n").unwrap();
        let ctx = ToolContext::new(dir.path(), &[]).unwrap();
        let scripted = Arc::new(ScriptedProvider::new(vec![
            scripted_tool("read", "c1", r#"{"path":"README.md"}"#),
            scripted_tool(
                "write",
                "c2",
                r#"{"path":"README.md","content":"blocked\n"}"#,
            ),
            scripted_tool(
                "write",
                "c3",
                r#"{"path":"src/new.txt","content":"allowed\n"}"#,
            ),
            scripted_text("done"),
        ]));
        let provider: Arc<dyn Provider> = scripted.clone();
        let tool = TaskTool::worker(provider, AgentConfig::default(), false);
        let out = tool
            .execute(
                &ctx,
                json!({"prompt": "update files", "scope": ["src/**"], "background": false}),
                CancellationToken::new(),
            )
            .await
            .unwrap();
        assert!(out.content.contains("done"), "{}", out.content);
        assert_eq!(
            std::fs::read_to_string(dir.path().join("README.md")).unwrap(),
            "hello\n"
        );
        assert_eq!(
            std::fs::read_to_string(dir.path().join("src/new.txt")).unwrap(),
            "allowed\n"
        );
        assert!(
            out.trailer.contains("files changed: src/new.txt"),
            "{}",
            out.trailer
        );
        let requests = scripted.requests();
        let first_prompt = requests[0]
            .messages
            .iter()
            .filter(|message| message.role == tcode_core::Role::User)
            .map(tcode_core::Message::text)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(first_prompt.contains("Write scope:"), "{first_prompt}");
        assert!(
            requests
                .iter()
                .flat_map(|request| request.messages.iter())
                .flat_map(|message| message.tool_results())
                .any(|result| result.is_error && result.content.contains("write scope")),
            "scope denial should reach the child"
        );
    }

    #[tokio::test]
    async fn worker_cannot_write_protected_files() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("Cargo.toml");
        std::fs::write(&path, "[package]\nname = \"demo\"\n").unwrap();
        let ctx = ToolContext::new(dir.path(), &[]).unwrap();
        let scripted = Arc::new(ScriptedProvider::new(vec![
            scripted_tool("read", "c1", r#"{"path":"Cargo.toml"}"#),
            scripted_tool(
                "write",
                "c2",
                r#"{"path":"Cargo.toml","content":"[package]\nname = \"changed\"\n"}"#,
            ),
            scripted_text("blocked"),
        ]));
        let provider: Arc<dyn Provider> = scripted.clone();
        let tool = TaskTool::worker(provider, AgentConfig::default(), false);
        let out = tool
            .execute(
                &ctx,
                json!({"prompt": "edit Cargo.toml", "background": false}),
                CancellationToken::new(),
            )
            .await
            .unwrap();
        assert!(out.content.contains("blocked"), "{}", out.content);
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "[package]\nname = \"demo\"\n"
        );
        assert!(
            out.trailer.contains("files changed: none"),
            "{}",
            out.trailer
        );
        let requests = scripted.requests();
        let denied = requests
            .iter()
            .flat_map(|request| request.messages.iter())
            .flat_map(|message| message.tool_results())
            .any(|result| result.is_error && result.content.contains("protected"));
        assert!(denied, "worker should see a protected-path denial");
    }

    #[tokio::test]
    async fn subagent_runs_in_background_by_default_and_delivers_report() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = ToolContext::new(dir.path(), &[]).unwrap();
        let scripted = Arc::new(ScriptedProvider::new(vec![scripted_text(
            "default background report",
        )]));
        let provider: Arc<dyn Provider> = scripted;
        let manager = Arc::new(SubagentManager::new());
        let delivered = Arc::new(StdMutex::new(Vec::new()));
        let captured = Arc::clone(&delivered);
        manager.set_delivery_listener(Arc::new(move |delivery| {
            captured.lock().unwrap().push(delivery);
        }));
        let tool = TaskTool::new(provider, AgentConfig::default(), false)
            .with_manager(Arc::clone(&manager));
        let out = tool
            .execute(
                &ctx,
                json!({"prompt": "default background check", "description": "bg check"}),
                CancellationToken::new(),
            )
            .await
            .unwrap();
        assert!(
            out.content.contains("started background task #1"),
            "{}",
            out.content
        );
        assert!(out.content.contains("automatically"), "{}", out.content);
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(2);
        loop {
            let done = manager
                .get(1)
                .is_some_and(|entry| entry.status == SubagentStatus::Completed);
            if done && !delivered.lock().unwrap().is_empty() {
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "background task timed out"
            );
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        let entry = manager.get(1).expect("task entry");
        assert!(entry.background);
        assert_eq!(entry.status, SubagentStatus::Completed);
        let delivered = delivered.lock().unwrap();
        assert_eq!(delivered.len(), 1);
        assert_eq!(delivered[0].id, 1);
        assert_eq!(delivered[0].status, SubagentStatus::Completed);
        assert!(delivered[0].content.contains("default background report"));
        assert!(delivered[0]
            .prompt_text()
            .contains("[background-task-result]"));
        drop(delivered);
        assert!(ctx.take_workspace_notices().is_empty());
    }

    #[tokio::test]
    async fn background_task_completes_queues_notice_and_collects_usage_once() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = ToolContext::new(dir.path(), &[]).unwrap();
        let scripted = Arc::new(ScriptedProvider::new(vec![vec![
            ProviderEvent::Usage(Usage {
                input: 7,
                output: 3,
                cache_read: 0,
                cache_write: 0,
                cost_usd: None,
            }),
            ProviderEvent::Text(Arc::from("background done")),
            ProviderEvent::Done {
                stop: StopReason::Stop,
            },
        ]]));
        let provider: Arc<dyn Provider> = scripted;
        let manager = Arc::new(SubagentManager::new());
        let tool = TaskTool::worker(provider, AgentConfig::default(), false)
            .with_manager(Arc::clone(&manager));
        let out = tool
            .execute(
                &ctx,
                json!({"prompt": "work in background", "background": true}),
                CancellationToken::new(),
            )
            .await
            .unwrap();
        assert!(
            out.content.contains("started background worker #1"),
            "{}",
            out.content
        );
        let entry = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            manager.wait(1, &CancellationToken::new()),
        )
        .await
        .expect("background task timed out")
        .unwrap();
        assert_eq!(entry.status.label(), "completed");
        assert_eq!(entry.result.as_ref().unwrap().content, "background done");
        let notices = ctx.take_workspace_notices();
        assert!(
            notices.iter().any(|notice| {
                notice.contains("background worker #1") && notice.contains("completed")
            }),
            "{notices:?}"
        );

        let result_tool = crate::subagents::TaskResultTool::new(Arc::clone(&manager));
        let collected = result_tool
            .execute(&ctx, json!({"id": 1}), CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(collected.content, "background done");
        assert_eq!(collected.trailer, "files changed: none");
        assert_eq!(
            collected.usage,
            Some(Usage {
                input: 7,
                output: 3,
                cache_read: 0,
                cache_write: 0,
                cost_usd: None,
            })
        );
        let again = result_tool
            .execute(&ctx, json!({"id": 1}), CancellationToken::new())
            .await
            .unwrap();
        assert!(again.usage.is_none());
    }

    #[tokio::test]
    async fn background_task_failure_is_reported_and_collected() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = ToolContext::new(dir.path(), &[]).unwrap();
        let scripted = Arc::new(ScriptedProvider::new(Vec::new()));
        let provider: Arc<dyn Provider> = scripted;
        let manager = Arc::new(SubagentManager::new());
        let tool = TaskTool::new(provider, AgentConfig::default(), false)
            .with_manager(Arc::clone(&manager));
        tool.execute(
            &ctx,
            json!({"prompt": "will fail", "background": true}),
            CancellationToken::new(),
        )
        .await
        .unwrap();
        let entry = tokio::time::timeout(
            std::time::Duration::from_secs(3),
            manager.wait(1, &CancellationToken::new()),
        )
        .await
        .expect("failed task timed out")
        .unwrap();
        assert_eq!(entry.status.label(), "failed");
        let notices = ctx.take_workspace_notices();
        assert!(
            notices
                .iter()
                .any(|notice| notice.contains("background task #1") && notice.contains("failed")),
            "{notices:?}"
        );
        let result_tool = crate::subagents::TaskResultTool::new(Arc::clone(&manager));
        let failed = result_tool
            .execute(&ctx, json!({"id": 1}), CancellationToken::new())
            .await
            .unwrap();
        assert!(failed.content.contains("failed"), "{}", failed.content);
    }

    #[tokio::test]
    async fn queued_background_task_can_be_steered_before_start() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = ToolContext::new(dir.path(), &[]).unwrap();
        let permits = Arc::new(Semaphore::new(0));
        let scripted = Arc::new(ScriptedProvider::new(vec![scripted_text("steered")]));
        let provider: Arc<dyn Provider> = scripted.clone();
        let manager = Arc::new(SubagentManager::new());
        let tool = TaskTool::new(provider, AgentConfig::default(), false)
            .with_permits(Arc::clone(&permits))
            .with_manager(Arc::clone(&manager));
        tool.execute(
            &ctx,
            json!({"prompt": "FIRST prompt", "background": true}),
            CancellationToken::new(),
        )
        .await
        .unwrap();
        manager.steer(1, "focus on parser").unwrap();
        permits.add_permits(1);
        let entry = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            manager.wait(1, &CancellationToken::new()),
        )
        .await
        .expect("steered task timed out")
        .unwrap();
        assert_eq!(entry.status.label(), "completed");
        let requests = scripted.requests();
        let user_text = requests[0]
            .messages
            .iter()
            .filter(|message| message.role == tcode_core::Role::User)
            .map(tcode_core::Message::text)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(user_text.contains("focus on parser"), "{user_text}");
    }

    #[tokio::test]
    async fn queued_background_task_can_be_cancelled() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = ToolContext::new(dir.path(), &[]).unwrap();
        let permits = Arc::new(Semaphore::new(0));
        let scripted = Arc::new(ScriptedProvider::new(vec![scripted_text("never")]));
        let provider: Arc<dyn Provider> = scripted.clone();
        let manager = Arc::new(SubagentManager::new());
        let tool = TaskTool::new(provider, AgentConfig::default(), false)
            .with_permits(Arc::clone(&permits))
            .with_manager(Arc::clone(&manager));
        tool.execute(
            &ctx,
            json!({"prompt": "queued", "background": true}),
            CancellationToken::new(),
        )
        .await
        .unwrap();
        assert!(manager.cancel(1));
        let entry = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            manager.wait(1, &CancellationToken::new()),
        )
        .await
        .expect("cancelled task timed out")
        .unwrap();
        assert_eq!(entry.status.label(), "cancelled");
        assert!(scripted.requests().is_empty());
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(1);
        let mut notices = Vec::new();
        loop {
            notices.extend(ctx.take_workspace_notices());
            if notices
                .iter()
                .any(|notice| notice.contains("background task #1") && notice.contains("cancelled"))
            {
                break;
            }
            if tokio::time::Instant::now() >= deadline {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        assert!(
            notices
                .iter()
                .any(|notice| notice.contains("background task #1"))
                && notices.iter().any(|notice| notice.contains("cancelled")),
            "{notices:?}"
        );
    }

    fn git(dir: &std::path::Path, args: &[&str]) {
        let output = std::process::Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .output()
            .expect("run git");
        assert!(
            output.status.success(),
            "git {args:?} failed: {}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }

    fn init_git_repo(dir: &std::path::Path) {
        git(dir, &["init", "-q"]);
        git(dir, &["config", "user.email", "test@example.com"]);
        git(dir, &["config", "user.name", "Test"]);
        std::fs::write(dir.join("a.txt"), "old\n").unwrap();
        git(dir, &["add", "a.txt"]);
        git(dir, &["commit", "-q", "-m", "init"]);
    }

    #[tokio::test]
    async fn worker_worktree_isolates_changes_and_reports_path() {
        let repo = tempfile::tempdir().unwrap();
        init_git_repo(repo.path());
        let ctx = ToolContext::new(repo.path(), &[]).unwrap();
        let scripted = Arc::new(ScriptedProvider::new(vec![
            scripted_tool("read", "c1", r#"{"path":"a.txt"}"#),
            scripted_tool("write", "c2", r#"{"path":"a.txt","content":"new\n"}"#),
            scripted_text("edited in worktree"),
        ]));
        let provider: Arc<dyn Provider> = scripted;
        let manager = Arc::new(SubagentManager::new());
        let tool = TaskTool::worker(provider, AgentConfig::default(), false)
            .with_manager(Arc::clone(&manager));
        let out = tool
            .execute(
                &ctx,
                json!({
                    "prompt": "edit a.txt",
                    "isolation": "worktree",
                    "description": "isolated edit",
                    "background": false
                }),
                CancellationToken::new(),
            )
            .await
            .unwrap();
        assert!(
            out.content.contains("edited in worktree"),
            "{}",
            out.content
        );
        assert_eq!(
            std::fs::read_to_string(repo.path().join("a.txt")).unwrap(),
            "old\n"
        );
        assert!(
            out.trailer.contains("files changed: a.txt"),
            "{}",
            out.trailer
        );
        assert!(out.trailer.contains("base: "), "{}", out.trailer);
        let worktree = out
            .trailer
            .lines()
            .find_map(|line| line.strip_prefix("worktree: "))
            .map(std::path::PathBuf::from)
            .expect("worktree path in trailer");
        assert_eq!(
            std::fs::read_to_string(worktree.join("a.txt")).unwrap(),
            "new\n"
        );
        let entry = manager.get(1).unwrap();
        assert_eq!(
            entry.result.as_ref().unwrap().worktree.as_deref(),
            Some(worktree.to_string_lossy().as_ref())
        );
        git(
            repo.path(),
            &["worktree", "remove", "--force", worktree.to_str().unwrap()],
        );
    }

    #[tokio::test]
    async fn clean_worktree_is_removed_after_worker_finishes() {
        let repo = tempfile::tempdir().unwrap();
        init_git_repo(repo.path());
        let ctx = ToolContext::new(repo.path(), &[]).unwrap();
        let scripted = Arc::new(ScriptedProvider::new(vec![scripted_text("only read")]));
        let provider: Arc<dyn Provider> = scripted;
        let tool = TaskTool::worker(provider, AgentConfig::default(), false);
        let out = tool
            .execute(
                &ctx,
                json!({"prompt": "inspect only", "isolation": "worktree", "background": false}),
                CancellationToken::new(),
            )
            .await
            .unwrap();
        assert!(
            out.trailer.contains("files changed: none"),
            "{}",
            out.trailer
        );
        assert!(!out.trailer.contains("worktree:"), "{}", out.trailer);
        let list = std::process::Command::new("git")
            .arg("-C")
            .arg(repo.path())
            .args(["worktree", "list"])
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&list.stdout);
        assert_eq!(text.lines().count(), 1, "{text}");
    }

    #[tokio::test]
    async fn worktree_isolation_requires_git_repository() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = ToolContext::new(dir.path(), &[]).unwrap();
        let scripted = Arc::new(ScriptedProvider::new(Vec::new()));
        let provider: Arc<dyn Provider> = scripted;
        let tool = TaskTool::worker(provider, AgentConfig::default(), false);
        let error = tool
            .execute(
                &ctx,
                json!({"prompt": "edit", "isolation": "worktree", "background": false}),
                CancellationToken::new(),
            )
            .await
            .unwrap_err();
        assert!(
            error.to_string().contains("requires a git repository"),
            "{error}"
        );
    }

    #[tokio::test]
    async fn per_call_model_and_variant_overrides_apply() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = ToolContext::new(dir.path(), &[]).unwrap();
        let scripted = Arc::new(ScriptedProvider::new(vec![scripted_text("ok")]));
        let provider: Arc<dyn Provider> = scripted.clone();
        let tool = TaskTool::new(
            provider,
            AgentConfig {
                model: "base-model".to_string(),
                reasoning_effort: Some("low".to_string()),
                ..Default::default()
            },
            false,
        );
        tool.execute(
            &ctx,
            json!({
                "prompt": "cheap scan",
                "model": "cheap-model",
                "variant": "off",
                "background": false
            }),
            CancellationToken::new(),
        )
        .await
        .unwrap();
        let requests = scripted.requests();
        assert_eq!(requests[0].model, "cheap-model");
        assert_eq!(requests[0].reasoning_effort.as_deref(), Some("off"));
        let error = tool
            .execute(
                &ctx,
                json!({"prompt": "x", "model": "   "}),
                CancellationToken::new(),
            )
            .await
            .unwrap_err();
        assert!(
            error.to_string().contains("model must not be empty"),
            "{error}"
        );
    }

    #[tokio::test]
    async fn model_changes_propagate_to_worker_requests() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = ToolContext::new(dir.path(), &[]).unwrap();
        let scripted = Arc::new(ScriptedProvider::new(vec![scripted_text("ok")]));
        let provider: Arc<dyn Provider> = scripted.clone();
        let tool = TaskTool::worker(
            provider,
            AgentConfig {
                model: "old-model".to_string(),
                reasoning_effort: Some("low".to_string()),
                ..Default::default()
            },
            false,
        );
        tool.on_model_change("new-model", Some("high"));
        tool.execute(
            &ctx,
            json!({"prompt": "check", "background": false}),
            CancellationToken::new(),
        )
        .await
        .unwrap();
        let requests = scripted.requests();
        assert_eq!(requests[0].model, "new-model");
        assert_eq!(requests[0].reasoning_effort.as_deref(), Some("high"));
    }

    #[test]
    fn child_prompts_inherit_base_and_append_role() {
        let default_base = tcode_core::base_system_prompt(None);
        let explorer = child_system(SubagentRole::Explorer, None);
        assert!(explorer.starts_with(default_base));
        assert!(explorer.ends_with(CHILD_ROLE));
        let custom = child_system(SubagentRole::Worker, Some("custom parent"));
        assert!(custom.starts_with("custom parent\n\n"));
        assert!(custom.ends_with(WORKER_ROLE));
        assert!(!custom.starts_with(default_base));
    }

    #[test]
    fn child_config_applies_thinking_toggle() {
        let base = AgentConfig {
            model: "deepseek-flash".to_string(),
            reasoning_effort: Some("low".to_string()),
            ..Default::default()
        };
        let provider = NamedProvider { name: "deepseek" };
        let config = build_child_config(
            &base,
            SubagentRole::Explorer,
            None,
            &provider,
            None,
            None,
            None,
            Some(true),
        );
        assert_eq!(config.reasoning_effort.as_deref(), Some("low"));
        let config = build_child_config(
            &base,
            SubagentRole::Explorer,
            None,
            &provider,
            None,
            None,
            None,
            Some(false),
        );
        assert_eq!(config.reasoning_effort.as_deref(), Some("off"));
        let mut off = base.clone();
        off.reasoning_effort = Some("off".to_string());
        let config = build_child_config(
            &off,
            SubagentRole::Explorer,
            None,
            &provider,
            None,
            None,
            None,
            Some(true),
        );
        assert_eq!(config.reasoning_effort.as_deref(), Some("high"));
    }

    #[test]
    fn child_config_has_no_hardcoded_context_or_turn_caps() {
        let base = AgentConfig {
            model: "deepseek-flash".to_string(),
            system_append: Some("append rules".to_string()),
            context_window_tokens: 321_000,
            keep_recent: 9,
            keep_recent_tokens: 44_000,
            max_turns: 100,
            ..Default::default()
        };
        let provider = NamedProvider { name: "deepseek" };
        let config = build_child_config(
            &base,
            SubagentRole::Explorer,
            None,
            &provider,
            None,
            None,
            None,
            None,
        );
        assert_eq!(config.max_turns, 0);
        assert_eq!(config.context_window_tokens, 321_000);
        assert_eq!(config.keep_recent, 9);
        assert_eq!(config.keep_recent_tokens, 44_000);
        assert_eq!(config.system_append.as_deref(), Some("append rules"));
        let config = build_child_config(
            &base,
            SubagentRole::Explorer,
            None,
            &provider,
            Some(5),
            Some("deepseek-flash".to_string()),
            None,
            None,
        );
        assert_eq!(config.max_turns, 5);
        assert_eq!(config.context_window_tokens, 1_048_576);
    }

    #[tokio::test]
    async fn subagent_runs_past_the_old_eight_turn_cap_by_default() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.txt"), "hello\n").unwrap();
        let ctx = ToolContext::new(dir.path(), &[]).unwrap();
        let mut scripts = read_turns(12);
        scripts.push(scripted_text("finished audit"));
        let scripted = Arc::new(ScriptedProvider::new(scripts));
        let provider: Arc<dyn Provider> = scripted.clone();
        let manager = Arc::new(SubagentManager::new());
        let tool = TaskTool::new(provider, AgentConfig::default(), false)
            .with_manager(Arc::clone(&manager));
        let out = tool
            .execute(
                &ctx,
                json!({"prompt": "audit", "background": false}),
                CancellationToken::new(),
            )
            .await
            .unwrap();
        assert_eq!(out.content, "finished audit");
        assert!(out.summary.starts_with("task: 13 turns"), "{}", out.summary);
        assert!(!out.trailer.contains("partial:"), "{}", out.trailer);
        assert_eq!(scripted.requests().len(), 13);
        let entry = manager.get(1).expect("task entry");
        assert_eq!(entry.status, SubagentStatus::Completed);
        assert!(!entry.result.unwrap().partial);
    }

    #[tokio::test]
    async fn max_turns_forces_final_text_summary_and_returns_partial_result() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.txt"), "hello\n").unwrap();
        let ctx = ToolContext::new(dir.path(), &[]).unwrap();
        let mut scripts = read_turns(7);
        scripts.push(scripted_text("partial summary"));
        let scripted = Arc::new(ScriptedProvider::new(scripts));
        let provider: Arc<dyn Provider> = scripted.clone();
        let manager = Arc::new(SubagentManager::new());
        let tool = TaskTool::new(provider, AgentConfig::default(), false)
            .with_manager(Arc::clone(&manager));
        let out = tool
            .execute(
                &ctx,
                json!({"prompt": "audit", "max_turns": 8, "background": false}),
                CancellationToken::new(),
            )
            .await
            .unwrap();
        assert_eq!(out.content, "partial summary");
        assert!(out.summary.contains("(partial)"), "{}", out.summary);
        assert!(
            out.trailer
                .contains("partial: max turns reached; resume with task resume=1"),
            "{}",
            out.trailer
        );
        let requests = scripted.requests();
        assert_eq!(requests.len(), 8);
        assert!(
            requests[7].tools.is_empty(),
            "final turn must not advertise tools"
        );
        assert!(
            requests[7]
                .messages
                .last()
                .is_some_and(|message| message.text().contains("Tools are disabled")),
            "final turn should instruct a text-only summary"
        );
        let entry = manager.get(1).expect("task entry");
        assert_eq!(entry.status, SubagentStatus::Partial);
        assert!(entry.result.as_ref().unwrap().partial);
    }

    #[tokio::test]
    async fn resume_keeps_history_and_continues_the_same_task() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.txt"), "hello\n").unwrap();
        let ctx = ToolContext::new(dir.path(), &[]).unwrap();
        let scripted = Arc::new(ScriptedProvider::new(vec![
            scripted_tool("read", "c1", r#"{"path":"a.txt"}"#),
            scripted_text("partial summary"),
            scripted_text("follow up done"),
        ]));
        let provider: Arc<dyn Provider> = scripted.clone();
        let manager = Arc::new(SubagentManager::new());
        let tool = TaskTool::new(provider, AgentConfig::default(), false)
            .with_manager(Arc::clone(&manager));
        let first = tool
            .execute(
                &ctx,
                json!({"prompt": "first prompt", "max_turns": 2, "background": false}),
                CancellationToken::new(),
            )
            .await
            .unwrap();
        assert!(first.trailer.contains("partial:"), "{}", first.trailer);
        let second = tool
            .execute(
                &ctx,
                json!({"prompt": "follow up question", "resume": 1, "background": false}),
                CancellationToken::new(),
            )
            .await
            .unwrap();
        assert_eq!(second.content, "follow up done");
        assert!(!second.trailer.contains("partial:"), "{}", second.trailer);
        let requests = scripted.requests();
        assert_eq!(requests.len(), 3);
        let resumed = &requests[2];
        assert!(!resumed.tools.is_empty(), "resume should have tools again");
        let texts: Vec<String> = resumed.messages.iter().map(Message::text).collect();
        assert!(
            texts.iter().any(|text| text.contains("partial summary")),
            "{texts:?}"
        );
        assert!(
            texts.iter().any(|text| text.contains("follow up question")),
            "{texts:?}"
        );
        let entry = manager.get(1).expect("task entry");
        assert_eq!(entry.status, SubagentStatus::Completed);
        assert_eq!(entry.result.unwrap().content, "follow up done");
    }

    #[tokio::test]
    async fn finished_task_follow_up_resumes_in_background() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = ToolContext::new(dir.path(), &[]).unwrap();
        let scripted = Arc::new(ScriptedProvider::new(vec![
            scripted_text("first result"),
            scripted_text("second result"),
        ]));
        let provider: Arc<dyn Provider> = scripted.clone();
        let manager = Arc::new(SubagentManager::new());
        let tool = TaskTool::new(provider, AgentConfig::default(), false)
            .with_manager(Arc::clone(&manager));
        tool.execute(
            &ctx,
            json!({"prompt": "first prompt", "background": false}),
            CancellationToken::new(),
        )
        .await
        .unwrap();
        let message = manager.follow_up(1, "second prompt").unwrap();
        assert!(
            message.contains("resumed task #1 in background"),
            "{message}"
        );
        let entry = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            manager.wait(1, &CancellationToken::new()),
        )
        .await
        .expect("background resume timed out")
        .unwrap();
        assert_eq!(entry.status, SubagentStatus::Completed);
        assert_eq!(entry.result.as_ref().unwrap().content, "second result");
        let requests = scripted.requests();
        assert_eq!(requests.len(), 2);
        let texts: Vec<String> = requests[1].messages.iter().map(Message::text).collect();
        assert!(
            texts.iter().any(|text| text.contains("first result")),
            "{texts:?}"
        );
        assert!(
            texts.iter().any(|text| text.contains("second prompt")),
            "{texts:?}"
        );
    }

    #[tokio::test]
    async fn running_task_restores_interrupted_without_restart_and_resumes_explicitly() {
        let dir = tempfile::tempdir().unwrap();
        let blob_dir = dir.path().join("blobs");
        let ctx = ToolContext::new_with_blob_dir(dir.path(), &[], &blob_dir).unwrap();
        let old = Arc::new(SubagentManager::new());
        let cancel = CancellationToken::new();
        let (id, _steer, token) = old.register_scoped(
            SubagentRole::Explorer,
            "task-1".to_string(),
            "original task".to_string(),
            true,
            "mock-model".to_string(),
            None,
            cancel,
        );
        old.attach_meta(
            id,
            crate::subagents::TaskMeta {
                search: false,
                notify_agent: "main".to_string(),
                context_window_tokens: 200_000,
                blob_dir: blob_dir.clone(),
                cwd: ctx.cwd().to_path_buf(),
                scope: Vec::new(),
                worktree: None,
                profile: None,
            },
        );
        old.set_running_for(id, token);
        old.set_turn_for(id, token, 2);
        old.add_usage_for(
            id,
            token,
            Usage {
                input: 5,
                output: 2,
                ..Usage::default()
            },
        );
        let persisted = blob_dir.join("subagents").join("agent-1.json");
        assert!(persisted.exists(), "{}", persisted.display());
        assert!(
            std::fs::read_to_string(&persisted)
                .unwrap()
                .contains("\"Running\""),
            "persisted task should still be marked running"
        );
        drop(old);

        let restored = Arc::new(SubagentManager::new());
        let deliveries = Arc::new(std::sync::Mutex::new(Vec::new()));
        let captured = Arc::clone(&deliveries);
        restored.set_delivery_listener(Arc::new(move |delivery| {
            captured.lock().unwrap().push(delivery);
        }));
        restored.restore(&ctx);
        let entry = restored.get(1).expect("restored interrupted task");
        assert_eq!(entry.status, SubagentStatus::Interrupted);
        assert_eq!(entry.prompt, "original task");
        assert_eq!(entry.turns, 2);
        assert_eq!(entry.usage.input, 5);
        assert_eq!(entry.usage.output, 2);
        assert!(entry.result.is_none());
        assert!(entry
            .error
            .as_deref()
            .is_some_and(|error| error.contains("not restarted")));
        assert_eq!(restored.running_count(), 0);
        assert!(deliveries.lock().unwrap().is_empty());

        let scripted = Arc::new(ScriptedProvider::new(vec![scripted_text(
            "explicitly resumed",
        )]));
        let provider: Arc<dyn Provider> = scripted.clone();
        let tool = TaskTool::new(provider, AgentConfig::default(), false)
            .with_manager(Arc::clone(&restored));
        let out = tool
            .execute(
                &ctx,
                json!({"prompt": "continue now", "resume": 1, "background": false}),
                CancellationToken::new(),
            )
            .await
            .unwrap();
        assert_eq!(out.content, "explicitly resumed");
        let requests = scripted.requests();
        assert_eq!(requests.len(), 1);
        let history = requests[0]
            .messages
            .iter()
            .map(Message::text)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(history.contains("original task"), "{history}");
        assert!(history.contains("continue now"), "{history}");
        assert_eq!(restored.get(1).unwrap().status, SubagentStatus::Completed);
        assert!(deliveries.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn partial_transcript_restores_and_resumes_after_restart() {
        let dir = tempfile::tempdir().unwrap();
        let blob_dir = dir.path().join("blobs");
        let ctx = ToolContext::new_with_blob_dir(dir.path(), &[], &blob_dir).unwrap();
        let first = Arc::new(ScriptedProvider::new(vec![scripted_text("partial first")]));
        let first_provider: Arc<dyn Provider> = first;
        let first_manager = Arc::new(SubagentManager::new());
        let first_tool = TaskTool::new(first_provider, AgentConfig::default(), false)
            .with_manager(Arc::clone(&first_manager));
        let partial = first_tool
            .execute(
                &ctx,
                json!({"prompt": "first question", "max_turns": 1, "background": false}),
                CancellationToken::new(),
            )
            .await
            .unwrap();
        assert!(partial.trailer.contains("partial: max turns reached"));
        assert_eq!(
            first_manager.get(1).unwrap().status,
            SubagentStatus::Partial
        );
        let persisted = ctx.blob_dir().join("subagents").join("agent-1.json");
        assert!(persisted.exists(), "{}", persisted.display());
        drop(first_tool);
        drop(first_manager);

        let restored = Arc::new(SubagentManager::new());
        restored.restore(&ctx);
        let entry = restored.get(1).expect("restored task");
        assert_eq!(entry.status, SubagentStatus::Partial);
        assert_eq!(entry.result.as_ref().unwrap().content, "partial first");

        let second = Arc::new(ScriptedProvider::new(vec![scripted_text("second result")]));
        let second_provider: Arc<dyn Provider> = second.clone();
        let second_tool = TaskTool::new(second_provider, AgentConfig::default(), false)
            .with_manager(Arc::clone(&restored));
        let resumed = second_tool
            .execute(
                &ctx,
                json!({"prompt": "finish it", "resume": 1, "background": false}),
                CancellationToken::new(),
            )
            .await
            .unwrap();
        assert_eq!(resumed.content, "second result");
        let requests = second.requests();
        assert_eq!(requests.len(), 1);
        let history = requests[0]
            .messages
            .iter()
            .map(Message::text)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(history.contains("first question"), "{history}");
        assert!(history.contains("partial first"), "{history}");
        assert!(history.contains("finish it"), "{history}");
        assert_eq!(restored.get(1).unwrap().status, SubagentStatus::Completed);
    }

    #[tokio::test]
    async fn partial_background_task_is_collectable_via_task_result() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = ToolContext::new(dir.path(), &[]).unwrap();
        let scripted = Arc::new(ScriptedProvider::new(vec![scripted_text("bg partial")]));
        let provider: Arc<dyn Provider> = scripted;
        let manager = Arc::new(SubagentManager::new());
        let tool = TaskTool::new(provider, AgentConfig::default(), false)
            .with_manager(Arc::clone(&manager));
        let started = tool
            .execute(
                &ctx,
                json!({"prompt": "background audit", "max_turns": 1, "background": true}),
                CancellationToken::new(),
            )
            .await
            .unwrap();
        assert!(
            started.content.contains("started background task #1"),
            "{}",
            started.content
        );
        let entry = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            manager.wait(1, &CancellationToken::new()),
        )
        .await
        .expect("background task timed out")
        .unwrap();
        assert_eq!(entry.status, SubagentStatus::Partial);
        let result_tool = crate::subagents::TaskResultTool::new(Arc::clone(&manager));
        let collected = result_tool
            .execute(&ctx, json!({"id": 1}), CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(collected.content, "bg partial");
        assert!(
            collected.trailer.contains("partial: max turns reached"),
            "{}",
            collected.trailer
        );
    }

    #[tokio::test]
    async fn subagent_activity_records_user_tool_and_assistant_steps() {
        use crate::subagents::SubagentStepKind;
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("README.md"), "hello from readme\n").unwrap();
        let ctx =
            ToolContext::new_with_blob_dir(dir.path(), &[], dir.path().join("activity-blobs"))
                .unwrap();
        let scripted = Arc::new(ScriptedProvider::new(vec![
            scripted_tool("read", "c1", r#"{"path":"README.md"}"#),
            scripted_text("Found the README."),
        ]));
        let provider: Arc<dyn Provider> = scripted;
        let manager = Arc::new(SubagentManager::new());
        let tool = TaskTool::new(provider, AgentConfig::default(), false)
            .with_manager(Arc::clone(&manager));
        let out = tool
            .execute(
                &ctx,
                json!({"prompt": "audit the readme", "background": false}),
                CancellationToken::new(),
            )
            .await
            .unwrap();
        assert_eq!(out.content, "Found the README.");
        let steps = manager.steps(1).expect("live activity");
        assert!(steps.iter().any(|step| matches!(
            &step.kind,
            SubagentStepKind::User { text } if text == "audit the readme"
        )));
        assert!(steps.iter().any(|step| matches!(
            &step.kind,
            SubagentStepKind::Tool {
                name,
                output: Some(output),
                ok: Some(true),
                ..
            } if name == "read" && output.contains("hello from readme")
        )));
        assert!(steps.iter().any(|step| matches!(
            &step.kind,
            SubagentStepKind::Assistant { text } if text.contains("Found the README.")
        )));

        let restored = Arc::new(SubagentManager::new());
        restored.restore(&ctx);
        let restored_steps = restored.steps(1).expect("restored activity");
        assert!(restored_steps.iter().any(|step| matches!(
            &step.kind,
            SubagentStepKind::Tool {
                name,
                output: Some(output),
                ok: Some(true),
                ..
            } if name == "read" && output.contains("hello from readme")
        )));
        assert!(restored_steps.iter().any(|step| matches!(
            &step.kind,
            SubagentStepKind::Assistant { text } if text.contains("Found the README.")
        )));
    }
}
