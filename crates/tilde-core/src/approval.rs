use crate::message::Usage;
use crate::review::ReviewContext;
use crate::tool::{RiskLevel, ToolTier};
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::sync::Arc;
use tokio_util::sync::CancellationToken;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ApprovalRequest {
    pub tool: String,
    pub tier: ToolTier,
    pub args: Value,
    pub summary: String,
    #[serde(default)]
    pub risk: RiskLevel,
    /// Agent/build/CI files that must not be silently accepted by auto mode.
    #[serde(default)]
    pub protected: bool,
    /// Bounded transcript/context for a model reviewer. Never serialized.
    #[serde(default, skip_serializing, skip_deserializing)]
    pub context: Option<Arc<ReviewContext>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ApprovalDecision {
    Allow,
    Deny,
}

#[derive(Debug, Clone)]
pub struct ApprovalOutcome {
    pub decision: ApprovalDecision,
    /// Human-readable reason when a reviewer or rule denied the call.
    pub reason: Option<String>,
    /// Tokens spent by a model reviewer, if any.
    pub usage: Option<Usage>,
}

impl ApprovalOutcome {
    pub fn allow() -> Self {
        Self {
            decision: ApprovalDecision::Allow,
            reason: None,
            usage: None,
        }
    }

    pub fn deny(reason: impl Into<String>) -> Self {
        Self {
            decision: ApprovalDecision::Deny,
            reason: Some(reason.into()),
            usage: None,
        }
    }

    pub fn with_usage(mut self, usage: Usage) -> Self {
        self.usage = Some(usage);
        self
    }

    pub fn is_allowed(&self) -> bool {
        self.decision == ApprovalDecision::Allow
    }
}

/// Behavioral guidance appended to the system prompt in plan mode, the
/// read-only approval mode. Reading is always allowed and the `plan` tool is
/// the only write.
pub const PLAN_MODE_INSTRUCTION: &str = "PLAN MODE (read-only): Inspect the repository and answer using read-only tools only. \
Do not modify workspace files and do not run mutating commands; the `plan` tool is the only write allowed. \
When the user asks for an implementation plan, use the `plan` tool to write it to `.tilde/plans/plan.md`: \
include context, exact files and functions to change, ordered steps, risks, and verification commands, then \
summarize it briefly and stop; the user will approve or discard it with `/plan approve` or `/plan discard`.";

/// Behavioral guidance appended to the system prompt in auto mode. Claude Code
/// uses auto mode to suppress clarifying-question stops as well as permission
/// prompts; the model should finish the task instead of asking to proceed.
pub const AUTO_MODE_INSTRUCTION: &str = "AUTO MODE: Keep working without stopping to ask for confirmation. \
The user's request authorizes the ordinary steps needed to fulfill it: inspecting files, searching, \
editing inside the workspace, running builds/tests/lints, and retrying when a check fails. Do not ask \
\"shall I proceed?\", do not stop to re-present the plan for approval, and do not wait \
for permission before those steps. A short approval such as \"ok\", \"go ahead\", or \"do it\" \
means proceed now. Make a reasonable assumption and verify it instead of asking. Ask only when the \
request is genuinely ambiguous in a way that changes the outcome, or when an action was blocked and no \
safe alternative exists.";

/// Behavioral guidance appended to the system prompt in yolo mode. Every tool
/// call is pre-approved; only deny rules and hard safety blocks remain.
pub const YOLO_MODE_INSTRUCTION: &str = "YOLO MODE: Every tool call is pre-approved and runs without a permission prompt, \
including writes, shell commands and network access. Deny rules and hard safety blocks (such as \
catastrophic commands) still apply. Complete the task end to end without asking for confirmation or \
waiting for approval; make reasonable assumptions and verify your changes.";

#[async_trait]
pub trait Approver: Send + Sync {
    async fn approve(&self, request: ApprovalRequest, cancel: CancellationToken)
        -> ApprovalOutcome;

    /// Whether the agent should attach bounded review context to requests.
    fn needs_context(&self) -> bool {
        false
    }

    /// Mode-specific system instruction for this turn. Auto mode uses it to
    /// keep the model working instead of stopping for confirmation.
    fn system_instruction(&self) -> Option<&'static str> {
        None
    }

    /// Whether the active approval mode is read-only plan mode. Goals cannot
    /// be created in plan mode and an active goal pauses when it is entered.
    fn is_plan_mode(&self) -> bool {
        self.system_instruction() == Some(PLAN_MODE_INSTRUCTION)
    }

    /// Returns an approver that tags its prompts with a side-fork source while
    /// sharing the same rules, grants and UI channel. Approvers without a UI
    /// prompt channel return `None` and the caller reuses `self`.
    fn for_side_fork(&self, _source: &str) -> Option<Arc<dyn Approver>> {
        None
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ApprovalPolicy {
    DenyAll,
    ReadOnly,
    Plan,
    AllowAll,
}

#[async_trait]
impl Approver for ApprovalPolicy {
    async fn approve(
        &self,
        request: ApprovalRequest,
        cancel: CancellationToken,
    ) -> ApprovalOutcome {
        if cancel.is_cancelled() {
            return ApprovalOutcome::deny("approval cancelled");
        }
        let allow = match self {
            Self::DenyAll => false,
            Self::ReadOnly => request.tier == ToolTier::Read,
            Self::Plan => request.tier == ToolTier::Read || request.tool == "plan",
            Self::AllowAll => true,
        };
        if allow {
            ApprovalOutcome::allow()
        } else {
            ApprovalOutcome::deny("denied by approval policy")
        }
    }

    fn system_instruction(&self) -> Option<&'static str> {
        match self {
            Self::AllowAll => Some(YOLO_MODE_INSTRUCTION),
            _ => None,
        }
    }

    fn is_plan_mode(&self) -> bool {
        matches!(self, Self::Plan)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request(tier: ToolTier) -> ApprovalRequest {
        ApprovalRequest {
            tool: "test".to_string(),
            tier,
            args: Value::Null,
            summary: String::new(),
            risk: RiskLevel::Confirm,
            protected: false,
            context: None,
        }
    }

    #[tokio::test]
    async fn policies_enforce_tiers() {
        let cancel = CancellationToken::new();
        assert_eq!(
            ApprovalPolicy::DenyAll
                .approve(request(ToolTier::Read), cancel.clone())
                .await
                .decision,
            ApprovalDecision::Deny
        );
        assert_eq!(
            ApprovalPolicy::ReadOnly
                .approve(request(ToolTier::Read), cancel.clone())
                .await
                .decision,
            ApprovalDecision::Allow
        );
        assert_eq!(
            ApprovalPolicy::ReadOnly
                .approve(request(ToolTier::Write), cancel.clone())
                .await
                .decision,
            ApprovalDecision::Deny
        );
        let mut plan_request = request(ToolTier::Write);
        plan_request.tool = "plan".to_string();
        assert_eq!(
            ApprovalPolicy::Plan
                .approve(plan_request, cancel.clone())
                .await
                .decision,
            ApprovalDecision::Allow
        );
        let mut other_write = request(ToolTier::Write);
        other_write.tool = "write".to_string();
        assert_eq!(
            ApprovalPolicy::Plan
                .approve(other_write, cancel.clone())
                .await
                .decision,
            ApprovalDecision::Deny
        );
        assert_eq!(
            ApprovalPolicy::AllowAll
                .approve(request(ToolTier::Exec), cancel)
                .await
                .decision,
            ApprovalDecision::Allow
        );
    }

    #[tokio::test]
    async fn read_only_denies_mutations() {
        assert_eq!(
            ApprovalPolicy::ReadOnly
                .approve(request(ToolTier::Read), CancellationToken::new())
                .await
                .decision,
            ApprovalDecision::Allow
        );
        assert_eq!(
            ApprovalPolicy::ReadOnly
                .approve(request(ToolTier::Write), CancellationToken::new())
                .await
                .decision,
            ApprovalDecision::Deny
        );
        assert_eq!(
            ApprovalPolicy::ReadOnly
                .approve(request(ToolTier::Exec), CancellationToken::new())
                .await
                .decision,
            ApprovalDecision::Deny
        );
    }
}
