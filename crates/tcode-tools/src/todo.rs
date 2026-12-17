use async_trait::async_trait;
use serde::Deserialize;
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
    #[serde(default)]
    status: Option<TodoStatus>,
}

pub struct TodoTool;

#[async_trait]
impl Tool for TodoTool {
    fn name(&self) -> &str {
        "todo"
    }

    fn description(&self) -> &str {
        "Replace the session todo list. At most one item may be in_progress."
    }

    fn prompt_guidelines(&self) -> &'static [&'static str] {
        &["Use todo for multi-step tasks to keep progress visible; keep at most one item in progress, mark items done as soon as they finish, and skip it for trivial tasks."]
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
                                "enum": ["pending", "in_progress", "done"]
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
