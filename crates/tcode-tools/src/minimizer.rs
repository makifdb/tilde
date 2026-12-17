//! Per-command output minimization for `bash` results.
//!
//! The minimizer removes terminal control noise and command-specific chatter
//! (compiler progress, passing test names, git hints) while preserving errors,
//! warnings, failures and summaries. The raw output stays available through
//! the tool's `full` blob handle when anything was removed.

use regex::Regex;
use std::sync::LazyLock;

static ANSI: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\x1b\[[0-9;?]*[ -/]*[@-~]").expect("ansi regex"));
static CARGO_PROGRESS: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)^\s*(Compiling|Checking|Fresh|Blocking|Downloading|Downloaded|Updating|Adding|Locking|Documenting|Finished)\b")
        .expect("cargo progress regex")
});
static CARGO_TEST_PASS: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^test .+ \.\.\. ok$").expect("cargo test regex"));
static PYTEST_PROGRESS: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[.FEsxX]+(\s+\[\s*\d+%\])?$").expect("pytest regex"));
static GO_PASS: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^ok\s+\S+\s+").expect("go test regex"));

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MinimizedOutput {
    pub stdout: String,
    pub stderr: String,
    pub original_bytes: usize,
    pub minimized_bytes: usize,
    pub rule: Option<&'static str>,
}

/// Savings needed before attaching the minimization note and full-output blob;
/// smaller wins would be outweighed by the extra trailer text.
pub const MIN_SPILL_SAVINGS_BYTES: usize = 192;

impl MinimizedOutput {
    pub fn saved_bytes(&self) -> usize {
        self.original_bytes.saturating_sub(self.minimized_bytes)
    }

    pub fn changed(&self) -> bool {
        self.saved_bytes() > 0 || self.rule.is_some()
    }

    /// Whether the saved bytes justify the note and full-output handle.
    pub fn worth_spilling(&self) -> bool {
        self.saved_bytes() >= MIN_SPILL_SAVINGS_BYTES
    }

    pub fn note(&self) -> Option<String> {
        if !self.changed() {
            return None;
        }
        let saved = self.saved_bytes();
        if saved == 0 {
            return None;
        }
        Some(match self.rule {
            Some(rule) => format!("[minimized {rule} output: saved {saved} bytes]"),
            None => format!("[minimized output: saved {saved} bytes]"),
        })
    }
}

/// Strips terminal control noise and carriage-return progress rewrites so raw
/// command output can be rendered directly in the TUI transcript.
pub fn normalize_terminal_text(text: &str) -> String {
    normalize_noise(text)
}

fn normalize_noise(text: &str) -> String {
    if text.is_empty() {
        return String::new();
    }
    let stripped = ANSI.replace_all(text, "");
    let mut out = String::with_capacity(stripped.len());
    let normalized = stripped.replace("\r\n", "\n");
    for line in normalized.split('\n') {
        // Progress bars rewrite one line with carriage returns; keep the final state.
        let line = line.rsplit('\r').next().unwrap_or(line);
        out.push_str(line.trim_end());
        out.push('\n');
    }
    out
}

fn command_rule(command: &str) -> Option<&'static str> {
    let normalized = command
        .split_whitespace()
        .skip_while(|word| {
            matches!(
                *word,
                "env" | "time" | "nice" | "sudo" | "bash" | "-lc" | "-c"
            )
        })
        .collect::<Vec<_>>()
        .join(" ")
        .to_ascii_lowercase();
    if normalized.starts_with("cargo test") || normalized.starts_with("cargo nextest") {
        Some("cargo-test")
    } else if normalized.starts_with("cargo check")
        || normalized.starts_with("cargo build")
        || normalized.starts_with("cargo clippy")
    {
        Some("cargo-build")
    } else if normalized.starts_with("git status") {
        Some("git-status")
    } else if normalized.starts_with("pytest") || normalized.starts_with("python -m pytest") {
        Some("pytest")
    } else if normalized.starts_with("go test") {
        Some("go-test")
    } else if normalized.starts_with("npm test")
        || normalized.starts_with("pnpm test")
        || normalized.starts_with("yarn test")
        || normalized.starts_with("vitest")
        || normalized.starts_with("jest")
    {
        Some("js-test")
    } else {
        None
    }
}

fn filter_lines(text: &str, rule: &str) -> String {
    let mut kept = Vec::new();
    for line in text.lines() {
        let trimmed = line.trim();
        let keep = match rule {
            "cargo-test" => {
                !CARGO_TEST_PASS.is_match(trimmed)
                    && !CARGO_PROGRESS.is_match(trimmed)
                    && !trimmed.starts_with("Running ")
                    && !trimmed.starts_with("Doc-tests ")
            }
            "cargo-build" => {
                !CARGO_PROGRESS.is_match(trimmed)
                    && !trimmed.starts_with("Updating ")
                    && !trimmed.starts_with("Downloading ")
            }
            "git-status" => {
                !trimmed.starts_with('(')
                    && !trimmed.starts_with("no changes added to commit")
                    && !trimmed.starts_with("use \"git ")
            }
            "pytest" => {
                !PYTEST_PROGRESS.is_match(trimmed)
                    && !trimmed.starts_with("platform ")
                    && !trimmed.starts_with("rootdir:")
                    && !trimmed.starts_with("cachedir:")
            }
            "go-test" => !GO_PASS.is_match(trimmed),
            "js-test" => {
                !trimmed.starts_with("PASS ")
                    && !trimmed.starts_with("✓ ")
                    && !trimmed.starts_with("√ ")
                    && !trimmed.starts_with("> ")
            }
            _ => true,
        };
        if !keep {
            continue;
        }
        if trimmed.is_empty() && kept.last().is_some_and(|last: &String| last.is_empty()) {
            continue;
        }
        if kept.last().map(String::as_str) != Some(line) {
            kept.push(line.to_string());
        }
    }
    while kept.last().is_some_and(|line| line.is_empty()) {
        kept.pop();
    }
    kept.join("\n")
}

fn minimize_stream(_command: &str, text: &str, rule: Option<&str>) -> String {
    if text.is_empty() {
        return String::new();
    }
    let mut out = normalize_noise(text);
    if let Some(rule) = rule {
        let filtered = filter_lines(&out, rule);
        if !filtered.trim().is_empty() {
            out = filtered;
            if !out.ends_with('\n') {
                out.push('\n');
            }
        }
    }
    out
}

/// Minimizes stdout and stderr for a command. If filtering would erase all
/// output, the original text is returned so the model never loses a result.
pub fn minimize_command(command: &str, stdout: &str, stderr: &str) -> MinimizedOutput {
    let rule = command_rule(command);
    let original_bytes = stdout.len() + stderr.len();
    let mut minimized_stdout = minimize_stream(command, stdout, rule);
    let mut minimized_stderr = minimize_stream(command, stderr, rule);
    if !stdout.trim().is_empty() && minimized_stdout.trim().is_empty() {
        minimized_stdout = stdout.to_string();
    }
    if !stderr.trim().is_empty() && minimized_stderr.trim().is_empty() {
        minimized_stderr = stderr.to_string();
    }
    let minimized_bytes = minimized_stdout.len() + minimized_stderr.len();
    let changed = minimized_bytes < original_bytes
        || minimized_stdout.trim() != stdout.trim()
        || minimized_stderr.trim() != stderr.trim();
    MinimizedOutput {
        stdout: minimized_stdout,
        stderr: minimized_stderr,
        original_bytes,
        minimized_bytes,
        rule: changed.then_some(rule.unwrap_or("generic")),
    }
}

/// Minimizes a single combined text payload (used by the diagnostic test hook).
pub fn minimize_text(command: &str, text: &str) -> MinimizedOutput {
    minimize_command(command, text, "")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cargo_test_keeps_failures_and_summary() {
        let stdout = "   Compiling app v0.1\n     Running unittests\n\
test a ... ok\ntest b ... ok\ntest c ... FAILED\n\
failures:\n---- c stdout ----\nassertion failed\n\
test result: FAILED. 2 passed; 1 failed\n";
        let out = minimize_command("cargo test", stdout, "");
        assert!(!out.stdout.contains("test a ... ok"));
        assert!(out.stdout.contains("test c ... FAILED"));
        assert!(out.stdout.contains("test result: FAILED"));
        assert!(!out.stdout.contains("Compiling"));
        assert!(out.saved_bytes() > 0);
        assert!(out.note().unwrap().contains("saved"));
    }

    #[test]
    fn git_status_drops_hints_and_ansi() {
        let stdout =
            "\x1b[32m M src/lib.rs\x1b[0m\n(use \"git add <file>...\" to update)\n?? new.txt\n";
        let out = minimize_command("git status --short", stdout, "");
        assert!(out.stdout.contains(" M src/lib.rs"));
        assert!(!out.stdout.contains("use \"git"));
        assert!(out.stdout.contains("?? new.txt"));
        assert!(!out.stdout.contains('\x1b'));
    }

    #[test]
    fn tiny_savings_are_not_worth_spilling() {
        let out = minimize_command("echo hi", "\x1b[31mhi\x1b[0m\n", "");
        assert!(out.changed());
        assert!(out.saved_bytes() > 0);
        assert!(!out.worth_spilling());
    }

    #[test]
    fn generic_output_keeps_data_but_strips_progress() {
        let text = "starting\r50%\r100%\nline\nline\n\n\nline2\n";
        let out = minimize_command("echo hi", text, "");
        assert!(out.stdout.contains("100%"));
        assert!(!out.stdout.contains("starting"));
        // Duplicate data lines from generic commands are not collapsed.
        assert_eq!(out.stdout.matches("line\n").count(), 2);
        assert!(out.stdout.contains("line2"));
    }
}
