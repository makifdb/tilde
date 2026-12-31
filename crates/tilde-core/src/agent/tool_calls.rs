//! Tool batch execution, approval and result recording.

use super::*;

struct PreparedCall {
    pub(super) index: usize,
    pub(super) call: ToolCall,
    pub(super) tool: Arc<dyn crate::tool::Tool>,
    args: Value,
}

struct CallOutcome {
    pub(super) call: ToolCall,
    pub(super) content: String,
    trailer: String,
    pub(super) summary: String,
    pub(super) is_error: bool,
    pub(super) full: Option<String>,
    pub(super) duration_ms: u64,
    pub(super) usage: Option<Usage>,
    activate: Vec<String>,
    pub(super) ui: Option<ToolUi>,
    pub(super) attachments: Vec<AttachmentBlock>,
}

fn outcome_from_result(
    call: ToolCall,
    result: Result<crate::tool::ToolOutput, ToolError>,
    duration_ms: u64,
) -> CallOutcome {
    match result {
        Ok(output) => CallOutcome {
            call,
            content: output.content,
            trailer: output.trailer,
            summary: output.summary,
            is_error: output.is_error,
            full: output.full,
            duration_ms,
            usage: output.usage,
            activate: output.activate,
            ui: output.ui,
            attachments: output.attachments,
        },
        Err(ToolError::Cancelled) => error_outcome(&call, "cancelled"),
        Err(error) => error_outcome(&call, error.to_string()),
    }
}

fn error_outcome(call: &ToolCall, content: impl Into<String>) -> CallOutcome {
    let content = content.into();
    CallOutcome {
        call: call.clone(),
        summary: content.clone(),
        content,
        trailer: String::new(),
        is_error: true,
        full: None,
        duration_ms: 0,
        usage: None,
        activate: Vec::new(),
        ui: None,
        attachments: Vec::new(),
    }
}

fn fill_cancelled(outcomes: &mut [Option<CallOutcome>], calls: &[ToolCall]) {
    for (index, outcome) in outcomes.iter_mut().enumerate() {
        if outcome.is_none() {
            *outcome = Some(error_outcome(&calls[index], "cancelled"));
        }
    }
}

fn preview_tool_call(_name: &str, args: &serde_json::Value) -> String {
    truncate_bytes(&args.to_string(), 160)
}

/// Bounds the `ToolStarted` preview. JSON argument summaries are compacted
/// instead of hard-truncated so UIs can still parse short fields like `path`;
/// plain-text summaries keep the previous truncation.
pub(super) fn tool_preview(summary: &str) -> String {
    if summary.len() <= TOOL_PREVIEW_LIMIT {
        return summary.to_string();
    }
    let Ok(serde_json::Value::Object(object)) = serde_json::from_str(summary) else {
        return truncate_bytes(summary, TOOL_PREVIEW_LIMIT);
    };
    let mut preview = String::from("{");
    for (key, value) in object {
        let value = match value {
            serde_json::Value::String(text) => {
                serde_json::Value::String(truncate_bytes(&text, TOOL_PREVIEW_VALUE_LIMIT))
            }
            serde_json::Value::Array(_) | serde_json::Value::Object(_) => continue,
            value => value,
        };
        let entry = format!("{}:{}", serde_json::Value::String(key), value);
        let separator = usize::from(preview.len() > 1);
        if preview.len() + separator + entry.len() + 1 > TOOL_PREVIEW_LIMIT {
            continue;
        }
        if separator == 1 {
            preview.push(',');
        }
        preview.push_str(&entry);
    }
    preview.push('}');
    preview
}

/// Builds a throttled progress callback that emits `AgentEvent::ToolProgress`
/// at most about ten times per second. The final tool result still arrives
/// through the ordinary `ToolOutput` event.
fn tool_progress_sink(
    events: &UnboundedSender<AgentEvent>,
    call_id: std::sync::Arc<str>,
) -> crate::tool::ToolProgress {
    let events = events.clone();
    let last = Mutex::new(None::<Instant>);
    Arc::new(move |chunk: &str| {
        if chunk.is_empty() {
            return;
        }
        let mut last = last.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        if last.is_some_and(|at| at.elapsed() < std::time::Duration::from_millis(100)) {
            return;
        }
        *last = Some(Instant::now());
        let chunk: String = chunk.chars().take(16 * 1024).collect();
        let _ = events.send(AgentEvent::ToolProgress {
            call_id: call_id.clone(),
            chunk,
        });
    })
}

impl Agent {
    /// Approves all calls first, then runs consecutive parallel-safe tools
    /// concurrently while writes/exec stay serial barriers. Results are
    /// appended in assistant source order.
    pub(super) async fn execute_tool_batch(
        &mut self,
        calls: Vec<ToolCall>,
        cancel: &CancellationToken,
    ) -> bool {
        let call_list = calls.clone();
        let mut outcomes: Vec<Option<CallOutcome>> = (0..calls.len()).map(|_| None).collect();
        let mut ready = Vec::new();

        for (index, call) in calls.into_iter().enumerate() {
            if cancel.is_cancelled() {
                break;
            }
            if index > 0 && self.has_steering() {
                for later in index..call_list.len() {
                    if outcomes[later].is_none() {
                        outcomes[later] =
                            Some(error_outcome(&call_list[later], "not executed: steered"));
                    }
                }
                break;
            }
            let tool = match self.tools.get(&call.name) {
                Some(tool) => tool,
                None => {
                    outcomes[index] =
                        Some(error_outcome(&call, format!("unknown tool: {}", call.name)));
                    continue;
                }
            };
            let tool_active = self.active_tools.contains(call.name.as_ref())
                || (call.name.as_ref() == "plan" && self.approver.is_plan_mode());
            if !tool_active {
                outcomes[index] = Some(error_outcome(
                    &call,
                    format!("tool not active: {}; use tool_search first", call.name),
                ));
                continue;
            }
            let mut args = match parse_arguments(&call.arguments) {
                Ok(args) => args,
                Err(error) => {
                    outcomes[index] = Some(error_outcome(&call, error.to_string()));
                    continue;
                }
            };
            coerce_tool_arguments(&tool.schema(), &mut args);
            if let Err(error) = tool.preflight(&self.tool_context, &args) {
                outcomes[index] = Some(error_outcome(&call, error.to_string()));
                continue;
            }
            let review = tool.review(&args).unwrap_or_else(|error| {
                ToolReview::new(preview_tool_call(&call.name, &args), RiskLevel::Confirm)
                    .with_details(error.to_string())
            });
            self.emit(AgentEvent::ToolStarted {
                call_id: call.id.clone(),
                name: call.name.clone(),
                preview: tool_preview(&review.summary),
            });

            let pre_hook = run_hooks(
                &self.config.hooks,
                HookEvent::PreToolUse,
                serde_json::json!({
                    "tool": call.name.as_ref(),
                    "args": args,
                    "summary": review.summary,
                    "cwd": self.tool_context.cwd().display().to_string(),
                }),
                self.tool_context.cwd(),
                cancel,
            )
            .await;
            self.emit_hook_outcome(&pre_hook);
            if let Some(reason) = pre_hook.denied {
                outcomes[index] = Some(error_outcome(&call, format!("denied by hook: {reason}")));
                continue;
            }

            if review.risk == RiskLevel::Catastrophic {
                let reason = review
                    .details
                    .unwrap_or_else(|| "catastrophic command".to_string());
                outcomes[index] = Some(error_outcome(&call, format!("blocked: {reason}")));
                continue;
            }

            let request = ApprovalRequest {
                tool: call.name.to_string(),
                tier: tool.tier(),
                protected: is_protected_write(&call.name, &args)
                    || is_protected_resolved_write(&self.tool_context, &call.name, &args),
                risk: review.risk,
                args: args.clone(),
                summary: review.summary,
                context: self.review_context(),
            };
            let outcome = tokio::select! {
                _ = cancel.cancelled() => ApprovalOutcome::deny("approval cancelled"),
                decision = self.approver.approve(request, cancel.clone()) => decision,
            };
            if let Some(usage) = outcome.usage {
                self.record_review_usage(usage);
            }
            if !outcome.is_allowed() {
                let reason = outcome
                    .reason
                    .unwrap_or_else(|| "denied by user".to_string());
                let message = if reason.starts_with("denied") {
                    reason
                } else {
                    format!("denied: {reason}")
                };
                outcomes[index] = Some(error_outcome(&call, message));
                continue;
            }
            if call.name.as_ref() == "tool_search" {
                // Activate matching lazy tools before sibling calls in this
                // same batch are validated, so `tool_search` + its result can
                // be emitted together. The search itself has still gone
                // through preflight, review, approval and hooks above.
                let started = Instant::now();
                let result = tool
                    .execute(&self.tool_context, args, cancel.child_token())
                    .await;
                let duration_ms = started.elapsed().as_millis().min(u64::MAX as u128) as u64;
                let outcome = outcome_from_result(call, result, duration_ms);
                for name in &outcome.activate {
                    self.activate_tool(name);
                }
                outcomes[index] = Some(outcome);
                continue;
            }
            ready.push(PreparedCall {
                index,
                call,
                tool,
                args,
            });
        }

        if cancel.is_cancelled() {
            fill_cancelled(&mut outcomes, &call_list);
            self.record_outcomes(outcomes);
            return true;
        }

        let mut parallel_group: Vec<PreparedCall> = Vec::new();
        let mut steered_skip = false;
        for prepared in ready {
            if steered_skip {
                outcomes[prepared.index] =
                    Some(error_outcome(&prepared.call, "not executed: steered"));
                continue;
            }
            if prepared.tool.parallel_safe() {
                parallel_group.push(prepared);
                continue;
            }
            if !parallel_group.is_empty() {
                self.run_parallel_group(std::mem::take(&mut parallel_group), &mut outcomes, cancel)
                    .await;
                if self.has_steering() {
                    steered_skip = true;
                    outcomes[prepared.index] =
                        Some(error_outcome(&prepared.call, "not executed: steered"));
                    continue;
                }
            }
            let started = Instant::now();
            let progress = tool_progress_sink(&self.events, prepared.call.id.clone());
            let result = prepared
                .tool
                .execute_with_progress(
                    &self.tool_context,
                    prepared.args,
                    cancel.clone(),
                    Some(progress),
                )
                .await;
            let duration_ms = started.elapsed().as_millis().min(u64::MAX as u128) as u64;
            outcomes[prepared.index] =
                Some(outcome_from_result(prepared.call, result, duration_ms));
            if self.has_steering() {
                steered_skip = true;
            }
        }
        if !parallel_group.is_empty() {
            if steered_skip {
                for prepared in parallel_group {
                    outcomes[prepared.index] =
                        Some(error_outcome(&prepared.call, "not executed: steered"));
                }
            } else {
                self.run_parallel_group(parallel_group, &mut outcomes, cancel)
                    .await;
            }
        }

        if cancel.is_cancelled() {
            fill_cancelled(&mut outcomes, &call_list);
        }
        for (index, outcome) in outcomes.iter_mut().enumerate() {
            if outcome.is_none() {
                let call = &call_list[index];
                *outcome = Some(error_outcome(call, "tool task did not return"));
            }
        }
        if !self.config.hooks.post_tool_use.is_empty() && !cancel.is_cancelled() {
            for outcome in outcomes.iter_mut().flatten() {
                let post = run_hooks(
                    &self.config.hooks,
                    HookEvent::PostToolUse,
                    serde_json::json!({
                        "tool": outcome.call.name.as_ref(),
                        "call_id": outcome.call.id.as_ref(),
                        "summary": outcome.summary,
                        "is_error": outcome.is_error,
                        "content": truncate_bytes(&outcome.content, 4000),
                        "cwd": self.tool_context.cwd().display().to_string(),
                    }),
                    self.tool_context.cwd(),
                    cancel,
                )
                .await;
                self.emit_hook_outcome(&post);
                if let Some(reason) = post.denied {
                    append_line(&mut outcome.trailer, &format!("[post hook: {reason}]"));
                }
            }
        }
        self.record_outcomes(outcomes);
        cancel.is_cancelled()
    }

    /// Runs one contiguous run of parallel-safe calls concurrently. Callers
    /// flush these groups in source order so serial tools stay barriers.
    async fn run_parallel_group(
        &self,
        group: Vec<PreparedCall>,
        outcomes: &mut [Option<CallOutcome>],
        cancel: &CancellationToken,
    ) {
        let mut set = JoinSet::new();
        for prepared in group {
            let context = self.tool_context.clone();
            let tool_cancel = cancel.clone();
            let progress = tool_progress_sink(&self.events, prepared.call.id.clone());
            set.spawn(async move {
                let started = Instant::now();
                let result = prepared
                    .tool
                    .execute_with_progress(&context, prepared.args, tool_cancel, Some(progress))
                    .await;
                let duration_ms = started.elapsed().as_millis().min(u64::MAX as u128) as u64;
                (prepared.index, prepared.call, result, duration_ms)
            });
        }
        while let Some(joined) = set.join_next().await {
            match joined {
                Ok((index, call, result, duration_ms)) => {
                    outcomes[index] = Some(outcome_from_result(call, result, duration_ms));
                }
                Err(error) => {
                    eprintln!("parallel tool task failed: {error}");
                }
            }
        }
    }

    /// Surfaces peer file changes recorded by the shared workspace tracker.
    /// Notices arrive between tool turns so the model can account for them
    /// while working, matching the optimistic coordination used by other agents.
    pub(super) fn inject_workspace_notices(&mut self) {
        let notices = self.tool_context.take_workspace_notices();
        if notices.is_empty() {
            return;
        }
        let body = format!(
            "[workspace notice]\n{}\nTake changed files into account before editing; keep going with your assigned task.",
            notices.join("\n")
        );
        self.emit(AgentEvent::Notice {
            message: format!("workspace update:\n{}", notices.join("\n")),
        });
        self.append(Message::synthetic_user(
            MessageKind::WorkspaceNotice,
            Arc::from(body),
        ));
    }

    fn record_outcomes(&mut self, outcomes: Vec<Option<CallOutcome>>) {
        for outcome in outcomes.into_iter().flatten() {
            let CallOutcome {
                call,
                content,
                trailer,
                summary,
                is_error,
                full,
                duration_ms,
                usage,
                activate,
                ui,
                attachments,
            } = outcome;
            for name in activate {
                self.activate_tool(&name);
            }
            let attachment_modalities = attachments
                .iter()
                .map(AttachmentBlock::modality)
                .collect::<Vec<_>>();
            self.note_goal_tool_outcome(&call, is_error, &summary, &content);
            let content = self.record_tool_result(
                &call,
                content,
                trailer,
                is_error,
                full,
                usage,
                duration_ms,
                attachments,
            );
            self.emit(AgentEvent::ToolOutput {
                call_id: call.id.clone(),
                content,
            });
            self.emit(AgentEvent::ToolFinished {
                call_id: call.id.clone(),
                ok: !is_error,
                summary,
                duration_ms,
                usage,
                ui,
                attachment_modalities,
            });
        }
        self.sync_goal_after_tools();
        self.sync_todos();
    }

    pub(super) fn activate_tool(&mut self, name: &str) {
        if !self.active_tools.insert(name.to_string()) {
            return;
        }
        if let Some(spec) = self.tools.spec(name) {
            // Append rather than re-sort: existing tool schema bytes stay a
            // stable provider prefix when a lazy MCP tool is discovered mid-session.
            self.tool_specs.push(spec);
        }
        if let Some(session) = self.session.as_mut() {
            if let Err(error) = session.record_tool_change(&[name.to_string()], &[]) {
                let message = format!(
                    "session tool set append failed ({}): {error}",
                    session.path().display()
                );
                self.emit(AgentEvent::Notice { message });
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn record_tool_result(
        &mut self,
        call: &ToolCall,
        content: String,
        trailer: String,
        is_error: bool,
        full: Option<String>,
        usage: Option<Usage>,
        duration_ms: u64,
        attachments: Vec<AttachmentBlock>,
    ) -> String {
        let (attachments, notes) = self.dedupe_tool_attachments(attachments);
        let mut trailer = trailer;
        for note in notes {
            if !trailer.is_empty() {
                trailer.push('\n');
            }
            trailer.push_str(&note);
        }

        let fitted = fit_tool_body(&content, self.tool_context.output_budget());
        let fitted_len = fitted.body.len();
        let truncated = fitted.truncated;
        let mut result = fitted.body;

        // One budgeted body (with its middle omitted-count marker), then
        // never-cut trailers, then the blob handle.
        if !trailer.is_empty() {
            append_line(&mut result, &trailer);
        }
        let spill: Option<&str> = match full.as_deref() {
            Some(full) if full.len() > fitted_len => Some(full),
            _ if truncated => Some(content.as_str()),
            _ => None,
        };
        if let Some(full) = spill {
            if let Some(handle) = self.store_blob(full) {
                append_line(
                    &mut result,
                    &format!("[full output: {handle} (read this path to inspect)]"),
                );
            }
        }

        self.append_timed(
            Message::tool(ToolResult {
                call_id: call.id.clone(),
                content: result.clone(),
                is_error,
                usage,
                attachments,
            }),
            Some(duration_ms),
        );
        result
    }

    pub(super) fn store_blob(&self, content: &str) -> Option<String> {
        let dir = self.tool_context.blob_dir();
        crate::storage::private_dir(dir).ok()?;
        let hash = blake3::hash(content.as_bytes()).to_hex().to_string();
        let path = dir.join(&hash);
        match crate::storage::write_private_new_file(&path, content.as_bytes()) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                let meta = std::fs::symlink_metadata(&path).ok()?;
                if !meta.file_type().is_file() {
                    return None;
                }
            }
            Err(_) => return None,
        }
        Some(format!("blob://{hash}"))
    }

    /// Drops attachments whose bytes are already present in the transcript so
    /// re-reading the same image/PDF does not resend it on every request. The
    /// tool content gets a visible note instead.
    fn dedupe_tool_attachments(
        &self,
        attachments: Vec<AttachmentBlock>,
    ) -> (Vec<AttachmentBlock>, Vec<String>) {
        if attachments.is_empty() {
            return (attachments, Vec::new());
        }
        let (kept, notes) = {
            let existing: Vec<(&str, &str)> = self
                .messages
                .iter()
                .flat_map(|message| {
                    message
                        .attachments()
                        .map(|attachment| (attachment.mime.as_ref(), attachment.data.as_ref()))
                        .chain(message.tool_results().flat_map(|result| {
                            result.attachments.iter().map(|attachment| {
                                (attachment.mime.as_ref(), attachment.data.as_ref())
                            })
                        }))
                })
                .collect();
            let mut kept: Vec<AttachmentBlock> = Vec::with_capacity(attachments.len());
            let mut notes = Vec::new();
            for attachment in attachments {
                let duplicated = existing.iter().any(|(mime, data)| {
                    *mime == attachment.mime.as_ref() && *data == attachment.data.as_ref()
                }) || kept
                    .iter()
                    .any(|other| other.mime == attachment.mime && other.data == attachment.data);
                if duplicated {
                    notes.push(format!(
                        "[{} already attached earlier in this conversation; not re-sent]",
                        attachment.modality().label()
                    ));
                } else {
                    kept.push(attachment);
                }
            }
            (kept, notes)
        };
        (kept, notes)
    }
}
