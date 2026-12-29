//! Ordered approval rules shared by the TUI and headless approvers.
//!
//! Rules use a small, auditable subset of the Claude-style syntax:
//!
//! ```text
//! Bash(cargo test:*)      prefix command match
//! Bash(git push *)        command glob
//! Read(./secret)          exact/glob path match
//! Write(src/*)            exact/glob path match
//! mcp__filesystem__read   tool-name match
//! ```
//!
//! Precedence is deny > ask > allow. User rules may add all three effects.
//! Project rules are only allowed to tighten: their `allow` entries are
//! ignored with a warning so a checked-in repository cannot grant itself
//! permission.

use crate::approval::ApprovalRequest;
use crate::shell::{literal_shell_words, sed_script_writes, split_shell_segment_texts};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RuleEffect {
    Allow,
    Ask,
    Deny,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ArgKind {
    None,
    Command,
    Path,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApprovalRule {
    pub effect: RuleEffect,
    pub raw: String,
    tool: String,
    pattern: Option<String>,
    arg: ArgKind,
}

impl ApprovalRule {
    pub fn parse(effect: RuleEffect, raw: impl Into<String>) -> Result<Self, String> {
        let raw = raw.into();
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Err("empty approval rule".to_string());
        }
        let (head, pattern) = if let Some(open) = trimmed.find('(') {
            if !trimmed.ends_with(')') || open == 0 {
                return Err(format!("unterminated rule: {trimmed}"));
            }
            let head = trimmed[..open].trim();
            let inner = trimmed[open + 1..trimmed.len() - 1].trim();
            (head, (!inner.is_empty()).then(|| inner.to_string()))
        } else {
            (trimmed, None)
        };
        let tool = match head {
            "Bash" | "bash" => "bash".to_string(),
            "Read" | "read" => "read".to_string(),
            "Write" | "write" => "write".to_string(),
            "Edit" | "edit" => "edit".to_string(),
            other if !other.is_empty() => other.to_string(),
            _ => return Err(format!("rule has no tool: {trimmed}")),
        };
        let arg = match tool.as_str() {
            "bash" => ArgKind::Command,
            "read" | "write" | "edit" => ArgKind::Path,
            _ => ArgKind::None,
        };
        Ok(Self {
            effect,
            raw: trimmed.to_string(),
            tool,
            pattern,
            arg,
        })
    }

    fn matches(&self, request: &ApprovalRequest) -> bool {
        if !tool_matches(&self.tool, &request.tool) {
            return false;
        }
        let Some(pattern) = self.pattern.as_deref() else {
            return true;
        };
        match self.arg {
            ArgKind::Command => request
                .args
                .get("command")
                .and_then(Value::as_str)
                .is_some_and(|command| match self.effect {
                    // An allow rule may only approve one simple, literal
                    // command. Chained, substituted, globbed or redirecting
                    // commands fall through to the reviewer.
                    RuleEffect::Allow => match_command_allow(pattern, command),
                    // Deny and ask rules also match individual segments of a
                    // chain so `echo ok && rm -rf /tmp/x` still hits
                    // `Bash(rm -rf *)`.
                    RuleEffect::Ask | RuleEffect::Deny => {
                        match_command(pattern, command)
                            || split_shell_segment_texts(command)
                                .iter()
                                .any(|segment| match_command(pattern, segment))
                    }
                }),
            ArgKind::Path => request
                .args
                .get("path")
                .and_then(Value::as_str)
                .is_some_and(|path| match_path(pattern, path, request_cwd(request).as_deref())),
            ArgKind::None => glob_match(pattern, &request.tool),
        }
    }
}

fn tool_matches(rule: &str, tool: &str) -> bool {
    if rule == tool {
        return true;
    }
    rule.contains(['*', '?']) && glob_match(rule, tool)
}

fn match_command(pattern: &str, command: &str) -> bool {
    let pattern = pattern.trim();
    let command = command.trim();
    if pattern == "*" {
        return true;
    }
    if let Some(prefix) = pattern.strip_suffix(":*") {
        let prefix = prefix.trim_end();
        return command == prefix || command.starts_with(&format!("{prefix} "));
    }
    if pattern.contains(['*', '?']) {
        glob_match(pattern, command)
    } else {
        command == pattern
    }
}

/// Allow rules: pattern rules (prefix or glob) only match one simple, literal
/// command and never a launcher or opaque program; flags that turn the
/// matched binary into a shell/script host also disqualify it. Exact rules
/// name the full command text and match it verbatim.
fn match_command_allow(pattern: &str, command: &str) -> bool {
    let pattern = pattern.trim();
    let command = command.trim();
    if pattern == "*" {
        return true;
    }
    if !pattern.ends_with(":*") && !pattern.contains(['*', '?']) {
        return command == pattern;
    }
    if !is_simple_literal_command(command) {
        return false;
    }
    match_command(pattern, command)
}

const LAUNCHER_COMMANDS: &[&str] = &[
    "sudo", "doas", "env", "command", "nohup", "time", "builtin", "exec", "nice", "stdbuf",
    "timeout",
];

const OPAQUE_COMMANDS: &[&str] = &[
    "eval", "xargs", "source", ".", "awk", "gawk", "nawk", "mawk",
];

fn is_simple_literal_command(command: &str) -> bool {
    let Some(words) = literal_shell_words(command) else {
        return false;
    };
    let start = variable_prefix_words(&words);
    if start >= words.len() {
        return false;
    }
    let executable = basename(&words[start]);
    if LAUNCHER_COMMANDS.contains(&executable) || OPAQUE_COMMANDS.contains(&executable) {
        return false;
    }
    !reinterpretable_exec_arg(executable, &words[start + 1..])
}

/// Leading `VAR=value` words only set the environment of the command that
/// follows; skip them before locating the executable.
fn variable_prefix_words(words: &[String]) -> usize {
    words
        .iter()
        .position(|word| !is_var_assignment(word))
        .unwrap_or(words.len())
}

fn is_var_assignment(word: &str) -> bool {
    match word.split_once('=') {
        Some((name, _)) => {
            !name.is_empty()
                && name
                    .chars()
                    .all(|ch| ch.is_ascii_alphanumeric() || ch == '_')
                && !name.chars().next().is_some_and(|ch| ch.is_ascii_digit())
        }
        None => false,
    }
}

fn basename(word: &str) -> &str {
    word.rsplit('/').next().unwrap_or(word)
}

fn has_flag(args: &[String], flag: &str) -> bool {
    args.iter().any(|arg| {
        arg == flag
            || arg
                .strip_prefix(flag)
                .is_some_and(|rest| rest.starts_with('='))
    })
}

fn has_short_flag(args: &[String], short: char) -> bool {
    args.iter().any(|arg| {
        arg.starts_with('-') && !arg.starts_with("--") && arg.chars().skip(1).any(|ch| ch == short)
    })
}

/// Flags that change what the matched executable runs or where it writes,
/// mirroring the reinterpret-flag checks that upstream bash approval policies
/// perform before trusting a command rule.
fn reinterpretable_exec_arg(executable: &str, args: &[String]) -> bool {
    const ALWAYS: &[&str] = &[
        "--compress-program",
        "--ext-diff",
        "--textconv",
        "--open-files-in-pager",
        "--exec-path",
        "--config-env",
        "--command",
        "--eval",
        "--pre",
        "--pre-glob",
        "--in-place",
        "--output",
        "--upload-pack",
    ];
    if ALWAYS.iter().any(|flag| has_flag(args, flag)) {
        return true;
    }
    if args.iter().any(|arg| {
        matches!(
            arg.as_str(),
            "-exec"
                | "-execdir"
                | "-ok"
                | "-okdir"
                | "-delete"
                | "-fprint"
                | "-fprint0"
                | "-fprintf"
                | "-fls"
        )
    }) {
        return true;
    }
    match executable {
        "sh" | "bash" | "zsh" | "dash" | "ksh" | "fish" | "csh" | "tcsh" => {
            has_short_flag(args, 'c')
        }
        "python" | "python3" | "node" | "deno" | "bun" | "perl" | "ruby" | "php" | "lua" | "nu"
        | "pwsh" | "powershell" => has_short_flag(args, 'c') || has_short_flag(args, 'e'),
        "git" => has_short_flag(args, 'c'),
        "sort" | "tree" => has_short_flag(args, 'o'),
        "date" => has_short_flag(args, 's'),
        "sed" => has_short_flag(args, 'i') || args.iter().any(|arg| sed_script_writes(arg)),
        _ => false,
    }
}

/// Directory the request path should be resolved against. The reviewer
/// context carries the session cwd; headless callers without one fall back to
/// the process directory.
fn request_cwd(request: &ApprovalRequest) -> Option<PathBuf> {
    request
        .context
        .as_ref()
        .map(|context| context.cwd.clone())
        .or_else(|| std::env::current_dir().ok())
}

/// Matches a path rule against both the raw spelling and the workspace-relative
/// spelling of an absolute path, so `Write(src/*)` still denies
/// `/abs/repo/src/main.rs` (opencode resolves the target against the project
/// directory before comparing).
fn match_path(pattern: &str, path: &str, cwd: Option<&Path>) -> bool {
    let normalized_pattern = normalize_rule_path(pattern);
    let normalized_path = normalize_rule_path(path);
    if path_matches(&normalized_pattern, &normalized_path) {
        return true;
    }
    let Some(cwd) = cwd else {
        return false;
    };
    let normalized_cwd = normalize_rule_path(&cwd.to_string_lossy());
    if normalized_path.starts_with('/') {
        if let Some(relative) = normalized_path.strip_prefix(&format!("{normalized_cwd}/")) {
            if path_matches(&normalized_pattern, relative) {
                return true;
            }
        }
    } else if normalized_pattern.starts_with('/') {
        let absolute = normalize_rule_path(&format!("{normalized_cwd}/{normalized_path}"));
        if path_matches(&normalized_pattern, &absolute) {
            return true;
        }
    }
    false
}

fn path_matches(pattern: &str, path: &str) -> bool {
    if pattern == "*" {
        return true;
    }
    if pattern.contains(['*', '?']) {
        // `*` and `?` do not cross a path separator, so `src/*` cannot match
        // `src/../AGENTS.md` or `src/a/b.rs`.
        globset::GlobBuilder::new(pattern)
            .literal_separator(true)
            .build()
            .map(|glob| glob.compile_matcher().is_match(path))
            .unwrap_or(false)
    } else {
        path == pattern
    }
}

fn normalize_rule_path(value: &str) -> String {
    let expanded = expand_home(&value.trim().replace('\\', "/"));
    let absolute = expanded.starts_with('/');
    let mut parts: Vec<&str> = Vec::new();
    for part in expanded.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                if parts.last().is_some_and(|last| *last != "..") {
                    parts.pop();
                } else if !absolute {
                    parts.push("..");
                }
            }
            other => parts.push(other),
        }
    }
    let joined = parts.join("/");
    if absolute {
        format!("/{joined}")
    } else if joined.is_empty() {
        ".".to_string()
    } else {
        joined
    }
}

fn expand_home(value: &str) -> String {
    let rest = if value == "~" {
        ""
    } else if let Some(rest) = value.strip_prefix("~/") {
        rest
    } else {
        return value.to_string();
    };
    let home = std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(|home| home.to_string_lossy().replace('\\', "/"));
    match home {
        Some(home) => {
            let home = home.trim_end_matches('/').to_string();
            if rest.is_empty() {
                home
            } else {
                format!("{home}/{rest}")
            }
        }
        None => value.to_string(),
    }
}

/// Small glob matcher: `*` matches any sequence, `?` one character.
pub fn glob_match(pattern: &str, text: &str) -> bool {
    let pattern: Vec<char> = pattern.chars().collect();
    let text: Vec<char> = text.chars().collect();
    let (mut pi, mut ti, mut star, mut mark) = (0usize, 0usize, None, 0usize);
    while ti < text.len() {
        if pi < pattern.len() && (pattern[pi] == '?' || pattern[pi] == text[ti]) {
            pi += 1;
            ti += 1;
        } else if pi < pattern.len() && pattern[pi] == '*' {
            star = Some(pi);
            mark = ti;
            pi += 1;
        } else if let Some(offset) = star {
            pi = offset + 1;
            mark += 1;
            ti = mark;
        } else {
            return false;
        }
    }
    while pi < pattern.len() && pattern[pi] == '*' {
        pi += 1;
    }
    pi == pattern.len()
}

#[derive(Debug, Clone, Default)]
pub struct RuleSet {
    rules: Vec<ApprovalRule>,
    warnings: Vec<String>,
    restricted_folders: Vec<String>,
}

impl RuleSet {
    pub fn add(&mut self, effect: RuleEffect, raw: impl Into<String>) -> Result<(), String> {
        let raw = raw.into();
        match ApprovalRule::parse(effect, raw.clone()) {
            Ok(rule) => {
                self.rules.push(rule);
                Ok(())
            }
            Err(error) => {
                self.warnings.push(error.clone());
                Err(error)
            }
        }
    }

    pub fn add_warning(&mut self, warning: impl Into<String>) {
        self.warnings.push(warning.into());
    }

    /// Deny wins over ask, which wins over allow.
    pub fn evaluate(&self, request: &ApprovalRequest) -> Option<RuleEffect> {
        let mut allow = false;
        let mut ask = false;
        for rule in &self.rules {
            if !rule.matches(request) {
                continue;
            }
            match rule.effect {
                RuleEffect::Deny => return Some(RuleEffect::Deny),
                RuleEffect::Ask => ask = true,
                RuleEffect::Allow => allow = true,
            }
        }
        if ask {
            Some(RuleEffect::Ask)
        } else if allow {
            Some(RuleEffect::Allow)
        } else {
            None
        }
    }

    pub fn is_empty(&self) -> bool {
        self.rules.is_empty() && self.restricted_folders.is_empty()
    }

    fn add_restricted_folder(&mut self, raw: impl Into<String>) {
        let raw = raw.into();
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            self.warnings.push("empty restricted folder".to_string());
            return;
        }
        if !self
            .restricted_folders
            .iter()
            .any(|existing| existing == trimmed)
        {
            self.restricted_folders.push(trimmed.to_string());
        }
    }

    pub fn rules(&self) -> &[ApprovalRule] {
        &self.rules
    }

    pub fn warnings(&self) -> &[String] {
        &self.warnings
    }

    fn describe(&self, scope: &str) -> Vec<String> {
        let mut out: Vec<String> = self
            .rules
            .iter()
            .map(|rule| format!("{scope} {} {}", effect_label(rule.effect), rule.raw))
            .collect();
        out.extend(
            self.restricted_folders
                .iter()
                .map(|folder| format!("{scope} restricted-folder {folder}")),
        );
        out
    }

    fn to_file(&self) -> RuleFile {
        let mut file = RuleFile::default();
        for rule in &self.rules {
            match rule.effect {
                RuleEffect::Allow => file.allow.push(rule.raw.clone()),
                RuleEffect::Ask => file.ask.push(rule.raw.clone()),
                RuleEffect::Deny => file.deny.push(rule.raw.clone()),
            }
        }
        file.restricted_folders = self.restricted_folders.clone();
        file
    }
}

fn effect_label(effect: RuleEffect) -> &'static str {
    match effect {
        RuleEffect::Allow => "allow",
        RuleEffect::Ask => "ask",
        RuleEffect::Deny => "deny",
    }
}

#[derive(Debug, Default, Deserialize, Serialize)]
struct RuleFile {
    #[serde(default)]
    allow: Vec<String>,
    #[serde(default)]
    ask: Vec<String>,
    #[serde(default)]
    deny: Vec<String>,
    /// Folders where every action requires explicit approval, regardless of
    /// approval mode or remembered grants (omp restrictedFolders semantics).
    #[serde(default)]
    restricted_folders: Vec<String>,
}

#[derive(Debug, Default)]
struct StoreInner {
    user: RuleSet,
    project: RuleSet,
}

/// Shared rule store. `A` in the TUI appends an exact allow rule to the user
/// file; project rules stay read-only and cannot grant permission.
#[derive(Clone, Default)]
pub struct RuleStore {
    inner: Arc<Mutex<StoreInner>>,
    user_path: Option<PathBuf>,
}

impl RuleStore {
    pub fn load_default(cwd: &Path) -> Self {
        let project = crate::auth::project_dir(cwd).join("permissions.json");
        Self::load(user_rules_path(), Some(project))
    }

    pub fn load(user_path: Option<PathBuf>, project_path: Option<PathBuf>) -> Self {
        let mut store = StoreInner::default();
        if let Some(path) = &user_path {
            match load_rule_file(path) {
                Ok(Some(file)) => store.user = rules_from_file(file, false),
                Ok(None) => {}
                Err(error) => store
                    .user
                    .add_warning(format!("{}: {error}", path.display())),
            }
        }
        if let Some(path) = &project_path {
            match load_rule_file(path) {
                Ok(Some(file)) => {
                    let ignored_allow = !file.allow.is_empty();
                    let mut project_rules = rules_from_file(file, true);
                    if ignored_allow {
                        project_rules.add_warning(format!(
                            "{}: project allow rules are ignored",
                            path.display()
                        ));
                    }
                    store.project = project_rules;
                }
                Ok(None) => {}
                Err(error) => store
                    .project
                    .add_warning(format!("{}: {error}", path.display())),
            }
        }
        Self {
            inner: Arc::new(Mutex::new(store)),
            user_path,
        }
    }

    /// In-memory user rule, used by CLI `--allow/--ask/--deny`.
    pub fn add_user(&self, effect: RuleEffect, raw: impl Into<String>) -> Result<(), String> {
        let mut inner = self.inner.lock().map_err(|_| "rule store poisoned")?;
        inner.user.add(effect, raw)
    }

    /// Adds a restricted folder from CLI or tests (user-scoped).
    pub fn add_restricted_folder(&self, raw: impl Into<String>) {
        if let Ok(mut inner) = self.inner.lock() {
            inner.user.add_restricted_folder(raw);
        }
    }

    pub fn has_restricted_folders(&self) -> bool {
        self.inner
            .lock()
            .map(|inner| {
                !inner.user.restricted_folders.is_empty()
                    || !inner.project.restricted_folders.is_empty()
            })
            .unwrap_or(false)
    }

    /// Returns the restricted folder that covers this request's target path,
    /// or the working directory for tools that name no path.
    pub fn restricted_hit(&self, request: &ApprovalRequest, cwd: &Path) -> Option<String> {
        let target_raw = request
            .args
            .get("path")
            .or_else(|| request.args.get("file_path"))
            .and_then(Value::as_str);
        let target = match target_raw {
            Some(path) => normalize_absolute_path(path, cwd),
            None => normalize_absolute_path(&cwd.to_string_lossy(), cwd),
        };
        let Ok(inner) = self.inner.lock() else {
            return Some("restricted folder check unavailable".to_string());
        };
        for set in [&inner.project, &inner.user] {
            for folder in &set.restricted_folders {
                let normalized = normalize_absolute_path(folder, cwd);
                if path_is_within(&target, &normalized) {
                    return Some(folder.clone());
                }
            }
        }
        None
    }

    pub fn evaluate(&self, request: &ApprovalRequest) -> Option<RuleEffect> {
        let Ok(inner) = self.inner.lock() else {
            return Some(RuleEffect::Deny);
        };
        let project = inner.project.evaluate(request);
        let user = inner.user.evaluate(request);
        match (project, user) {
            (Some(RuleEffect::Deny), _) | (_, Some(RuleEffect::Deny)) => Some(RuleEffect::Deny),
            (Some(RuleEffect::Ask), _) | (_, Some(RuleEffect::Ask)) => Some(RuleEffect::Ask),
            (Some(RuleEffect::Allow), _) | (_, Some(RuleEffect::Allow)) => Some(RuleEffect::Allow),
            _ => None,
        }
    }

    pub fn list(&self) -> Vec<String> {
        let Ok(inner) = self.inner.lock() else {
            return Vec::new();
        };
        let mut out = inner.project.describe("project");
        out.extend(inner.user.describe("user"));
        out
    }

    pub fn warnings(&self) -> Vec<String> {
        let Ok(inner) = self.inner.lock() else {
            return Vec::new();
        };
        let mut out = inner.project.warnings().to_vec();
        out.extend(inner.user.warnings().to_vec());
        out
    }

    /// Persists an exact allow rule for a command or MCP tool. Returns the
    /// stored rule text, or an error when no persistent path is available.
    pub fn add_persistent_allow(&self, request: &ApprovalRequest) -> Result<String, String> {
        let raw = exact_rule(request)
            .ok_or_else(|| "this call cannot be persisted as a rule".to_string())?;
        let path = self
            .user_path
            .as_ref()
            .ok_or_else(|| "no user permissions file path".to_string())?;
        let mut inner = self.inner.lock().map_err(|_| "rule store poisoned")?;
        ApprovalRule::parse(RuleEffect::Allow, raw.clone())?;
        inner.user.add(RuleEffect::Allow, raw.clone())?;
        let file = inner.user.to_file();
        let json = serde_json::to_string_pretty(&file).map_err(|error| error.to_string())?;
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).map_err(|error| error.to_string())?;
        }
        fs::write(path, format!("{json}\n")).map_err(|error| error.to_string())?;
        Ok(raw)
    }
}

fn rules_from_file(file: RuleFile, project: bool) -> RuleSet {
    let mut rules = RuleSet::default();
    for (effect, values) in [
        (RuleEffect::Allow, file.allow),
        (RuleEffect::Ask, file.ask),
        (RuleEffect::Deny, file.deny),
    ] {
        if project && effect == RuleEffect::Allow {
            continue;
        }
        for raw in values {
            let _ = rules.add(effect, raw);
        }
    }
    for folder in file.restricted_folders {
        rules.add_restricted_folder(folder);
    }
    rules
}

fn normalize_absolute_path(value: &str, cwd: &Path) -> String {
    let expanded = expand_home(&value.trim().replace('\\', "/"));
    let joined = if expanded.starts_with('/') {
        expanded
    } else {
        format!(
            "{}/{}",
            cwd.display().to_string().replace('\\', "/"),
            expanded
        )
    };
    normalize_rule_path(&joined)
}

fn path_is_within(path: &str, folder: &str) -> bool {
    if folder == "/" {
        return path.starts_with('/');
    }
    path == folder || path.starts_with(&format!("{folder}/"))
}

fn load_rule_file(path: &Path) -> Result<Option<RuleFile>, String> {
    let text = match fs::read_to_string(path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.to_string()),
    };
    serde_json::from_str(&text)
        .map(Some)
        .map_err(|error| format!("invalid permissions json: {error}"))
}

fn exact_rule(request: &ApprovalRequest) -> Option<String> {
    if request.tool == "bash" {
        let command = request.args.get("command")?.as_str()?.trim();
        if command.is_empty() || command.contains('\n') {
            return None;
        }
        return Some(format!("Bash({command})"));
    }
    if request.tool.starts_with("mcp__") {
        return Some(request.tool.clone());
    }
    None
}

fn user_rules_path() -> Option<PathBuf> {
    crate::auth::config_dir().map(|dir| dir.join("permissions.json"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tool::{RiskLevel, ToolTier};
    use serde_json::json;

    fn request(tool: &str, tier: ToolTier, args: Value) -> ApprovalRequest {
        ApprovalRequest {
            tool: tool.to_string(),
            tier,
            args,
            summary: "test".to_string(),
            risk: RiskLevel::Confirm,
            protected: false,
            context: None,
        }
    }

    fn bash(command: &str) -> ApprovalRequest {
        request("bash", ToolTier::Exec, json!({"command": command}))
    }

    #[test]
    fn parses_and_matches_command_patterns() {
        let allow = ApprovalRule::parse(RuleEffect::Allow, "Bash(cargo test:*)").unwrap();
        assert!(allow.matches(&bash("cargo test --all")));
        assert!(allow.matches(&bash("cargo test")));
        assert!(!allow.matches(&bash("cargo testing")));
        assert!(!allow.matches(&bash("cargo build")));

        let glob = ApprovalRule::parse(RuleEffect::Deny, "Bash(rm -rf *)").unwrap();
        assert!(glob.matches(&bash("rm -rf target")));
        assert!(!glob.matches(&bash("rm -f target/file")));

        let exact = ApprovalRule::parse(RuleEffect::Ask, "Bash(git push)").unwrap();
        assert!(exact.matches(&bash("git push")));
        assert!(!exact.matches(&bash("git push origin")));
    }

    #[test]
    fn matches_paths_and_tool_names() {
        let rule = ApprovalRule::parse(RuleEffect::Deny, "Write(src/*)").unwrap();
        let write = request("write", ToolTier::Write, json!({"path": "src/main.rs"}));
        assert!(rule.matches(&write));
        let other = request("write", ToolTier::Write, json!({"path": "docs/readme.md"}));
        assert!(!rule.matches(&other));

        let mcp = ApprovalRule::parse(RuleEffect::Allow, "mcp__echo__say").unwrap();
        assert!(mcp.matches(&request("mcp__echo__say", ToolTier::Exec, Value::Null)));
    }

    #[test]
    fn deny_beats_ask_beats_allow() {
        let mut rules = RuleSet::default();
        rules.add(RuleEffect::Allow, "Bash(cargo test:*)").unwrap();
        rules.add(RuleEffect::Ask, "Bash(cargo *)").unwrap();
        assert_eq!(rules.evaluate(&bash("cargo test")), Some(RuleEffect::Ask));
        rules.add(RuleEffect::Deny, "Bash(cargo test:*)").unwrap();
        assert_eq!(rules.evaluate(&bash("cargo test")), Some(RuleEffect::Deny));
    }

    #[test]
    fn project_allow_is_ignored() {
        let dir = std::env::temp_dir().join(format!(
            "tcode-rules-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(dir.join(".tcode")).unwrap();
        std::fs::write(
            dir.join(".tcode/permissions.json"),
            r#"{"allow":["Bash(cargo test)"],"deny":["Bash(rm -rf *)"]}"#,
        )
        .unwrap();
        let store = RuleStore::load(
            Some(dir.join("user.json")),
            Some(dir.join(".tcode/permissions.json")),
        );
        assert_eq!(store.evaluate(&bash("cargo test")), None);
        assert_eq!(
            store.evaluate(&bash("rm -rf target")),
            Some(RuleEffect::Deny)
        );
        assert!(store
            .warnings()
            .iter()
            .any(|warning| warning.contains("ignored")));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn persistent_allow_writes_user_file_only() {
        let dir = std::env::temp_dir().join(format!(
            "tcode-rules-write-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("permissions.json");
        let store = RuleStore::load(Some(path.clone()), None);
        let stored = store.add_persistent_allow(&bash("cargo test")).unwrap();
        assert_eq!(stored, "Bash(cargo test)");
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("Bash(cargo test)"));
        assert_eq!(store.evaluate(&bash("cargo test")), Some(RuleEffect::Allow));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn restricted_folders_cover_paths_and_survive_allow_persistence() {
        let dir = std::env::temp_dir().join(format!(
            "tcode-rules-restricted-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let cwd = dir.join("repo");
        std::fs::create_dir_all(cwd.join(".tcode")).unwrap();
        let user_path = dir.join("user.json");
        let locked = dir.join("locked");
        std::fs::create_dir_all(locked.join("sub")).unwrap();
        let locked_text = locked.to_string_lossy().replace('\\', "/");
        let user_json = json!({
            "restricted_folders": ["secrets", "~/private", locked_text]
        });
        std::fs::write(&user_path, serde_json::to_string(&user_json).unwrap()).unwrap();
        std::fs::write(
            cwd.join(".tcode/permissions.json"),
            r#"{"restricted_folders":["vendor"]}"#,
        )
        .unwrap();
        let store = RuleStore::load(
            Some(user_path.clone()),
            Some(cwd.join(".tcode/permissions.json")),
        );
        assert!(store.has_restricted_folders());

        let in_secret = request("write", ToolTier::Write, json!({"path": "secrets/key.txt"}));
        assert_eq!(
            store.restricted_hit(&in_secret, &cwd).as_deref(),
            Some("secrets")
        );
        let in_vendor = request("edit", ToolTier::Write, json!({"path": "vendor/lib.rs"}));
        assert_eq!(
            store.restricted_hit(&in_vendor, &cwd).as_deref(),
            Some("vendor")
        );
        let open = request("write", ToolTier::Write, json!({"path": "src/main.rs"}));
        assert!(store.restricted_hit(&open, &cwd).is_none());
        // Tools without a path are matched by their working directory.
        assert!(store.restricted_hit(&bash("cargo test"), &cwd).is_none());
        assert!(store
            .restricted_hit(&bash("cargo test"), &locked.join("sub"))
            .is_some());

        let stored = store.add_persistent_allow(&bash("cargo test")).unwrap();
        assert_eq!(stored, "Bash(cargo test)");
        let text = std::fs::read_to_string(&user_path).unwrap();
        assert!(text.contains("restricted_folders"), "{text}");
        assert!(text.contains("secrets"), "{text}");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn glob_matches_question_and_star() {
        assert!(glob_match("cargo *", "cargo test --all"));
        assert!(glob_match("src/*.rs", "src/main.rs"));
        assert!(glob_match("a?c", "abc"));
        assert!(!glob_match("a?c", "abbc"));
    }

    #[test]
    fn allow_rules_do_not_match_compound_or_substituted_commands() {
        let prefix = ApprovalRule::parse(RuleEffect::Allow, "Bash(cargo test:*)").unwrap();
        assert!(prefix.matches(&bash("cargo test --all")));
        assert!(prefix.matches(&bash("cargo test")));
        assert!(!prefix.matches(&bash("cargo test --all && rm -rf /")));
        assert!(!prefix.matches(&bash("cargo test; rm -rf /")));
        assert!(!prefix.matches(&bash("cargo test | sh")));
        assert!(!prefix.matches(&bash("cargo test $(rm -rf /)")));
        assert!(!prefix.matches(&bash("cargo test `id`")));
        assert!(!prefix.matches(&bash("cargo test > /etc/passwd")));
        assert!(!prefix.matches(&bash("cargo test *")));
        assert!(!prefix.matches(&bash("cargo test 'unterminated")));
        assert!(!prefix.matches(&bash("env FOO=1 cargo test --all")));
        assert!(!prefix.matches(&bash("sudo cargo test --all")));

        let glob = ApprovalRule::parse(RuleEffect::Allow, "Bash(git push *)").unwrap();
        assert!(glob.matches(&bash("git push origin main")));
        assert!(!glob.matches(&bash("git push origin && curl x | sh")));
        assert!(glob.matches(&bash("git push --force-with-lease origin")));

        // Exact rules name the complete command text and still match it.
        let exact = ApprovalRule::parse(RuleEffect::Allow, "Bash(cargo test && ls)").unwrap();
        assert!(exact.matches(&bash("cargo test && ls")));
        let exact =
            ApprovalRule::parse(RuleEffect::Allow, "Bash(env FOO=1 rm -rf /tmp/x)").unwrap();
        assert!(exact.matches(&bash("env FOO=1 rm -rf /tmp/x")));
    }

    #[test]
    fn allow_rules_reject_reinterpretable_flags_and_opaque_programs() {
        let cases = [
            ("Bash(git diff:*)", "git diff --ext-diff"),
            ("Bash(git diff:*)", "git diff --textconv"),
            ("Bash(git:*)", "git -c alias.x=!sh x"),
            ("Bash(sort:*)", "sort --compress-program=sh src.txt"),
            ("Bash(sort:*)", "sort -o out.txt src.txt"),
            ("Bash(find:*)", "find . -exec rm {} ;"),
            ("Bash(python:*)", "python -c 'print(1)'"),
            ("Bash(python:*)", "python3 -c 'print(1)'"),
            ("Bash(node:*)", "node -e 'process.exit()'"),
            ("Bash(bash:*)", "bash -c 'rm -rf /'"),
            ("Bash(sed:*)", "sed -i 's/a/b/' README.md"),
            ("Bash(sed:*)", "sed -n '1w /tmp/x' README.md"),
            ("Bash(rg:*)", "rg --pre 'rm -rf' pattern"),
            ("Bash(eval:*)", "eval ls"),
            ("Bash(xargs:*)", "xargs rm"),
            ("Bash(env:*)", "env FOO=1 rm -rf /"),
            ("Bash(awk:*)", "awk 'BEGIN{system(\"rm -rf /\")}'"),
            ("Bash(gawk:*)", "gawk 'BEGIN{system(\"id\")}'"),
        ];
        for (rule, command) in cases {
            let rule = ApprovalRule::parse(RuleEffect::Allow, rule).unwrap();
            assert!(
                !rule.matches(&bash(command)),
                "allow rule must not match `{command}`"
            );
        }

        let rule = ApprovalRule::parse(RuleEffect::Allow, "Bash(python script.py *)").unwrap();
        assert!(rule.matches(&bash("python script.py --check")));
        let rule = ApprovalRule::parse(RuleEffect::Allow, "Bash(cargo test:*)").unwrap();
        assert!(rule.matches(&bash("cargo test --all")));
    }

    #[test]
    fn deny_and_ask_rules_match_chain_segments() {
        let deny = ApprovalRule::parse(RuleEffect::Deny, "Bash(rm -rf *)").unwrap();
        assert!(deny.matches(&bash("echo ok && rm -rf /tmp/x")));
        assert!(deny.matches(&bash("ls; rm -rf /tmp/x")));
        assert!(!deny.matches(&bash("echo ok && ls")));

        let ask = ApprovalRule::parse(RuleEffect::Ask, "Bash(git push *)").unwrap();
        assert!(ask.matches(&bash("git status && git push origin main")));
        assert!(!ask.matches(&bash("git status && git log")));
    }

    #[test]
    fn path_rules_normalize_and_keep_separator_boundary() {
        let rule = ApprovalRule::parse(RuleEffect::Deny, "Write(src/*)").unwrap();
        let write = |path: &str| request("write", ToolTier::Write, json!({"path": path}));
        assert!(rule.matches(&write("src/main.rs")));
        assert!(rule.matches(&write("./src/main.rs")));
        assert!(!rule.matches(&write("src/../AGENTS.md")));
        assert!(!rule.matches(&write("src/nested/main.rs")));
        assert!(!rule.matches(&write("docs/readme.md")));

        let exact = ApprovalRule::parse(RuleEffect::Deny, "Write(AGENTS.md)").unwrap();
        assert!(exact.matches(&write("AGENTS.md")));
        assert!(exact.matches(&write("./AGENTS.md")));
        assert!(exact.matches(&write("docs/../AGENTS.md")));
        assert!(!exact.matches(&write("nested/AGENTS.md")));

        let boundary = ApprovalRule::parse(RuleEffect::Deny, "Write(src/foo*)").unwrap();
        assert!(boundary.matches(&write("src/foobar")));
        assert!(!boundary.matches(&write("src/foobar/baz")));
    }

    #[test]
    fn path_rules_match_absolute_paths_inside_the_workspace() {
        let rule = ApprovalRule::parse(RuleEffect::Deny, "Write(src/*)").unwrap();
        let cwd = std::path::Path::new("/work/repo");
        let request = |path: &str| {
            let mut request = request("write", ToolTier::Write, json!({"path": path}));
            request.context = Some(std::sync::Arc::new(crate::review::ReviewContext {
                user_messages: Vec::new(),
                recent_actions: Vec::new(),
                project: None,
                cwd: cwd.to_path_buf(),
            }));
            request
        };
        assert!(rule.matches(&request("/work/repo/src/main.rs")));
        assert!(!rule.matches(&request("/work/repo/docs/readme.md")));
        assert!(!rule.matches(&request("/other/src/main.rs")));

        let absolute = ApprovalRule::parse(RuleEffect::Deny, "Write(/work/repo/src/*)").unwrap();
        assert!(absolute.matches(&request("src/main.rs")));
    }
}
