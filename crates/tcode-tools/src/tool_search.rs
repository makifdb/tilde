use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{json, Value};
use tcode_core::{Tool, ToolContext, ToolError, ToolOutput, ToolRegistry, ToolSpec, ToolTier};
use tokio_util::sync::CancellationToken;

const MAX_MATCHES: usize = 8;

pub struct ToolSearchTool {
    specs: Vec<ToolSpec>,
}

impl ToolSearchTool {
    pub fn new(specs: Vec<ToolSpec>) -> Self {
        Self { specs }
    }

    fn search(&self, query: &str) -> Vec<(usize, &ToolSpec)> {
        let query = query.to_lowercase();
        let terms: Vec<&str> = query.split_whitespace().collect();
        let mut scored = Vec::new();
        for spec in &self.specs {
            if spec.name == "tool_search" {
                continue;
            }
            let name = spec.name.to_lowercase();
            let description = spec.description.to_lowercase();
            let mut score = 0usize;
            if name == query {
                score += 100;
            }
            if name.contains(&query) {
                score += 40;
            }
            if description.contains(&query) {
                score += 20;
            }
            for term in &terms {
                if name.contains(term) {
                    score += 12;
                }
                if description.contains(term) {
                    score += 4;
                }
            }
            if score > 0 {
                scored.push((score, spec));
            }
        }
        scored.sort_by(|(left_score, left), (right_score, right)| {
            right_score
                .cmp(left_score)
                .then_with(|| left.name.cmp(&right.name))
        });
        scored
    }
}

#[derive(Debug, Deserialize)]
struct SearchArgs {
    query: String,
}

#[async_trait]
impl Tool for ToolSearchTool {
    fn name(&self) -> &str {
        "tool_search"
    }

    fn description(&self) -> &str {
        "Search the full tool catalog, including lazy MCP tools. Call this before using a tool that is not currently listed; matching tools are exposed immediately for the rest of this turn and later turns."
    }

    fn schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "query": {
                    "type": "string",
                    "minLength": 2,
                    "description": "Tool name or task keywords, e.g. 'jira issue' or 'echo'."
                }
            },
            "required": ["query"],
            "additionalProperties": false
        })
    }

    fn tier(&self) -> ToolTier {
        ToolTier::Read
    }

    async fn execute(
        &self,
        _ctx: &ToolContext,
        args: Value,
        _cancel: CancellationToken,
    ) -> Result<ToolOutput, ToolError> {
        let args: SearchArgs = serde_json::from_value(args)
            .map_err(|error| ToolError::Message(format!("invalid tool_search args: {error}")))?;
        let query = args.query.trim();
        if query.len() < 2 {
            return Err(ToolError::Message(
                "tool_search query must be at least 2 characters".to_string(),
            ));
        }
        let matches = self.search(query);
        if matches.is_empty() {
            return Ok(ToolOutput::new(
                format!("no tools matched: {query}"),
                "tool search: 0",
            ));
        }
        let activate: Vec<String> = matches
            .iter()
            .take(MAX_MATCHES)
            .map(|(_, spec)| spec.name.clone())
            .collect();
        let mut content = format!("tools matching '{query}':\n");
        for (_, spec) in matches.iter().take(MAX_MATCHES) {
            content.push_str(&format!("- {}: {}\n", spec.name, spec.description));
        }
        content.push_str("\nThese tools are now available; call one in this turn or a later turn.");
        Ok(ToolOutput::new(content, format!("tools: {}", activate.len())).with_activate(activate))
    }
}

/// Registers `tool_search` after all other tools so it can search the full catalog.
pub fn register_tool_search(registry: &mut ToolRegistry) {
    let specs = registry.specs();
    registry.register(ToolSearchTool::new(specs));
}

/// Registers `tool_search` only when the registry has at least one lazy tool.
pub fn register_tool_search_if_needed(registry: &mut ToolRegistry) {
    if !registry.lazy_tool_names().is_empty() && registry.get("tool_search").is_none() {
        register_tool_search(registry);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[tokio::test]
    async fn execute_returns_activation_names() {
        let tool = ToolSearchTool::new(vec![ToolSpec {
            name: "mcp__echo__echo".to_string(),
            description: "Echo text".to_string(),
            parameters: json!({"type":"object"}),
        }]);
        let ctx = ToolContext::new(std::env::temp_dir(), &[]).unwrap();
        let output = tool
            .execute(&ctx, json!({"query": "echo"}), CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(output.activate, vec!["mcp__echo__echo".to_string()]);
    }

    #[test]
    fn finds_and_activates_matching_tools() {
        let tool = ToolSearchTool::new(vec![
            ToolSpec {
                name: "mcp__jira__create_issue".to_string(),
                description: "[MCP:jira] Create an issue".to_string(),
                parameters: json!({"type":"object"}),
            },
            ToolSpec {
                name: "read".to_string(),
                description: "Read a file".to_string(),
                parameters: json!({"type":"object"}),
            },
        ]);
        let result = tool.search("jira issue");
        assert_eq!(result.len(), 1);
        assert_eq!(result[0].1.name, "mcp__jira__create_issue");
    }
}
