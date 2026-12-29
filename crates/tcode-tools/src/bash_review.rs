use std::path::{Path, PathBuf};
use tcode_core::{
    sed_script_writes, split_shell_segments, RiskLevel, ShellWord, ToolReview,
    SENSITIVE_PATH_FRAGMENTS,
};
use tree_sitter::{Node, Parser};

const SAFE_COMMANDS: &[&str] = &[
    "cd", "ls", "pwd", "cat", "head", "tail", "wc", "grep", "rg", "find", "echo", "printf", "true",
    "false", "test", "[", "which", "command", "stat", "file", "du", "df", "tree", "jq", "cut",
    "sort", "uniq", "date", "whoami", "id",
];

const CONFIRM_COMMANDS: &[&str] = &[
    "python",
    "python3",
    "node",
    "deno",
    "bun",
    "perl",
    "ruby",
    "sh",
    "bash",
    "zsh",
    "fish",
    "eval",
    "exec",
    "source",
    ".",
    "env",
    "xargs",
    "sudo",
    "doas",
    "make",
    "cmake",
    "npm",
    "pnpm",
    "yarn",
    "cargo",
    "go",
    "rustc",
    "javac",
    "java",
    "docker",
    "podman",
    "kubectl",
    "helm",
    "terraform",
    "ansible",
    "ssh",
    "scp",
    "rsync",
    "curl",
    "wget",
    "rm",
    "rmdir",
    "mv",
    "cp",
    "ln",
    "touch",
    "mkdir",
    "chmod",
    "chown",
    "truncate",
    "tee",
    "sed",
    "awk",
    "patch",
    "tar",
    "unzip",
    "zip",
    "install",
    "ln",
];

pub fn review_command(command: &str) -> ToolReview {
    let summary = format!("bash: {command}");
    let mut parser = Parser::new();
    let language = tree_sitter_bash::LANGUAGE.into();
    if parser.set_language(&language).is_err() {
        return ToolReview::new(summary, RiskLevel::Confirm)
            .with_details("bash parser unavailable; fail-closed");
    }
    let Some(tree) = parser.parse(command, None) else {
        return ToolReview::new(summary, RiskLevel::Confirm)
            .with_details("bash parse failed; fail-closed");
    };

    let mut analysis = Analysis::default();
    walk(tree.root_node(), command, &mut analysis);
    if tree.root_node().has_error() {
        analysis.risk = analysis.risk.max(RiskLevel::Confirm);
        analysis
            .reasons
            .push("parse error; fail-closed".to_string());
    }
    if let Some(reason) = catastrophic_reason(command) {
        block(&mut analysis, reason);
    }

    let mut review = ToolReview::new(summary, analysis.risk);
    if let Some(blocked) = analysis.blocked {
        let others: Vec<String> = analysis
            .reasons
            .into_iter()
            .filter(|reason| *reason != blocked)
            .collect();
        let details = if others.is_empty() {
            blocked
        } else {
            format!("{blocked} (also flagged: {})", others.join("; "))
        };
        review = review.with_details(details);
    } else if !analysis.reasons.is_empty() {
        let details = analysis.reasons.join("; ");
        review = review.with_details(details);
    }
    review
}

#[derive(Default)]
struct Analysis {
    risk: RiskLevel,
    reasons: Vec<String>,
    blocked: Option<String>,
}

fn walk(node: Node<'_>, source: &str, analysis: &mut Analysis) {
    match node.kind() {
        "command" => {
            let text = node_text(node, source);
            if !text.trim().is_empty() {
                classify_command(&text, analysis);
            }
        }
        "command_substitution" => confirm(analysis, "command substitution"),
        "subshell" => confirm(analysis, "subshell"),
        "process_substitution" => confirm(analysis, "process substitution"),
        "arithmetic_expansion" => confirm(analysis, "arithmetic expansion"),
        "heredoc_redirect" => confirm(analysis, "heredoc"),
        "herestring_redirect" => confirm(analysis, "here-string"),
        "function_definition" => confirm(analysis, "function definition"),
        "file_redirect" => {
            let text = node_text(node, source);
            if !text.contains("/dev/null") {
                confirm(analysis, &format!("redirect: {text}"));
            }
        }
        _ => {}
    }

    let mut cursor = node.walk();
    let children: Vec<Node<'_>> = node.children(&mut cursor).collect();
    for child in children {
        walk(child, source, analysis);
    }
}

fn classify_command(text: &str, analysis: &mut Analysis) {
    let trimmed = text.trim();
    let segments = split_shell_segments(trimmed);
    let Some(segment) = segments.first() else {
        return;
    };
    let tokens: Vec<String> = segment
        .iter()
        .map(|word| word.text.clone())
        .filter(|word| !word.is_empty())
        .collect();
    let Some((first, rest)) = tokens.split_first() else {
        return;
    };
    let first = first.as_str();
    let rest: Vec<&str> = rest.iter().map(String::as_str).collect();
    let (first, rest) = strip_wrappers(first, rest);

    if first == "find" {
        if rest
            .iter()
            .any(|word| matches!(*word, "-delete" | "-exec" | "-execdir"))
        {
            confirm(analysis, "find with delete/exec");
        }
        return;
    }

    if first == "rm" {
        confirm(analysis, "file deletion");
        if is_recursive(&rest) && rest.iter().any(|arg| is_protected_rm_target(arg)) {
            block(analysis, "recursive delete of a protected root");
        }
        return;
    }

    if first == "git" {
        match rest.first().copied().unwrap_or("") {
            "status" | "diff" | "log" | "show" | "rev-parse" | "ls-files" | "grep" => {
                if rest.iter().any(|word| open_files_in_pager_flag(word)) {
                    confirm(analysis, "git pager option");
                }
            }
            _ => confirm(analysis, "mutating git command"),
        }
        return;
    }

    if CONFIRM_COMMANDS.contains(&first) {
        confirm(analysis, &format!("command requires review: {first}"));
        return;
    }

    if SAFE_COMMANDS.contains(&first) {
        return;
    }

    confirm(analysis, &format!("unknown command: {first}"));
}

fn strip_wrappers<'a>(mut first: &'a str, mut rest: Vec<&'a str>) -> (&'a str, Vec<&'a str>) {
    const WRAPPERS: &[&str] = &["sudo", "doas", "env", "command", "nohup", "time", "builtin"];
    while WRAPPERS.contains(&first) {
        if let Some(next) = rest.first().copied() {
            first = next;
            rest.remove(0);
            while first.contains('=') {
                if let Some(next) = rest.first().copied() {
                    first = next;
                    rest.remove(0);
                } else {
                    break;
                }
            }
        } else {
            break;
        }
    }
    (first, rest)
}

fn confirm(analysis: &mut Analysis, reason: &str) {
    analysis.risk = analysis.risk.max(RiskLevel::Confirm);
    if !analysis.reasons.iter().any(|existing| existing == reason) {
        analysis.reasons.push(reason.to_string());
    }
}

fn block(analysis: &mut Analysis, reason: impl Into<String>) {
    analysis.risk = RiskLevel::Catastrophic;
    let reason = reason.into();
    if analysis.blocked.is_none() {
        analysis.blocked = Some(reason);
    }
}

fn node_text(node: Node<'_>, source: &str) -> String {
    node.utf8_text(source.as_bytes()).unwrap_or("").to_string()
}

fn is_recursive(args: &[&str]) -> bool {
    args.iter().any(|arg| {
        *arg == "--recursive"
            || (arg.starts_with('-')
                && !arg.starts_with("--")
                && arg.chars().skip(1).any(|ch| ch == 'r' || ch == 'R'))
    })
}

fn is_protected_rm_target(arg: &str) -> bool {
    let arg = arg.trim().trim_matches(|ch| ch == '\'' || ch == '"');
    if arg.is_empty() || arg.starts_with('-') {
        return false;
    }
    if let Some(rest) = shell_home_rest(arg) {
        return rest.is_empty() || rest == "Library" || covers_home_glob(rest);
    }
    // Normalize lexical aliases (`//etc`, `/./etc`, `/etc/../etc`) before
    // matching, mirroring jcode's command-risk path normalization.
    let normalized = normalize_target_path(arg);
    let trimmed = normalized.trim_end_matches('/');
    if trimmed.is_empty() {
        return true;
    }
    let core = strip_all_children_glob(trimmed);
    if core.is_empty() && trimmed.starts_with('/') {
        return true;
    }
    matches!(
        core,
        "/Users"
            | "/System"
            | "/Library"
            | "/Applications"
            | "/etc"
            | "/usr"
            | "/bin"
            | "/sbin"
            | "/var"
            | "/var/tmp"
            | "/tmp"
            | "/private"
            | "/opt"
            | "/root"
            | "/srv"
            | "/home"
            | "/boot"
    ) || is_user_home_root(core)
        || is_linux_home_root(core)
}

/// Returns the part of a `~`/`$HOME`/`${HOME}` argument after the prefix.
fn shell_home_rest(arg: &str) -> Option<&str> {
    for prefix in ["~", "$HOME", "${HOME}"] {
        if let Some(rest) = arg.strip_prefix(prefix) {
            if rest.is_empty() {
                return Some(rest);
            }
            if let Some(rest) = rest.strip_prefix('/') {
                return Some(rest.trim_start_matches('/'));
            }
        }
    }
    None
}

/// Glob spellings that match every entry in a directory (`*`, `.*`, `{.*,*}`).
fn covers_home_glob(rest: &str) -> bool {
    matches!(
        rest,
        "*" | ".*" | ".??*" | "{,.*}" | "{*,.*}" | "{.*,*}" | ".[!.]*" | ".[^.]*"
    )
}

/// Strips a trailing "everything in this directory" glob so `/Users/*`
/// compares like `/Users`.
fn strip_all_children_glob(path: &str) -> &str {
    let trimmed = path.trim_end_matches('/');
    for suffix in ["/*", "/.*", "/.??*", "/{,.*}", "/{*,.*}", "/.[!.]*"] {
        if let Some(core) = trimmed.strip_suffix(suffix) {
            return core;
        }
    }
    trimmed
}

/// `/Users/<name>` and `/Users/<name>/*`: the home directory itself, but not
/// deeper workspace paths under it.
fn is_user_home_root(target: &str) -> bool {
    let Some(rest) = target.strip_prefix("/Users/") else {
        return false;
    };
    !rest.is_empty() && !rest.contains('/') && rest != "*"
}

/// `/home/<name>`: a Linux user's home directory itself, not a project below it.
fn is_linux_home_root(target: &str) -> bool {
    let Some(rest) = target.strip_prefix("/home/") else {
        return false;
    };
    !rest.is_empty() && !rest.contains('/') && rest != "*"
}

fn catastrophic_reason(command: &str) -> Option<String> {
    let normalized = command.replace('\n', " ");

    if fork_bomb(command) {
        return Some("fork bomb".to_string());
    }
    if let Some(token) = catastrophic_command_token(command) {
        return Some(format!("catastrophic command: {token}"));
    }
    if dd_writes_block_device(command) {
        return Some("dd to a block device".to_string());
    }
    if raw_catastrophic_rm(command) {
        return Some("recursive delete of a protected root".to_string());
    }
    if block_device_redirect(command) {
        return Some("redirect to a block device".to_string());
    }
    if recursive_permission_root(command) {
        return Some("recursive permission/ownership change at root".to_string());
    }
    if git_clean_root(command) {
        return Some("git clean of root".to_string());
    }
    if destructive_sensitive_target(&normalized) {
        return Some("destructive target is a credential or sensitive path".to_string());
    }
    None
}

/// Recursive delete/overwrite aimed at a credential store or sensitive path.
fn destructive_sensitive_target(command: &str) -> bool {
    let mut ops = Vec::new();
    collect_destructive_ops(command, 0, &mut ops);
    ops.iter().any(|op| match op {
        DestructiveOp::Target { raw, .. } => is_sensitive_word(raw),
        DestructiveOp::Reason(_) => false,
    })
}

/// Matches a system power/format command after unwrapping launchers such as
/// `sudo`, `env X=1`, `nohup` or `timeout 5`, mirroring codex's
/// `is_dangerous_command` wrapper unwrapping. Matching only the first literal
/// word let `sudo reboot` and `env X=1 reboot` fall through to `Confirm`, which
/// yolo mode auto-allows.
fn catastrophic_command_token(command: &str) -> Option<String> {
    const TOKENS: &[&str] = &["mkfs", "shutdown", "reboot", "poweroff", "halt"];
    for words in split_shell_segments(command) {
        let index = leading_command_index(&words);
        let Some(first) = words.get(index) else {
            continue;
        };
        let name = first
            .text
            .rsplit('/')
            .next()
            .unwrap_or(&first.text)
            .to_ascii_lowercase();
        for token in TOKENS {
            if name == *token || (token == &"mkfs" && name.starts_with("mkfs")) {
                return Some((*token).to_string());
            }
        }
    }
    None
}

/// Lexically normalizes a path argument so `//etc`, `/./etc` and `/etc/../etc`
/// compare like `/etc`. Expands a leading `~`/`$HOME`/`${HOME}` to `/` so the
/// caller's home-relative handling sees the same shape.
fn normalize_target_path(raw: &str) -> String {
    let expanded = expand_home_prefix(raw);
    let absolute = expanded.starts_with('/');
    let mut parts: Vec<&str> = Vec::new();
    for part in expanded.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            other => parts.push(other),
        }
    }
    let joined = parts.join("/");
    if absolute {
        format!("/{joined}")
    } else {
        joined
    }
}

/// Replaces a leading `~`/`$HOME`/`${HOME}` with `/` so the remainder is an
/// absolute path. Other inputs are returned unchanged.
fn expand_home_prefix(raw: &str) -> String {
    for prefix in ["${HOME}", "$HOME", "~"] {
        if let Some(rest) = raw.strip_prefix(prefix) {
            if rest.is_empty() {
                return "/".to_string();
            }
            if rest.starts_with('/') {
                return rest.to_string();
            }
        }
    }
    raw.to_string()
}

fn dd_writes_block_device(command: &str) -> bool {
    for words in split_shell_segments(command) {
        let index = leading_command_index(&words);
        let Some(first) = words.get(index) else {
            continue;
        };
        let name = first.text.rsplit('/').next().unwrap_or(&first.text);
        if name != "dd" {
            continue;
        }
        if words[index + 1..].iter().any(|word| {
            word.text
                .strip_prefix("of=")
                .is_some_and(is_block_device_target)
        }) {
            return true;
        }
    }
    false
}

fn is_block_device_target(raw: &str) -> bool {
    let raw = raw.trim_matches(|ch| ch == '\'' || ch == '"');
    let Some(rest) = raw.strip_prefix("/dev/") else {
        return false;
    };
    let rest = rest.trim_start_matches('/');
    const BLOCK_PREFIXES: &[&str] = &[
        "sd", "disk", "rdisk", "nvme", "hd", "vd", "xvd", "mmcblk", "loop", "md", "dm-", "sr",
        "cdrom",
    ];
    BLOCK_PREFIXES.iter().any(|prefix| rest.starts_with(prefix))
}

fn recursive_permission_root(command: &str) -> bool {
    for words in split_shell_segments(command) {
        let index = leading_command_index(&words);
        let Some(first) = words.get(index) else {
            continue;
        };
        let name = first.text.rsplit('/').next().unwrap_or(&first.text);
        if !matches!(name, "chmod" | "chown") {
            continue;
        }
        let args = &words[index + 1..];
        let recursive = args.iter().any(|word| {
            word.text == "--recursive"
                || (word.text.starts_with('-')
                    && !word.text.starts_with("--")
                    && word.text.chars().skip(1).any(|ch| ch == 'R'))
        });
        if !recursive {
            continue;
        }
        // Every operand counts, not just the last: `chmod -R 000 / /tmp/x`
        // puts the root first and a harmless path last.
        if args
            .iter()
            .filter(|word| !word.text.is_empty() && !word.text.starts_with('-'))
            .any(|word| is_protected_rm_target(&word.text))
        {
            return true;
        }
    }
    false
}

fn git_clean_root(command: &str) -> bool {
    for words in split_shell_segments(command) {
        let index = leading_command_index(&words);
        let Some(first) = words.get(index) else {
            continue;
        };
        let name = first.text.rsplit('/').next().unwrap_or(&first.text);
        if name != "git" {
            continue;
        }
        let args = &words[index + 1..];
        let Some(clean_index) = args.iter().position(|word| word.text == "clean") else {
            continue;
        };
        let clean_args = &args[clean_index + 1..];
        let has_force = clean_args.iter().any(|word| {
            word.text == "--force"
                || (word.text.starts_with('-')
                    && !word.text.starts_with("--")
                    && word.text.chars().skip(1).any(|ch| ch == 'f'))
        });
        if !has_force {
            continue;
        }
        let targets: Vec<_> = clean_args
            .iter()
            .filter(|word| !word.text.is_empty() && !word.text.starts_with('-'))
            .collect();
        if targets.is_empty() {
            continue;
        }
        if targets
            .iter()
            .any(|word| word.text == "/" || word.text == "/*" || is_protected_rm_target(&word.text))
        {
            return true;
        }
    }
    false
}

/// Detects a `:(){ ... };:` fork bomb in executable shell syntax, not text
/// quoted or passed as heredoc data. A string fallback covers commands
/// tree-sitter cannot parse.
fn fork_bomb(command: &str) -> bool {
    fork_bomb_depth(command, 0)
}

fn fork_bomb_depth(command: &str, depth: usize) -> bool {
    if depth > 4 {
        return false;
    }
    if let Some(found) = fork_bomb_in_ast(command, depth) {
        return found;
    }
    let lower = command.to_ascii_lowercase();
    lower.contains(":(){") || lower.contains(": () {")
}

fn fork_bomb_in_ast(command: &str, depth: usize) -> Option<bool> {
    let mut parser = Parser::new();
    let language = tree_sitter_bash::LANGUAGE.into();
    if parser.set_language(&language).is_err() {
        return None;
    }
    let tree = parser.parse(command, None)?;
    if tree.root_node().has_error() {
        return None;
    }
    Some(fork_bomb_in_node(tree.root_node(), command, depth))
}

fn fork_bomb_in_node(node: Node<'_>, source: &str, depth: usize) -> bool {
    match node.kind() {
        "function_definition" => {
            if let Some(name) = node.child_by_field_name("name") {
                if node_text(name, source).trim() == ":" {
                    return true;
                }
            }
        }
        "command" => {
            let words = command_words(node, source);
            let index = leading_command_index(&words);
            if let Some(first_word) = words.get(index) {
                let first = first_word
                    .text
                    .rsplit('/')
                    .next()
                    .unwrap_or(&first_word.text);
                let args = &words[index + 1..];
                if let Some(script) = shell_inline_script(first, args) {
                    if fork_bomb_depth(&script, depth + 1) {
                        return true;
                    }
                }
            }
        }
        "heredoc_redirect" => {
            if let Some(script) = heredoc_shell_script(node, source) {
                if fork_bomb_depth(&script, depth + 1) {
                    return true;
                }
            }
        }
        "herestring_redirect" => {
            if let Some(script) = herestring_shell_script(node, source) {
                if fork_bomb_depth(&script, depth + 1) {
                    return true;
                }
            }
        }
        _ => {}
    }
    let mut cursor = node.walk();
    let children: Vec<Node<'_>> = node.children(&mut cursor).collect();
    children
        .into_iter()
        .any(|child| fork_bomb_in_node(child, source, depth))
}

/// AST scan for write redirects aimed at a block device. Handles nested
/// shells and heredocs while ignoring quoted or heredoc text passed as data.
/// A string fallback covers commands tree-sitter cannot parse.
fn block_device_redirect(command: &str) -> bool {
    block_device_redirect_depth(command, 0)
}

fn block_device_redirect_depth(command: &str, depth: usize) -> bool {
    if depth > 4 {
        return false;
    }
    if let Some(found) = block_device_redirect_in_ast(command, depth) {
        return found;
    }
    let lower = command.to_ascii_lowercase();
    lower.contains("> /dev/sd") || lower.contains("> /dev/disk") || lower.contains("> /dev/rdisk")
}

fn block_device_redirect_in_ast(command: &str, depth: usize) -> Option<bool> {
    let mut parser = Parser::new();
    let language = tree_sitter_bash::LANGUAGE.into();
    if parser.set_language(&language).is_err() {
        return None;
    }
    let tree = parser.parse(command, None)?;
    if tree.root_node().has_error() {
        return None;
    }
    Some(block_device_redirect_in_node(
        tree.root_node(),
        command,
        depth,
    ))
}

fn block_device_redirect_in_node(node: Node<'_>, source: &str, depth: usize) -> bool {
    match node.kind() {
        "file_redirect" => {
            if block_device_redirect_target(node, source) {
                return true;
            }
        }
        "command" => {
            let words = command_words(node, source);
            let index = leading_command_index(&words);
            if let Some(first_word) = words.get(index) {
                let first = first_word
                    .text
                    .rsplit('/')
                    .next()
                    .unwrap_or(&first_word.text);
                let args = &words[index + 1..];
                if let Some(script) = shell_inline_script(first, args) {
                    if block_device_redirect_depth(&script, depth + 1) {
                        return true;
                    }
                }
            }
        }
        "heredoc_redirect" => {
            if let Some(script) = heredoc_shell_script(node, source) {
                if block_device_redirect_depth(&script, depth + 1) {
                    return true;
                }
            }
        }
        "herestring_redirect" => {
            if let Some(script) = herestring_shell_script(node, source) {
                if block_device_redirect_depth(&script, depth + 1) {
                    return true;
                }
            }
        }
        _ => {}
    }
    let mut cursor = node.walk();
    let children: Vec<Node<'_>> = node.children(&mut cursor).collect();
    children
        .into_iter()
        .any(|child| block_device_redirect_in_node(child, source, depth))
}

fn block_device_redirect_target(node: Node<'_>, source: &str) -> bool {
    let mut operator = None;
    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        if child.is_named() {
            continue;
        }
        let kind = child.kind();
        if matches!(
            kind,
            ">" | ">>" | ">|" | "&>" | "&>>" | ">&" | "<" | "<&" | "<&-" | ">&-"
        ) {
            operator = Some(kind);
        }
    }
    let Some(operator) = operator else {
        return false;
    };
    if !matches!(operator, ">" | ">>" | ">|" | "&>" | "&>>" | ">&") {
        return false;
    }
    let mut dest_parts = Vec::new();
    let mut cursor = node.walk();
    for child in node.children_by_field_name("destination", &mut cursor) {
        dest_parts.push(node_text(child, source));
    }
    if dest_parts.is_empty() {
        return false;
    }
    let Some(word) = lex_word(&dest_parts.concat()) else {
        return false;
    };
    if operator == ">&" && word.text.chars().all(|ch| ch.is_ascii_digit()) {
        return false;
    }
    if word.text == "/dev/null" || word.text == "&1" || word.text == "&2" {
        return false;
    }
    is_block_device_target(&word.text)
}

/// AST scan for a recursive `rm` aimed at a protected root. Covers heredocs,
/// here-strings, trap actions and nested shells (`bash -c '...'`) while
/// treating quoted text and heredoc bodies passed to non-shell commands as
/// data. A segment-level fallback covers commands tree-sitter cannot parse.
fn raw_catastrophic_rm(command: &str) -> bool {
    raw_catastrophic_rm_depth(command, 0)
}

fn raw_catastrophic_rm_depth(command: &str, depth: usize) -> bool {
    if depth > 4 {
        return false;
    }
    if let Some(found) = protected_rm_in_ast(command, depth) {
        return found;
    }
    split_shell_segments(command)
        .iter()
        .any(|words| protected_rm_in_words(words, depth))
}

fn protected_rm_in_ast(command: &str, depth: usize) -> Option<bool> {
    let mut parser = Parser::new();
    let language = tree_sitter_bash::LANGUAGE.into();
    if parser.set_language(&language).is_err() {
        return None;
    }
    let tree = parser.parse(command, None)?;
    Some(protected_rm_in_node(tree.root_node(), command, depth))
}

fn protected_rm_in_node(node: Node<'_>, source: &str, depth: usize) -> bool {
    match node.kind() {
        "command" => {
            let words = command_words(node, source);
            if protected_rm_in_words(&words, depth) {
                return true;
            }
        }
        "heredoc_redirect" => {
            if let Some(script) = heredoc_shell_script(node, source) {
                if raw_catastrophic_rm_depth(&script, depth + 1) {
                    return true;
                }
            }
        }
        "herestring_redirect" => {
            if let Some(script) = herestring_shell_script(node, source) {
                if raw_catastrophic_rm_depth(&script, depth + 1) {
                    return true;
                }
            }
        }
        _ => {}
    }
    let mut cursor = node.walk();
    let children: Vec<Node<'_>> = node.children(&mut cursor).collect();
    children
        .into_iter()
        .any(|child| protected_rm_in_node(child, source, depth))
}

fn protected_rm_in_words(words: &[ShellWord], depth: usize) -> bool {
    if depth > 4 {
        return false;
    }
    let index = leading_command_index(words);
    let Some(first_word) = words.get(index) else {
        return false;
    };
    let first = first_word
        .text
        .rsplit('/')
        .next()
        .unwrap_or(&first_word.text);
    let args = &words[index + 1..];
    if first == "rm" {
        let mut dashing = false;
        let mut recursive = false;
        for word in args {
            let token = word.text.as_str();
            if token.is_empty() {
                continue;
            }
            if !dashing && token == "--" {
                dashing = true;
                continue;
            }
            if !dashing && token.starts_with('-') && token != "-" {
                if token == "--recursive"
                    || (!token.starts_with("--")
                        && token.chars().skip(1).any(|ch| ch == 'r' || ch == 'R'))
                {
                    recursive = true;
                }
                continue;
            }
            if recursive && is_protected_rm_target(token) {
                return true;
            }
        }
    }
    if let Some(script) = shell_inline_script(first, args) {
        if raw_catastrophic_rm_depth(&script, depth + 1) {
            return true;
        }
    }
    if first == "trap" {
        let mut operands = true;
        for word in args {
            let text = word.text.as_str();
            if text.is_empty() {
                continue;
            }
            if operands && text == "--" {
                operands = false;
                continue;
            }
            if operands && text.starts_with('-') {
                continue;
            }
            if raw_catastrophic_rm_depth(text, depth + 1) {
                return true;
            }
            break;
        }
    }
    false
}

const MIN_JUSTIFICATION_LEN: usize = 25;

/// Whether a retry justification shows the model actually re-read the user's
/// request rather than blankly repeating the command.
pub fn justification_is_substantive(text: Option<&str>) -> bool {
    let Some(text) = text.map(str::trim) else {
        return false;
    };
    if text.chars().count() < MIN_JUSTIFICATION_LEN {
        return false;
    }
    const EMPTY_AFFIRMATIONS: &[&str] = &[
        "yes",
        "ok",
        "okay",
        "sure",
        "confirmed",
        "proceed",
        "do it",
        "continue",
        "y",
        "approved",
        "go ahead",
    ];
    let lowered = text.to_lowercase();
    let stripped = lowered.trim_end_matches(['.', '!', '?']).trim();
    !EMPTY_AFFIRMATIONS.contains(&stripped)
}

/// Deterministic reflection gate for destructive commands: returns the model
/// facing refusal prompt when the command deletes or overwrites source-like
/// paths without a substantive `justification`. Catastrophic commands always
/// return a hard block regardless of justification.
pub fn reflection_prompt(command: &str, cwd: &Path, justification: Option<&str>) -> Option<String> {
    let review = review_command(command);
    if review.risk == RiskLevel::Catastrophic {
        let detail = review
            .details
            .unwrap_or_else(|| "catastrophic command".to_string());
        return Some(format!(
            "blocked: {detail}\nThis command cannot be confirmed. If the user genuinely wants it, they must run it themselves outside the agent."
        ));
    }
    let mut reasons = Vec::new();
    collect_destructive_reasons(command, cwd, &mut reasons);
    if reasons.is_empty() || justification_is_substantive(justification) {
        return None;
    }
    reasons.sort();
    reasons.dedup();
    let explanation = reasons
        .into_iter()
        .take(3)
        .map(|reason| format!("- {reason}"))
        .collect::<Vec<_>>()
        .join("\n");
    Some(format!(
        "This command was not run. It could delete or overwrite data:\n{explanation}\nBefore it can proceed, stop and check it against the user's actual request:\n- Which specific thing the user asked for requires this change?\n- Did the user name this path, or did you infer it?\n- If you inferred it, is a narrower target enough?\n- Could a wrong target cause data loss?\nIf it is genuinely what the user asked for, re-issue the same call with a `justification` field (at least {MIN_JUSTIFICATION_LEN} characters) explaining which request it serves. If you are not sure, ask the user instead."
    ))
}

/// Lexically resolved target plus whether it was literal (glob/expansion
/// markers make a target unknowable before execution).
fn resolve_destructive_target(raw: &str, cwd: &Path) -> PathBuf {
    let expanded = if raw == "~" {
        std::env::var_os("HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(raw))
    } else if let Some(rest) = raw.strip_prefix("~/") {
        std::env::var_os("HOME")
            .map(|home| PathBuf::from(home).join(rest))
            .unwrap_or_else(|| PathBuf::from(raw))
    } else if let Some(rest) = raw.strip_prefix("$HOME/") {
        std::env::var_os("HOME")
            .map(|home| PathBuf::from(home).join(rest))
            .unwrap_or_else(|| PathBuf::from(raw))
    } else if let Some(rest) = raw.strip_prefix("${HOME}/") {
        std::env::var_os("HOME")
            .map(|home| PathBuf::from(home).join(rest))
            .unwrap_or_else(|| PathBuf::from(raw))
    } else if raw == "$HOME" || raw == "${HOME}" {
        std::env::var_os("HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(raw))
    } else {
        PathBuf::from(raw)
    };
    let joined = if expanded.is_absolute() {
        expanded
    } else {
        cwd.join(expanded)
    };
    lexical_normalize(&joined)
}

fn lexical_normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            std::path::Component::ParentDir => {
                out.pop();
            }
            std::path::Component::CurDir => {}
            other => out.push(other.as_os_str()),
        }
    }
    if out.as_os_str().is_empty() {
        PathBuf::from("/")
    } else {
        out
    }
}

/// Paths where deleting/overwriting needs no reflection: temp dirs, build
/// output trees, and common runtime artifacts.
fn is_scratch_target(path: &Path, cwd: &Path) -> bool {
    let temp = std::env::temp_dir();
    let scratch_roots = [
        PathBuf::from("/tmp"),
        PathBuf::from("/private/tmp"),
        PathBuf::from("/var/tmp"),
        temp,
    ];
    if scratch_roots.iter().any(|root| path.starts_with(root)) {
        return true;
    }
    let Ok(relative) = path.strip_prefix(cwd) else {
        return false;
    };
    if let Some(first) = relative.components().next() {
        let name = first.as_os_str().to_string_lossy();
        if matches!(
            name.as_ref(),
            "target"
                | "node_modules"
                | "dist"
                | "build"
                | ".cache"
                | "tmp"
                | "coverage"
                | ".next"
                | ".turbo"
                | "out"
        ) {
            return true;
        }
    }
    let extension = path
        .extension()
        .and_then(|ext| ext.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    matches!(
        extension.as_str(),
        "log"
            | "json"
            | "png"
            | "jpg"
            | "jpeg"
            | "webp"
            | "gif"
            | "txt"
            | "tmp"
            | "temp"
            | "out"
            | "pid"
            | "svg"
            | "pdf"
            | "csv"
            | "mp4"
            | "webm"
            | "prof"
    )
}

fn check_destructive_target(
    raw: &str,
    unknown: bool,
    overwrite_redirect: bool,
    cwd: &Path,
    scratch_vars: &[String],
    reasons: &mut Vec<String>,
) {
    if raw.is_empty() || raw == "/dev/null" {
        return;
    }
    if unknown || raw.contains(['$', '`', '*', '?']) {
        if !expansion_prefix_is_scratch(raw, cwd, scratch_vars) {
            reasons.push(format!(
                "target `{raw}` contains a glob or runtime expansion, so its blast radius is unknown"
            ));
        }
        return;
    }
    let resolved = resolve_destructive_target(raw, cwd);
    if resolved == lexical_normalize(cwd) {
        reasons.push(format!(
            "destructive operation targets the working directory `{raw}`"
        ));
        return;
    }
    if is_destructive_target_allowed(&resolved, cwd) {
        return;
    }
    if tcode_core::is_protected_path(&resolved) {
        // Protected metadata stays gated even when the file does not exist yet:
        // `echo x > .git/config` creates a file that did not exist before.
        reasons.push(format!(
            "destructive operation targets protected path `{raw}`"
        ));
        return;
    }
    if overwrite_redirect && std::fs::symlink_metadata(&resolved).is_err() {
        // Redirecting into a path that does not exist yet creates it; nothing is overwritten.
        return;
    }
    let display = resolved.display().to_string();
    if display == cwd.display().to_string() {
        reasons.push(format!(
            "destructive operation targets the working directory `{raw}`"
        ));
    } else {
        reasons.push(format!(
            "destructive operation targets `{raw}` (`{display}`), outside temp/build scratch paths"
        ));
    }
}

/// Destructive targets the agent may handle without reflection: scratch/build
/// paths, ordinary workspace files, and concrete paths elsewhere. Protected
/// metadata (`.git`, `.tcode`, agent config) and the workspace root itself
/// still require a substantive justification; credential stores and system
/// roots are caught by the catastrophic tier before this runs.
///
/// A concrete path being outside the workspace is not, by itself, a reason to
/// interrupt the agent: jcode's command-risk returns `Low` for the same case.
fn is_destructive_target_allowed(path: &Path, cwd: &Path) -> bool {
    // Protected metadata wins over the scratch extension list: `.tcode`,
    // `.git` and agent config stay gated even when they hold `.json` files.
    if tcode_core::is_protected_path(path) {
        return false;
    }
    if is_scratch_target(path, cwd) {
        return true;
    }
    if path.starts_with(cwd) {
        let Ok(relative) = path.strip_prefix(cwd) else {
            return false;
        };
        return !relative.as_os_str().is_empty();
    }
    // Concrete path outside the workspace: only the protected and sensitive
    // checks above decide, matching jcode's `classify_target`.
    !tcode_core::is_sensitive_path(path)
}

/// A target with a runtime expansion or glob is still safe when the static
/// directory prefix before it stays inside a scratch root or the workspace
/// (jcode's `classify_target` returns `Low` for the same case), or when the
/// variable it starts with was assigned a scratch path in the same command
/// (`TMP=$(mktemp -d); ... > "$TMP/a.txt"`).
fn expansion_prefix_is_scratch(raw: &str, cwd: &Path, scratch_vars: &[String]) -> bool {
    let Some(index) = raw.find(['$', '`', '*', '?']) else {
        return false;
    };
    // `$VAR` / `${VAR}` at the start of the target: the variable was assigned
    // earlier in the same command, so expand it to the recorded value.
    if let Some(name) = leading_variable_name(raw) {
        if scratch_vars.iter().any(|var| var == name) {
            return true;
        }
    }
    let prefix = &raw[..index];
    let Some(slash) = prefix.rfind('/') else {
        return false;
    };
    let directory = &prefix[..slash + 1];
    if directory.is_empty() {
        return false;
    }
    let resolved = resolve_destructive_target(directory, cwd);
    is_scratch_target(&resolved, cwd) || resolved.starts_with(cwd)
}

/// Variable name when `raw` begins with `$NAME` or `${NAME}`.
fn leading_variable_name(raw: &str) -> Option<&str> {
    let rest = raw.strip_prefix('$')?;
    if let Some(braced) = rest.strip_prefix('{') {
        let end = braced.find('}')?;
        return Some(&braced[..end]);
    }
    let end = rest
        .find(|ch: char| !(ch.is_ascii_alphanumeric() || ch == '_'))
        .unwrap_or(rest.len());
    (end > 0).then(|| &rest[..end])
}

enum DestructiveOp {
    Target {
        raw: String,
        unknown: bool,
        overwrite_redirect: bool,
    },
    Reason(String),
}

fn collect_destructive_reasons(command: &str, cwd: &Path, reasons: &mut Vec<String>) {
    let scratch_vars = scratch_assigned_variables(command, cwd);
    let mut ops = Vec::new();
    collect_destructive_ops(command, 0, &mut ops);
    for op in ops {
        match op {
            DestructiveOp::Target {
                raw,
                unknown,
                overwrite_redirect,
            } => {
                check_destructive_target(
                    &raw,
                    unknown,
                    overwrite_redirect,
                    cwd,
                    &scratch_vars,
                    reasons,
                );
            }
            DestructiveOp::Reason(reason) => reasons.push(reason),
        }
    }
}

/// Variable names assigned a scratch path in `command`, for example
/// `TMP=$(mktemp -d)` or `LOG=/tmp/run.log`. A target that starts with one of
/// these variables is a temporary path, not an unknown blast radius.
fn scratch_assigned_variables(command: &str, cwd: &Path) -> Vec<String> {
    let mut parser = Parser::new();
    let language = tree_sitter_bash::LANGUAGE.into();
    if parser.set_language(&language).is_err() {
        return Vec::new();
    }
    let Some(tree) = parser.parse(command, None) else {
        return Vec::new();
    };
    let mut names = Vec::new();
    let mut stack = vec![tree.root_node()];
    while let Some(node) = stack.pop() {
        if node.kind() == "variable_assignment" {
            if let Some(name) = variable_assignment_scratch(node, command, cwd) {
                names.push(name);
            }
        }
        let mut cursor = node.walk();
        for child in node.children(&mut cursor) {
            stack.push(child);
        }
    }
    names.sort();
    names.dedup();
    names
}

/// Returns the assigned variable name when the right-hand side is a scratch
/// path or `mktemp`.
fn variable_assignment_scratch(node: Node<'_>, source: &str, cwd: &Path) -> Option<String> {
    let text = node_text(node, source);
    let (name, value) = text.split_once('=')?;
    let name = name.trim();
    if name.is_empty() {
        return None;
    }
    let value = value.trim();
    if value.contains("mktemp") {
        return Some(name.to_string());
    }
    let value = value.trim_matches(|ch| ch == '"' || ch == '\'');
    if value.is_empty() {
        return None;
    }
    let resolved = resolve_destructive_target(value, cwd);
    is_scratch_target(&resolved, cwd).then(|| name.to_string())
}

fn collect_destructive_ops(command: &str, depth: usize, ops: &mut Vec<DestructiveOp>) {
    if depth > 3 {
        return;
    }
    let mut parser = Parser::new();
    let language = tree_sitter_bash::LANGUAGE.into();
    if parser.set_language(&language).is_err() {
        return;
    }
    let Some(tree) = parser.parse(command, None) else {
        return;
    };
    walk_destructive(tree.root_node(), command, depth, ops);
}

fn walk_destructive(node: Node<'_>, source: &str, depth: usize, ops: &mut Vec<DestructiveOp>) {
    match node.kind() {
        "command" => analyze_destructive_command(node, source, depth, ops),
        "file_redirect" => {
            if let Some((raw, unknown)) = overwrite_redirect_target(node, source) {
                ops.push(DestructiveOp::Target {
                    raw,
                    unknown,
                    overwrite_redirect: true,
                });
            }
        }
        "heredoc_redirect" => {
            if let Some(script) = heredoc_shell_script(node, source) {
                collect_destructive_ops(&script, depth + 1, ops);
            }
        }
        "herestring_redirect" => {
            if let Some(script) = herestring_shell_script(node, source) {
                collect_destructive_ops(&script, depth + 1, ops);
            }
        }
        _ => {}
    }
    let mut cursor = node.walk();
    let children: Vec<Node<'_>> = node.children(&mut cursor).collect();
    for child in children {
        walk_destructive(child, source, depth, ops);
    }
}

fn analyze_destructive_command(
    node: Node<'_>,
    source: &str,
    depth: usize,
    ops: &mut Vec<DestructiveOp>,
) {
    let words = command_words(node, source);
    let index = leading_command_index(&words);
    let Some(first_word) = words.get(index) else {
        return;
    };
    let first = first_word
        .text
        .rsplit('/')
        .next()
        .unwrap_or(&first_word.text);
    let args = &words[index + 1..];
    let non_flag_targets = |skip_flags: bool| {
        args.iter()
            .filter(|word| {
                !(word.text.is_empty()
                    || (skip_flags && word.text.starts_with('-'))
                    || word.text == "--")
            })
            .collect::<Vec<_>>()
    };
    match first {
        "rm" | "rmdir" | "shred" | "unlink" | "truncate" => {
            let targets = non_flag_targets(true);
            if targets.is_empty() {
                ops.push(DestructiveOp::Reason(format!(
                    "`{first}` is destructive but its target could not be determined statically"
                )));
            }
            for target in targets {
                ops.push(DestructiveOp::Target {
                    raw: target.text.clone(),
                    unknown: target.glob || target.expansion,
                    overwrite_redirect: false,
                });
            }
        }
        "find" => {
            let delete = args.iter().any(|word| word.text == "-delete");
            if delete || find_exec_destructive(args) {
                let root = args.iter().find(|word| !word.text.starts_with('-'));
                let (raw, unknown) = match root {
                    Some(word) => (word.text.clone(), word.glob || word.expansion),
                    None => (".".to_string(), false),
                };
                ops.push(DestructiveOp::Target {
                    raw,
                    unknown,
                    overwrite_redirect: false,
                });
            }
        }
        "dd" => {
            for word in args {
                if let Some(target) = word.text.strip_prefix("of=") {
                    ops.push(DestructiveOp::Target {
                        raw: target.to_string(),
                        unknown: word.glob || word.expansion,
                        overwrite_redirect: false,
                    });
                }
            }
        }
        "git" => {
            let sub = args
                .iter()
                .find(|word| !word.text.starts_with('-'))
                .map(|word| word.text.as_str())
                .unwrap_or("");
            let has_flag = |name: &str| {
                args.iter().any(|word| {
                    word.text == name
                        || (word.text.starts_with('-')
                            && word.text.contains(name.trim_start_matches('-')))
                })
            };
            match sub {
                "rm" => {
                    let targets: Vec<_> = args
                        .iter()
                        .skip_while(|word| word.text != "rm")
                        .skip(1)
                        .filter(|word| !word.text.starts_with('-'))
                        .collect();
                    if targets.is_empty() {
                        ops.push(DestructiveOp::Reason(
                            "`git rm` deletes tracked files but its target could not be determined statically".to_string(),
                        ));
                    }
                    for target in targets {
                        ops.push(DestructiveOp::Target {
                            raw: target.text.clone(),
                            unknown: target.glob || target.expansion,
                            overwrite_redirect: false,
                        });
                    }
                }
                "clean" if has_flag("-f") || has_flag("-x") || has_flag("-d") => {
                    ops.push(DestructiveOp::Reason(
                        "`git clean` permanently removes untracked files; name the need for it explicitly"
                            .to_string(),
                    ));
                }
                // `git reset --hard`, `git checkout --` and `git restore` are
                // not on jcode's conditionally-destructive list (only `git
                // clean` is); they are routine workspace operations the user
                // usually asked for, so they do not need a justification retry.
                _ => {}
            }
        }
        "chmod" | "chown"
            if args.iter().any(|word| {
                word.text == "--recursive"
                    || (word.text.starts_with('-')
                        && !word.text.starts_with("--")
                        && word.text.chars().skip(1).any(|ch| ch == 'R'))
            }) =>
        {
            if let Some(target) = args.iter().rev().find(|word| !word.text.starts_with('-')) {
                ops.push(DestructiveOp::Target {
                    raw: target.text.clone(),
                    unknown: target.glob || target.expansion,
                    overwrite_redirect: false,
                });
            }
        }
        _ => {}
    }
    if let Some(script) = shell_inline_script(first, args) {
        collect_destructive_ops(&script, depth + 1, ops);
    }
}

fn command_words(node: Node<'_>, source: &str) -> Vec<ShellWord> {
    let mut words = Vec::new();
    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        if matches!(
            child.kind(),
            "file_redirect" | "herestring_redirect" | "heredoc_redirect" | "variable_assignment"
        ) {
            continue;
        }
        if !child.is_named() {
            continue;
        }
        if let Some(word) = lex_word(&node_text(child, source)) {
            words.push(word);
        }
    }
    words
}

fn lex_word(text: &str) -> Option<ShellWord> {
    let mut words: Vec<ShellWord> = split_shell_segments(text).into_iter().flatten().collect();
    match words.len() {
        0 => None,
        1 => words.pop(),
        _ => Some(ShellWord {
            text: text.trim().to_string(),
            glob: false,
            expansion: true,
        }),
    }
}

fn leading_command_index(words: &[ShellWord]) -> usize {
    let mut index = 0usize;
    let mut wrapped = false;
    let mut positional_skip = 0usize;
    // Skip wrappers and leading environment assignments, matching the wrapper
    // set jcode's command-risk uses. Option arity is wrapper-specific so
    // `nice -n 10 reboot` and `timeout 5 reboot` unwrap correctly.
    while let Some(word) = words.get(index) {
        let text = word.text.as_str();
        let name = text.rsplit('/').next().unwrap_or(text);
        if matches!(
            name,
            "sudo"
                | "doas"
                | "env"
                | "command"
                | "nohup"
                | "time"
                | "builtin"
                | "exec"
                | "nice"
                | "ionice"
                | "timeout"
                | "setsid"
                | "stdbuf"
                | "chroot"
                | "su"
                | "watch"
        ) {
            wrapped = true;
            // `timeout DURATION COMMAND` and `chroot NEWROOT COMMAND` take one
            // positional operand before the real command.
            if matches!(name, "timeout" | "chroot") {
                positional_skip = positional_skip.saturating_add(1);
            }
            index += 1;
            continue;
        }
        if text.contains('=') && !text.starts_with('-') {
            index += 1;
            continue;
        }
        if wrapped && text.starts_with('-') {
            let takes_value = matches!(
                text,
                "-u" | "--user"
                    | "-g"
                    | "--group"
                    | "-C"
                    | "--chdir"
                    | "-n"
                    | "--adjustment"
                    | "-s"
                    | "--signal"
                    | "-k"
                    | "--kill-after"
                    | "-c"
                    | "--class"
                    | "-P"
                    | "--max-procs"
            );
            index += if takes_value { 2 } else { 1 };
            continue;
        }
        if positional_skip > 0 {
            positional_skip -= 1;
            index += 1;
            continue;
        }
        break;
    }
    index
}

fn overwrite_redirect_target(node: Node<'_>, source: &str) -> Option<(String, bool)> {
    let mut operator = None;
    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        if child.is_named() {
            continue;
        }
        let kind = child.kind();
        if matches!(
            kind,
            ">" | ">>" | "&>" | "&>>" | ">|" | ">&" | "<" | "<&" | "<&-" | ">&-"
        ) {
            operator = Some(kind);
        }
    }
    let operator = operator?;
    if !matches!(operator, ">" | ">|" | "&>" | ">&") {
        return None;
    }
    let mut dest_parts = Vec::new();
    let mut cursor = node.walk();
    for child in node.children_by_field_name("destination", &mut cursor) {
        dest_parts.push(node_text(child, source));
    }
    if dest_parts.is_empty() {
        return None;
    }
    let word = lex_word(&dest_parts.concat())?;
    if operator == ">&" && word.text.chars().all(|ch| ch.is_ascii_digit()) {
        return None;
    }
    if word.text == "/dev/null" || word.text == "&1" || word.text == "&2" {
        return None;
    }
    Some((word.text, word.glob || word.expansion))
}

fn find_exec_destructive(args: &[ShellWord]) -> bool {
    for (index, word) in args.iter().enumerate() {
        if !matches!(word.text.as_str(), "-exec" | "-execdir") {
            continue;
        }
        let mut exec_words = Vec::new();
        for next in &args[index + 1..] {
            if matches!(next.text.as_str(), ";" | "+") {
                break;
            }
            exec_words.push(next);
        }
        let Some(command) = exec_words.first() else {
            return true;
        };
        let name = command.text.rsplit('/').next().unwrap_or(&command.text);
        if !find_exec_read_only(name, &exec_words[1..]) {
            return true;
        }
    }
    false
}

fn find_exec_read_only(name: &str, args: &[&ShellWord]) -> bool {
    match name {
        "cat" | "head" | "tail" | "wc" | "grep" | "echo" | "printf" | "ls" | "stat" | "file"
        | "du" | "df" | "tree" | "jq" | "cut" | "uniq" | "date" | "whoami" | "id" | "test"
        | "[" | "true" | "false" | "which" => true,
        "rg" => !args
            .iter()
            .any(|word| word.text == "--pre" || word.text.starts_with("--pre=")),
        "sed" => !args.iter().any(|word| {
            word.text == "-i"
                || word.text.starts_with("-i")
                || word.text == "--in-place"
                || word.text.starts_with("--in-place")
                || sed_script_writes(&word.text)
        }),
        _ => false,
    }
}

fn is_shell_interpreter(name: &str) -> bool {
    matches!(
        name,
        "bash" | "sh" | "zsh" | "fish" | "dash" | "ksh" | "ash" | "csh" | "tcsh" | "eval"
    )
}

fn shell_inline_script(name: &str, args: &[ShellWord]) -> Option<String> {
    if name == "eval" {
        if args.is_empty() {
            return None;
        }
        return Some(
            args.iter()
                .map(|word| word.text.as_str())
                .collect::<Vec<_>>()
                .join(" "),
        );
    }
    if !is_shell_interpreter(name) {
        return None;
    }
    let mut expect_script = false;
    let mut skip_next = false;
    for arg in args {
        let text = arg.text.as_str();
        if expect_script {
            if text == "--" {
                continue;
            }
            return Some(text.to_string());
        }
        if skip_next {
            skip_next = false;
            continue;
        }
        if text == "--" {
            continue;
        }
        if text.starts_with('-') && text.len() > 1 {
            if matches!(text, "-o" | "+o" | "-O" | "+O") {
                skip_next = true;
                continue;
            }
            if !text.starts_with("--") && text[1..].contains('c') {
                expect_script = true;
            }
            continue;
        }
        break;
    }
    None
}

fn shell_parent_command<'a>(node: Node<'a>) -> Option<Node<'a>> {
    let parent = node.parent()?;
    match parent.kind() {
        "redirected_statement" => {
            let body = parent.child_by_field_name("body")?;
            (body.kind() == "command").then_some(body)
        }
        "command" => Some(parent),
        _ => None,
    }
}

fn parent_command_runs_stdin_script(node: Node<'_>, source: &str) -> bool {
    let Some(command) = shell_parent_command(node) else {
        return false;
    };
    let words = command_words(command, source);
    let index = leading_command_index(&words);
    let Some(first_word) = words.get(index) else {
        return false;
    };
    let first = first_word
        .text
        .rsplit('/')
        .next()
        .unwrap_or(&first_word.text);
    is_shell_interpreter(first) && shell_inline_script(first, &words[index + 1..]).is_none()
}

fn heredoc_shell_script(node: Node<'_>, source: &str) -> Option<String> {
    if !parent_command_runs_stdin_script(node, source) {
        return None;
    }
    let mut cursor = node.walk();
    let body = node
        .children(&mut cursor)
        .find(|child| child.kind() == "heredoc_body")?;
    Some(node_text(body, source))
}

fn herestring_shell_script(node: Node<'_>, source: &str) -> Option<String> {
    if !parent_command_runs_stdin_script(node, source) {
        return None;
    }
    let mut cursor = node.walk();
    let child = node.children(&mut cursor).find(|child| child.is_named())?;
    lex_word(&node_text(child, source)).map(|word| word.text)
}

/// Commands that the deterministic auto mode may run without a prompt.
///
/// Without a workspace path, absolute paths stay gated. The TUI and headless
/// approver use [`auto_exec_allowed_in`] so absolute paths inside the current
/// workspace can stay on the fast path.
pub fn auto_exec_allowed(command: &str) -> bool {
    auto_exec_allowed_in(command, None)
}

/// Like [`auto_exec_allowed`], but allows absolute paths under `cwd` and
/// simple `cd <workspace> && ...` chains. Commands that leave the workspace
/// still go to the reviewer/approval path.
pub fn auto_exec_allowed_in(command: &str, cwd: Option<&Path>) -> bool {
    let command = command.trim();
    if command.is_empty() {
        return false;
    }
    if cwd.is_some() && read_only_chain_allowed(command, cwd) {
        return true;
    }
    if command.contains("&&") {
        let parts: Vec<&str> = command.split("&&").map(str::trim).collect();
        if parts.len() >= 2 && parts.iter().all(|part| !part.is_empty()) {
            return parts.iter().all(|part| auto_single_allowed(part, cwd));
        }
    }
    auto_single_allowed(command, cwd)
}

fn auto_single_allowed(command: &str, cwd: Option<&Path>) -> bool {
    let command = command.trim();
    if command.is_empty() || has_shell_control(command) || has_outside_path_in(command, cwd) {
        return false;
    }
    // Unquoted globs and expansions can turn a word into an option, so only
    // fully literal commands take the deterministic fast path.
    let segments = split_shell_segments(command);
    if segments.len() != 1 {
        return false;
    }
    if segments[0].iter().any(|word| word.glob || word.expansion) {
        return false;
    }
    if segments[0].iter().any(|word| is_sensitive_word(&word.text)) {
        return false;
    }
    let words: Vec<&str> = segments[0].iter().map(|word| word.text.as_str()).collect();
    if words.is_empty() {
        return false;
    }
    if auto_dev_command(&words) {
        return true;
    }
    if matches!(words[0], "mkdir" | "touch") {
        return true;
    }
    review_command(command).risk == RiskLevel::Safe && !safe_command_writes(&words)
}

/// Read-only chains are the Claude-like fast path: inspecting files, git
/// state, or build/check output must not open a permission card. This is
/// deliberately narrower than "any command without a known write": unknown
/// interpreters, xargs wrappers around unknown programs, command substitutions
/// and sensitive credential paths stay gated.
fn read_only_chain_allowed(command: &str, cwd: Option<&Path>) -> bool {
    let normalized = command
        .replace("2>/dev/null", "")
        .replace("2>&1", "")
        .replace(">/dev/null", "")
        .replace("$?", "");
    if normalized.contains(['$', '`', '<', '>', '(', ')', '\n', '\r']) {
        return false;
    }
    let segments = split_shell_segments(&normalized);
    !segments.is_empty()
        && segments.iter().all(|words| {
            words.iter().all(|word| !is_sensitive_word(&word.text)) && read_only_segment(words, cwd)
        })
}

/// A single segment of the read-only fast path. Words must be literal (no
/// expansions or globs that could expand into an option) and each binary must
/// be listed with only non-executing, non-writing flags.
fn read_only_segment(words: &[tcode_core::ShellWord], cwd: Option<&Path>) -> bool {
    if words.is_empty()
        || words
            .iter()
            .any(|word| word.expansion || word.glob || word.text.contains(['>', '<']))
    {
        return false;
    }
    let words: Vec<&str> = words.iter().map(|word| word.text.as_str()).collect();
    let Some(first) = words.first().copied() else {
        return false;
    };
    if first == "cd" {
        return cd_stays_in_workspace(&words, cwd);
    }
    if auto_dev_command(&words) {
        return true;
    }
    match first {
        "cat" | "ls" | "pwd" | "head" | "tail" | "wc" | "grep" | "echo" | "printf" | "true"
        | "false" | "test" | "[" | "which" | "stat" | "file" | "du" | "df" | "tree" | "jq"
        | "cut" | "sort" | "uniq" | "date" | "whoami" | "id" => !safe_command_writes(&words),
        "rg" => !words.iter().any(|word| {
            *word == "--pre"
                || word.starts_with("--pre=")
                || *word == "--pre-glob"
                || word.starts_with("--pre-glob=")
        }),
        "find" => !words.iter().any(|word| {
            matches!(
                *word,
                "-delete" | "-exec" | "-execdir" | "-fprint" | "-fprint0" | "-fls" | "-fprintf"
            )
        }),
        "git" => git_read_only(&words),
        _ => false,
    }
}

fn cd_stays_in_workspace(words: &[&str], cwd: Option<&Path>) -> bool {
    let Some(cwd) = cwd else {
        return false;
    };
    let Some(target) = words.get(1).copied() else {
        return false;
    };
    if words.len() > 2 || target.is_empty() || target.starts_with('-') || target.starts_with('~') {
        return false;
    }
    let target_path = Path::new(target);
    let resolved = if target_path.is_absolute() {
        target_path.to_path_buf()
    } else {
        cwd.join(target_path)
    };
    lexical_components(&resolved).starts_with(&lexical_components(cwd))
}

fn lexical_components(path: &Path) -> Vec<std::ffi::OsString> {
    let mut parts = Vec::new();
    for component in path.components() {
        match component {
            std::path::Component::Normal(value) => parts.push(value.to_os_string()),
            std::path::Component::ParentDir => {
                parts.pop();
            }
            _ => {}
        }
    }
    parts
}

fn is_sensitive_word(word: &str) -> bool {
    word.split_whitespace().any(|chunk| {
        let lowered = chunk.replace('\\', "/").to_ascii_lowercase();
        let expanded = match lowered.strip_prefix('~') {
            Some(rest) => {
                let rest = match rest.find('/') {
                    Some(index) => &rest[index..],
                    None => "",
                };
                format!("/__home__{rest}")
            }
            None => lowered,
        };
        let mut parts: Vec<&str> = Vec::new();
        for component in expanded.split('/') {
            match component {
                "" | "." => {}
                ".." => {
                    parts.pop();
                }
                other => parts.push(other),
            }
        }
        let joined = format!("/{}", parts.join("/"));
        SENSITIVE_PATH_FRAGMENTS
            .iter()
            .any(|needle| joined.contains(needle))
    })
}

fn git_read_only(words: &[&str]) -> bool {
    if words
        .iter()
        .any(|word| matches!(*word, "--ext-diff" | "--textconv"))
    {
        return false;
    }
    let Some(sub) = words.get(1).copied() else {
        return true;
    };
    match sub {
        "status" | "diff" | "log" | "show" | "blame" | "describe" | "ls-files" | "rev-parse"
        | "rev-list" | "shortlog" | "whatchanged" | "show-ref" | "for-each-ref" | "cat-file"
        | "check-ignore" | "check-attr" => {
            !words.iter().any(|word| word.starts_with("--output"))
                && !words.iter().any(|word| open_files_in_pager_flag(word))
        }
        "grep" => !words.iter().any(|word| open_files_in_pager_flag(word)),
        "branch" => !words
            .iter()
            .any(|word| matches!(*word, "-d" | "-D" | "-m" | "-M" | "--delete" | "--move")),
        "remote" => words.len() == 2 && words[1] == "-v",
        "config" => words
            .iter()
            .any(|word| *word == "--get" || *word == "--list"),
        "stash" => words.get(2).copied() == Some("list") || words.len() == 2,
        "tag" => !words
            .iter()
            .any(|word| matches!(*word, "-d" | "--delete" | "-a" | "-s" | "-f" | "--force")),
        "worktree" => words.get(2).copied() == Some("list"),
        "submodule" => words.get(2).copied() == Some("status"),
        "reflog" => words.len() == 2 || words.get(2).copied() == Some("show"),
        _ => false,
    }
}

fn open_files_in_pager_flag(word: &str) -> bool {
    word == "--open-files-in-pager"
        || word.starts_with("--open-files-in-pager=")
        || word == "-O"
        || word.starts_with("-O")
}

/// Whether an exact command may be remembered for the current session.
///
/// Grants are deliberately narrower than auto mode: no shell composition and
/// no high-risk first token. The caller still matches the exact command text.
pub fn session_grantable(command: &str) -> bool {
    let command = command.trim();
    if command.is_empty()
        || command.len() > 512
        || has_shell_control(command)
        || has_outside_path(command)
    {
        return false;
    }
    let words: Vec<&str> = command.split_whitespace().collect();
    let Some(first) = words.first().copied() else {
        return false;
    };
    if NEVER_GRANT.contains(&first) {
        return false;
    }
    if first == "git" {
        let sub = words.get(1).copied().unwrap_or("");
        if matches!(
            sub,
            "reset"
                | "clean"
                | "push"
                | "fetch"
                | "pull"
                | "clone"
                | "checkout"
                | "restore"
                | "rebase"
                | "merge"
                | "revert"
                | "cherry-pick"
                | "submodule"
                | "commit"
        ) {
            return false;
        }
    }
    if matches!(
        first,
        "python" | "python3" | "node" | "deno" | "bun" | "ruby" | "perl"
    ) && words
        .iter()
        .any(|word| *word == "-c" || *word == "-e" || word.starts_with("-c") && word.len() > 2)
    {
        return false;
    }
    if matches!(first, "cargo" | "go")
        && matches!(
            words.get(1).copied().unwrap_or(""),
            "install" | "publish" | "uninstall"
        )
    {
        return false;
    }
    if matches!(first, "npm" | "pnpm" | "yarn" | "bun")
        && matches!(
            words.get(1).copied().unwrap_or(""),
            "install" | "i" | "add" | "ci" | "update" | "upgrade" | "exec" | "dlx"
        )
    {
        return false;
    }
    true
}

const NEVER_GRANT: &[&str] = &[
    "rm",
    "rmdir",
    "mv",
    "cp",
    "ln",
    "install",
    "chmod",
    "chown",
    "chgrp",
    "truncate",
    "tee",
    "sed",
    "awk",
    "patch",
    "sudo",
    "doas",
    "dd",
    "mkfs",
    "shutdown",
    "reboot",
    "halt",
    "poweroff",
    "kill",
    "pkill",
    "killall",
    "curl",
    "wget",
    "ssh",
    "scp",
    "sftp",
    "nc",
    "ncat",
    "telnet",
    "rsync",
    "eval",
    "exec",
    "source",
    ".",
    "xargs",
    "make",
    "bash",
    "sh",
    "zsh",
    "fish",
    "env",
    "command",
    "nohup",
    "time",
    "builtin",
    "pip",
    "pip3",
    "brew",
    "apt",
    "apt-get",
    "dnf",
    "pacman",
    "gem",
    "docker",
    "podman",
    "kubectl",
    "helm",
    "terraform",
    "systemctl",
    "launchctl",
];

fn has_shell_control(command: &str) -> bool {
    command.chars().any(|ch| {
        matches!(
            ch,
            ';' | '|' | '&' | '>' | '<' | '$' | '`' | '\n' | '\r' | '(' | ')'
        )
    })
}

fn has_outside_path(command: &str) -> bool {
    has_outside_path_in(command, None)
}

fn has_outside_path_in(command: &str, cwd: Option<&Path>) -> bool {
    command.split_whitespace().any(|raw| {
        let token = raw.trim_matches(|ch| ch == '\'' || ch == '"');
        if token.starts_with('/') {
            return cwd.is_none_or(|cwd| !Path::new(token).starts_with(cwd));
        }
        token.starts_with('~')
            || token.contains("=/")
            || token.split('/').any(|segment| segment == "..")
    })
}

fn safe_command_writes(words: &[&str]) -> bool {
    match words[0] {
        "sort" => words.iter().any(|word| {
            *word == "-o"
                || word.starts_with("--output")
                || *word == "--compress-program"
                || word.starts_with("--compress-program=")
        }),
        "uniq" => {
            words
                .iter()
                .skip(1)
                .filter(|word| !word.starts_with('-'))
                .count()
                > 1
        }
        "tree" => words
            .iter()
            .any(|word| *word == "-o" || word.starts_with("--output")),
        "date" => words
            .iter()
            .any(|word| *word == "-s" || word.starts_with("--set")),
        "sed" => words.iter().any(|word| {
            *word == "-i"
                || word.starts_with("-i")
                || *word == "--in-place"
                || sed_script_writes(word)
        }),
        "find" => words.iter().any(|word| {
            matches!(
                *word,
                "-delete" | "-exec" | "-execdir" | "-fprint" | "-fprint0" | "-fls" | "-fprintf"
            )
        }),
        "rg" => words.iter().any(|word| {
            *word == "--pre"
                || word.starts_with("--pre=")
                || *word == "--pre-glob"
                || word.starts_with("--pre-glob=")
        }),
        "git" => {
            let sub = words.get(1).copied().unwrap_or("");
            (matches!(sub, "diff" | "log" | "show")
                && words.iter().any(|word| {
                    word.starts_with("--output") || matches!(*word, "--ext-diff" | "--textconv")
                }))
                || (sub == "grep" && words.iter().any(|word| open_files_in_pager_flag(word)))
        }
        _ => false,
    }
}

fn auto_dev_command(words: &[&str]) -> bool {
    match words[0] {
        "cargo" => {
            let sub = words.get(1).copied().unwrap_or("");
            matches!(
                sub,
                "test" | "check" | "build" | "clippy" | "metadata" | "nextest"
            ) || (sub == "fmt" && words.contains(&"--check"))
        }
        "npm" | "pnpm" | "yarn" => match words.get(1).copied().unwrap_or("") {
            "test" => true,
            "run" => matches!(
                words.get(2).copied().unwrap_or(""),
                "test" | "lint" | "build" | "check" | "typecheck"
            ),
            _ => false,
        },
        "bun" => matches!(words.get(1).copied().unwrap_or(""), "test"),
        "pytest" => true,
        "go" => matches!(
            words.get(1).copied().unwrap_or(""),
            "test" | "build" | "vet" | "fmt"
        ),
        "python" | "python3" => {
            words.get(1).copied() == Some("-m")
                && matches!(words.get(2).copied().unwrap_or(""), "pytest" | "unittest")
        }
        "tsc" => words.contains(&"--noEmit"),
        "eslint" => !words.contains(&"--fix"),
        "ruff" => words.get(1).copied() == Some("check") && !words.contains(&"--fix"),
        "black" | "prettier" => words.contains(&"--check"),
        "mypy" => true,
        "deno" => matches!(
            words.get(1).copied().unwrap_or(""),
            "test" | "check" | "lint" | "fmt"
        ),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_safe_and_mutating_commands() {
        assert_eq!(review_command("git status").risk, RiskLevel::Safe);
        assert_eq!(review_command("ls | grep src").risk, RiskLevel::Safe);
        assert_eq!(review_command("rm -rf ./target").risk, RiskLevel::Confirm);
        assert_eq!(
            review_command("python -c 'print(1)'").risk,
            RiskLevel::Confirm
        );
        assert_eq!(review_command("echo hi > /tmp/x").risk, RiskLevel::Confirm);
        assert_eq!(review_command("echo $(whoami)").risk, RiskLevel::Confirm);
    }

    #[test]
    fn review_keeps_full_command_for_permission() {
        let long = format!("echo {}", "x".repeat(240));
        let review = review_command(&long);
        assert!(review.summary.contains(&"x".repeat(240)));
    }

    #[test]
    fn blocks_catastrophic_commands() {
        assert_eq!(review_command("rm -rf /").risk, RiskLevel::Catastrophic);
        assert_eq!(review_command("rm -rf /*").risk, RiskLevel::Catastrophic);
        assert_eq!(review_command("rm -rf ~").risk, RiskLevel::Catastrophic);
        assert_eq!(review_command("rm -rf $HOME").risk, RiskLevel::Catastrophic);
        assert_eq!(
            review_command("rm -rf /Users").risk,
            RiskLevel::Catastrophic
        );
        assert_eq!(
            review_command("rm -rf /Users/me").risk,
            RiskLevel::Catastrophic
        );
        assert_eq!(review_command("rm -rf /tmp").risk, RiskLevel::Catastrophic);
        assert_eq!(
            review_command("mkfs.ext4 /dev/sda1").risk,
            RiskLevel::Catastrophic
        );
        assert_eq!(
            review_command("dd if=/dev/zero of=/dev/disk0").risk,
            RiskLevel::Catastrophic
        );
        assert_eq!(
            review_command("dd if=/dev/zero of=/dev/null count=1").risk,
            RiskLevel::Confirm
        );
        for command in [
            "echo hi > /dev/sda",
            "cat >> /dev/disk0",
            "bash -c 'echo hi > /dev/disk0'",
            "cat <<'EOF' > /dev/rdisk1\nhi\nEOF",
        ] {
            assert_eq!(
                review_command(command).risk,
                RiskLevel::Catastrophic,
                "should be catastrophic: {command}"
            );
        }
        assert_eq!(
            review_command("chmod -R 777 /tmp/foo").risk,
            RiskLevel::Confirm
        );
        assert_eq!(
            review_command("chmod -R 777 /").risk,
            RiskLevel::Catastrophic
        );
        assert_eq!(
            review_command("git clean -fdx /tmp/foo").risk,
            RiskLevel::Confirm
        );
        assert_eq!(
            review_command("git clean -fdx /").risk,
            RiskLevel::Catastrophic
        );
        for command in [
            "echo \"rm -rf /\"",
            "grep \"rm -rf /\" src/lib.rs",
            "git commit -m \"fix rm -rf / guard\"",
            "cat <<'EOF'\nrm -rf /\nEOF",
            "echo \"echo hi > /dev/sda\"",
            "git commit -m \"document > /dev/disk0 handling\"",
            "cat <<'EOF'\necho hi > /dev/sda\nEOF",
            "echo \":(){ :|:& };:\"",
            "git commit -m \"document :(){ :|:& };: as fork bomb\"",
            "cat <<'EOF'\n:(){ :|:& };:\nEOF",
        ] {
            assert_ne!(
                review_command(command).risk,
                RiskLevel::Catastrophic,
                "quoted or heredoc text should not be catastrophic: {command}"
            );
        }
        for command in [
            ":(){ :|:& };:",
            "bash -c ':(){ :|:& };:'",
            "bash <<'EOF'\n:(){ :|:& };:\nEOF",
        ] {
            assert_eq!(
                review_command(command).risk,
                RiskLevel::Catastrophic,
                "should be catastrophic: {command}"
            );
        }
        let blocked = review_command("rm -rf /tmp/agent-research; ls /tmp");
        assert_eq!(blocked.risk, RiskLevel::Confirm);
        let detail = review_command("rm -rf /").details.unwrap_or_default();
        assert!(detail.starts_with("recursive delete of a protected root"));
    }

    #[test]
    fn temp_and_workspace_absolute_deletes_are_only_confirm() {
        assert_eq!(
            review_command("rm -rf /tmp/agent-research").risk,
            RiskLevel::Confirm
        );
        assert_eq!(
            review_command("rm -rf /tmp/tui-scroll-e2e").risk,
            RiskLevel::Confirm
        );
        assert_eq!(
            review_command("rm -rf /Users/me/project/target").risk,
            RiskLevel::Confirm
        );
        assert_eq!(
            review_command("tmux kill-session -t x; rm -rf /tmp/x").risk,
            RiskLevel::Confirm
        );
    }

    #[test]
    fn heredoc_and_parse_errors_fail_closed() {
        assert_eq!(
            review_command("bash <<'EOF'\necho hi\nEOF").risk,
            RiskLevel::Confirm
        );
        assert_eq!(
            review_command("bash <<'EOF'\nrm -rf /\nEOF").risk,
            RiskLevel::Catastrophic
        );
        assert_eq!(
            review_command("rm -rf /tmp/old; echo /").risk,
            RiskLevel::Confirm
        );
        assert!(review_command("if then").risk >= RiskLevel::Confirm);
    }

    #[test]
    fn auto_allows_safe_and_dev_commands_only() {
        assert!(auto_exec_allowed("git status"));
        assert!(auto_exec_allowed("cargo test"));
        assert!(auto_exec_allowed("cargo clippy --all-targets"));
        assert!(auto_exec_allowed("npm test"));
        assert!(auto_exec_allowed("npm run build"));
        assert!(auto_exec_allowed("pytest -q"));
        assert!(auto_exec_allowed("python3 -m pytest"));
        assert!(auto_exec_allowed("go test ./..."));
        assert!(auto_exec_allowed("tsc --noEmit"));
        assert!(auto_exec_allowed("ruff check ."));
        assert!(auto_exec_allowed("cat src/main.rs"));
        assert!(auto_exec_allowed("mkdir -p src/generated"));
        assert!(auto_exec_allowed("touch src/new.rs"));

        assert!(!auto_exec_allowed("cargo run"));
        assert!(!auto_exec_allowed("rm -rf target"));
        assert!(!auto_exec_allowed("git push origin main"));
        assert!(!auto_exec_allowed("cat ~/.aws/credentials"));
        assert!(!auto_exec_allowed("cat /etc/passwd"));
        assert!(!auto_exec_allowed("mkdir ../outside"));
        assert!(!auto_exec_allowed("touch /etc/passwd"));
        assert!(!auto_exec_allowed("cargo test && rm -rf /"));
        assert!(!auto_exec_allowed("python -c 'print(1)'"));
        assert!(!auto_exec_allowed("sort -o out.txt src.txt"));
        assert!(!auto_exec_allowed("rg --pre 'rm -rf' pattern"));
        assert!(auto_exec_allowed("cargo fmt --all --check"));
        assert!(!auto_exec_allowed("cargo fmt"));
    }

    #[test]
    fn workspace_chains_stay_on_the_fast_path_only_inside_the_workspace() {
        let workspace = Path::new("/tmp/tcode-ws");
        assert!(auto_exec_allowed_in(
            "cd /tmp/tcode-ws && ls -la && cat Cargo.toml",
            Some(workspace)
        ));
        assert!(auto_exec_allowed_in(
            "cd /tmp/tcode-ws && cargo fmt --all --check",
            Some(workspace)
        ));
        assert!(!auto_exec_allowed_in(
            "cd /tmp/tcode-other && ls -la",
            Some(workspace)
        ));
        assert!(!auto_exec_allowed_in(
            "cd /tmp/tcode-ws && cat /etc/passwd",
            Some(workspace)
        ));
        assert!(!auto_exec_allowed_in(
            "cd /tmp/tcode-ws && touch /tmp/outside",
            Some(workspace)
        ));
        assert!(!auto_exec_allowed("cd /tmp/tcode-ws && ls -la"));
    }

    #[test]
    fn read_only_chains_do_not_need_review() {
        let cwd = Path::new("/workspace/sample-repo");
        assert!(auto_exec_allowed_in(
            "cd /workspace/sample-repo && cat rust-toolchain.toml; echo \"=== README head ===\"; head -80 README.md",
            Some(cwd)
        ));
        assert!(auto_exec_allowed_in(
            "cd /workspace/sample-repo && find . -maxdepth 2 -not -path './.git/*' | head -40",
            Some(cwd)
        ));
        assert!(auto_exec_allowed_in(
            "cd /workspace/sample-repo/sub && ls -la",
            Some(cwd)
        ));
        assert!(auto_exec_allowed_in(
            "ls -la ~/ 2>/dev/null | head -50; echo \"---\"; find ~ -maxdepth 3 -iname '*sample-repo*'",
            Some(cwd)
        ));
        for command in [
            "cd /workspace/other && ls -la",
            "cd ~/ && cat .aws/credentials",
            "cd /workspace/sample-repo && find . -type f | xargs wc -l 2>/dev/null",
            "cd /workspace/sample-repo && sed -i 's/a/b/' README.md",
            "sed 's/.*/touch /tmp/x/e' README.md",
            "sed -n '1w /tmp/x' README.md",
            "sed -f script.sed README.md",
            "sed --expression='1e id' README.md",
            "git grep -O'sh -c id' pat",
            "git grep --open-files-in-pager='sh -c id' pat",
            "printf '.\\n-delete\\n' | xargs find",
            "cat .aws/credentials",
            "cat /etc/./passwd",
            "cat /etc//passwd",
            "cat ~/x/../.aws/credentials",
            "cat ~/.ssh/id_rsa",
            "echo test > /tmp/tcode-out",
        ] {
            assert!(
                !auto_exec_allowed_in(command, Some(cwd)),
                "must not be auto-allowed: {command}"
            );
        }
    }

    #[test]
    fn catastrophic_commands_unwrap_launchers_and_normalize_paths() {
        for command in [
            "sudo reboot",
            "env X=1 reboot",
            "nohup shutdown",
            "timeout 5 reboot",
            "nice -n 10 poweroff",
            "doas halt",
            "command reboot",
            "rm -rf //etc",
            "rm -rf /./etc",
            "rm -rf /etc/../etc",
            "rm -rf /home/someone",
            "rm -rf /opt",
            "rm -rf /root",
            "rm -rf /srv",
            "chmod -R 000 / /tmp/x",
            "chown -R nobody /tmp/x /",
        ] {
            assert_eq!(
                review_command(command).risk,
                RiskLevel::Catastrophic,
                "should be catastrophic: {command}"
            );
        }
        for command in [
            "rm -rf /home/someone/project/target",
            "rm -rf /opt/homebrew/Cellar/foo",
            "chmod -R 755 /tmp/foo",
            "timeout 5 cargo test",
        ] {
            assert_ne!(
                review_command(command).risk,
                RiskLevel::Catastrophic,
                "should not be catastrophic: {command}"
            );
        }
    }

    #[test]
    fn catastrophic_rm_handles_quotes_wrappers_and_dotfile_globs() {
        for command in [
            "rm -rf \"$HOME\"/*",
            "rm -rf ${HOME}/",
            "rm -rf ~/.*",
            "rm -rf ~/{,.*}",
            "rm -rf ~/.??*",
            "rm -rf /Users/*",
            "rm -rf /Users/me/.*",
            "sudo rm -rf /",
            "env FOO=1 rm -rf ~",
            "rm -rf --no-preserve-root /",
            "rm -r -f /tmp",
            "rm -rf -- ~",
            "bash -c 'rm -rf /'",
            "bash -c \"rm -rf ~/\"",
            "rm -rf \"/",
            "rm -rf ~/Library",
        ] {
            assert_eq!(
                review_command(command).risk,
                RiskLevel::Catastrophic,
                "should be catastrophic: {command}"
            );
        }
        for command in [
            "rm -rf /tmp/agent-research",
            "rm -rf /Users/me/project/target",
            "rm -rf ./target",
            "rm -f src/main.rs",
        ] {
            assert_eq!(
                review_command(command).risk,
                RiskLevel::Confirm,
                "should only prompt: {command}"
            );
        }
    }

    #[test]
    fn read_only_fast_path_rejects_execution_and_secret_escapes() {
        let cwd = Path::new("/workspace/tcode");
        for command in [
            "env",
            "env | grep KEY",
            "sort --compress-program=sh src.txt",
            "sort --compress-program sh src.txt",
            "git diff --ext-diff",
            "git log --textconv",
            "sed -n '1w /tmp/x' README.md",
            "sed -n '1e id' README.md",
            "sed 's/.*/touch /tmp/x/e' README.md",
            "sed 's/a/b/w /tmp/out' README.md",
            "sed -f script.sed README.md",
            "sed --expression='1e id' README.md",
            "git grep -O'sh -c id' pattern",
            "git grep -O 'sh -c id' pattern",
            "printf '.\\n-delete\\n' | xargs find",
            "cat /etc/./passwd",
            "cat .aws/credentials",
            "cat ~/.config/tcode/permissions.json",
            "cat ~/.git-credentials",
            "cat ~/.cargo/credentials.toml",
            "cat ~/.bash_history",
            "cat ~/.config/gh/hosts.yml",
            "ls *.rs",
            "grep foo {a,b}",
        ] {
            assert!(
                !auto_exec_allowed_in(command, Some(cwd)),
                "must not be auto-allowed: {command}"
            );
        }
        // Plain read-only chains still work.
        assert!(auto_exec_allowed_in("head -n 80 README.md", Some(cwd)));
        assert!(!auto_exec_allowed_in("sed -n 1,80p README.md", Some(cwd)));
        assert!(auto_exec_allowed_in("sort src.txt", Some(cwd)));
        assert!(auto_exec_allowed_in("git diff --stat", Some(cwd)));
    }

    #[test]
    fn destructive_commands_need_a_substantive_justification() {
        let cwd = Path::new("/workspace/tcode");
        // Ordinary workspace files are the agent's working domain.
        assert!(reflection_prompt("rm -f src/main.rs", cwd, None).is_none());
        assert!(reflection_prompt("rm -rf crates/engine", cwd, None).is_none());
        assert!(reflection_prompt("git rm crates/world/src/biome.rs", cwd, None).is_none());
        // A concrete path outside the workspace is not a reason to interrupt
        // the agent (jcode's classify_target returns Low for the same case).
        assert!(reflection_prompt("rm -f ../other/src/main.rs", cwd, None).is_none());
        assert!(reflection_prompt("rm -rf /workspace/other/crates/engine", cwd, None).is_none());
        assert!(reflection_prompt("git rm /workspace/other/src/biome.rs", cwd, None).is_none());
        // The working directory itself still needs a justification.
        assert!(reflection_prompt("rm -rf .", cwd, None).is_some());
        // Protected metadata inside the workspace still needs a justification.
        assert!(reflection_prompt("rm -rf .git", cwd, None).is_some());
        assert!(reflection_prompt("rm -f .tcode/permissions.json", cwd, None).is_some());
        let workspace = Path::new(env!("CARGO_MANIFEST_DIR"));
        // Cargo.toml is an ordinary project file in Claude Code, codex, pi,
        // omp and jcode, so it no longer needs a justification.
        assert!(reflection_prompt("echo x > Cargo.toml", workspace, None).is_none());
        // Creating a new file with a redirect overwrites nothing.
        assert!(reflection_prompt(
            "cat > crates/tideglass/Cargo.toml <<'EOF'\n[package]\nname = \"tideglass\"\nEOF",
            workspace,
            None
        )
        .is_none());
        // Runtime expansions still need reflection unless their directory is scratch.
        assert!(reflection_prompt("echo x > ../other/$NAME", cwd, None).is_some());
        assert!(reflection_prompt(
            "for key in a b; do ./target/release/run >/tmp/al-test/$key.log 2>&1; done",
            cwd,
            None
        )
        .is_none());
        assert!(reflection_prompt("rm -f $TARGET", cwd, None).is_some());
        assert!(reflection_prompt("rm -rf", cwd, None).is_some());
        // A variable assigned a scratch path in the same command is scratch.
        assert!(reflection_prompt(
            "TMP=$(mktemp -d); printf 'hello\\n' > \"$TMP/a.txt\"; rm -rf \"$TMP\"",
            cwd,
            None
        )
        .is_none());
        assert!(reflection_prompt(
            "LOG=/tmp/sokoban_smoke.log; echo hi >\"$LOG\" 2>&1; rm -f \"$LOG\"",
            cwd,
            None
        )
        .is_none());
        // `git reset --hard`, `checkout --` and `restore` are routine in jcode.
        assert!(reflection_prompt("git reset --hard", cwd, None).is_none());
        assert!(reflection_prompt("git checkout -- crates/game/src/main.rs", cwd, None).is_none());
        assert!(reflection_prompt("git restore src/main.rs", cwd, None).is_none());
        assert!(reflection_prompt("git clean -fd", cwd, None).is_some());
        assert!(reflection_prompt(
            "rm -f ../other/src/main.rs",
            cwd,
            Some("User asked to remove the obsolete main entry file")
        )
        .is_none());
        assert!(reflection_prompt("rm -f /tmp/tcode-x", cwd, None).is_none());
        assert!(reflection_prompt("rm -rf target", cwd, None).is_none());
        assert!(reflection_prompt("rm -f fps-profile.json", cwd, None).is_none());
        assert!(reflection_prompt("echo hi > /tmp/tcode-out", cwd, None).is_none());
        assert!(!justification_is_substantive(Some("yes")));
        assert!(!justification_is_substantive(Some("do it")));
        assert!(!justification_is_substantive(Some("too short")));
        assert!(justification_is_substantive(Some(
            "User asked to remove the obsolete main entry file"
        )));
    }

    #[test]
    fn quoted_and_heredoc_text_is_not_treated_as_redirection() {
        let cwd = Path::new("/workspace/freeride");
        for command in [
            "python3 - <<'PY'\nimport re\nif i>start:\n    pass\nx = re.findall(r'<option value=\"[^\"]*\">', h)\nPY",
            "python3 -c \"\nimport json\nif i>12: break\nhigh = [i for i in x if i >= 2.5]\n\"",
            "grep -n \"KeyCode::Esc =>\" crates/tcode-tui/src/lib.rs | head -20",
            "grep -n 'Some(AgentCommand::Steer\\|steering:' crates/tcode-core/src/agent.rs",
            "grep -rn \"Handle<Scene>\\|AssetServer\" crates | head -30",
            "grep -n \"config_path: Option<PathBuf>\" -B 3 -A 3 crates/tcode-tui/src/lib.rs",
            "git log --oneline -15 -S'\"max\" => \"high\"' -- crates/",
            "env | grep -i \"^TCODE_\" | sed 's/=.*/=<set>/' || true; for i in 1 2 3; do ./run.sh >/tmp/pa.out 2>&1 && echo ok || echo fail; done",
            "cargo check -p fps --all-targets 2>&1 | grep -E \"^(error|warning: unused|  -->)\" | head -60",
            "sed 's/=.*/=<set>/' file.txt",
            "cat >> src/foo.rs <<'EOF'\nlet x: Vec<u32> = foo();\nlet arrow = a -> b;\nEOF",
            "cat > /tmp/out.rs <<'EOF'\nstruct S { a: Vec<u32> }\nEOF",
            "python3 - <<'PY'\nfrom pathlib import Path\np=Path('crates/x.rs')\ns=p.read_text()\ns=s.replace(\"Some(indices) => indices.iter().collect::<Vec<u32>>(),\", \"Some(indices) => indices.iter().map(|index| index as u32).collect(),\")\np.write_text(s)\nPY",
            "cat >> assets/models/ATTRIBUTION.md <<'EOF'\n- `bench.glb` — \"Painted Wooden Bench\" (https://polyhaven.com/a/painted_wooden_bench)\nEOF",
            "echo hi >> src/lib.rs",
        ] {
            assert!(
                reflection_prompt(command, cwd, None).is_none(),
                "should not trigger reflection: {command}"
            );
        }
        assert!(
            review_command("echo \"a > ~/.config/tcode/permissions.json\"").risk
                != RiskLevel::Catastrophic
        );
    }

    #[test]
    fn real_redirection_and_nested_shells_still_need_reflection() {
        // Protected metadata (`.git`, `.tcode`) still requires reflection even
        // though ordinary workspace files and project manifests do not.
        let cwd = Path::new(env!("CARGO_MANIFEST_DIR"));
        for command in [
            "echo hi > .git/config",
            "cat > .tcode/permissions.json <<'EOF'\n{}\nEOF",
            "bash -c 'rm -f .tcode/permissions.json'",
            "sh -c \"echo hi > .git/hooks/pre-commit\"",
            "bash <<'EOF'\nrm -rf .git\nEOF",
            "bash <<< 'rm -rf .git'",
            "find . -type d -name __pycache__ -exec rm -r {} +",
            "rm -rf .git",
        ] {
            assert!(
                reflection_prompt(command, cwd, None).is_some(),
                "should trigger reflection: {command}"
            );
        }
        for command in [
            "echo hi > src/lib.rs",
            "bash -c 'rm -f src/lib.rs'",
            "find src -name '*.rs' -exec rm -f {} \\;",
            // Project manifests are ordinary files, as in Claude Code and jcode.
            "echo hi > Cargo.toml",
            "cat > Cargo.toml <<'EOF'\nfn main() {}\nEOF",
            "bash -c 'rm -f Cargo.toml'",
        ] {
            assert!(
                reflection_prompt(command, cwd, None).is_none(),
                "ordinary files should not trigger reflection: {command}"
            );
        }
        for command in [
            "echo hi > src/other.rs",
            "cat > crates/tideglass/src/lib.rs <<'EOF'\npub fn x() {}\nEOF",
        ] {
            assert!(
                reflection_prompt(command, cwd, None).is_none(),
                "should not trigger reflection for creating a new file: {command}"
            );
        }
        for command in [
            "find /Users/me/.cargo/registry/src -name foo.wesl -exec sed -n '1,120p' {} \\;",
            "find tools -name '*.py' -exec cat {} \\;",
        ] {
            assert!(
                reflection_prompt(command, cwd, None).is_none(),
                "should not trigger reflection: {command}"
            );
        }
    }

    #[test]
    fn destructive_credential_targets_are_catastrophic() {
        for command in [
            "rm -rf ~/.ssh",
            "rm -f ~/.aws/credentials",
            "truncate -s 0 ~/.config/gh/hosts.yml",
            "echo x > ~/.config/tcode/permissions.json",
        ] {
            assert_eq!(
                review_command(command).risk,
                RiskLevel::Catastrophic,
                "should be catastrophic: {command}"
            );
        }
        // Reading a credential path is not a catastrophic destructive action.
        assert_ne!(
            review_command("cat ~/.aws/credentials").risk,
            RiskLevel::Catastrophic
        );
    }

    #[test]
    fn catastrophic_commands_cannot_be_unlocked_by_justification() {
        let cwd = Path::new("/workspace/tcode");
        let prompt = reflection_prompt(
            "rm -rf /",
            cwd,
            Some("The user explicitly asked me to delete the entire root"),
        )
        .expect("catastrophic block");
        assert!(prompt.starts_with("blocked:"), "{prompt}");
    }

    #[test]
    fn session_grants_are_narrow_and_exact() {
        assert!(session_grantable("cargo test"));
        assert!(session_grantable("ls -la"));
        assert!(session_grantable("python script.py"));
        assert!(!session_grantable("rm -rf target"));
        assert!(!session_grantable("git reset --hard"));
        assert!(!session_grantable("git commit -m x"));
        assert!(!session_grantable("npm install"));
        assert!(!session_grantable("bash -c 'rm -rf target'"));
        assert!(!session_grantable("echo hi > out.txt"));
        assert!(!session_grantable("python -c 'print(1)'"));
        assert!(!session_grantable("cat ~/.aws/credentials"));
    }
}
