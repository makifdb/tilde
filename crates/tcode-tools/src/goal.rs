use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{json, Value};
use tcode_core::{
    validate_goal_reason, Goal, GoalStatus, RiskLevel, Tool, ToolContext, ToolError, ToolOutput,
    ToolReview, ToolTier,
};
use tokio_util::sync::CancellationToken;

use crate::helpers::parse_args;

#[derive(Debug, Deserialize)]
struct GoalArgs {
    op: String,
    #[serde(default)]
    reason: Option<String>,
}

pub struct GoalTool;

#[async_trait]
impl Tool for GoalTool {
    fn name(&self) -> &str {
        "goal"
    }

    fn description(&self) -> &str {
        "Inspect or finish the active session goal. Ops: get returns the goal objective, status, token budget, usage and time; complete marks the goal complete after verification; blocked reports an impasse with a reason. Only the user can create, pause, resume, drop or re-budget a goal via /goal."
    }

    fn schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "op": {
                    "type": "string",
                    "enum": ["get", "complete", "blocked"],
                    "description": "Goal operation"
                },
                "reason": {
                    "type": "string",
                    "description": "Concise blocker reason (required for blocked)"
                }
            },
            "required": ["op"],
            "additionalProperties": false
        })
    }

    fn tier(&self) -> ToolTier {
        ToolTier::Read
    }

    fn lazy(&self) -> bool {
        true
    }

    fn review(&self, args: &Value) -> Result<ToolReview, ToolError> {
        let op = args.get("op").and_then(Value::as_str).unwrap_or("?");
        Ok(ToolReview::new(format!("goal: {op}"), RiskLevel::Safe))
    }

    async fn execute(
        &self,
        ctx: &ToolContext,
        args: Value,
        _cancel: CancellationToken,
    ) -> Result<ToolOutput, ToolError> {
        let args: GoalArgs = parse_args(args)?;
        let op = args.op.trim().to_ascii_lowercase();
        match op.as_str() {
            "get" => ctx.with_state(|state| {
                let Some(goal) = state.goal.as_ref() else {
                    return Ok(ToolOutput::new(
                        "no goal exists for this session".to_string(),
                        "goal: none",
                    ));
                };
                Ok(ToolOutput::new(
                    render_goal(goal),
                    format!("goal: {}", goal.status.as_str()),
                ))
            }),
            "complete" | "blocked" => {
                let new_status = if op == "complete" {
                    GoalStatus::Complete
                } else {
                    GoalStatus::Blocked
                };
                let reason = if new_status == GoalStatus::Blocked {
                    Some(validate_goal_reason(args.reason.as_deref()).map_err(ToolError::Message)?)
                } else {
                    None
                };
                let goal = ctx.with_state(|state| {
                    let goal = state.goal.as_mut().ok_or_else(|| {
                        ToolError::Message(
                            "cannot update goal because this session has no goal".to_string(),
                        )
                    })?;
                    if goal.status == GoalStatus::Complete {
                        return Err(ToolError::Message(
                            "goal is already complete; set a new goal with /goal <objective>"
                                .to_string(),
                        ));
                    }
                    goal.set_status(new_status, reason.clone());
                    Ok(goal.clone())
                })?;
                let mut content = render_goal(&goal);
                if new_status == GoalStatus::Complete {
                    content.push_str("\n\n");
                    content.push_str(&goal.completion_report());
                } else {
                    content.push_str("\n\nReport this blocker clearly and stop work.");
                }
                Ok(ToolOutput::new(
                    content,
                    format!("goal: {}", goal.status.as_str()),
                ))
            }
            other => Err(ToolError::Message(format!(
                "unknown goal op `{other}`; expected get, complete or blocked; user commands create, pause, resume, drop and re-budget goals via /goal"
            ))),
        }
    }
}

fn render_goal(goal: &Goal) -> String {
    let mut text = format!(
        "Objective: {}\nStatus: {}\nTokens used: {}{}\nTime used: {} seconds\nId: {}",
        goal.objective,
        goal.status.as_str(),
        goal.tokens_used,
        goal.budget_detail(),
        goal.time_used_seconds,
        goal.id
    );
    if let Some(reason) = goal.stop_reason.as_deref() {
        text.push_str(&format!("\nReason: {reason}"));
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    async fn run(ctx: &ToolContext, args: Value) -> Result<ToolOutput, ToolError> {
        GoalTool.execute(ctx, args, CancellationToken::new()).await
    }

    #[tokio::test]
    async fn get_blocked_and_complete_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = ToolContext::new(dir.path(), &[]).unwrap();
        assert!(run(&ctx, json!({"op":"get"}))
            .await
            .unwrap()
            .content
            .contains("no goal"));
        ctx.with_state(|state| {
            state.goal = Some(Goal::new("ship it", Some(100)).unwrap());
        });
        assert!(run(&ctx, json!({"op":"get"}))
            .await
            .unwrap()
            .content
            .contains("ship it"));
        let blocked = run(&ctx, json!({"op":"blocked","reason":"waiting for API key"}))
            .await
            .unwrap();
        assert!(blocked.content.contains("blocked"));
        assert!(blocked.content.contains("waiting for API key"));
        let completed = run(&ctx, json!({"op":"complete"})).await.unwrap();
        assert!(completed.content.contains("Goal complete"));
        assert!(completed.content.contains("Tokens used: 0 / 100 budget"));
        assert!(run(&ctx, json!({"op":"complete"})).await.is_err());
    }

    #[tokio::test]
    async fn rejects_user_control_ops_and_missing_reason() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = ToolContext::new(dir.path(), &[]).unwrap();
        assert!(run(&ctx, json!({"op":"complete"})).await.is_err());
        assert!(run(&ctx, json!({"op":"blocked","reason":"x"}))
            .await
            .is_err());
        ctx.with_state(|state| {
            state.goal = Some(Goal::new("x", None).unwrap());
        });
        for op in ["create", "update", "pause", "resume", "drop"] {
            assert!(run(&ctx, json!({"op": op})).await.is_err(), "{op}");
        }
        assert!(run(&ctx, json!({"op":"blocked"})).await.is_err());
        assert!(run(&ctx, json!({"op":"blocked","reason":"  "}))
            .await
            .is_err());
        let schema = GoalTool.schema();
        assert_eq!(
            schema["properties"]["op"]["enum"],
            json!(["get", "complete", "blocked"])
        );
    }
}
