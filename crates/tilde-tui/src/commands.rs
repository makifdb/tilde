//! Slash-command specifications, help text, goal-input parsing and `/loop` parsing.

use super::*;

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum GoalInputAction {
    Show,
    Pause,
    Resume,
    Drop,
    SetBudget(Option<u64>),
    SetObjective(String),
    InvalidBudget,
}

pub(crate) fn parse_goal_input(rest: &str) -> GoalInputAction {
    let rest = rest.trim();
    if rest.is_empty() {
        return GoalInputAction::Show;
    }
    let (command, args) = match rest.find(char::is_whitespace) {
        Some(index) => (&rest[..index], rest[index..].trim()),
        None => (rest, ""),
    };
    match (command, args) {
        ("pause", "") => GoalInputAction::Pause,
        ("resume", "") => GoalInputAction::Resume,
        ("drop", "") => GoalInputAction::Drop,
        ("budget", args) => match args {
            "off" => GoalInputAction::SetBudget(None),
            other => match other.parse::<u64>() {
                Ok(value) if value > 0 => GoalInputAction::SetBudget(Some(value)),
                _ => GoalInputAction::InvalidBudget,
            },
        },
        _ => GoalInputAction::SetObjective(rest.to_string()),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CommandCategory {
    Session,
    Model,
    Tools,
    Diagnostics,
    Help,
}

impl CommandCategory {
    pub(crate) fn title(self) -> &'static str {
        match self {
            Self::Session => "Session",
            Self::Model => "Model & auth",
            Self::Tools => "Tools",
            Self::Diagnostics => "Diagnostics",
            Self::Help => "Help",
        }
    }
}

pub(crate) struct SubcommandSpec {
    pub(crate) name: &'static str,
    pub(crate) summary: &'static str,
    pub(crate) needs_arg: bool,
}

pub(crate) struct CommandSpec {
    pub(crate) name: &'static str,
    pub(crate) category: CommandCategory,
    pub(crate) summary: &'static str,
    pub(crate) subcommands: &'static [SubcommandSpec],
    pub(crate) hidden: bool,
}

pub(crate) const COMMANDS: &[CommandSpec] = &[
    CommandSpec {
        name: "/new",
        category: CommandCategory::Session,
        summary: "Clear the screen; the next message starts a new conversation",
        subcommands: &[],
        hidden: false,
    },
    CommandSpec {
        name: "/resume",
        category: CommandCategory::Session,
        summary: "Choose a session from the current folder",
        subcommands: &[],
        hidden: false,
    },
    CommandSpec {
        name: "/undo",
        category: CommandCategory::Session,
        summary: "Undo the last turn; restore its message to the input",
        subcommands: &[],
        hidden: false,
    },
    CommandSpec {
        name: "/retry",
        category: CommandCategory::Session,
        summary: "Undo the last turn and run the prompt again",
        subcommands: &[],
        hidden: false,
    },
    CommandSpec {
        name: "/fork",
        category: CommandCategory::Session,
        summary: "Copy the conversation into a new session",
        subcommands: &[],
        hidden: false,
    },
    CommandSpec {
        name: "/btw",
        category: CommandCategory::Session,
        summary: "Ask a side question in a forked branch (Ctrl+P main · Ctrl+S save)",
        subcommands: &[],
        hidden: false,
    },
    CommandSpec {
        name: "/rename",
        category: CommandCategory::Session,
        summary: "Set the current session title",
        subcommands: &[],
        hidden: false,
    },
    CommandSpec {
        name: "/compact",
        category: CommandCategory::Session,
        summary: "Compact the conversation context",
        subcommands: &[],
        hidden: false,
    },
    CommandSpec {
        name: "/queue",
        category: CommandCategory::Session,
        summary: "List queued inputs; /queue clear drops them",
        subcommands: &[SubcommandSpec {
            name: "clear",
            summary: "Drop all queued steering and follow-up inputs",
            needs_arg: false,
        }],
        hidden: false,
    },
    CommandSpec {
        name: "/export",
        category: CommandCategory::Session,
        summary: "Export the transcript as Markdown",
        subcommands: &[],
        hidden: false,
    },
    CommandSpec {
        name: "/copy",
        category: CommandCategory::Session,
        summary: "Copy the last assistant response",
        subcommands: &[],
        hidden: false,
    },
    CommandSpec {
        name: "/init",
        category: CommandCategory::Session,
        summary: "Create or update the project AGENTS.md",
        subcommands: &[],
        hidden: false,
    },
    CommandSpec {
        name: "/goal",
        category: CommandCategory::Session,
        summary: "Goal mode: /goal <objective> | pause | resume | drop | budget",
        subcommands: &[
            SubcommandSpec {
                name: "pause",
                summary: "Pause the active goal",
                needs_arg: false,
            },
            SubcommandSpec {
                name: "resume",
                summary: "Resume a paused or blocked goal",
                needs_arg: false,
            },
            SubcommandSpec {
                name: "drop",
                summary: "Clear the session goal",
                needs_arg: false,
            },
            SubcommandSpec {
                name: "budget",
                summary: "Set or remove the goal token budget: /goal budget <N|off>",
                needs_arg: true,
            },
        ],
        hidden: false,
    },
    CommandSpec {
        name: "/tree",
        category: CommandCategory::Session,
        summary: "Show the session id/parent/leaf tree",
        subcommands: &[],
        hidden: true,
    },
    CommandSpec {
        name: "/leaf",
        category: CommandCategory::Session,
        summary: "Switch to a session entry id",
        subcommands: &[],
        hidden: true,
    },
    CommandSpec {
        name: "/models",
        category: CommandCategory::Model,
        summary: "Choose a model; /models refresh updates the catalog",
        subcommands: &[SubcommandSpec {
            name: "refresh",
            summary: "Fetch the online model catalog",
            needs_arg: false,
        }],
        hidden: false,
    },
    CommandSpec {
        name: "/variant",
        category: CommandCategory::Model,
        summary: "Choose a thinking variant for the current model",
        subcommands: &[],
        hidden: false,
    },
    CommandSpec {
        name: "/thinking",
        category: CommandCategory::Model,
        summary: "Toggle model thinking or thought visibility",
        subcommands: &[
            SubcommandSpec {
                name: "on",
                summary: "Enable model thinking",
                needs_arg: false,
            },
            SubcommandSpec {
                name: "off",
                summary: "Disable model thinking",
                needs_arg: false,
            },
            SubcommandSpec {
                name: "show",
                summary: "Show thought blocks",
                needs_arg: false,
            },
            SubcommandSpec {
                name: "hide",
                summary: "Hide thought blocks",
                needs_arg: false,
            },
        ],
        hidden: false,
    },
    CommandSpec {
        name: "/notify",
        category: CommandCategory::Model,
        summary: "Toggle terminal notification when a response finishes",
        subcommands: &[
            SubcommandSpec {
                name: "on",
                summary: "Notify on run completion",
                needs_arg: false,
            },
            SubcommandSpec {
                name: "off",
                summary: "Disable completion notifications",
                needs_arg: false,
            },
        ],
        hidden: false,
    },
    CommandSpec {
        name: "/mode",
        category: CommandCategory::Model,
        summary: "Choose approval mode (Shift+Tab cycles)",
        subcommands: &[],
        hidden: false,
    },
    CommandSpec {
        name: "/plan",
        category: CommandCategory::Model,
        summary: "Plan mode: /plan <task>|review|approve|discard",
        subcommands: &[
            SubcommandSpec {
                name: "review",
                summary: "Open the plan review modal",
                needs_arg: false,
            },
            SubcommandSpec {
                name: "approve",
                summary: "Implement the saved plan",
                needs_arg: false,
            },
            SubcommandSpec {
                name: "discard",
                summary: "Delete the plan file and exit plan mode",
                needs_arg: false,
            },
            SubcommandSpec {
                name: "off",
                summary: "Exit plan mode without touching the plan file",
                needs_arg: false,
            },
        ],
        hidden: false,
    },
    CommandSpec {
        name: "/auth",
        category: CommandCategory::Model,
        summary: "Connect or manage provider API keys",
        subcommands: &[
            SubcommandSpec {
                name: "status",
                summary: "Show provider credential status",
                needs_arg: false,
            },
            SubcommandSpec {
                name: "login",
                summary: "Connect a provider: /auth login [provider]",
                needs_arg: false,
            },
            SubcommandSpec {
                name: "logout",
                summary: "Remove stored credentials: /auth logout [provider]",
                needs_arg: false,
            },
            SubcommandSpec {
                name: "accounts",
                summary: "List saved accounts",
                needs_arg: false,
            },
            SubcommandSpec {
                name: "use",
                summary: "Activate an account: /auth use <provider> <label>",
                needs_arg: true,
            },
        ],
        hidden: false,
    },
    CommandSpec {
        name: "/permissions",
        category: CommandCategory::Model,
        summary: "List or clear session command grants",
        subcommands: &[SubcommandSpec {
            name: "clear",
            summary: "Clear session grants and recent blocks",
            needs_arg: false,
        }],
        hidden: true,
    },
    CommandSpec {
        name: "/diff",
        category: CommandCategory::Tools,
        summary: "Review working-tree diff hunks (a stage · r revert)",
        subcommands: &[SubcommandSpec {
            name: "raw",
            summary: "Print the raw git diff summary",
            needs_arg: false,
        }],
        hidden: false,
    },
    CommandSpec {
        name: "/review",
        category: CommandCategory::Tools,
        summary: "Find bugs in a change: /review [<branch> | commit <ref>]",
        subcommands: &[SubcommandSpec {
            name: "commit",
            summary: "Review one commit: /review commit <ref>",
            needs_arg: true,
        }],
        hidden: false,
    },
    CommandSpec {
        name: "/search",
        category: CommandCategory::Tools,
        summary: "Search the transcript: /search <query>",
        subcommands: &[],
        hidden: false,
    },
    CommandSpec {
        name: "/mcp",
        category: CommandCategory::Tools,
        summary: "List MCP servers/tools: /mcp reconnect [name] · /mcp trust <path>",
        subcommands: &[
            SubcommandSpec {
                name: "reconnect",
                summary: "Reconnect all trusted MCP servers or one by name",
                needs_arg: false,
            },
            SubcommandSpec {
                name: "trust",
                summary: "Pin an MCP config file hash: /mcp trust <path>",
                needs_arg: true,
            },
        ],
        hidden: false,
    },
    CommandSpec {
        name: "/skills",
        category: CommandCategory::Tools,
        summary: "List discovered SKILL.md skills; /skill <name> [args]",
        subcommands: &[],
        hidden: false,
    },
    CommandSpec {
        name: "/commands",
        category: CommandCategory::Tools,
        summary: "List custom slash commands from .tilde/commands",
        subcommands: &[],
        hidden: false,
    },
    CommandSpec {
        name: "/bg",
        category: CommandCategory::Tools,
        summary: "Run a background shell command: /bg <command>",
        subcommands: &[],
        hidden: false,
    },
    CommandSpec {
        name: "/jobs",
        category: CommandCategory::Tools,
        summary: "List, inspect or kill background jobs",
        subcommands: &[
            SubcommandSpec {
                name: "all",
                summary: "Include finished jobs",
                needs_arg: false,
            },
            SubcommandSpec {
                name: "kill",
                summary: "Stop a job: /jobs kill <id>",
                needs_arg: true,
            },
        ],
        hidden: false,
    },
    CommandSpec {
        name: "/loop",
        category: CommandCategory::Tools,
        summary: "Repeat a prompt: /loop [count|duration|--until '<cmd>'|--while '<cmd>'] <prompt> | /loop off",
        subcommands: &[],
        hidden: false,
    },
    CommandSpec {
        name: "/todos",
        category: CommandCategory::Tools,
        summary: "Toggle the session todo panel",
        subcommands: &[],
        hidden: false,
    },
    CommandSpec {
        name: "/tasks",
        category: CommandCategory::Tools,
        summary: "Open live subagents; /tasks all|<id>|stop|send",
        subcommands: &[
            SubcommandSpec {
                name: "all",
                summary: "Include finished tasks",
                needs_arg: false,
            },
            SubcommandSpec {
                name: "stop",
                summary: "Stop a task: /tasks stop <id>",
                needs_arg: true,
            },
            SubcommandSpec {
                name: "send",
                summary: "Send a task a message: /tasks send <id> <message>",
                needs_arg: true,
            },
        ],
        hidden: false,
    },
    CommandSpec {
        name: "/toolcalls",
        category: CommandCategory::Tools,
        summary: "Set tool-call detail: quiet or full",
        subcommands: &[
            SubcommandSpec {
                name: "quiet",
                summary: "Quiet one-line tool cards",
                needs_arg: false,
            },
            SubcommandSpec {
                name: "full",
                summary: "Show compact tool previews",
                needs_arg: false,
            },
        ],
        hidden: true,
    },
    CommandSpec {
        name: "/theme",
        category: CommandCategory::Tools,
        summary: "Choose a TUI color theme (auto, dark, light, contrast)",
        subcommands: &[],
        hidden: false,
    },
    CommandSpec {
        name: "/settings",
        category: CommandCategory::Tools,
        summary: "Configure TUI settings",
        subcommands: &[],
        hidden: false,
    },
    CommandSpec {
        name: "/usage",
        category: CommandCategory::Diagnostics,
        summary: "Show session token, cache, cost and tool-output totals",
        subcommands: &[],
        hidden: false,
    },
    CommandSpec {
        name: "/cache",
        category: CommandCategory::Diagnostics,
        summary: "Show prompt-cache hit and rate details",
        subcommands: &[SubcommandSpec {
            name: "clear",
            summary: "Clear cache diagnostics",
            needs_arg: false,
        }],
        hidden: true,
    },
    CommandSpec {
        name: "/context",
        category: CommandCategory::Diagnostics,
        summary: "Show context window; /context files lists instructions",
        subcommands: &[SubcommandSpec {
            name: "files",
            summary: "List loaded instruction files",
            needs_arg: false,
        }],
        hidden: false,
    },
    CommandSpec {
        name: "/doctor",
        category: CommandCategory::Diagnostics,
        summary: "Show provider, auth, model and session diagnostics",
        subcommands: &[],
        hidden: false,
    },
    CommandSpec {
        name: "/update",
        category: CommandCategory::Diagnostics,
        summary: "Install the latest release and restart into it",
        subcommands: &[],
        hidden: false,
    },
    CommandSpec {
        name: "/help",
        category: CommandCategory::Help,
        summary: "Show commands and key bindings",
        subcommands: &[],
        hidden: false,
    },
    CommandSpec {
        name: "/keys",
        category: CommandCategory::Help,
        summary: "Show global key bindings",
        subcommands: &[],
        hidden: false,
    },
];

/// Commands that refuse to start while the agent is running. Bare commands
/// cover their arguments; longer entries match one subcommand.
const IDLE_COMMANDS: &[&str] = &[
    "/new",
    "/resume",
    "/undo",
    "/retry",
    "/fork",
    "/rename",
    "/compact",
    "/export",
    "/init",
    "/leaf",
    "/auth login",
    "/auth logout",
    "/auth use",
    "/plan approve",
    "/context files",
    "/update",
];

pub(crate) fn command_needs_idle(command: &str) -> bool {
    let command = command.trim();
    // Bare `/auth` opens the credential picker; `/auth status` always works.
    command == "/auth"
        || IDLE_COMMANDS.iter().any(|idle| {
            command
                .strip_prefix(idle)
                .is_some_and(|rest| rest.is_empty() || rest.starts_with(' '))
        })
}

pub(crate) fn command_palette_item(spec: &'static CommandSpec) -> PaletteItem {
    PaletteItem {
        label: spec.name.to_string(),
        detail: spec.summary.to_string(),
        value: spec.name.to_string(),
        header: false,
    }
}

pub(crate) fn summary_matches(summary: &str, needle: &str) -> bool {
    summary
        .to_lowercase()
        .split(|ch: char| !ch.is_alphanumeric() && ch != '-')
        .any(|word| !word.is_empty() && word.starts_with(needle))
}

pub(crate) fn help_text() -> String {
    let mut out = String::from("commands:");
    let mut category: Option<CommandCategory> = None;
    for spec in COMMANDS {
        if category != Some(spec.category) {
            category = Some(spec.category);
            out.push_str(&format!("\n\n{}", spec.category.title()));
        }
        out.push_str(&format!("\n  {:<12} {}", spec.name, spec.summary));
    }
    out.push_str(
        "\n\nshell: !<command> opens an interactive shell modal in the workspace without the agent (PTY prompts work; Ctrl+S shares the last result with the model)",
    );
    out.push_str("\n\nkey bindings: /keys");
    out
}

pub(crate) fn parse_loop_spec(input: &str) -> Result<Option<LoopSpec>, String> {
    let rest = input.trim();
    if rest.is_empty() {
        return Err(
            "usage: /loop [count|duration|--until '<cmd>'|--while '<cmd>'] <prompt> | /loop off"
                .to_string(),
        );
    }
    if rest == "off" {
        return Ok(None);
    }
    if let Some(body) = rest.strip_prefix("--until ") {
        let (command, prompt) = split_loop_condition(body)?;
        return Ok(Some(LoopSpec {
            prompt,
            remaining: None,
            deadline: None,
            condition: Some(LoopCondition::Until(command)),
        }));
    }
    if let Some(body) = rest.strip_prefix("--while ") {
        let (command, prompt) = split_loop_condition(body)?;
        return Ok(Some(LoopSpec {
            prompt,
            remaining: None,
            deadline: None,
            condition: Some(LoopCondition::While(command)),
        }));
    }
    if let Some((token, remainder)) = rest.split_once(|ch: char| ch.is_whitespace()) {
        let prompt = remainder.trim();
        if token.chars().all(|ch| ch.is_ascii_digit()) && !token.is_empty() {
            let count: u32 = token
                .parse()
                .map_err(|_| format!("invalid loop count `{token}`"))?;
            if count == 0 {
                return Err("loop count must be at least 1".to_string());
            }
            if prompt.is_empty() {
                return Err("loop needs a prompt after the count".to_string());
            }
            return Ok(Some(LoopSpec {
                prompt: prompt.to_string(),
                remaining: Some(count),
                deadline: None,
                condition: None,
            }));
        }
        if let Some(duration) = parse_loop_duration(token) {
            if prompt.is_empty() {
                return Err("loop needs a prompt after the duration".to_string());
            }
            return Ok(Some(LoopSpec {
                prompt: prompt.to_string(),
                remaining: None,
                deadline: Some(std::time::Instant::now() + duration),
                condition: None,
            }));
        }
    }
    Ok(Some(LoopSpec {
        prompt: rest.to_string(),
        remaining: None,
        deadline: None,
        condition: None,
    }))
}

pub(crate) fn split_loop_condition(body: &str) -> Result<(String, String), String> {
    let text = body.trim();
    let (command, prompt) =
        if let Some(rest) = text.strip_prefix('\'').or_else(|| text.strip_prefix('"')) {
            let quote = text.chars().next().unwrap_or('\'');
            let end = rest
                .find(quote)
                .ok_or_else(|| "unterminated quoted loop condition".to_string())?;
            (rest[..end].trim().to_string(), rest[end + 1..].trim())
        } else {
            let (command, rest) = text
                .split_once(|ch: char| ch.is_whitespace())
                .ok_or_else(|| "loop condition needs a prompt after the command".to_string())?;
            (command.to_string(), rest.trim())
        };
    if command.is_empty() {
        return Err("loop condition command must not be empty".to_string());
    }
    if prompt.is_empty() {
        return Err("loop condition needs a prompt after the command".to_string());
    }
    Ok((command, prompt.to_string()))
}

pub(crate) fn parse_loop_duration(token: &str) -> Option<std::time::Duration> {
    let mut seconds = 0u64;
    let mut digits = String::new();
    for ch in token.chars() {
        if ch.is_ascii_digit() {
            digits.push(ch);
            continue;
        }
        if digits.is_empty() {
            return None;
        }
        let value: u64 = digits.parse().ok()?;
        digits.clear();
        let multiplier = match ch {
            's' => 1,
            'm' => 60,
            'h' => 3_600,
            'd' => 86_400,
            _ => return None,
        };
        seconds = seconds.checked_add(value.checked_mul(multiplier)?)?;
    }
    if !digits.is_empty() || seconds == 0 {
        return None;
    }
    Some(std::time::Duration::from_secs(seconds))
}

pub(crate) fn extract_plan_steps(content: &str) -> Vec<String> {
    let mut steps = Vec::new();
    let mut bullets = Vec::new();
    let mut in_fence = false;
    for line in content.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with("```") {
            in_fence = !in_fence;
            continue;
        }
        if in_fence {
            continue;
        }
        let item = if let Some(rest) = trimmed.strip_prefix("- [ ] ") {
            Some(rest)
        } else if let Some(rest) = trimmed.strip_prefix("* [ ] ") {
            Some(rest)
        } else if let Some(rest) = trimmed.strip_prefix("- ") {
            bullets.push(rest);
            None
        } else if let Some(rest) = trimmed.strip_prefix("* ") {
            bullets.push(rest);
            None
        } else {
            numbered_list_item(trimmed)
        };
        if let Some(text) = item {
            let text = clean_plan_step(text);
            if !text.is_empty() {
                steps.push(text);
            }
        }
        if steps.len() >= 20 {
            break;
        }
    }
    if steps.is_empty() {
        steps = bullets
            .into_iter()
            .map(clean_plan_step)
            .filter(|step| !step.is_empty())
            .take(12)
            .collect();
    }
    steps
}

pub(crate) fn numbered_list_item(line: &str) -> Option<&str> {
    let digits = line.chars().take_while(char::is_ascii_digit).count();
    if digits == 0 || digits > 3 {
        return None;
    }
    let rest = line.get(digits..)?;
    let rest = rest.strip_prefix('.').or_else(|| rest.strip_prefix(')'))?;
    if !rest.chars().next().is_some_and(char::is_whitespace) {
        return None;
    }
    let rest = rest.trim_start();
    (!rest.is_empty()).then_some(rest)
}

pub(crate) fn clean_plan_step(text: &str) -> String {
    let cleaned = text.replace("**", "").replace("__", "");
    let text = cleaned.trim().trim_matches('`').trim();
    text.chars()
        .take(400)
        .collect::<String>()
        .trim()
        .to_string()
}

pub(crate) fn init_prompt(target: &Path) -> String {
    format!(
        "Initialize project instructions for this repository.\n\
         1. Inspect the repository layout, build/test/lint commands, and conventions.\n\
         2. Create or update `{target}` with concise, concrete, verifiable guidance (target under 200 lines).\n\
         3. If the file exists, read it first and improve it instead of discarding useful content.\n\
         4. If only `CLAUDE.md` exists, use it as input but write `{target}` as the canonical file.\n\
         5. Do not include secrets, generic advice, or a full file tree.\n\
         Use the write tool and report the result.",
        target = target.display()
    )
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum ReviewTarget {
    Uncommitted,
    Branch(String),
    Commit(String),
}

pub(crate) const REVIEW_USAGE: &str = "usage: /review [<branch> | commit <ref>]";

pub(crate) fn parse_review_target(rest: &str) -> Result<ReviewTarget, String> {
    let words: Vec<&str> = rest.split_whitespace().collect();
    // A leading dash would reach git as an option.
    if words.iter().any(|word| word.starts_with('-')) {
        return Err(REVIEW_USAGE.to_string());
    }
    match words.as_slice() {
        [] => Ok(ReviewTarget::Uncommitted),
        ["commit", rev] => Ok(ReviewTarget::Commit(rev.to_string())),
        ["commit"] => Err(REVIEW_USAGE.to_string()),
        [branch] => Ok(ReviewTarget::Branch(branch.to_string())),
        _ => Err(REVIEW_USAGE.to_string()),
    }
}

const REVIEW_UNTRACKED_MAX: usize = 100;

pub(crate) fn review_prompt(scope: &ReviewScope) -> String {
    let mut prompt = format!(
        "Review {}.\nGet the change with: `{}`",
        scope.label, scope.command
    );
    if !scope.untracked.is_empty() {
        prompt.push_str("\n\nUntracked files that belong to the change:");
        for path in scope.untracked.iter().take(REVIEW_UNTRACKED_MAX) {
            prompt.push_str(&format!("\n- {path}"));
        }
        if scope.untracked.len() > REVIEW_UNTRACKED_MAX {
            prompt.push_str(&format!(
                "\n- ... +{} more; list them with `git ls-files --others --exclude-standard`",
                scope.untracked.len() - REVIEW_UNTRACKED_MAX
            ));
        }
    }
    prompt
}

pub(crate) fn local_command(input: &str) -> Option<String> {
    match input.trim() {
        "/help" => Some(help_text()),
        _ => None,
    }
}
