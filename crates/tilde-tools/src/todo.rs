use async_trait::async_trait;
use serde::de::Error as _;
use serde::{Deserialize, Deserializer};
use serde_json::{json, Value};
use tilde_core::{TodoItem, TodoStatus, Tool, ToolContext, ToolError, ToolOutput, ToolTier};
use tokio_util::sync::CancellationToken;

use crate::helpers::parse_args;

const MAX_TODOS: usize = 50;
const MAX_TEXT_CHARS: usize = 400;
const MAX_EVIDENCE_CHARS: usize = 300;

#[derive(Debug, Deserialize)]
struct TodoArgs {
    ops: Vec<TodoOp>,
}

/// Parses `ops` one entry at a time so a malformed op names its index and
/// action instead of failing with a bare serde error.
fn parse_todo_args(args: Value) -> Result<TodoArgs, ToolError> {
    #[derive(Deserialize)]
    struct RawArgs {
        ops: Vec<Value>,
    }
    let raw: RawArgs = parse_args(args)?;
    let mut ops = Vec::with_capacity(raw.ops.len());
    for (index, value) in raw.ops.into_iter().enumerate() {
        let action = value.get("op").and_then(Value::as_str).map(str::to_string);
        match serde_json::from_value::<TodoOp>(value) {
            Ok(op) => ops.push(op),
            Err(error) => {
                let hint = match action.as_deref() {
                    Some("update") => " (each update needs an `id` from the current list)",
                    Some("remove") => " (each remove needs an `id` from the current list)",
                    Some(
                        "pending" | "in_progress" | "in-progress" | "inprogress" | "done"
                        | "completed" | "finished" | "cancelled" | "canceled",
                    ) => {
                        " (status values belong in `status`, not `op`; use {\"op\":\"update\",\"id\":<id>,\"status\":\"<status>\"})"
                    }
                    _ => "",
                };
                return Err(ToolError::Message(format!(
                    "invalid args: ops[{index}] ({}): {error}{hint}",
                    action.as_deref().unwrap_or("unknown")
                )));
            }
        }
    }
    Ok(TodoArgs { ops })
}

#[derive(Debug, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
enum TodoOp {
    Add {
        text: String,
        #[serde(default, deserialize_with = "deserialize_status")]
        status: Option<TodoStatus>,
        #[serde(default)]
        evidence: Option<String>,
        #[serde(default)]
        waiting_on: Option<Vec<String>>,
    },
    Update {
        id: u32,
        #[serde(default)]
        text: Option<String>,
        #[serde(default, deserialize_with = "deserialize_status")]
        status: Option<TodoStatus>,
        #[serde(default)]
        evidence: Option<String>,
        #[serde(default)]
        waiting_on: Option<Vec<String>>,
    },
    Remove {
        id: u32,
    },
    Clear,
}

/// Accepts the common status synonyms models emit instead of rejecting them
/// with an invalid-args error: completed/complete/finished map to done,
/// in-progress maps to in_progress, cancelled maps to cancelled.
fn deserialize_status<'de, D>(deserializer: D) -> Result<Option<TodoStatus>, D::Error>
where
    D: Deserializer<'de>,
{
    let status = Option::<String>::deserialize(deserializer)?;
    let Some(status) = status else {
        return Ok(None);
    };
    let normalized = status.trim().to_ascii_lowercase().replace([' ', '-'], "_");
    let parsed = match normalized.as_str() {
        "pending" => TodoStatus::Pending,
        "in_progress" | "inprogress" => TodoStatus::InProgress,
        "done" | "complete" | "completed" | "finished" => TodoStatus::Done,
        "cancelled" | "canceled" => TodoStatus::Cancelled,
        other => {
            return Err(D::Error::custom(format!(
                "unknown status `{other}`; expected one of pending, in_progress, done, cancelled"
            )))
        }
    };
    Ok(Some(parsed))
}

pub struct TodoTool;

#[async_trait]
impl Tool for TodoTool {
    fn name(&self) -> &str {
        "todo"
    }

    fn description(&self) -> &str {
        "Update the session todo list incrementally with ops: add, update, remove, clear. Stable ids are assigned on add and shown in the rendered list. At most one item may be in_progress; status aliases such as completed, finished, and in-progress are accepted."
    }

    fn prompt_guidelines(&self) -> &'static [&'static str] {
        &["Use todo for multi-step tasks to keep progress visible; add items once, keep at most one in progress, mark items done or cancelled as soon as they finish, and include short evidence when marking done. Skip it for trivial tasks. Keep items accurate: incomplete items trigger automatic continuation until they are marked done or cancelled."]
    }

    fn schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "ops": {
                    "type": "array",
                    "minItems": 1,
                    "maxItems": 50,
                    "description": "Incremental todo edits applied in order.",
                    "items": {
                        "type": "object",
                        "properties": {
                            "op": {
                                "type": "string",
                                "enum": ["add", "update", "remove", "clear"]
                            },
                            "id": {
                                "type": "integer",
                                "minimum": 1,
                                "description": "Existing todo id for update or remove."
                            },
                            "text": {
                                "type": "string",
                                "description": "Todo text for add or update."
                            },
                            "status": {
                                "type": "string",
                                "enum": ["pending", "in_progress", "done", "cancelled"],
                                "description": "Item status; aliases completed, finished, in-progress, canceled are accepted."
                            },
                            "evidence": {
                                "type": "string",
                                "description": "Optional short verification evidence when marking an item done or cancelled."
                            },
                            "waiting_on": {
                                "type": "array",
                                "items": { "type": "string" },
                                "maxItems": 8,
                                "description": "Optional background handles this item waits on, for example task:3 or job:7."
                            }
                        },
                        "required": ["op"],
                        "additionalProperties": false
                    }
                }
            },
            "required": ["ops"],
            "additionalProperties": false
        })
    }

    fn tier(&self) -> ToolTier {
        ToolTier::Read
    }

    async fn execute(
        &self,
        ctx: &ToolContext,
        args: Value,
        _cancel: CancellationToken,
    ) -> Result<ToolOutput, ToolError> {
        let args = parse_todo_args(args)?;
        let items = ctx.with_state(|state| {
            let mut items = state.todos.clone();
            let mut next_id = state.next_todo_id.max(
                items
                    .iter()
                    .map(|item| item.id)
                    .max()
                    .unwrap_or(0)
                    .saturating_add(1),
            );
            for op in args.ops {
                match op {
                    TodoOp::Add {
                        text,
                        status,
                        evidence,
                        waiting_on,
                    } => {
                        if items.len() >= MAX_TODOS {
                            return Err(ToolError::Message(format!(
                                "todo list limit reached ({MAX_TODOS} items)"
                            )));
                        }
                        let text = validate_text(&text)?;
                        let evidence = validate_evidence(evidence)?;
                        let waiting_on = validate_waiting_on(waiting_on)?;
                        items.push(TodoItem {
                            id: next_id,
                            text,
                            status: status.unwrap_or(TodoStatus::Pending),
                            evidence,
                            waiting_on,
                        });
                        next_id = next_id.saturating_add(1);
                    }
                    TodoOp::Update {
                        id,
                        text,
                        status,
                        evidence,
                        waiting_on,
                    } => {
                        let item =
                            items.iter_mut().find(|item| item.id == id).ok_or_else(|| {
                                ToolError::Message(format!("no todo #{id}; list current ids first"))
                            })?;
                        if let Some(text) = text {
                            item.text = validate_text(&text)?;
                        }
                        if let Some(status) = status {
                            item.status = status;
                        }
                        if let Some(evidence) = evidence {
                            item.evidence = validate_evidence(Some(evidence))?;
                        }
                        if let Some(waiting_on) = waiting_on {
                            item.waiting_on = validate_waiting_on(Some(waiting_on))?;
                        }
                    }
                    TodoOp::Remove { id } => {
                        let before = items.len();
                        items.retain(|item| item.id != id);
                        if items.len() == before {
                            return Err(ToolError::Message(format!(
                                "no todo #{id}; list current ids first"
                            )));
                        }
                    }
                    TodoOp::Clear => items.clear(),
                }
            }
            let in_progress = items
                .iter()
                .filter(|item| item.status == TodoStatus::InProgress)
                .count();
            if in_progress > 1 {
                return Err(ToolError::Message(
                    "at most one todo may be in_progress".to_string(),
                ));
            }
            state.todos = items.clone();
            state.next_todo_id = next_id;
            Ok::<_, ToolError>(items)
        })?;
        let rendered = render(&items);
        let count = items.len();
        let done = items
            .iter()
            .filter(|item| matches!(item.status, TodoStatus::Done | TodoStatus::Cancelled))
            .count();
        let content = if rendered.is_empty() {
            "todo list cleared".to_string()
        } else {
            rendered
        };
        Ok(ToolOutput::new(
            content,
            format!("todo: {done}/{count} complete"),
        ))
    }
}

fn validate_text(text: &str) -> Result<String, ToolError> {
    let text = text.trim();
    if text.is_empty() {
        return Err(ToolError::Message(
            "todo text must not be empty".to_string(),
        ));
    }
    if text.chars().count() > MAX_TEXT_CHARS {
        return Err(ToolError::Message(format!(
            "todo text must be at most {MAX_TEXT_CHARS} characters"
        )));
    }
    Ok(text.to_string())
}

fn validate_evidence(evidence: Option<String>) -> Result<Option<String>, ToolError> {
    let Some(evidence) = evidence else {
        return Ok(None);
    };
    let evidence = evidence.trim();
    if evidence.is_empty() {
        return Ok(None);
    }
    if evidence.chars().count() > MAX_EVIDENCE_CHARS {
        return Err(ToolError::Message(format!(
            "todo evidence must be at most {MAX_EVIDENCE_CHARS} characters"
        )));
    }
    Ok(Some(evidence.to_string()))
}

fn validate_waiting_on(waiting_on: Option<Vec<String>>) -> Result<Option<Vec<String>>, ToolError> {
    let Some(list) = waiting_on else {
        return Ok(None);
    };
    let mut out = Vec::new();
    for handle in list {
        let handle = handle.trim();
        if handle.is_empty() {
            return Err(ToolError::Message(
                "waiting_on entries must not be empty".to_string(),
            ));
        }
        if !out.iter().any(|existing| existing == handle) {
            out.push(handle.to_string());
        }
    }
    if out.len() > 8 {
        return Err(ToolError::Message(
            "waiting_on supports at most 8 handles".to_string(),
        ));
    }
    Ok((!out.is_empty()).then_some(out))
}

fn render(items: &[TodoItem]) -> String {
    items
        .iter()
        .map(|item| {
            let mark = match item.status {
                TodoStatus::Pending => " ",
                TodoStatus::InProgress => "~",
                TodoStatus::Done => "x",
                TodoStatus::Cancelled => "-",
            };
            format!(
                "[{mark}] {}. {}{}",
                item.id,
                item.text,
                item.waiting_on
                    .as_ref()
                    .map(|handles| format!(" (waiting on {})", handles.join(", ")))
                    .unwrap_or_default()
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn status_in_op_reports_update_example() {
        let error = parse_todo_args(json!({
            "ops": [{"op": "in_progress", "status": "in_progress", "text": "x"}]
        }))
        .unwrap_err()
        .to_string();
        assert!(
            error.contains("status values belong in `status`, not `op`"),
            "{error}"
        );
        assert!(error.contains("\"op\":\"update\""), "{error}");
    }

    #[test]
    fn missing_update_id_reports_the_offending_op() {
        let error = parse_todo_args(json!({
            "ops": [
                {"op": "add", "text": "first"},
                {"op": "update", "status": "done"}
            ]
        }))
        .unwrap_err();
        let message = error.to_string();
        assert!(message.contains("ops[1] (update)"), "{message}");
        assert!(message.contains("id"), "{message}");
        assert!(message.contains("each update needs an `id`"), "{message}");
    }

    #[test]
    fn valid_ops_still_parse() {
        let args = parse_todo_args(json!({"ops": [{"op": "add", "text": "first"}]})).unwrap();
        assert_eq!(args.ops.len(), 1);
    }
}
