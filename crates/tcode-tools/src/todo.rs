use async_trait::async_trait;
use serde::de::Error as _;
use serde::{Deserialize, Deserializer};
use serde_json::{json, Value};
use tcode_core::{TodoItem, TodoStatus, Tool, ToolContext, ToolError, ToolOutput, ToolTier};
use tokio_util::sync::CancellationToken;

use crate::helpers::parse_args;

#[derive(Debug, Deserialize)]
struct TodoArgs {
    items: Vec<TodoInput>,
}

#[derive(Debug, Deserialize)]
struct TodoInput {
    text: String,
    #[serde(default, deserialize_with = "deserialize_status")]
    status: Option<TodoStatus>,
}

/// Accepts the common status synonyms models emit instead of rejecting them
/// with an invalid-args error: completed/complete/finished map to done,
/// in-progress maps to in_progress, cancelled maps to done.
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
        "done" | "complete" | "completed" | "finished" | "cancelled" | "canceled" => {
            TodoStatus::Done
        }
        other => {
            return Err(D::Error::custom(format!(
                "unknown status `{other}`; expected one of pending, in_progress, done"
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
        "Replace the session todo list. At most one item may be in_progress. Status aliases such as completed, finished, and in-progress are accepted."
    }

    fn prompt_guidelines(&self) -> &'static [&'static str] {
        &["Use todo for multi-step tasks to keep progress visible; keep at most one item in progress, mark items done as soon as they finish, and skip it for trivial tasks. Keep items accurate: incomplete items trigger automatic continuation until they are marked done or removed."]
    }

    fn schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "items": {
                    "type": "array",
                    "items": {
                        "type": "object",
                        "properties": {
                            "text": { "type": "string" },
                            "status": {
                                "type": "string",
                                "enum": ["pending", "in_progress", "done"],
                                "description": "Canonical values pending, in_progress, done; aliases completed, finished, in-progress are accepted"
                            }
                        },
                        "required": ["text"],
                        "additionalProperties": false
                    }
                }
            },
            "required": ["items"],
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
        let args: TodoArgs = parse_args(args)?;
        let in_progress = args
            .items
            .iter()
            .filter(|item| item.status == Some(TodoStatus::InProgress))
            .count();
        if in_progress > 1 {
            return Err(ToolError::Message(
                "at most one todo may be in_progress".to_string(),
            ));
        }

        let items: Vec<TodoItem> = args
            .items
            .into_iter()
            .enumerate()
            .map(|(index, item)| TodoItem {
                id: index as u32 + 1,
                text: item.text,
                status: item.status.unwrap_or(TodoStatus::Pending),
            })
            .collect();
        let rendered = render(&items);
        let count = items.len();
        ctx.with_state(|state| {
            state.todos = items;
            state.next_todo_id = count as u32 + 1;
        });
        let content = if rendered.is_empty() {
            "todo list cleared".to_string()
        } else {
            rendered
        };
        Ok(ToolOutput::new(content, format!("todo: {count} items")))
    }
}

fn render(items: &[TodoItem]) -> String {
    items
        .iter()
        .map(|item| {
            let mark = match item.status {
                TodoStatus::Pending => " ",
                TodoStatus::InProgress => "~",
                TodoStatus::Done => "x",
            };
            format!("[{mark}] {}. {}", item.id, item.text)
        })
        .collect::<Vec<_>>()
        .join("\n")
}
