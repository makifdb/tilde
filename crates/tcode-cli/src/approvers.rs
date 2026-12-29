//! Approval policies: restricted (plan/read-only) and auto-review approvers.

use super::*;

/// Enforces permission rules in front of a headless approver that has no
/// prompt channel: deny rules block, ask rules cannot prompt so they deny, and
/// every call touching a restricted folder is denied. Deny rules apply in every
/// mode, including `--yes` (yolo).
pub(crate) struct RuleGuardApprover {
    pub(crate) inner: Arc<dyn Approver>,
    pub(crate) rules: RuleStore,
    pub(crate) cwd: std::path::PathBuf,
}

#[async_trait::async_trait]
impl Approver for RuleGuardApprover {
    async fn approve(
        &self,
        request: ApprovalRequest,
        cancel: tokio_util::sync::CancellationToken,
    ) -> ApprovalOutcome {
        if cancel.is_cancelled() {
            return ApprovalOutcome::deny("approval cancelled");
        }
        match self.rules.evaluate(&request) {
            Some(RuleEffect::Deny) => {
                return ApprovalOutcome::deny("denied by approval rule");
            }
            Some(RuleEffect::Ask) => {
                return ApprovalOutcome::deny("approval required by rule; this run has no prompt");
            }
            _ => {}
        }
        if let Some(folder) = self.rules.restricted_hit(&request, &self.cwd) {
            return ApprovalOutcome::deny(format!(
                "restricted folder requires explicit approval: {folder}"
            ));
        }
        self.inner.approve(request, cancel).await
    }

    fn needs_context(&self) -> bool {
        self.inner.needs_context()
    }

    fn system_instruction(&self) -> Option<&'static str> {
        self.inner.system_instruction()
    }

    fn is_plan_mode(&self) -> bool {
        self.inner.is_plan_mode()
    }
}

/// Headless auto mode has no UI to prompt, so actions outside the deterministic
/// allowlist or reviewer allow are denied.
pub(crate) struct AutoApprover {
    pub(crate) rules: RuleStore,
    pub(crate) reviewer: Option<Arc<dyn ActionReviewer>>,
    pub(crate) cwd: std::path::PathBuf,
}

impl AutoApprover {
    pub(crate) async fn review_action(
        &self,
        request: ApprovalRequest,
        cancel: tokio_util::sync::CancellationToken,
    ) -> ApprovalOutcome {
        let Some(reviewer) = &self.reviewer else {
            return ApprovalOutcome::deny(
                "auto mode reviewer unavailable; action not auto-approved",
            );
        };
        if request.context.is_none() {
            return ApprovalOutcome::deny("auto mode reviewer context unavailable");
        }
        let outcome = reviewer.review(&request, cancel).await;
        let mut result = match outcome.verdict {
            ReviewVerdict::Allow => ApprovalOutcome::allow(),
            ReviewVerdict::Deny => ApprovalOutcome::deny(
                outcome
                    .reason
                    .unwrap_or_else(|| "auto-review denied".to_string()),
            ),
            ReviewVerdict::Ask => ApprovalOutcome::deny(format!(
                "auto mode could not get a verdict and this run cannot prompt; action denied: {}",
                outcome
                    .reason
                    .unwrap_or_else(|| "auto-review undecided".to_string())
            )),
        };
        result.usage = outcome.usage;
        result
    }
}

#[async_trait::async_trait]
impl Approver for AutoApprover {
    async fn approve(
        &self,
        request: ApprovalRequest,
        cancel: tokio_util::sync::CancellationToken,
    ) -> ApprovalOutcome {
        if cancel.is_cancelled() {
            return ApprovalOutcome::deny("approval cancelled");
        }
        let effect = self.rules.evaluate(&request);
        match effect {
            Some(RuleEffect::Deny) => {
                return ApprovalOutcome::deny("denied by approval rule");
            }
            Some(RuleEffect::Ask) => {
                return ApprovalOutcome::deny("auto mode has no prompt; action requires approval");
            }
            _ => {}
        }
        if let Some(folder) = self.rules.restricted_hit(&request, &self.cwd) {
            return ApprovalOutcome::deny(format!(
                "restricted folder requires explicit approval: {folder}"
            ));
        }
        let allow_by_rule = effect == Some(RuleEffect::Allow);
        match request.tier {
            ToolTier::Read => ApprovalOutcome::allow(),
            ToolTier::Write if !request.protected => ApprovalOutcome::allow(),
            ToolTier::Write => self.review_action(request, cancel).await,
            ToolTier::Exec if request.tool == "bash" => {
                let command_allowed = request
                    .args
                    .get("command")
                    .and_then(|value| value.as_str())
                    .is_some_and(|command| {
                        tcode_tools::bash_review::auto_exec_allowed_in(command, Some(&self.cwd))
                    });
                if allow_by_rule || command_allowed {
                    return ApprovalOutcome::allow();
                }
                self.review_action(request, cancel).await
            }
            ToolTier::Exec if allow_by_rule => ApprovalOutcome::allow(),
            ToolTier::Exec => self.review_action(request, cancel).await,
        }
    }

    fn needs_context(&self) -> bool {
        self.reviewer.is_some()
    }

    fn system_instruction(&self) -> Option<&'static str> {
        Some(AUTO_MODE_INSTRUCTION)
    }
}
