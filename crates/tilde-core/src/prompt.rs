//! Built-in base system prompt, prompt sections, and environment/model sections.
//!
//! The base prompt stays stable at the front of the prompt-cache prefix. Tool
//! guidelines, append-prompt instructions, environment, project context, skills,
//! model identity, and mode guidance are named sections appended in a fixed
//! order; mid-session changes can be rendered as a compact update while the
//! leading prompt stays intact.

use crate::auth::{config_dir, project_dir};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::path::Path;

/// Default main-agent instructions used when no `--system` override is given.
pub const DEFAULT_SYSTEM_PROMPT: &str = include_str!("../prompts/base.md");

/// File name replacing the base system prompt inside the user/project config dir.
pub const SYSTEM_PROMPT_FILE: &str = "SYSTEM.md";
/// File name appended to the prompt inside the user/project config dir.
pub const APPEND_SYSTEM_PROMPT_FILE: &str = "APPEND_SYSTEM.md";

/// User/project prompt files discovered for a workspace.
///
/// Project `.tilde/SYSTEM.md` and `.tilde/APPEND_SYSTEM.md` take precedence
/// over the corresponding files in `$XDG_CONFIG_HOME/tilde/`; matching files
/// are not combined.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PromptFiles {
    pub system: Option<String>,
    pub append: Option<String>,
}

impl PromptFiles {
    /// Loads prompt files from the given user config directory and `cwd`.
    pub fn load(cwd: &Path, user_config_dir: Option<&Path>) -> Self {
        Self {
            system: select_prompt_file(cwd, user_config_dir, SYSTEM_PROMPT_FILE),
            append: select_prompt_file(cwd, user_config_dir, APPEND_SYSTEM_PROMPT_FILE),
        }
    }

    /// Scans the active XDG config directory and `cwd/.tilde`.
    pub fn discover(cwd: &Path) -> Self {
        Self::load(cwd, config_dir().as_deref())
    }
}

/// Loads project/user `SYSTEM.md` and `APPEND_SYSTEM.md` for `cwd`.
pub fn load_prompt_files(cwd: &Path) -> PromptFiles {
    PromptFiles::discover(cwd)
}

fn select_prompt_file(
    cwd: &Path,
    user_config_dir: Option<&Path>,
    file_name: &str,
) -> Option<String> {
    let project = project_dir(cwd).join(file_name);
    if let Some(text) = read_prompt_file(&project) {
        return Some(text);
    }
    let user = user_config_dir?.join(file_name);
    read_prompt_file(&user)
}

fn read_prompt_file(path: &Path) -> Option<String> {
    let text = std::fs::read_to_string(path).ok()?;
    let trimmed = text.trim_start_matches('\u{feff}').trim();
    (!trimmed.is_empty()).then(|| trimmed.to_string())
}

/// Returns the configured base prompt, falling back to the built-in default
/// when the override is absent or blank.
pub fn base_system_prompt(custom: Option<&str>) -> &str {
    match custom {
        Some(text) if !text.trim().is_empty() => text,
        _ => DEFAULT_SYSTEM_PROMPT.trim_end(),
    }
}

/// Dynamic environment facts placed after the stable base prompt.
pub fn environment_section(cwd: &Path) -> String {
    format!(
        "# Environment\n- Working directory: {}\n- Platform: {} ({})",
        cwd.display(),
        std::env::consts::OS,
        std::env::consts::ARCH
    )
}

/// Names the model and provider that handle the request. Some models reason
/// noticeably less on agent turns when the prompt does not identify them.
pub fn model_section(model: &str, provider: &str) -> Option<String> {
    let model = model.trim();
    if model.is_empty() {
        return None;
    }
    let provider = provider.trim();
    Some(if provider.is_empty() {
        format!("# Model\nYou are powered by the model {model}.")
    } else {
        format!("# Model\nYou are powered by the model {model} (provider: {provider}).")
    })
}

/// Renders deduplicated tool guideline bullets for the active tool set.
pub fn tool_guidelines_section(rules: &[String]) -> Option<String> {
    let mut seen = HashSet::new();
    let mut lines = Vec::new();
    for rule in rules {
        let rule = rule.trim();
        if !rule.is_empty() && seen.insert(rule) {
            lines.push(format!("- {rule}"));
        }
    }
    (!lines.is_empty()).then(|| format!("# Tool guidelines\n{}", lines.join("\n")))
}

/// Escapes text for XML attributes and element bodies used in prompt context.
pub(crate) fn escape_xml(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            other => out.push(other),
        }
    }
    out
}

/// Ordered, named parts of the system prompt.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PromptSections {
    pub base: String,
    pub tool_guidelines: Option<String>,
    pub system_append: Option<String>,
    pub environment: Option<String>,
    pub project_context: Option<String>,
    pub skills: Option<String>,
    pub model: Option<String>,
    pub mode: Option<String>,
}

impl PromptSections {
    /// Joins non-empty sections in cache-friendly order.
    pub fn render(&self) -> String {
        let mut parts: Vec<&str> = vec![self.base.as_str()];
        for section in [
            self.tool_guidelines.as_deref(),
            self.system_append.as_deref(),
            self.environment.as_deref(),
            self.project_context.as_deref(),
            self.skills.as_deref(),
            self.model.as_deref(),
            self.mode.as_deref(),
        ]
        .into_iter()
        .flatten()
        {
            if !section.trim().is_empty() {
                parts.push(section);
            }
        }
        parts.join("\n\n")
    }

    fn named_sections(&self) -> [(&'static str, Option<&str>); 8] {
        [
            ("base", Some(self.base.as_str())),
            ("tool_guidelines", self.tool_guidelines.as_deref()),
            ("system_append", self.system_append.as_deref()),
            ("environment", self.environment.as_deref()),
            ("project_context", self.project_context.as_deref()),
            ("skills", self.skills.as_deref()),
            ("model", self.model.as_deref()),
            ("mode", self.mode.as_deref()),
        ]
    }

    /// Lists named sections whose content differs from `previous`.
    pub fn changes_from(&self, previous: &Self) -> Vec<(&'static str, Option<&str>)> {
        let current = self.named_sections();
        let old = previous.named_sections();
        current
            .into_iter()
            .zip(old)
            .filter_map(|((name, current), (_, previous))| {
                let current = current.filter(|value| !value.trim().is_empty());
                let previous = previous.filter(|value| !value.trim().is_empty());
                (current != previous).then_some((name, current))
            })
            .collect()
    }

    /// Renders changed sections as a framed system update, or `None` when the
    /// prompt matches `previous`.
    pub fn render_update(&self, previous: &Self) -> Option<String> {
        let changes = self.changes_from(previous);
        if changes.is_empty() {
            return None;
        }
        let mut parts = Vec::with_capacity(changes.len());
        for (name, content) in changes {
            match content {
                Some(text) => parts.push(format!(
                    "Updated system prompt section \"{name}\":\n\n{text}"
                )),
                None => parts.push(format!("Removed system prompt section \"{name}\".")),
            }
        }
        Some(format!("[System prompt update]\n\n{}", parts.join("\n\n")))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blank_override_falls_back_to_default() {
        let default = base_system_prompt(None);
        assert!(!default.trim().is_empty());
        assert_eq!(base_system_prompt(Some("")), default);
        assert_eq!(base_system_prompt(Some(" \n\t")), default);
        assert_eq!(base_system_prompt(Some("custom")), "custom");
    }

    #[test]
    fn prompt_files_prefer_project_and_ignore_blank_files() {
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root =
            std::env::temp_dir().join(format!("tilde-prompt-files-{}-{stamp}", std::process::id()));
        let cwd = root.join("repo");
        let user_dir = root.join("user");
        std::fs::create_dir_all(cwd.join(".tilde")).unwrap();
        std::fs::create_dir_all(&user_dir).unwrap();
        std::fs::write(user_dir.join("SYSTEM.md"), "global base").unwrap();
        std::fs::write(user_dir.join("APPEND_SYSTEM.md"), "global append").unwrap();

        let files = PromptFiles::load(&cwd, Some(&user_dir));
        assert_eq!(files.system.as_deref(), Some("global base"));
        assert_eq!(files.append.as_deref(), Some("global append"));

        std::fs::write(cwd.join(".tilde/SYSTEM.md"), "\u{feff}project base\n").unwrap();
        std::fs::write(cwd.join(".tilde/APPEND_SYSTEM.md"), "   \n").unwrap();
        let files = PromptFiles::load(&cwd, Some(&user_dir));
        assert_eq!(files.system.as_deref(), Some("project base"));
        // A blank project file falls back to the user-level file.
        assert_eq!(files.append.as_deref(), Some("global append"));

        std::fs::write(cwd.join(".tilde/APPEND_SYSTEM.md"), "project append").unwrap();
        let files = PromptFiles::load(&cwd, Some(&user_dir));
        assert_eq!(files.append.as_deref(), Some("project append"));

        let missing = PromptFiles::load(&root.join("missing"), Some(&user_dir));
        assert_eq!(missing.system.as_deref(), Some("global base"));
        let missing = PromptFiles::load(&root.join("missing"), None);
        assert_eq!(missing, PromptFiles::default());
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn environment_section_reports_cwd_and_platform() {
        let section = environment_section(Path::new("/tmp/example-workspace"));
        assert!(section.contains("/tmp/example-workspace"));
        assert!(section.contains(std::env::consts::OS));
        assert!(section.contains(std::env::consts::ARCH));
    }

    #[test]
    fn model_section_names_model_and_provider() {
        let section = model_section("deepseek-chat", "deepseek").expect("model section");
        assert!(section.contains("deepseek-chat"));
        assert!(section.contains("provider: deepseek"));
        assert!(model_section("  ", "deepseek").is_none());
    }

    #[test]
    fn tool_guidelines_are_deduplicated_and_trimmed() {
        let section = tool_guidelines_section(&[
            "  Read before editing.  ".to_string(),
            "Read before editing.".to_string(),
            "   ".to_string(),
            "Batch edits.".to_string(),
        ])
        .expect("guidelines");
        assert_eq!(section.matches("Read before editing.").count(), 1);
        assert!(section.contains("- Batch edits."));
        assert!(tool_guidelines_section(&[]).is_none());
    }

    #[test]
    fn render_orders_sections_and_update_reports_changes() {
        let mut first = PromptSections {
            base: "base".to_string(),
            tool_guidelines: Some("guidelines".to_string()),
            system_append: Some("appended".to_string()),
            environment: Some("environment".to_string()),
            project_context: Some("context".to_string()),
            skills: Some("skills".to_string()),
            model: Some("model one".to_string()),
            mode: Some("auto".to_string()),
        };
        let rendered = first.render();
        let order = [
            "base",
            "guidelines",
            "appended",
            "environment",
            "context",
            "skills",
            "model one",
            "auto",
        ]
        .map(|part| rendered.find(part).expect(part));
        assert!(order.windows(2).all(|pair| pair[0] < pair[1]), "{rendered}");

        first.model = Some("model two".to_string());
        first.skills = None;
        first.system_append = None;
        let update = first.render_update(&PromptSections {
            base: "base".to_string(),
            tool_guidelines: Some("guidelines".to_string()),
            system_append: Some("appended".to_string()),
            environment: Some("environment".to_string()),
            project_context: Some("context".to_string()),
            skills: Some("skills".to_string()),
            model: Some("model one".to_string()),
            mode: Some("auto".to_string()),
        });
        let update = update.expect("update");
        assert!(update.contains("Updated system prompt section \"model\""));
        assert!(update.contains("model two"));
        assert!(update.contains("Removed system prompt section \"skills\"."));
        assert!(update.contains("Removed system prompt section \"system_append\"."));
        assert!(!update.contains("\"environment\""));

        let baseline = first.clone();
        assert!(first.render_update(&baseline).is_none());
    }

    #[test]
    fn xml_escape_handles_attributes_and_content() {
        assert_eq!(escape_xml("a&b<c>\"'"), "a&amp;b&lt;c&gt;&quot;&apos;");
    }
}
