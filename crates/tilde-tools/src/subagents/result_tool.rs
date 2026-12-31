//! The model-facing `task_result` tool.

use super::*;

#[derive(Debug, Deserialize)]
struct TaskResultArgs {
    #[serde(default)]
    pub(super) action: Option<String>,
    #[serde(default)]
    pub(super) id: Option<u64>,
    #[serde(default)]
    pub(super) ids: Option<Vec<u64>>,
    #[serde(default)]
    pub(super) wait_mode: Option<String>,
    #[serde(default)]
    timeout_ms: Option<u64>,
    #[serde(default)]
    pub(super) message: Option<String>,
}

const DEFAULT_TASK_WAIT_MS: u64 = 30_000;

const MAX_TASK_WAIT_MS: u64 = 3_600_000;

/// Model-facing tool to inspect, wait on, cancel or message a subagent.
pub struct TaskResultTool {
    pub(super) manager: Arc<SubagentManager>,
}

impl TaskResultTool {
    pub fn new(manager: Arc<SubagentManager>) -> Self {
        Self { manager }
    }

    fn entry_output(&self, entry: &SubagentEntry) -> ToolOutput {
        let label = entry.role.label_prefix();
        match entry.status {
            SubagentStatus::Queued | SubagentStatus::Running => ToolOutput::new(
                format!(
                    "{label} #{} ({}) is {} · turn {}{}",
                    entry.id,
                    entry.label,
                    entry.status.label(),
                    entry.turns,
                    entry
                        .current_tool
                        .as_deref()
                        .map(|tool| format!(" · {tool}"))
                        .unwrap_or_default()
                ),
                format!("{label} #{}: {}", entry.id, entry.status.label()),
            ),
            SubagentStatus::Completed | SubagentStatus::Partial => {
                let result = entry.result.clone().unwrap_or(SubagentResult {
                    content: String::new(),
                    summary: format!("{label}: {} turns", entry.turns),
                    trailer: String::new(),
                    usage: entry.usage,
                    changed_files: Vec::new(),
                    worktree: None,
                    partial: entry.status == SubagentStatus::Partial,
                });
                let mut output =
                    ToolOutput::new(result.content, result.summary).with_trailer(result.trailer);
                if let Some(usage) = self.manager.claim_background_usage(entry.id) {
                    output = output.with_usage(usage);
                }
                output
            }
            SubagentStatus::Failed => {
                let mut output = ToolOutput::new(
                    format!(
                        "task #{} ({}) failed: {}",
                        entry.id,
                        entry.label,
                        entry.error.as_deref().unwrap_or("subagent failed")
                    ),
                    format!("{label} #{}: failed", entry.id),
                );
                if let Some(usage) = self.manager.claim_background_usage(entry.id) {
                    output = output.with_usage(usage);
                }
                output
            }
            SubagentStatus::Cancelled => ToolOutput::new(
                format!("task #{} ({}) was cancelled", entry.id, entry.label),
                format!("{label} #{}: cancelled", entry.id),
            ),
            SubagentStatus::Interrupted => {
                let mut output = ToolOutput::new(
                    format!(
                        "task #{} ({}) was interrupted when the previous session ended and was not restarted; inspect /tasks or resume it explicitly with `{} resume={}` plus a prompt",
                        entry.id,
                        entry.label,
                        entry.role.tool_name(),
                        entry.id
                    ),
                    format!("{label} #{}: interrupted", entry.id),
                );
                if let Some(usage) = self.manager.claim_background_usage(entry.id) {
                    output = output.with_usage(usage);
                }
                output
            }
        }
    }

    fn list_output(&self) -> ToolOutput {
        let entries = self.manager.list();
        if entries.is_empty() {
            return ToolOutput::new("no subagents", "tasks: 0");
        }
        let active = entries
            .iter()
            .filter(|entry| entry.status.is_active())
            .count();
        let mut content = format!("tasks: {active} active · {} total\n", entries.len());
        for entry in &entries {
            let tokens = entry.usage.input.saturating_add(entry.usage.output);
            content.push_str(&format!(
                "#{} {} · {} · {} · turn {} · {} tok{}\n",
                entry.id,
                entry.label,
                entry.role.label_prefix(),
                entry.status.label(),
                entry.turns,
                tilde_core::token_label(tokens),
                entry
                    .current_tool
                    .as_deref()
                    .map(|tool| format!(" · {tool}"))
                    .unwrap_or_default()
            ));
        }
        ToolOutput::new(content, format!("tasks: {active} active"))
    }

    fn wait_output(&self, entries: Vec<SubagentEntry>, timed_out: bool) -> ToolOutput {
        if entries.len() == 1 {
            let mut output = self.entry_output(&entries[0]);
            if timed_out && entries[0].status.is_active() {
                output
                    .content
                    .push_str("\n[still running after timeout; wait again or continue other work]");
            }
            return output;
        }
        let mut content = String::new();
        let mut trailer = String::new();
        let mut usage = Usage::default();
        let mut any_usage = false;
        let mut statuses = Vec::new();
        for entry in &entries {
            let output = self.entry_output(entry);
            if let Some(next) = output.usage {
                usage.merge(next);
                any_usage = true;
            }
            if !entry.status.is_active() {
                statuses.push(format!("#{} {}", entry.id, entry.status.label()));
            } else {
                statuses.push(format!("#{} running", entry.id));
            }
            content.push_str(&format!(
                "task #{} ({}) {}:\n{}\n",
                entry.id,
                entry.label,
                entry.status.label(),
                output.content.trim()
            ));
            if !output.trailer.trim().is_empty() {
                trailer.push_str(&format!("#{}: {}\n", entry.id, output.trailer.trim()));
            }
        }
        if timed_out {
            content.push_str("\n[some tasks are still running after timeout]\n");
        }
        let mut out = ToolOutput::new(content, format!("tasks: {}", statuses.join(", ")));
        if !trailer.is_empty() {
            out = out.with_trailer(trailer.trim_end().to_string());
        }
        if any_usage {
            out = out.with_usage(usage);
        }
        out
    }
}

#[async_trait::async_trait]
impl Tool for TaskResultTool {
    fn name(&self) -> &str {
        "task_result"
    }

    fn description(&self) -> &str {
        "Inspect, list, wait on, cancel or message subagents started by task/worker. Background tasks deliver reports automatically, so prefer action result or list for snapshots; use action wait only when you cannot continue without the results. action send steers a running task or resumes a finished one; action cancel stops a running task."
    }

    fn prompt_guidelines(&self) -> &'static [&'static str] {
        &["Background subagent reports arrive automatically; use task_result with action result or list for a snapshot, action wait with ids only when you cannot continue without the result, action send to steer or resume, and action cancel to stop a task."]
    }

    fn schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "action": {
                    "type": "string",
                    "enum": ["result", "list", "wait", "cancel", "send"],
                    "description": "Operation; defaults to result when id is given, wait when ids is given, otherwise list."
                },
                "id": {
                    "type": "integer",
                    "minimum": 1,
                    "description": "Task id returned by task/worker."
                },
                "ids": {
                    "type": "array",
                    "items": { "type": "integer", "minimum": 1 },
                    "description": "Task ids for action wait."
                },
                "wait_mode": {
                    "type": "string",
                    "enum": ["any", "all", "first_failure"],
                    "description": "For action wait: wait until any task finishes, all finish, or the first failure (default all)."
                },
                "timeout_ms": {
                    "type": "integer",
                    "minimum": 100,
                    "maximum": MAX_TASK_WAIT_MS,
                    "description": format!("For action wait: maximum time to wait (default {DEFAULT_TASK_WAIT_MS}, max {MAX_TASK_WAIT_MS}).")
                },
                "message": {
                    "type": "string",
                    "description": "For action send: steering message or resume follow-up prompt."
                }
            },
            "additionalProperties": false
        })
    }

    fn tier(&self) -> ToolTier {
        ToolTier::Read
    }

    fn parallel_safe(&self) -> bool {
        true
    }

    async fn execute(
        &self,
        _ctx: &ToolContext,
        args: Value,
        cancel: CancellationToken,
    ) -> Result<ToolOutput, ToolError> {
        let args: TaskResultArgs = parse_args(args)?;
        let action = args.action.clone().unwrap_or_else(|| {
            if args.id.is_some() {
                "result".to_string()
            } else if args.ids.is_some() {
                "wait".to_string()
            } else {
                "list".to_string()
            }
        });
        match action.as_str() {
            "list" => Ok(self.list_output()),
            "result" => {
                let id = args.id.ok_or_else(|| {
                    ToolError::Message("action result requires an id".to_string())
                })?;
                let entry = self
                    .manager
                    .get(id)
                    .ok_or_else(|| ToolError::Message(format!("no task #{id}")))?;
                Ok(self.entry_output(&entry))
            }
            "wait" => {
                let mut ids = args.ids.clone().unwrap_or_default();
                if let Some(id) = args.id {
                    ids.push(id);
                }
                ids.sort_unstable();
                ids.dedup();
                if ids.is_empty() {
                    return Err(ToolError::Message(
                        "action wait requires an id or ids".to_string(),
                    ));
                }
                let mode =
                    TaskWaitMode::parse(args.wait_mode.as_deref()).map_err(ToolError::Message)?;
                let timeout_ms = args
                    .timeout_ms
                    .unwrap_or(DEFAULT_TASK_WAIT_MS)
                    .clamp(100, MAX_TASK_WAIT_MS);
                let entries = self
                    .manager
                    .wait_many(&ids, mode, Duration::from_millis(timeout_ms), &cancel)
                    .await
                    .map_err(|error| match error {
                        WaitError::NotFound => {
                            ToolError::Message("one or more task ids were not found".to_string())
                        }
                        WaitError::Cancelled => ToolError::Cancelled,
                    })?;
                let timed_out = entries.iter().any(|entry| entry.status.is_active());
                Ok(self.wait_output(entries, timed_out))
            }
            "cancel" => {
                let id = args.id.ok_or_else(|| {
                    ToolError::Message("action cancel requires an id".to_string())
                })?;
                if self.manager.cancel(id) {
                    Ok(ToolOutput::new(
                        format!("cancelling task #{id}"),
                        format!("task #{id}: cancelling"),
                    ))
                } else if self.manager.get(id).is_some() {
                    Ok(ToolOutput::new(
                        format!("task #{id} is already finished"),
                        format!("task #{id}: not running"),
                    ))
                } else {
                    Err(ToolError::Message(format!("no task #{id}")))
                }
            }
            "send" => {
                let id = args
                    .id
                    .ok_or_else(|| ToolError::Message("action send requires an id".to_string()))?;
                let message = args
                    .message
                    .as_deref()
                    .map(str::trim)
                    .filter(|message| !message.is_empty())
                    .ok_or_else(|| {
                        ToolError::Message("action send requires a non-empty message".to_string())
                    })?;
                let result = self
                    .manager
                    .follow_up(id, message.to_string())
                    .map_err(ToolError::Message)?;
                Ok(ToolOutput::new(
                    result.clone(),
                    format!("task #{id}: message sent"),
                ))
            }
            other => Err(ToolError::Message(format!(
                "unknown task_result action {other:?}; expected result, list, wait, cancel or send"
            ))),
        }
    }
}
