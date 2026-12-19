use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{json, Value};
use tcode_core::{
    discover_skills, find_skill, skill_prompt, Tool, ToolContext, ToolError, ToolOutput, ToolTier,
};
use tokio_util::sync::CancellationToken;

use crate::helpers::parse_args;

#[derive(Debug, Deserialize)]
struct SkillArgs {
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    arguments: Option<String>,
}

/// Loads a SKILL.md body on demand. The system prompt lists available skill
/// names so the model only spends a tool call when it needs the full body.
pub struct SkillTool;

#[async_trait]
impl Tool for SkillTool {
    fn name(&self) -> &str {
        "skill"
    }

    fn description(&self) -> &str {
        "Load a project or user skill by name. Omit name to list available skills. Skills are Markdown instruction files discovered from SKILL.md directories."
    }

    fn prompt_guidelines(&self) -> &'static [&'static str] {
        &["When a skill matches the task, load it with skill and follow its instructions. Resolve relative paths against the skill's directory."]
    }

    fn schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "name": {
                    "type": "string",
                    "description": "Skill name from the Available skills list"
                },
                "arguments": {
                    "type": "string",
                    "description": "Optional task arguments to append to the skill instructions"
                }
            },
            "additionalProperties": false
        })
    }

    fn lazy(&self) -> bool {
        true
    }

    fn tier(&self) -> ToolTier {
        ToolTier::Read
    }

    fn parallel_safe(&self) -> bool {
        true
    }

    async fn execute(
        &self,
        ctx: &ToolContext,
        args: Value,
        _cancel: CancellationToken,
    ) -> Result<ToolOutput, ToolError> {
        let args: SkillArgs = parse_args(args)?;
        let Some(name) = args.name.as_deref().filter(|name| !name.trim().is_empty()) else {
            let skills = discover_skills(ctx.cwd());
            if skills.is_empty() {
                return Ok(ToolOutput::new(
                    "no skills found (.tcode/skills/<name>/SKILL.md)",
                    "0 skills",
                ));
            }
            let lines: Vec<String> = skills
                .iter()
                .map(|skill| {
                    if skill.description.is_empty() {
                        format!("- {} ({})", skill.name, skill.scope)
                    } else {
                        format!("- {} ({}): {}", skill.name, skill.scope, skill.description)
                    }
                })
                .collect();
            return Ok(ToolOutput::new(
                format!("available skills:\n{}", lines.join("\n")),
                format!("{} skills", skills.len()),
            ));
        };
        let Some(skill) = find_skill(ctx.cwd(), name) else {
            let names: Vec<String> = discover_skills(ctx.cwd())
                .into_iter()
                .map(|skill| skill.name)
                .collect();
            let hint = if names.is_empty() {
                "no skills are installed".to_string()
            } else {
                format!("available: {}", names.join(", "))
            };
            return Err(ToolError::Message(format!(
                "unknown skill {name:?}; {hint}"
            )));
        };
        let prompt = skill_prompt(&skill, args.arguments.as_deref().unwrap_or(""));
        Ok(ToolOutput::new(
            prompt,
            format!("loaded skill {}", skill.name),
        ))
    }
}
