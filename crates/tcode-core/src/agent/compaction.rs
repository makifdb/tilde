//! Token estimation, compaction triggers and history summarization.

use super::*;

/// Start speculative/background summary preparation once context reaches this
/// fraction of the automatic compaction threshold.
const SPECULATIVE_COMPACTION_RATIO: f32 = 0.65;

/// Returns the user-message index that started the turn split by `start`, or
/// `None` when the cut lands on a turn boundary.
fn split_turn_boundary(messages: &[Message], start: usize) -> Option<usize> {
    if start == 0
        || messages
            .get(start)
            .is_some_and(|message| message.role == Role::User)
    {
        return None;
    }
    messages[..start]
        .iter()
        .rposition(|message| message.role == Role::User && !message.is_synthetic())
}

struct PendingCompactionResult {
    outcome: Result<Option<String>, String>,
    usage: Usage,
}

pub(super) struct PendingCompaction {
    start: usize,
    prefix_fingerprint: String,
    result: Arc<Mutex<Option<PendingCompactionResult>>>,
    cancel: CancellationToken,
    ready: Option<Option<String>>,
}

impl Drop for PendingCompaction {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PendingPoll {
    None,
    Running,
    Ready,
    Failed,
}

/// Streams a summary request in a background task. Usage is returned even when
/// the stream fails or is cancelled because the provider may have billed it.
/// Retries a failed summarization call on transient errors, mirroring pi's
/// `completeSummarization` which wraps every compaction call in the retry
/// policy. Deterministic errors and cancellation return immediately.
async fn run_summary_stream(
    provider: Arc<dyn Provider>,
    request: CompletionRequest,
    cancel: CancellationToken,
    usage_out: &mut Usage,
    provider_name: &str,
    model: &str,
) -> Result<Option<String>, ProviderError> {
    const MAX_ATTEMPTS: u32 = 2;
    let mut attempt = 0u32;
    loop {
        attempt += 1;
        match run_summary_stream_once(
            Arc::clone(&provider),
            request.clone(),
            cancel.clone(),
            usage_out,
            provider_name,
            model,
        )
        .await
        {
            Err(error) if attempt < MAX_ATTEMPTS && error.is_retryable() => {
                if cancel.is_cancelled() {
                    return Err(ProviderError::Cancelled);
                }
                let delay =
                    std::time::Duration::from_millis(400 * 2u64.saturating_pow(attempt - 1));
                tokio::select! {
                    _ = cancel.cancelled() => return Err(ProviderError::Cancelled),
                    _ = tokio::time::sleep(delay) => {}
                }
            }
            result => return result,
        }
    }
}

async fn run_summary_stream_once(
    provider: Arc<dyn Provider>,
    request: CompletionRequest,
    cancel: CancellationToken,
    usage_out: &mut Usage,
    provider_name: &str,
    model: &str,
) -> Result<Option<String>, ProviderError> {
    let stream_fut = provider.stream(request, cancel.clone());
    let mut stream = tokio::select! {
        _ = cancel.cancelled() => return Err(ProviderError::Cancelled),
        result = stream_fut => result?,
    };
    let mut summary = String::new();
    let mut stop = StopReason::Stop;
    let mut chunk_usage = Usage::default();
    let mut saw_done = false;
    let mut saw_tool_call = false;
    loop {
        tokio::select! {
            _ = cancel.cancelled() => {
                usage_out.merge(chunk_usage);
                return Err(ProviderError::Cancelled);
            }
            item = stream.next() => match item {
                Some(Ok(ProviderEvent::Text(delta))) => summary.push_str(&delta),
                Some(Ok(ProviderEvent::ToolCallDelta { .. })) => saw_tool_call = true,
                Some(Ok(ProviderEvent::Usage(usage))) => {
                    chunk_usage = crate::models::with_estimated_cost(provider_name, model, usage);
                }
                Some(Ok(ProviderEvent::Done { stop: done })) => {
                    stop = done;
                    saw_done = true;
                    break;
                }
                None => break,
                Some(Ok(_)) => {}
                Some(Err(error)) => {
                    usage_out.merge(chunk_usage);
                    return Err(error);
                }
            },
        }
    }
    usage_out.merge(chunk_usage);
    if !saw_done || stop == StopReason::Length || saw_tool_call || summary.trim().is_empty() {
        return Ok(None);
    }
    Ok(Some(summary))
}

impl Agent {
    fn record_compaction_usage(&mut self, usage: Usage) {
        if usage == Usage::default() {
            return;
        }
        self.total_usage.merge(usage);
        let error = self.session.as_mut().and_then(|session| {
            session.record_usage(usage).err().map(|error| {
                format!(
                    "session usage append failed ({}): {error}",
                    session.path().display()
                )
            })
        });
        if let Some(message) = error {
            self.emit(AgentEvent::Notice { message });
        }
        self.emit(AgentEvent::Usage(usage));
    }

    pub(super) async fn compact_if_due(&mut self, cancel: &CancellationToken) -> bool {
        let pending = self.poll_pending_compaction();
        let critical = self.critical_compaction_due();
        if critical || self.compaction_due() {
            let reason = if critical { "critical" } else { "threshold" };
            if matches!(pending, PendingPoll::Ready) {
                if let Some((start, summary)) = self.take_pending_ready_summary() {
                    return self
                        .apply_speculative_summary(reason, summary, start, cancel)
                        .await;
                }
            }
            self.clear_pending_compaction();
            // Replaying the pinned prefix lets provider caching price the
            // summary against cached input; pruning old tool output first
            // would mutate that prefix and destroy the cache hit. Prune
            // only when no prefix can be replayed or nothing is compactable.
            if self.prompt_baseline.is_some() && self.can_compact() {
                if !self.compact(reason, None, cancel).await {
                    return false;
                }
            } else {
                let pruned = self.prune_old_tool_results();
                if (pruned == 0 || self.should_compact() || critical)
                    && !self.compact(reason, None, cancel).await
                {
                    return false;
                }
            }
        } else if matches!(pending, PendingPoll::None) {
            self.start_speculative_compaction();
        }
        true
    }

    /// Characters/4 estimate for the fixed part of a request: system prompt
    /// and tool schemas. The provider never reports these separately.
    fn fixed_prefix_tokens(&self) -> usize {
        let system = self.effective_system();
        let mut chars = system.as_deref().unwrap_or("").len();
        for spec in self.request_tool_specs() {
            chars += spec.name.len() + spec.description.len() + spec.parameters.to_string().len();
        }
        chars / 4 + 32
    }

    /// Tokens of one message (text, tool arguments, tool output, attachments).
    /// Attachment payloads are base64 and must not be estimated with chars/4;
    /// images use an area-based tile estimate instead.
    pub(super) fn message_tokens(message: &Message) -> usize {
        let mut chars = message.text().len() + 32;
        if let Some(reasoning) = message.reasoning() {
            chars += reasoning.len();
        }
        for call in message.tool_calls() {
            chars += call.name.len() + call.arguments.len();
        }
        for result in message.tool_results() {
            chars += result.content.len();
        }
        let mut tokens = chars / 4 + 1;
        for attachment in message.attachments() {
            tokens += attachment_tokens(attachment);
        }
        for result in message.tool_results() {
            for attachment in &result.attachments {
                tokens += attachment_tokens(attachment);
            }
        }
        tokens
    }

    /// Size of the next request: the provider-reported prompt size of the last
    /// answered turn plus an estimate of everything appended since. Falls back
    /// to a full estimate when no usage has been reported yet or when the last
    /// usage predates the most recent compaction (its input counted the old
    /// history before rewriting).
    pub fn estimate_tokens(&self) -> usize {
        let measured_from = self.last_compaction_at.unwrap_or(0);
        let measured = self
            .messages
            .iter()
            .enumerate()
            .rev()
            .find_map(|(index, message)| {
                (index >= measured_from
                    && message.role == Role::Assistant
                    && message.usage.input > 0)
                    .then_some(index)
            });
        let calibrate = |tokens: usize| -> usize {
            ((tokens as f32) * self.estimate_calibration).round() as usize
        };
        match measured {
            Some(index) => {
                let base = self.messages[index].usage.input as usize;
                let since: usize = self.messages[index + 1..]
                    .iter()
                    .map(Self::message_tokens)
                    .sum();
                base + calibrate(since) + 32
            }
            None => calibrate(
                self.fixed_prefix_tokens()
                    + self
                        .messages
                        .iter()
                        .map(Self::message_tokens)
                        .sum::<usize>(),
            ),
        }
    }

    /// Learn how far the local estimate undercounts the provider's reported
    /// prompt tokens. Ratios below 1 are clamped away: the provider number is
    /// the exact base, so only trailing-estimate inflation is needed.
    pub(super) fn learn_estimate_calibration(
        &mut self,
        raw_estimate: usize,
        observed_prompt: usize,
    ) {
        if raw_estimate < 2_000 || observed_prompt == 0 {
            return;
        }
        let ratio = (observed_prompt as f32 / raw_estimate as f32).clamp(1.0, 3.0);
        self.estimate_calibration = ratio;
    }

    fn compaction_recovery_band_tokens(&self) -> usize {
        if self.config.context_window_tokens == 0 {
            return 0;
        }
        ((self.compact_threshold_tokens() as f32) * COMPACTION_RECOVERY_BAND) as usize
    }

    /// Verbatim tail budget. Large windows keep the configured budget; small
    /// windows shrink it so tail + summary can land inside the recovery band
    /// under the trigger instead of re-compacting immediately.
    pub(super) fn effective_keep_recent_tokens(&self) -> usize {
        let configured = self.config.keep_recent_tokens;
        if configured == 0 || self.config.context_window_tokens == 0 {
            return configured;
        }
        let band = self.compaction_recovery_band_tokens();
        let reserve = crate::config::compact_reserve_tokens(self.config.context_window_tokens);
        let tail_budget = if band > reserve {
            band - reserve
        } else {
            band / 2
        };
        configured.min(tail_budget.max(1))
    }

    fn retained_user_message_budget(&self, discarded_tokens: usize) -> usize {
        if self.config.context_window_tokens == 0 {
            return COMPACT_USER_MESSAGE_MAX_TOKENS;
        }
        let band = self.compaction_recovery_band_tokens();
        let tail = self.effective_keep_recent_tokens();
        let summary = self.compaction_summary_budget(discarded_tokens);
        band.saturating_sub(tail.saturating_add(summary))
            .min(COMPACT_USER_MESSAGE_MAX_TOKENS)
    }

    /// Indices of recent user-authored messages before `cut` to re-insert
    /// verbatim after compaction, newest first within `budget`, deduplicated
    /// against the kept tail, returned in chronological order.
    fn retained_user_message_indices(&self, cut: usize, budget: usize) -> Vec<usize> {
        if budget == 0 || cut == 0 {
            return Vec::new();
        }
        let mut seen: HashSet<String> = self.messages[cut..]
            .iter()
            .filter(|message| message.role == Role::User)
            .map(|message| message.text())
            .collect();
        let mut picked = Vec::new();
        let mut used = 0usize;
        for index in (0..cut).rev() {
            let message = &self.messages[index];
            if message.role != Role::User || message.kind.is_some() {
                continue;
            }
            let text = message.text();
            if text.starts_with(COMPACTED_SUMMARY_PREFIX) {
                continue;
            }
            if text.trim().is_empty() && message.attachments().next().is_none() {
                continue;
            }
            if seen.contains(&text) {
                continue;
            }
            let tokens = Self::message_tokens(message);
            if used.saturating_add(tokens) > budget {
                continue;
            }
            used += tokens;
            seen.insert(text);
            picked.push(index);
        }
        picked.reverse();
        picked
    }

    pub(super) fn compaction_summary_budget(&self, discarded_tokens: usize) -> usize {
        let configured = if self.config.compact_summary_tokens > 0 {
            self.config.compact_summary_tokens
        } else {
            (discarded_tokens / SUMMARY_DISCARDED_PER_TOKEN)
                .clamp(SUMMARY_MIN_TOKENS, SUMMARY_MAX_TOKENS)
        };
        let window_capped = if self.config.context_window_tokens > 0 {
            let reserve = crate::config::compact_reserve_tokens(self.config.context_window_tokens);
            let reserve_cap = ((reserve as f32) * COMPACTION_RECOVERY_BAND) as usize;
            let band_cap = self
                .compaction_recovery_band_tokens()
                .saturating_sub(self.effective_keep_recent_tokens())
                .max(1);
            configured.min(reserve_cap.max(1)).min(band_cap)
        } else {
            configured
        };
        let limited = match self.config.max_tokens {
            Some(limit) => window_capped.min(limit as usize),
            None => window_capped,
        };
        limited.max(1)
    }

    pub(super) fn compact_threshold_tokens(&self) -> usize {
        crate::config::compact_threshold_tokens(
            self.config.context_window_tokens,
            self.compaction_threshold(),
        )
    }

    /// Effective automatic compaction threshold for the active model, honoring
    /// exact and glob per-model overrides from config.
    fn compaction_threshold(&self) -> f32 {
        crate::config::compaction_threshold_for(
            &self.config.compaction_threshold_overrides,
            &self.provider.resolved_name(),
            &self.config.model,
            self.config.compact_threshold,
        )
    }

    /// Model used for compaction summaries; falls back to the session model.
    fn compaction_model(&self) -> String {
        self.config
            .compaction_model
            .as_deref()
            .map(str::trim)
            .filter(|model| !model.is_empty())
            .unwrap_or(&self.config.model)
            .to_string()
    }

    fn uses_separate_compaction_model(&self) -> bool {
        self.compaction_model() != self.config.model
    }

    fn should_compact(&self) -> bool {
        if self.config.context_window_tokens == 0 {
            return false;
        }
        self.estimate_tokens() >= self.compact_threshold_tokens()
    }

    /// Emergency pressure check that bypasses the thrash guard.
    fn critical_compaction_due(&self) -> bool {
        if self.config.context_window_tokens == 0 {
            return false;
        }
        self.estimate_tokens()
            >= crate::config::critical_compact_threshold_tokens(self.config.context_window_tokens)
    }

    /// True when the threshold is crossed and the thrash guard allows another
    /// pass. The message count since the last compaction is the guard: a
    /// summary that did not bring the session under the threshold would
    /// otherwise re-compact on every turn.
    fn compaction_due(&mut self) -> bool {
        if !self.should_compact() {
            return false;
        }
        if let Some(at) = self.last_compaction_at {
            if self.messages.len().saturating_sub(at) < MIN_MESSAGES_BETWEEN_COMPACTIONS {
                return false;
            }
        }
        true
    }

    /// Start index of the verbatim tail: bounded by `keep_recent_tokens`, never
    /// split from the assistant message that owns a tool result, and never
    /// shorter than `keep_recent` messages.
    ///
    /// A zero token budget disables the token bound, so `keep_recent` alone
    /// decides the tail (the pre-v2 behavior).
    pub(super) fn compaction_start(&self) -> Option<usize> {
        if self.messages.len() <= self.config.keep_recent.max(1) + 1 {
            return None;
        }
        let keep_at_least = self
            .messages
            .len()
            .saturating_sub(self.config.keep_recent.max(1));
        let mut start = keep_at_least;
        let tail_budget = self.effective_keep_recent_tokens();
        if tail_budget > 0 {
            let mut tokens = 0;
            let mut index = self.messages.len();
            let mut reached_budget = false;
            for (position, message) in self.messages.iter().enumerate().rev() {
                tokens += Self::message_tokens(message);
                index = position;
                if tokens >= tail_budget {
                    reached_budget = true;
                    break;
                }
            }
            // If the oldest message crosses the budget, keep the rest of the
            // tail instead of letting start become zero and disabling compaction.
            if reached_budget && index == 0 {
                index = 1;
            }
            start = start.min(index);
        }
        // Never split an assistant tool-call message from its tool results.
        while start > 0 && self.messages[start].role == Role::Tool {
            start -= 1;
        }
        (start > 0).then_some(start)
    }

    /// Replaces large tool outputs outside the compaction tail with a short
    /// stub and removes old image attachments. Used when a provider prefix
    /// cache cannot be replayed because mutating old messages invalidates it;
    /// cached sessions compact first instead, keeping the prefix byte-stable.
    /// Returns the estimated tokens saved.
    pub(super) fn prune_old_tool_results(&mut self) -> usize {
        const KEEP_TURNS: usize = 4;
        const PRUNE_ABOVE_CHARS: usize = 2_000;
        const HEAD_CHARS: usize = 400;
        let cutoff = match self.compaction_start() {
            Some(start) => start,
            None => self.messages.len().saturating_sub(KEEP_TURNS),
        };
        let mut saved_chars = 0;
        let mut saved_image_tokens = 0;
        let mut blob_pending: Vec<(usize, usize, String)> = Vec::new();
        for (message_index, message) in self.messages[..cutoff].iter_mut().enumerate() {
            for (block_index, block) in message.blocks.iter_mut().enumerate() {
                let ContentBlock::ToolResult(result) = block else {
                    continue;
                };
                if !result.attachments.is_empty() {
                    let count = result.attachments.len();
                    saved_image_tokens += result
                        .attachments
                        .iter()
                        .map(attachment_tokens)
                        .sum::<usize>();
                    result.attachments.clear();
                    let note = if count == 1 {
                        "[image attachment pruned from request]".to_string()
                    } else {
                        format!("[{count} image attachments pruned from request]")
                    };
                    if !result.content.is_empty() {
                        result.content.push('\n');
                    }
                    result.content.push_str(&note);
                }
                if result.content.len() <= PRUNE_ABOVE_CHARS {
                    continue;
                }
                let full = std::mem::take(&mut result.content);
                let head: String = full.chars().take(HEAD_CHARS).collect();
                let blob = blob_handle(&full);
                let mut stub = format!(
                    "{head}\n… [tool output pruned: {} bytes removed from the request]",
                    full.len().saturating_sub(head.len())
                );
                match blob {
                    Some(handle) => {
                        stub.push_str(&format!(
                            "\nfull output: {handle} (read this path to inspect)"
                        ));
                    }
                    None => blob_pending.push((message_index, block_index, full.clone())),
                }
                saved_chars += full.len().saturating_sub(stub.len());
                result.content = stub;
            }
        }
        for (message_index, block_index, full) in blob_pending {
            let Some(handle) = self.store_blob(&full) else {
                continue;
            };
            if let ContentBlock::ToolResult(result) =
                &mut self.messages[message_index].blocks[block_index]
            {
                result.content.push_str(&format!(
                    "\nfull output: {handle} (read this path to inspect)"
                ));
            }
        }
        let saved = saved_chars / 4 + saved_image_tokens;
        if saved == 0 {
            return 0;
        }
        self.publish_messages();
        self.emit(AgentEvent::Notice {
            message: format!("pruned old tool output/images: ~{} tokens saved", saved),
        });
        saved
    }

    pub async fn compact_now(&mut self, cancel: &CancellationToken) -> bool {
        self.compact("manual", None, cancel).await
    }

    /// Manual compaction with an optional focus line for the summarizer.
    pub async fn compact_with_focus(
        &mut self,
        focus: Option<&str>,
        cancel: &CancellationToken,
    ) -> bool {
        self.compact("manual", focus, cancel).await
    }

    pub(super) async fn compact(
        &mut self,
        reason: &str,
        focus: Option<&str>,
        cancel: &CancellationToken,
    ) -> bool {
        let Some(start) = self.compaction_start() else {
            return true;
        };
        if start == 0 {
            return true;
        }
        let tokens_before = self.estimate_tokens();
        let kept_count = self.messages.len().saturating_sub(start);
        let trigger = if reason == "manual" { "manual" } else { "auto" };
        let session_path = self
            .session
            .as_ref()
            .map(|session| session.path().display().to_string());
        let pre_hook = run_hooks(
            &self.config.hooks,
            HookEvent::PreCompact,
            serde_json::json!({
                "reason": reason,
                "trigger": trigger,
                "model": self.config.model.as_str(),
                "tokens_before": tokens_before,
                "messages": self.messages.len(),
                "kept": kept_count,
                "session_path": session_path.as_deref(),
            }),
            self.tool_context.cwd(),
            cancel,
        )
        .await;
        self.emit_hook_outcome(&pre_hook);
        if let Some(deny_reason) = pre_hook.denied {
            let message = format!("compaction cancelled by pre_compact hook: {deny_reason}");
            self.emit(AgentEvent::CompactionFailed {
                reason: reason.to_string(),
                message,
            });
            return false;
        }
        self.emit(AgentEvent::CompactionStarted {
            reason: reason.to_string(),
        });
        let old: Vec<Message> = self.messages[..start]
            .iter()
            .map(|message| Message {
                role: message.role,
                blocks: message.blocks.clone(),
                usage: message.usage,
                stop: message.stop,
                kind: message.kind,
            })
            .collect();
        let split_turn = split_turn_boundary(&self.messages, start);
        let (previous_summary, new_messages) = split_previous_summary(&old);
        let previous_clean = previous_summary
            .as_deref()
            .map(|summary| parse_file_lists(summary).0)
            .filter(|summary| !summary.trim().is_empty());
        let (read_files, modified_files) =
            collect_file_lists(previous_summary.as_deref(), &new_messages);
        let file_lists = format_file_lists(&read_files, &modified_files);
        let fallback = match &previous_clean {
            Some(previous) => format!(
                "{previous}\n\n[new messages were not summarized: {}]",
                new_messages.len()
            ),
            None => deterministic_summary(&old),
        };
        let fallback = format!("{}{file_lists}", fallback.trim_end());
        let discarded_tokens: usize = old.iter().map(Self::message_tokens).sum();
        let summary_budget = self.compaction_summary_budget(discarded_tokens);
        let mut summary_usage = Usage::default();
        let summary_result = if let Some(turn_start) = split_turn {
            let history_old = &old[..turn_start];
            let (history_previous, history_new) = split_previous_summary(history_old);
            let history_clean = history_previous
                .as_deref()
                .map(|summary| parse_file_lists(summary).0)
                .filter(|summary| !summary.trim().is_empty());
            let history_result = if history_new.is_empty() {
                Ok(Some(
                    history_clean.unwrap_or_else(|| "No prior history.".to_string()),
                ))
            } else {
                self.summarize_old(
                    history_old,
                    &history_new,
                    history_clean.as_deref(),
                    focus,
                    discarded_tokens,
                    cancel,
                    &mut summary_usage,
                )
                .await
            };
            match history_result {
                Ok(Some(history)) => self
                    .summarize_turn_prefix(
                        &old[turn_start..],
                        focus,
                        summary_budget,
                        cancel,
                        &mut summary_usage,
                    )
                    .await
                    .map(|prefix| {
                        prefix.map(|prefix| {
                            format!(
                                "{history}\n\n---\n\n**Turn Context (split turn):**\n\n{prefix}"
                            )
                        })
                    }),
                other => other,
            }
        } else {
            self.summarize_old(
                &old,
                &new_messages,
                previous_clean.as_deref(),
                focus,
                discarded_tokens,
                cancel,
                &mut summary_usage,
            )
            .await
        };
        self.record_compaction_usage(summary_usage);
        if cancel.is_cancelled() {
            self.emit(AgentEvent::CompactionFailed {
                reason: reason.to_string(),
                message: "compaction cancelled".to_string(),
            });
            return false;
        }
        let (summary, summary_failure) = match summary_result {
            Ok(Some(summary)) if !summary.trim().is_empty() => {
                let clean = parse_file_lists(&summary).0;
                (Some(format!("{}{file_lists}", clean.trim_end())), None)
            }
            Ok(Some(_)) => (None, Some("compaction summary was empty".to_string())),
            Ok(None) => (
                None,
                Some("compaction summary was truncated or unusable".to_string()),
            ),
            Err(error) => (None, Some(format!("compaction summary failed: {error}"))),
        };
        let (summary, fallback_used) = match summary {
            Some(summary) => (summary, false),
            None => {
                let failure =
                    summary_failure.unwrap_or_else(|| "compaction summary failed".to_string());
                // A failed summary must not silently discard history unless
                // context pressure makes compaction mandatory. This mirrors
                // pi and jcode, which keep the original messages when the
                // summarizer fails outside emergency recovery.
                if !matches!(reason, "critical" | "overflow") {
                    let message = format!("{failure}; conversation left unchanged");
                    self.emit(AgentEvent::CompactionFailed {
                        reason: reason.to_string(),
                        message,
                    });
                    return false;
                }
                self.emit(AgentEvent::Notice {
                    message: format!("{failure}; using deterministic fallback checkpoint"),
                });
                (fallback, true)
            }
        };
        let summary_message = format!("{COMPACTED_SUMMARY_PREFIX}{summary}");
        let Some(tokens_after) = self.commit_compaction(
            reason,
            start,
            kept_count,
            &summary_message,
            tokens_before,
            fallback_used,
        ) else {
            self.emit(AgentEvent::CompactionFailed {
                reason: reason.to_string(),
                message: "compaction checkpoint could not be written".to_string(),
            });
            return false;
        };
        let post_hook = run_hooks(
            &self.config.hooks,
            HookEvent::PostCompact,
            serde_json::json!({
                "reason": reason,
                "trigger": trigger,
                "model": self.config.model.as_str(),
                "tokens_before": tokens_before,
                "tokens_after": tokens_after,
                "kept": kept_count,
                "fallback": fallback_used,
                "session_path": session_path.as_deref(),
            }),
            self.tool_context.cwd(),
            cancel,
        )
        .await;
        self.emit_hook_outcome(&post_hook);
        true
    }

    /// Applies a prepared summary: rewrites the in-memory history, writes the
    /// session checkpoint and emits `CompactionFinished`. Returns the new token
    /// estimate, or `None` when the checkpoint could not be written.
    fn commit_compaction(
        &mut self,
        reason: &str,
        start: usize,
        kept_count: usize,
        summary_message: &str,
        tokens_before: usize,
        fallback_used: bool,
    ) -> Option<usize> {
        self.speculative_failed_len = None;
        self.clear_pending_compaction();
        let discarded_tokens: usize = self.messages[..start]
            .iter()
            .map(Self::message_tokens)
            .sum();
        let retained_budget = self.retained_user_message_budget(discarded_tokens);
        let retained_indices = self.retained_user_message_indices(start, retained_budget);
        let retained_messages: Vec<Message> = retained_indices
            .iter()
            .map(|&index| self.messages[index].clone())
            .collect();
        if let Some(session) = self.session.as_mut() {
            if let Err(error) =
                session.checkpoint_with_retained(summary_message, kept_count, &retained_indices)
            {
                let notice = format!(
                    "session checkpoint append failed ({}): {error}",
                    session.path().display()
                );
                self.emit(AgentEvent::Notice { message: notice });
                return None;
            }
        }
        let kept = self.messages.split_off(start);
        self.messages.clear();
        self.messages.push(Message::synthetic_user(
            MessageKind::CompactionSummary,
            summary_message.to_string(),
        ));
        self.messages.extend(retained_messages);
        self.messages.extend(kept);
        // Compaction rewrote history, so the next request starts a new prefix:
        // re-pin the system prompt to the current sections instead of resending
        // updates that the summary replaced.
        self.prompt_baseline = None;
        self.prompt_sent = None;
        self.persist_prompt_state();
        self.last_compaction_at = Some(self.messages.len());
        self.compaction_count = self.compaction_count.saturating_add(1);
        if self.goal_snapshot().is_some_and(|goal| goal.is_active()) {
            self.goal_runtime.context_pending = true;
        }
        self.publish_messages();
        let tokens_after = self.estimate_tokens();
        if let Some(session) = self.session.as_mut() {
            if let Err(error) = session.append_compaction(
                reason,
                tokens_before,
                tokens_after,
                kept_count,
                fallback_used,
            ) {
                let notice = format!(
                    "session compaction record failed ({}): {error}",
                    session.path().display()
                );
                self.emit(AgentEvent::Notice { message: notice });
            }
        }
        self.emit(AgentEvent::CompactionFinished {
            before: tokens_before,
            after: tokens_after,
        });
        Some(tokens_after)
    }

    pub(super) fn clear_pending_compaction(&mut self) {
        if let Some(pending) = self.pending_compaction.take() {
            pending.cancel.cancel();
        }
    }

    /// True when a speculative summary can be started for the current history.
    fn wants_speculative_compaction(&self) -> bool {
        if self.pending_compaction.is_some()
            || self.config.context_window_tokens == 0
            || !self.can_compact()
            || self.speculative_failed_len == Some(self.messages.len())
        {
            return false;
        }
        let lead =
            ((self.compact_threshold_tokens() as f32) * SPECULATIVE_COMPACTION_RATIO) as usize;
        self.estimate_tokens() >= lead
    }

    pub fn has_pending_compaction(&self) -> bool {
        self.pending_compaction.is_some()
    }

    /// True when the idle host loop should tick `idle_compaction_tick`.
    pub fn wants_idle_compaction(&self) -> bool {
        self.has_pending_compaction() || self.wants_speculative_compaction()
    }

    /// Builds the one-request summary plan for a background compaction. Only
    /// turn-boundary cuts are speculated; split-turn and oversized chunked
    /// histories fall back to the synchronous path at the trigger.
    fn speculative_compaction_request(&self, start: usize) -> Option<(CompletionRequest, String)> {
        if split_turn_boundary(&self.messages, start).is_some() {
            return None;
        }
        let old = &self.messages[..start];
        let (previous_summary, new_messages) = split_previous_summary(old);
        if new_messages.is_empty() {
            return None;
        }
        let previous_clean = previous_summary
            .as_deref()
            .map(|summary| parse_file_lists(summary).0)
            .filter(|summary| !summary.trim().is_empty());
        let discarded_tokens: usize = old.iter().map(Self::message_tokens).sum();
        let budget = self.compaction_summary_budget(discarded_tokens);
        let detail = format!(
            "Use up to about {budget} output tokens when the discarded conversation contains that much useful detail. Prefer preserving facts over brevity."
        );
        let request = if self.prompt_baseline.is_some() && !self.uses_separate_compaction_model() {
            self.cached_summary_request(old, previous_clean.as_deref(), None, &detail, budget)?
        } else {
            let chunks = transcript_chunks(&new_messages);
            if chunks.len() != 1 {
                return None;
            }
            let system = if previous_clean.is_some() {
                COMPACTION_UPDATE_SYSTEM_PROMPT
            } else {
                COMPACTION_SYSTEM_PROMPT
            };
            let escaped_chunk = escape_summary_boundary_tags(&chunks[0]);
            let prompt = match previous_clean.as_deref() {
                Some(previous) => format!(
                    "The messages below are NEW conversation messages to incorporate into the existing summary provided in <previous-summary> tags.\n\n<previous-summary>\n{}\n</previous-summary>\n\n{detail}\n\n{escaped_chunk}",
                    escape_summary_boundary_tags(previous)
                ),
                None => format!("Summarize this conversation:\n\n{detail}\n\n{escaped_chunk}"),
            };
            CompletionRequest {
                model: self.compaction_model(),
                system: Some(system.to_string()),
                messages: vec![Message::user(prompt)],
                tools: Vec::new(),
                max_tokens: Some(budget as u32),
                temperature: Some(0.0),
                reasoning_effort: Some("off".to_string()),
                json_mode: false,
                prompt_cache_key: self.prompt_cache_key(),
            }
        };
        Some((request, messages_fingerprint(old)))
    }

    fn start_speculative_compaction(&mut self) -> bool {
        if !self.wants_speculative_compaction() {
            return false;
        }
        let Some(start) = self.compaction_start() else {
            return false;
        };
        let Some((request, prefix_fingerprint)) = self.speculative_compaction_request(start) else {
            return false;
        };
        let provider = Arc::clone(&self.provider);
        let provider_name = self.provider.resolved_name();
        let model = request.model.clone();
        let cancel = CancellationToken::new();
        let task_cancel = cancel.clone();
        let result: Arc<Mutex<Option<PendingCompactionResult>>> = Arc::new(Mutex::new(None));
        let task_result = Arc::clone(&result);
        tokio::spawn(async move {
            let mut usage = Usage::default();
            let outcome = run_summary_stream(
                provider,
                request,
                task_cancel,
                &mut usage,
                &provider_name,
                &model,
            )
            .await
            .map_err(|error| error.to_string());
            let mut slot = task_result
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            *slot = Some(PendingCompactionResult { outcome, usage });
        });
        self.pending_compaction = Some(PendingCompaction {
            start,
            prefix_fingerprint,
            result,
            cancel,
            ready: None,
        });
        true
    }

    fn poll_pending_compaction(&mut self) -> PendingPoll {
        let finished = {
            let Some(pending) = self.pending_compaction.as_ref() else {
                return PendingPoll::None;
            };
            if pending.ready.is_some() {
                None
            } else if let Ok(mut slot) = pending.result.lock() {
                slot.take()
            } else {
                return PendingPoll::Failed;
            }
        };
        if let Some(finished) = finished {
            self.record_compaction_usage(finished.usage);
            let summary = match finished.outcome {
                Ok(Some(summary)) if !summary.trim().is_empty() => Some(summary),
                _ => None,
            };
            if let Some(pending) = self.pending_compaction.as_mut() {
                pending.ready = Some(summary);
            }
        } else if self
            .pending_compaction
            .as_ref()
            .is_some_and(|pending| pending.ready.is_none() && pending.cancel.is_cancelled())
        {
            self.clear_pending_compaction();
            return PendingPoll::Failed;
        }
        let Some(pending) = self.pending_compaction.as_ref() else {
            return PendingPoll::None;
        };
        let Some(ready) = pending.ready.as_ref() else {
            return PendingPoll::Running;
        };
        let prefix_valid = pending.start <= self.messages.len()
            && messages_fingerprint(&self.messages[..pending.start]) == pending.prefix_fingerprint;
        if ready.is_none() || !prefix_valid {
            self.speculative_failed_len = Some(self.messages.len());
            self.clear_pending_compaction();
            return PendingPoll::Failed;
        }
        PendingPoll::Ready
    }

    fn take_pending_ready_summary(&mut self) -> Option<(usize, String)> {
        let (start, summary) = {
            let pending = self.pending_compaction.as_ref()?;
            let summary = pending.ready.as_ref()?.clone()?;
            (pending.start, summary)
        };
        let tail_tokens: usize = self.messages[start..]
            .iter()
            .map(Self::message_tokens)
            .sum();
        if tail_tokens > self.compact_threshold_tokens() {
            self.speculative_failed_len = Some(self.messages.len());
            self.clear_pending_compaction();
            return None;
        }
        self.clear_pending_compaction();
        Some((start, summary))
    }

    /// Applies a ready background summary with the same hooks and session
    /// checkpoint path as synchronous compaction.
    async fn apply_speculative_summary(
        &mut self,
        reason: &str,
        summary: String,
        start: usize,
        cancel: &CancellationToken,
    ) -> bool {
        let tokens_before = self.estimate_tokens();
        let trigger = if reason == "manual" { "manual" } else { "auto" };
        let session_path = self
            .session
            .as_ref()
            .map(|session| session.path().display().to_string());
        let kept_count = self.messages.len().saturating_sub(start);
        let pre_hook = run_hooks(
            &self.config.hooks,
            HookEvent::PreCompact,
            serde_json::json!({
                "reason": reason,
                "trigger": trigger,
                "model": self.config.model.as_str(),
                "tokens_before": tokens_before,
                "messages": self.messages.len(),
                "kept": kept_count,
                "session_path": session_path.as_deref(),
            }),
            self.tool_context.cwd(),
            cancel,
        )
        .await;
        self.emit_hook_outcome(&pre_hook);
        if let Some(deny_reason) = pre_hook.denied {
            self.speculative_failed_len = Some(self.messages.len());
            self.emit(AgentEvent::CompactionFailed {
                reason: reason.to_string(),
                message: format!("compaction cancelled by pre_compact hook: {deny_reason}"),
            });
            return false;
        }
        self.emit(AgentEvent::CompactionStarted {
            reason: reason.to_string(),
        });
        let (read_files, modified_files) = {
            let old = &self.messages[..start];
            let (previous_summary, new_messages) = split_previous_summary(old);
            collect_file_lists(previous_summary.as_deref(), &new_messages)
        };
        let file_lists = format_file_lists(&read_files, &modified_files);
        let clean = parse_file_lists(&summary).0;
        let annotated = format!("{}{file_lists}", clean.trim_end());
        let summary_message = format!("{COMPACTED_SUMMARY_PREFIX}{annotated}");
        let Some(tokens_after) = self.commit_compaction(
            reason,
            start,
            kept_count,
            &summary_message,
            tokens_before,
            false,
        ) else {
            self.emit(AgentEvent::CompactionFailed {
                reason: reason.to_string(),
                message: "compaction checkpoint could not be written".to_string(),
            });
            return false;
        };
        let post_hook = run_hooks(
            &self.config.hooks,
            HookEvent::PostCompact,
            serde_json::json!({
                "reason": reason,
                "trigger": trigger,
                "model": self.config.model.as_str(),
                "tokens_before": tokens_before,
                "tokens_after": tokens_after,
                "kept": kept_count,
                "fallback": false,
                "session_path": session_path.as_deref(),
            }),
            self.tool_context.cwd(),
            cancel,
        )
        .await;
        self.emit_hook_outcome(&post_hook);
        true
    }

    /// Idle-host tick: apply a ready speculative summary, or start preparing
    /// one when the history is approaching the compaction threshold.
    pub async fn idle_compaction_tick(&mut self, cancel: &CancellationToken) -> bool {
        match self.poll_pending_compaction() {
            PendingPoll::Ready => {
                if let Some((start, summary)) = self.take_pending_ready_summary() {
                    return self
                        .apply_speculative_summary("idle", summary, start, cancel)
                        .await;
                }
                self.wants_speculative_compaction() && self.start_speculative_compaction()
            }
            PendingPoll::None => self.start_speculative_compaction(),
            PendingPoll::Running | PendingPoll::Failed => false,
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn summarize_old(
        &self,
        full_history: &[Message],
        old: &[Message],
        previous_summary: Option<&str>,
        focus: Option<&str>,
        discarded_tokens: usize,
        cancel: &CancellationToken,
        usage_out: &mut Usage,
    ) -> Result<Option<String>, ProviderError> {
        let chunks = transcript_chunks(old);
        if chunks.is_empty() {
            return Ok(None);
        }
        let budget = self.compaction_summary_budget(discarded_tokens);
        let detail = format!(
            "Use up to about {budget} output tokens when the discarded conversation contains that much useful detail. Prefer preserving facts over brevity."
        );
        let focus = focus.map(str::trim).filter(|focus| !focus.is_empty());
        if self.prompt_baseline.is_some() && !self.uses_separate_compaction_model() {
            match self
                .summarize_cached(
                    full_history,
                    previous_summary,
                    focus,
                    &detail,
                    budget,
                    cancel,
                    usage_out,
                )
                .await
            {
                Ok(Some(summary)) => return Ok(Some(summary)),
                Ok(None) => {}
                Err(ProviderError::Cancelled) => return Err(ProviderError::Cancelled),
                // A full-history request can overflow when manual compaction
                // runs near the window limit; fall back to chunked transcripts.
                Err(_) => {}
            }
        }
        let mut previous = previous_summary.map(str::to_string);
        let mut summary_out = None;
        for chunk in chunks {
            let system = if previous.is_some() {
                COMPACTION_UPDATE_SYSTEM_PROMPT
            } else {
                COMPACTION_SYSTEM_PROMPT
            };
            let escaped_previous = previous.as_deref().map(escape_summary_boundary_tags);
            let escaped_chunk = escape_summary_boundary_tags(&chunk);
            let prompt = match (escaped_previous.as_deref(), focus) {
                (Some(previous), Some(focus)) => format!(
                    "Keep details relevant to: {focus}\n\nThe messages below are NEW conversation messages to incorporate into the existing summary provided in <previous-summary> tags.\n\n<previous-summary>\n{previous}\n</previous-summary>\n\n{detail}\n\n{escaped_chunk}"
                ),
                (Some(previous), None) => format!(
                    "The messages below are NEW conversation messages to incorporate into the existing summary provided in <previous-summary> tags.\n\n<previous-summary>\n{previous}\n</previous-summary>\n\n{detail}\n\n{escaped_chunk}"
                ),
                (None, Some(focus)) => format!(
                    "Summarize this conversation. Keep details relevant to: {focus}\n\n{detail}\n\n{escaped_chunk}"
                ),
                (None, None) => {
                    format!("Summarize this conversation:\n\n{detail}\n\n{escaped_chunk}")
                }
            };
            let request = CompletionRequest {
                model: self.compaction_model(),
                system: Some(system.to_string()),
                messages: vec![Message::user(prompt)],
                tools: Vec::new(),
                max_tokens: Some(budget as u32),
                temperature: Some(0.0),
                reasoning_effort: Some("off".to_string()),
                json_mode: false,
                prompt_cache_key: self.prompt_cache_key(),
            };
            let Some(summary) = self.stream_summary(request, cancel, usage_out).await? else {
                return Ok(None);
            };
            previous = Some(summary.clone());
            summary_out = Some(summary);
        }
        Ok(summary_out)
    }

    /// Summarizes the earlier part of a turn split by the compaction cut.
    /// The kept tail contains the rest of that turn, so the turn prefix gets a
    /// dedicated checkpoint instead of being folded into the history summary.
    async fn summarize_turn_prefix(
        &self,
        messages: &[Message],
        focus: Option<&str>,
        budget: usize,
        cancel: &CancellationToken,
        usage_out: &mut Usage,
    ) -> Result<Option<String>, ProviderError> {
        let chunks = transcript_chunks(messages);
        if chunks.is_empty() {
            return Ok(None);
        }
        let focus = focus.map(str::trim).filter(|focus| !focus.is_empty());
        let mut previous: Option<String> = None;
        for chunk in chunks {
            let escaped_chunk = escape_summary_boundary_tags(&chunk);
            let mut prompt = String::new();
            if let Some(previous) = previous.as_deref() {
                prompt.push_str(
                    "Earlier summary of this turn (preserve its facts while incorporating the next messages):\n<previous-summary>\n",
                );
                prompt.push_str(&escape_summary_boundary_tags(previous));
                prompt.push_str("\n</previous-summary>\n\n");
            }
            prompt.push_str("# Conversation\n");
            prompt.push_str(&escaped_chunk);
            prompt.push_str("\n\n# Instructions\nSummarize the earlier part of this ongoing turn using the required sections and rules.");
            if let Some(focus) = focus {
                prompt.push_str(&format!("\n\nKeep details relevant to: {focus}"));
            }
            let request = CompletionRequest {
                model: self.compaction_model(),
                system: Some(COMPACTION_TURN_PREFIX_SYSTEM_PROMPT.to_string()),
                messages: vec![Message::user(prompt)],
                tools: Vec::new(),
                max_tokens: Some(budget as u32),
                temperature: Some(0.0),
                reasoning_effort: Some("off".to_string()),
                json_mode: false,
                prompt_cache_key: self.prompt_cache_key(),
            };
            let Some(summary) = self.stream_summary(request, cancel, usage_out).await? else {
                return Ok(None);
            };
            previous = Some(summary);
        }
        Ok(previous)
    }

    /// Builds the cached-prefix summary request; `None` when there is no
    /// pinned prompt baseline to replay.
    fn cached_summary_request(
        &self,
        history: &[Message],
        previous_summary: Option<&str>,
        focus: Option<&str>,
        detail: &str,
        budget: usize,
    ) -> Option<CompletionRequest> {
        let baseline = self.prompt_baseline.as_ref()?;
        let rules = if previous_summary.is_some() {
            COMPACTION_UPDATE_SYSTEM_PROMPT
        } else {
            COMPACTION_SYSTEM_PROMPT
        };
        let mut prompt = String::from(
            "The conversation above is the history to compact into a context checkpoint for another LLM that will continue the work.\n\n",
        );
        prompt.push_str(rules);
        prompt.push_str("\n\n");
        if previous_summary.is_some() {
            prompt.push_str(
                "The conversation starts with the existing summary; preserve its facts while updating it with the later messages.\n\n",
            );
        }
        if let Some(focus) = focus {
            prompt.push_str(&format!("Keep details relevant to: {focus}\n\n"));
        }
        prompt.push_str(detail);
        prompt.push_str("\n\nDo not call any tools; reply only with the summary text.");
        let system = baseline.render();
        let tools = self.request_tool_specs();
        let fingerprint = request_prefix_fingerprint(&self.config.model, Some(&system), &tools);
        let (mut messages, _) = provider_messages(history, &self.reasoning_base(&fingerprint));
        messages.push(Message::user(prompt));
        let max_tokens =
            if self.config.reasoning_effort.as_deref() == Some(crate::models::VARIANT_OFF) {
                budget
            } else {
                budget.saturating_add(SUMMARY_REASONING_HEADROOM)
            };
        Some(CompletionRequest {
            model: self.config.model.clone(),
            system: Some(system),
            messages,
            tools,
            max_tokens: Some(max_tokens as u32),
            // Keep cache-relevant request fields identical to ordinary turns;
            // only the output limit changes for the summary budget.
            temperature: self.config.temperature,
            reasoning_effort: self.config.reasoning_effort.clone(),
            json_mode: false,
            prompt_cache_key: self.prompt_cache_key(),
        })
    }

    /// Summarizes by replaying the session's own prompt prefix (stable system
    /// prompt, same tool catalog, same history messages) so provider prefix
    /// caching serves the bulky history at the cached-input rate. Only the
    /// trailing summary instruction is uncached.
    #[allow(clippy::too_many_arguments)]
    async fn summarize_cached(
        &self,
        history: &[Message],
        previous_summary: Option<&str>,
        focus: Option<&str>,
        detail: &str,
        budget: usize,
        cancel: &CancellationToken,
        usage_out: &mut Usage,
    ) -> Result<Option<String>, ProviderError> {
        let Some(request) =
            self.cached_summary_request(history, previous_summary, focus, detail, budget)
        else {
            return Ok(None);
        };
        self.stream_summary(request, cancel, usage_out).await
    }

    async fn stream_summary(
        &self,
        request: CompletionRequest,
        cancel: &CancellationToken,
        usage_out: &mut Usage,
    ) -> Result<Option<String>, ProviderError> {
        let provider_name = self.provider.resolved_name();
        let model = self.compaction_model();
        run_summary_stream(
            Arc::clone(&self.provider),
            request,
            cancel.clone(),
            usage_out,
            &provider_name,
            &model,
        )
        .await
    }
}
