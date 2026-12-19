use serde::{Deserialize, Serialize};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

/// Maximum accepted objective length in bytes.
pub const MAX_GOAL_OBJECTIVE_BYTES: usize = 8_192;
/// Maximum accepted blocked reason length in bytes.
pub const MAX_GOAL_REASON_BYTES: usize = 2_048;
/// Consecutive empty/repeated automatic turns before a goal is blocked.
pub const GOAL_NO_PROGRESS_TURNS: u32 = 3;
/// Consecutive failed execution turns before a goal is blocked.
pub const GOAL_EXECUTION_FAILURE_TURNS: u32 = 3;

const ACTIVE_TEMPLATE: &str = include_str!("../prompts/goal/active.md");
const CONTINUATION_TEMPLATE: &str = include_str!("../prompts/goal/continuation.md");
const BUDGET_LIMIT_TEMPLATE: &str = include_str!("../prompts/goal/budget_limit.md");

static NEXT_GOAL_SEQ: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GoalStatus {
    Active,
    Paused,
    Blocked,
    BudgetLimited,
    Complete,
}

impl GoalStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Active => "active",
            Self::Paused => "paused",
            Self::Blocked => "blocked",
            Self::BudgetLimited => "budget_limited",
            Self::Complete => "complete",
        }
    }

    pub fn is_terminal(self) -> bool {
        matches!(self, Self::Complete)
    }

    pub fn is_resumable(self) -> bool {
        matches!(self, Self::Paused | Self::Blocked | Self::BudgetLimited)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Goal {
    pub id: String,
    pub objective: String,
    pub status: GoalStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token_budget: Option<u64>,
    #[serde(default)]
    pub tokens_used: u64,
    #[serde(default)]
    pub time_used_seconds: u64,
    #[serde(default)]
    pub created_at_ms: u64,
    #[serde(default)]
    pub updated_at_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stop_reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub evidence: Option<String>,
}

impl Goal {
    pub fn new(objective: &str, token_budget: Option<u64>) -> Result<Self, String> {
        let objective = validate_goal_objective(objective)?;
        validate_goal_budget(token_budget, None)?;
        let now = now_ms();
        let seq = NEXT_GOAL_SEQ.fetch_add(1, Ordering::Relaxed);
        Ok(Self {
            id: format!("goal-{now:x}-{seq:x}"),
            objective,
            status: GoalStatus::Active,
            token_budget,
            tokens_used: 0,
            time_used_seconds: 0,
            created_at_ms: now,
            updated_at_ms: now,
            stop_reason: None,
            evidence: None,
        })
    }

    pub fn remaining_tokens(&self) -> Option<u64> {
        self.token_budget
            .map(|budget| budget.saturating_sub(self.tokens_used))
    }

    pub fn budget_exhausted(&self) -> bool {
        self.token_budget
            .is_some_and(|budget| self.tokens_used >= budget)
    }

    pub fn is_active(&self) -> bool {
        self.status == GoalStatus::Active
    }

    /// A goal blocks creation of another goal until it reaches `complete`.
    pub fn is_unfinished(&self) -> bool {
        self.status != GoalStatus::Complete
    }

    pub fn touch(&mut self) {
        self.updated_at_ms = now_ms();
    }

    pub fn set_status(&mut self, status: GoalStatus, reason: Option<String>) {
        self.status = status;
        self.stop_reason = reason;
        self.updated_at_ms = now_ms();
    }

    pub fn set_objective(&mut self, objective: &str) -> Result<(), String> {
        self.objective = validate_goal_objective(objective)?;
        self.updated_at_ms = now_ms();
        Ok(())
    }

    pub fn set_token_budget(&mut self, budget: Option<u64>) -> Result<(), String> {
        validate_goal_budget(budget, None)?;
        self.token_budget = budget;
        self.updated_at_ms = now_ms();
        Ok(())
    }

    pub fn budget_detail(&self) -> String {
        match self.token_budget {
            Some(budget) => format!(
                " / {budget} budget ({} remaining)",
                budget.saturating_sub(self.tokens_used)
            ),
            None => " (unbounded)".to_string(),
        }
    }

    pub fn completion_report(&self) -> String {
        let mut report = format!(
            "Goal complete: {}\nTokens used: {}{}\nTime used: {} seconds",
            self.objective,
            self.tokens_used,
            self.budget_detail(),
            self.time_used_seconds
        );
        if let Some(budget) = self.token_budget {
            report.push_str(&format!("\nToken budget: {budget}"));
        }
        if let Some(evidence) = self.evidence.as_deref() {
            report.push_str(&format!("\nEvidence: {evidence}"));
        }
        report
    }

    fn render(&self, template: &str, todo_detail: Option<&str>) -> String {
        let todo_detail = todo_detail
            .map(str::trim)
            .filter(|text| !text.is_empty())
            .map(|text| format!("Active todo progress:\n{text}"))
            .unwrap_or_default();
        template
            .replace("{{objective}}", &escape_xml_text(&self.objective))
            .replace("{{status}}", self.status.as_str())
            .replace("{{tokens_used}}", &self.tokens_used.to_string())
            .replace("{{budget_detail}}", &self.budget_detail())
            .replace("{{time_used_seconds}}", &self.time_used_seconds.to_string())
            .replace("{{todo_detail}}", &todo_detail)
    }

    pub fn render_context(&self) -> String {
        self.render(ACTIVE_TEMPLATE, None)
    }

    pub fn render_continuation(&self, todo_detail: Option<&str>) -> String {
        self.render(CONTINUATION_TEMPLATE, todo_detail)
    }

    pub fn render_budget_limit(&self) -> String {
        self.render(BUDGET_LIMIT_TEMPLATE, None)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GoalCommand {
    Set {
        objective: String,
        token_budget: Option<u64>,
    },
    Pause,
    Resume,
    Drop,
    SetBudget(Option<u64>),
}

pub fn validate_goal_objective(objective: &str) -> Result<String, String> {
    let trimmed = objective.trim();
    if trimmed.is_empty() {
        return Err("goal objective must not be empty".to_string());
    }
    if trimmed.len() > MAX_GOAL_OBJECTIVE_BYTES {
        return Err(format!(
            "goal objective is too long ({} bytes; max {MAX_GOAL_OBJECTIVE_BYTES})",
            trimmed.len()
        ));
    }
    Ok(trimmed.to_string())
}

pub fn validate_goal_budget(budget: Option<u64>, max: Option<u64>) -> Result<(), String> {
    let Some(budget) = budget else {
        return Ok(());
    };
    if budget == 0 {
        return Err("goal token_budget must be a positive integer".to_string());
    }
    if let Some(max) = max {
        if budget > max {
            return Err(format!(
                "goal token_budget {budget} exceeds the maximum allowed goal token budget of {max}"
            ));
        }
    }
    Ok(())
}

pub fn validate_goal_reason(reason: Option<&str>) -> Result<String, String> {
    let reason = reason.map(str::trim).unwrap_or("");
    if reason.is_empty() {
        return Err("blocked goals require a reason".to_string());
    }
    if reason.len() > MAX_GOAL_REASON_BYTES {
        return Err(format!(
            "goal reason is too long ({} bytes; max {MAX_GOAL_REASON_BYTES})",
            reason.len()
        ));
    }
    Ok(reason.to_string())
}

pub fn escape_xml_text(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .min(u64::MAX as u128) as u64
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::message::Usage;

    #[test]
    fn goal_validation_rejects_empty_and_oversized_objectives() {
        assert!(validate_goal_objective("   ").is_err());
        assert!(validate_goal_objective("ship it").is_ok());
        let too_long = "x".repeat(MAX_GOAL_OBJECTIVE_BYTES + 1);
        assert!(validate_goal_objective(&too_long).is_err());
    }

    #[test]
    fn goal_budget_validation_enforces_positive_and_maximum() {
        assert!(validate_goal_budget(Some(0), None).is_err());
        assert!(validate_goal_budget(Some(10), Some(5)).is_err());
        assert!(validate_goal_budget(Some(10), Some(10)).is_ok());
        assert!(validate_goal_budget(None, Some(1)).is_ok());
    }

    #[test]
    fn goal_prompts_escape_the_objective_and_include_budget() {
        let goal = Goal::new("fix <tag> & tests", Some(1000)).unwrap();
        let context = goal.render_context();
        assert!(context.contains("fix &lt;tag&gt; &amp; tests"), "{context}");
        assert!(context.contains("Tokens used: 0 / 1000 budget (1000 remaining)"));
        let continuation = goal.render_continuation(Some("- [~] 1. verify"));
        assert!(continuation.contains("Active todo progress:\n- [~] 1. verify"));
        assert!(continuation.contains("goal-continuation"));
    }

    #[test]
    fn usage_goal_tokens_excludes_cache_reads() {
        let usage = Usage {
            input: 100,
            output: 30,
            cache_read: 80,
            cache_write: 10,
            cost_usd: None,
        };
        assert_eq!(usage.goal_tokens(), 50);
    }

    #[test]
    fn goal_completion_report_includes_limits() {
        let mut goal = Goal::new("ship", Some(500)).unwrap();
        goal.tokens_used = 120;
        goal.time_used_seconds = 7;
        let report = goal.completion_report();
        assert!(report.contains("Tokens used: 120 / 500 budget (380 remaining)"));
        assert!(report.contains("Time used: 7 seconds"));
    }
}
