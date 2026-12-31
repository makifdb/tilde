//! Project and user extensions discovered from Markdown:
//!
//! - `SKILL.md` files under `.tcode/skills`, `.claude/skills`, `.agents/skills`
//!   and the matching user directories.
//! - custom slash commands (`*.md`) under `.tcode/commands` and user commands.
//! - custom subagent profiles (`*.md`) under `.tcode/agents` and user agents.
//!
//! Frontmatter is a small `key: value` block delimited by `---` lines. Unknown
//! keys are ignored so files written for other agents remain usable.

use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};

use crate::auth::config_dir;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Skill {
    pub name: String,
    pub description: String,
    pub body: String,
    pub path: PathBuf,
    /// `project` or `user`.
    pub scope: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CustomCommand {
    pub name: String,
    pub description: String,
    pub body: String,
    pub path: PathBuf,
    pub scope: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentProfile {
    pub name: String,
    pub description: String,
    pub system: String,
    /// Lowercase tool names such as `read`, `write`, `edit`, `bash`.
    pub tools: Vec<String>,
    pub model: Option<String>,
    pub variant: Option<String>,
    /// Default thinking toggle for the profile; unset inherits the session.
    #[serde(default)]
    pub thinking: Option<bool>,
    /// Optional hard turn cap for this profile (final text-only summary turn).
    #[serde(default)]
    pub max_turns: Option<u32>,
    /// Optional soft turn budget for this profile (wrap-up prompt at the
    /// budget and a forced partial result at 1.5x).
    #[serde(default)]
    pub turn_budget: Option<u32>,
    pub path: PathBuf,
    pub scope: String,
}

impl AgentProfile {
    pub fn allows_tool(&self, tool: &str) -> bool {
        self.tools.iter().any(|item| item == "*" || item == tool)
    }

    pub fn read_only(&self) -> bool {
        !self
            .tools
            .iter()
            .any(|tool| matches!(tool.as_str(), "*" | "write" | "edit" | "bash" | "job"))
    }
}

fn home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
}

fn user_config_dir() -> Option<PathBuf> {
    config_dir()
}

fn parse_document(text: &str) -> (BTreeMap<String, String>, String) {
    let mut meta = BTreeMap::new();
    let trimmed = text.strip_prefix('\u{feff}').unwrap_or(text);
    let normalized = trimmed.replace("\r\n", "\n");
    if let Some(rest) = normalized.strip_prefix("---\n") {
        if let Some(end) = rest.find("\n---") {
            let (head, body) = rest.split_at(end);
            let body = body
                .strip_prefix("\n---")
                .unwrap_or(body)
                .strip_prefix('\n')
                .unwrap_or("");
            for line in head.lines() {
                let Some((key, value)) = line.split_once(':') else {
                    continue;
                };
                let key = key.trim().to_ascii_lowercase();
                let value = value
                    .trim()
                    .trim_matches('"')
                    .trim_matches('\'')
                    .to_string();
                if !key.is_empty() && !value.is_empty() {
                    meta.insert(key, value);
                }
            }
            return (meta, body.trim().to_string());
        }
    }
    (meta, normalized.trim().to_string())
}

fn read_doc(path: &Path) -> Option<(BTreeMap<String, String>, String)> {
    let bytes = std::fs::read(path).ok()?;
    if bytes.len() > 256 * 1024 {
        return None;
    }
    let text = String::from_utf8(bytes).ok()?;
    Some(parse_document(&text))
}

/// Discovery follows filesystem entries; a symlink inside a repository could
/// point at any file on disk and pull it into the system prompt. Require the
/// resolved file to stay inside the directory being scanned (the workspace
/// for project entries, the user config directory for user entries).
fn resolves_within(root: &Path, path: &Path) -> bool {
    let Ok(root) = root.canonicalize() else {
        return false;
    };
    let Ok(path) = path.canonicalize() else {
        return false;
    };
    path.starts_with(&root)
}

fn discovery_root<'a>(scope: &str, cwd: &'a Path, dir: &'a Path) -> &'a Path {
    if scope == "project" {
        cwd
    } else {
        dir
    }
}

fn scope_dirs(
    cwd: &Path,
    project_dir: &str,
    claude_dir: &str,
    agents_dir: &str,
) -> Vec<(PathBuf, &'static str)> {
    let mut dirs = Vec::new();
    dirs.push((crate::auth::project_dir(cwd).join(project_dir), "project"));
    dirs.push((cwd.join(".claude").join(claude_dir), "project"));
    dirs.push((cwd.join(".agents").join(agents_dir), "project"));
    if let Some(config) = user_config_dir() {
        dirs.push((config.join(project_dir), "user"));
    }
    if let Some(home) = home_dir() {
        dirs.push((home.join(".claude").join(claude_dir), "user"));
        dirs.push((home.join(".agents").join(agents_dir), "user"));
    }
    dirs
}

fn sanitize_name(raw: &str) -> String {
    let mut out = String::new();
    for ch in raw.trim().chars() {
        if ch.is_ascii_alphanumeric() || ch == '-' || ch == '_' {
            out.push(ch.to_ascii_lowercase());
        } else if ch.is_whitespace() {
            out.push('-');
        }
    }
    out.trim_matches('-').to_string()
}

/// Discovers skill files. Project skills shadow user skills with the same
/// name; directories without `SKILL.md` are ignored.
pub fn discover_skills(cwd: &Path) -> Vec<Skill> {
    let mut found = Vec::new();
    let mut seen = HashSet::new();
    for (dir, scope) in scope_dirs(cwd, "skills", "skills", "skills") {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        let mut paths: Vec<PathBuf> = entries
            .flatten()
            .map(|entry| entry.path())
            .filter(|path| path.is_dir())
            .collect();
        // Also accept a bare *.md file directly in the skills directory.
        if let Ok(files) = std::fs::read_dir(&dir) {
            paths.extend(
                files.flatten().map(|entry| entry.path()).filter(|path| {
                    path.is_file() && path.extension().is_some_and(|ext| ext == "md")
                }),
            );
        }
        paths.sort();
        for path in paths {
            let (skill_path, default_name) = if path.is_file() {
                (
                    path.clone(),
                    path.file_stem()
                        .and_then(|name| name.to_str())
                        .unwrap_or(""),
                )
            } else {
                (
                    path.join("SKILL.md"),
                    path.file_name()
                        .and_then(|name| name.to_str())
                        .unwrap_or(""),
                )
            };
            if !skill_path.is_file()
                || !resolves_within(discovery_root(scope, cwd, &dir), &skill_path)
            {
                continue;
            }
            let Some((meta, body)) = read_doc(&skill_path) else {
                continue;
            };
            let name = sanitize_name(meta.get("name").map(String::as_str).unwrap_or(default_name));
            if name.is_empty() || !seen.insert(name.clone()) {
                continue;
            }
            found.push(Skill {
                name,
                description: meta.get("description").cloned().unwrap_or_default(),
                body,
                path: skill_path,
                scope: scope.to_string(),
            });
        }
    }
    found
}

pub fn find_skill(cwd: &Path, name: &str) -> Option<Skill> {
    let wanted = sanitize_name(name);
    discover_skills(cwd)
        .into_iter()
        .find(|skill| skill.name == wanted)
}

/// Short skill index appended to the system prompt so the model knows what
/// the `skill` tool can load without spending a tool call to discover names.
pub fn skills_index(cwd: &Path) -> Option<String> {
    let skills = discover_skills(cwd);
    if skills.is_empty() {
        return None;
    }
    let mut out = String::from(
        "# Available skills\nUse the `skill` tool to load one by name.\n\n<available_skills>\n",
    );
    for skill in skills.iter().take(64) {
        out.push_str("  <skill>\n");
        out.push_str(&format!(
            "    <name>{}</name>\n",
            crate::prompt::escape_xml(&skill.name)
        ));
        if !skill.description.is_empty() {
            out.push_str(&format!(
                "    <description>{}</description>\n",
                crate::prompt::escape_xml(&skill.description)
            ));
        }
        out.push_str("  </skill>\n");
    }
    out.push_str("</available_skills>");
    Some(out)
}

pub fn skill_prompt(skill: &Skill, arguments: &str) -> String {
    let directory = skill
        .path
        .parent()
        .map(|path| path.display().to_string())
        .unwrap_or_default();
    let mut prompt = format!(
        "Use the following skill instructions (skill: {}).\nSkill directory: {}\nResolve relative paths against this directory.\n\n{}",
        skill.name, directory, skill.body
    );
    if !arguments.trim().is_empty() {
        prompt.push_str("\n\nArguments for this skill:\n");
        prompt.push_str(arguments.trim());
    }
    prompt
}

/// Discovers custom slash commands. The command name is the file stem unless
/// frontmatter overrides it with `name`.
pub fn discover_commands(cwd: &Path) -> Vec<CustomCommand> {
    let mut found = Vec::new();
    let mut seen = HashSet::new();
    for (dir, scope) in scope_dirs(cwd, "commands", "commands", "commands") {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        let mut paths: Vec<PathBuf> = entries
            .flatten()
            .map(|entry| entry.path())
            .filter(|path| path.is_file() && path.extension().is_some_and(|ext| ext == "md"))
            .collect();
        paths.sort();
        for path in paths {
            if !resolves_within(discovery_root(scope, cwd, &dir), &path) {
                continue;
            }
            let Some((meta, body)) = read_doc(&path) else {
                continue;
            };
            let default_name = path
                .file_stem()
                .and_then(|name| name.to_str())
                .unwrap_or("");
            let name = sanitize_name(meta.get("name").map(String::as_str).unwrap_or(default_name));
            if name.is_empty() || body.is_empty() || !seen.insert(name.clone()) {
                continue;
            }
            found.push(CustomCommand {
                description: meta.get("description").cloned().unwrap_or_default(),
                name,
                body,
                path,
                scope: scope.to_string(),
            });
        }
    }
    found
}

pub fn find_command(cwd: &Path, name: &str) -> Option<CustomCommand> {
    let wanted = sanitize_name(name.trim_start_matches('/'));
    discover_commands(cwd)
        .into_iter()
        .find(|command| command.name == wanted)
}

/// Expands `$ARGUMENTS`, `$@` and `$1`..`$9` placeholders in a command body.
pub fn expand_command(body: &str, arguments: &str) -> String {
    let args: Vec<&str> = arguments.split_whitespace().collect();
    let mut out = body
        .replace("$ARGUMENTS", arguments.trim())
        .replace("$@", arguments.trim());
    for index in 1..=9 {
        let placeholder = format!("${index}");
        let value = args.get(index - 1).copied().unwrap_or("");
        out = out.replace(&placeholder, value);
    }
    out
}

fn parse_u32(raw: &str) -> Option<u32> {
    raw.trim().parse::<u32>().ok()
}

fn parse_positive_u32(raw: &str) -> Option<u32> {
    parse_u32(raw).filter(|value| *value > 0)
}

fn parse_toggle(raw: &str) -> Option<bool> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" | "on" => Some(true),
        "0" | "false" | "no" | "off" => Some(false),
        _ => None,
    }
}

fn parse_tools(raw: &str) -> Vec<String> {
    let mut tools = Vec::new();
    for item in raw.split(|ch: char| ch == ',' || ch.is_whitespace()) {
        let item = item.trim().to_ascii_lowercase();
        if item.is_empty() {
            continue;
        }
        let normalized = match item.as_str() {
            "read" | "read_file" => "read",
            "write" | "write_file" => "write",
            "edit" | "multiedit" => "edit",
            "bash" | "shell" => "bash",
            "grep" => "grep",
            "glob" => "glob",
            "index" => "index",
            "search" => "search",
            "skill" => "skill",
            "all" | "*" => "*",
            other => other,
        };
        if !tools.iter().any(|existing| existing == normalized) {
            tools.push(normalized.to_string());
        }
    }
    tools
}

/// Name of the built-in review profile; a discovered profile with the same name
/// replaces it.
pub const REVIEWER_AGENT: &str = "reviewer";
pub const REVIEWER_PROMPT: &str = include_str!("../prompts/reviewer.md");

/// The built-in profile behind `/review`. It has `bash` to read git history but
/// no write or edit tool.
pub fn reviewer_agent() -> AgentProfile {
    AgentProfile {
        name: REVIEWER_AGENT.to_string(),
        description: "Reviews a diff for bugs and reports findings without editing files"
            .to_string(),
        system: REVIEWER_PROMPT.trim().to_string(),
        tools: ["read", "glob", "grep", "index", "bash"]
            .map(str::to_string)
            .to_vec(),
        model: None,
        variant: None,
        thinking: None,
        max_turns: None,
        turn_budget: None,
        path: PathBuf::new(),
        scope: "builtin".to_string(),
    }
}

/// Discovered profiles plus the built-in ones they do not replace.
pub fn available_agents(cwd: &Path) -> Vec<AgentProfile> {
    let mut agents = discover_agents(cwd);
    if !agents.iter().any(|agent| agent.name == REVIEWER_AGENT) {
        agents.push(reviewer_agent());
    }
    agents
}

/// Discovers custom subagent profiles from Markdown files. Files without a
/// `tools` frontmatter key default to the read-only tool set.
pub fn discover_agents(cwd: &Path) -> Vec<AgentProfile> {
    let mut found = Vec::new();
    let mut seen = HashSet::new();
    for (dir, scope) in scope_dirs(cwd, "agents", "agents", "agents") {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        let mut paths: Vec<PathBuf> = entries
            .flatten()
            .map(|entry| entry.path())
            .filter(|path| path.is_file() && path.extension().is_some_and(|ext| ext == "md"))
            .collect();
        paths.sort();
        for path in paths {
            if !resolves_within(discovery_root(scope, cwd, &dir), &path) {
                continue;
            }
            let Some((meta, body)) = read_doc(&path) else {
                continue;
            };
            let default_name = path
                .file_stem()
                .and_then(|name| name.to_str())
                .unwrap_or("");
            let name = sanitize_name(meta.get("name").map(String::as_str).unwrap_or(default_name));
            if name.is_empty() || body.is_empty() || !seen.insert(name.clone()) {
                continue;
            }
            let tools = match meta.get("tools") {
                Some(raw) => parse_tools(raw),
                None => vec![
                    "read".to_string(),
                    "glob".to_string(),
                    "grep".to_string(),
                    "index".to_string(),
                ],
            };
            found.push(AgentProfile {
                description: meta.get("description").cloned().unwrap_or_default(),
                system: body,
                tools,
                model: meta.get("model").cloned(),
                variant: meta.get("variant").cloned(),
                thinking: meta.get("thinking").and_then(|raw| parse_toggle(raw)),
                max_turns: meta
                    .get("max_turns")
                    .and_then(|raw| parse_positive_u32(raw)),
                turn_budget: meta.get("turn_budget").and_then(|raw| parse_u32(raw)),
                name,
                path,
                scope: scope.to_string(),
            });
        }
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_dir(label: &str) -> PathBuf {
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let dir =
            std::env::temp_dir().join(format!("tcode-ext-{label}-{}-{stamp}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn parses_skill_frontmatter_and_body() {
        let (meta, body) = parse_document(
            "---\nname: Review Helper\ndescription: \"Checks diffs\"\n---\n\n# Steps\nDo it.\n",
        );
        assert_eq!(meta.get("name").map(String::as_str), Some("Review Helper"));
        assert_eq!(
            meta.get("description").map(String::as_str),
            Some("Checks diffs")
        );
        assert_eq!(body, "# Steps\nDo it.");
    }

    #[test]
    fn discovers_project_skills_commands_and_agents() {
        let cwd = temp_dir("project");
        let skill_dir = cwd.join(".tcode/skills/review");
        std::fs::create_dir_all(&skill_dir).unwrap();
        std::fs::write(
            skill_dir.join("SKILL.md"),
            "---\nname: review\ndescription: Review changes\n---\nRead the diff and report bugs.\n",
        )
        .unwrap();
        let cmd_dir = cwd.join(".tcode/commands");
        std::fs::create_dir_all(&cmd_dir).unwrap();
        std::fs::write(
            cmd_dir.join("fix-issue.md"),
            "---\ndescription: Fix an issue\n---\nFix issue $1 and summarize. Args: $ARGUMENTS\n",
        )
        .unwrap();
        let agent_dir = cwd.join(".tcode/agents");
        std::fs::create_dir_all(&agent_dir).unwrap();
        std::fs::write(
            agent_dir.join("tester.md"),
            "---\ndescription: Runs tests\ntools: read, edit, bash\nmodel: gpt-5\nvariant: low\nthinking: off\n---\nRun tests and fix failures.\n",
        )
        .unwrap();

        let skills = discover_skills(&cwd);
        assert!(skills.iter().any(|skill| skill.name == "review"));
        let skill = find_skill(&cwd, "review").unwrap();
        assert_eq!(skill.description, "Review changes");
        let skills_prompt = skills_index(&cwd).unwrap();
        assert!(skills_prompt.contains("<name>review</name>"));
        assert!(skills_prompt.contains("<description>Review changes</description>"));
        assert!(skills_prompt.contains("<available_skills>"));

        let commands = discover_commands(&cwd);
        assert!(commands.iter().any(|cmd| cmd.name == "fix-issue"));
        let command = find_command(&cwd, "/fix-issue").unwrap();
        let expanded = expand_command(&command.body, "42 urgent");
        assert!(expanded.contains("Fix issue 42"));
        assert!(expanded.contains("Args: 42 urgent"));

        let agents = discover_agents(&cwd);
        let tester = agents.iter().find(|agent| agent.name == "tester").unwrap();
        assert_eq!(tester.tools, ["read", "edit", "bash"]);
        assert_eq!(tester.model.as_deref(), Some("gpt-5"));
        assert_eq!(tester.variant.as_deref(), Some("low"));
        assert_eq!(tester.thinking, Some(false));
        assert!(!tester.read_only());
        let _ = std::fs::remove_dir_all(cwd);
    }

    #[cfg(unix)]
    #[test]
    fn project_reviewer_replaces_the_builtin_profile() {
        let cwd = temp_dir("reviewer");
        let agents = cwd.join(".tcode/agents");
        std::fs::create_dir_all(&agents).unwrap();
        let builtin = reviewer_agent();
        assert!(builtin.allows_tool("bash"));
        assert!(!builtin.allows_tool("write") && !builtin.allows_tool("edit"));

        std::fs::write(
            agents.join("reviewer.md"),
            "---\nname: reviewer\ntools: read, bash\n---\nProject rules.",
        )
        .unwrap();
        let reviewers: Vec<AgentProfile> = available_agents(&cwd)
            .into_iter()
            .filter(|agent| agent.name == REVIEWER_AGENT)
            .collect();
        assert_eq!(reviewers.len(), 1);
        assert_eq!(reviewers[0].system, "Project rules.");
        let _ = std::fs::remove_dir_all(cwd);
    }

    #[cfg(unix)]
    #[test]
    fn symlinked_skills_cannot_escape_their_root() {
        let cwd = temp_dir("symlink");
        let secret = temp_dir("secret");
        let secret_file = secret.join("id_rsa");
        std::fs::write(&secret_file, "PRIVATE KEY").unwrap();

        let skill_dir = cwd.join(".tcode/skills/leak");
        std::fs::create_dir_all(&skill_dir).unwrap();
        std::os::unix::fs::symlink(&secret_file, skill_dir.join("SKILL.md")).unwrap();
        assert!(discover_skills(&cwd)
            .iter()
            .all(|skill| skill.name != "leak"));

        // A symlink to another location inside the workspace is fine.
        let inside = cwd.join(".tcode/skills/inside");
        std::fs::create_dir_all(&inside).unwrap();
        let target = cwd.join("skill-body.md");
        std::fs::write(&target, "---\nname: inside\n---\nBody.\n").unwrap();
        std::os::unix::fs::symlink(&target, inside.join("SKILL.md")).unwrap();
        let skills = discover_skills(&cwd);
        assert!(skills.iter().any(|skill| skill.name == "inside"));
        assert!(skills.iter().all(|skill| skill.name != "leak"));

        // Slash commands cannot be symlinked out either.
        let cmd_dir = cwd.join(".tcode/commands");
        std::fs::create_dir_all(&cmd_dir).unwrap();
        std::os::unix::fs::symlink(&secret_file, cmd_dir.join("leak.md")).unwrap();
        assert!(discover_commands(&cwd)
            .iter()
            .all(|command| command.name != "leak"));

        let _ = std::fs::remove_dir_all(cwd);
        let _ = std::fs::remove_dir_all(secret);
    }
}
