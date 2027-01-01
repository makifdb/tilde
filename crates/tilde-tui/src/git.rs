//! Git status polling and diff hunk helpers.

use super::*;

pub(crate) const GIT_STATUS_INTERVAL: Duration = Duration::from_secs(10);
/// Back-off after `git status` fails (no repository): the poller keeps a
/// low-frequency check so a later `git init` still shows up.
pub(crate) const GIT_STATUS_IDLE_INTERVAL: Duration = Duration::from_secs(60);
pub(crate) const GIT_FOLDER_MAX_CHARS: usize = 24;
pub(crate) const GIT_BRANCH_MAX_CHARS: usize = 32;

/// Folder and git work-tree context shown in the status line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct GitInfo {
    pub(crate) folder: String,
    pub(crate) branch: Option<String>,
    pub(crate) dirty: bool,
}

/// Parses `git status --porcelain=v2 --branch` into `(branch, dirty)`.
/// Detached HEAD renders as `@<short-sha>`; `None` when no branch header exists.
pub(crate) fn parse_git_status(output: &str) -> Option<(String, bool)> {
    let mut head: Option<&str> = None;
    let mut oid: Option<&str> = None;
    let mut dirty = false;
    for line in output.lines() {
        if let Some(value) = line.strip_prefix("# branch.head ") {
            head = Some(value.trim());
        } else if let Some(value) = line.strip_prefix("# branch.oid ") {
            oid = Some(value.trim());
        } else if !line.starts_with('#') && !line.trim().is_empty() {
            dirty = true;
        }
    }
    let head = head?;
    let branch = if head == "(detached)" {
        match oid.filter(|oid| *oid != "(initial)") {
            Some(oid) => format!("@{}", &oid[..oid.len().min(7)]),
            None => "@HEAD".to_string(),
        }
    } else {
        head.to_string()
    };
    Some((branch, dirty))
}

pub(crate) fn probe_git_info(cwd: &Path) -> GitInfo {
    let folder = cwd
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| cwd.to_string_lossy().into_owned());
    let parsed = Command::new("git")
        .arg("-C")
        .arg(cwd)
        .args([
            "--no-optional-locks",
            "status",
            "--porcelain=v2",
            "--branch",
        ])
        .output()
        .ok()
        .filter(|output| output.status.success())
        .and_then(|output| parse_git_status(&String::from_utf8_lossy(&output.stdout)));
    let (branch, dirty) = match parsed {
        Some((branch, dirty)) => (Some(branch), dirty),
        None => (None, false),
    };
    GitInfo {
        folder,
        branch,
        dirty,
    }
}

pub(crate) fn spawn_git_status_poller(cwd: PathBuf, tx: mpsc::UnboundedSender<GitInfo>) {
    tokio::spawn(async move {
        // The first probe runs immediately so the status line has the branch
        // right away; later probes are spaced out.
        let mut delay = Duration::ZERO;
        loop {
            if !delay.is_zero() {
                tokio::time::sleep(delay).await;
            }
            let probe_cwd = cwd.clone();
            let Ok(info) = tokio::task::spawn_blocking(move || probe_git_info(&probe_cwd)).await
            else {
                delay = GIT_STATUS_IDLE_INTERVAL;
                continue;
            };
            // A directory outside a repository cannot report a branch; poll it
            // rarely instead of spawning `git status` every few seconds.
            delay = if info.branch.is_some() {
                GIT_STATUS_INTERVAL
            } else {
                GIT_STATUS_IDLE_INTERVAL
            };
            if tx.send(info).is_err() {
                break;
            }
        }
    });
}

pub(crate) fn git_output(args: &[&str]) -> Result<String, String> {
    let output = Command::new("git")
        .args(args)
        .output()
        .map_err(|error| format!("git {}: {error}", args.join(" ")))?;
    if !output.status.success() {
        return Err(String::from_utf8_lossy(&output.stderr).trim().to_string());
    }
    Ok(String::from_utf8_lossy(&output.stdout).to_string())
}

pub(crate) fn cap_text_lines(text: &str, max_lines: usize) -> String {
    let mut lines: Vec<&str> = text.lines().collect();
    let total = lines.len();
    lines.truncate(max_lines);
    let mut out = lines.join("\n");
    if total > max_lines {
        out.push_str(&format!("\n... +{} lines", total - max_lines));
    }
    out
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DiffView {
    Review,
    Raw,
}

#[derive(Debug)]
pub(crate) enum DiffOutcome {
    Review(Result<Vec<DiffHunk>, String>),
    Raw(String),
}

pub(crate) fn spawn_diff(view: DiffView, tx: mpsc::UnboundedSender<DiffOutcome>) {
    tokio::task::spawn_blocking(move || {
        let _ = tx.send(match view {
            DiffView::Review => DiffOutcome::Review(git_diff_hunks()),
            DiffView::Raw => DiffOutcome::Raw(git_diff_text()),
        });
    });
}

pub(crate) fn git_diff_hunks() -> Result<Vec<DiffHunk>, String> {
    let diff = git_output(&["diff", "--no-ext-diff", "--color=never"])?;
    let mut hunks = Vec::new();
    let mut path = String::new();
    let mut file_headers: Vec<String> = Vec::new();
    let mut hunk_header: Option<String> = None;
    let mut hunk_lines: Vec<String> = Vec::new();
    let flush = |hunks: &mut Vec<DiffHunk>,
                 path: &str,
                 file_headers: &[String],
                 header: &mut Option<String>,
                 lines: &mut Vec<String>| {
        if let Some(header_text) = header.take() {
            if lines.is_empty() {
                return;
            }
            let mut patch = String::new();
            for item in file_headers {
                patch.push_str(item);
                patch.push('\n');
            }
            patch.push_str(&header_text);
            patch.push('\n');
            for line in lines.iter() {
                patch.push_str(line);
                patch.push('\n');
            }
            hunks.push(DiffHunk {
                path: path.to_string(),
                header: header_text,
                patch,
            });
            lines.clear();
        }
    };
    for line in diff.lines() {
        if line.starts_with("diff --git ") {
            flush(
                &mut hunks,
                &path,
                &file_headers,
                &mut hunk_header,
                &mut hunk_lines,
            );
            file_headers.clear();
            path = line
                .split_whitespace()
                .last()
                .unwrap_or("")
                .trim_start_matches("b/")
                .to_string();
        } else if line.starts_with("--- ") || line.starts_with("+++ ") {
            file_headers.push(line.to_string());
            if let Some(rest) = line.strip_prefix("+++ ") {
                let name = rest.trim_start_matches("b/").trim_start_matches("a/");
                if !name.is_empty() && name != "/dev/null" {
                    path = name.to_string();
                }
            }
        } else if line.starts_with("@@") {
            flush(
                &mut hunks,
                &path,
                &file_headers,
                &mut hunk_header,
                &mut hunk_lines,
            );
            hunk_header = Some(line.to_string());
        } else if hunk_header.is_some() {
            hunk_lines.push(line.to_string());
        }
    }
    flush(
        &mut hunks,
        &path,
        &file_headers,
        &mut hunk_header,
        &mut hunk_lines,
    );
    Ok(hunks)
}

fn run_git_apply(dir: &Path, args: &[&str], patch: &str) -> Result<(), String> {
    use std::io::Write as _;
    use std::process::Stdio;
    let mut child = Command::new("git")
        .current_dir(dir)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|error| format!("git apply: {error}"))?;
    if let Some(mut stdin) = child.stdin.take() {
        stdin
            .write_all(patch.as_bytes())
            .map_err(|error| format!("git apply stdin: {error}"))?;
    }
    let output = child
        .wait_with_output()
        .map_err(|error| format!("git apply wait: {error}"))?;
    if output.status.success() {
        Ok(())
    } else {
        Err(String::from_utf8_lossy(&output.stderr).trim().to_string())
    }
}

/// Reverse-applies a patch to the working tree, reverting a reviewed hunk.
pub(crate) fn git_apply_reverse(dir: &Path, patch: &str) -> Result<(), String> {
    run_git_apply(
        dir,
        &["apply", "--reverse", "--whitespace=nowarn", "-"],
        patch,
    )
}

/// Stages a reviewed hunk so it no longer shows up in the unstaged `/diff`
/// review, without moving it out of the working tree.
pub(crate) fn git_apply_cached(dir: &Path, patch: &str) -> Result<(), String> {
    run_git_apply(
        dir,
        &["apply", "--cached", "--whitespace=nowarn", "-"],
        patch,
    )
}

/// A resolved `/review` target with at least one change in it.
#[derive(Debug)]
pub(crate) struct ReviewScope {
    pub(crate) label: String,
    /// Read-only git command that prints the change.
    pub(crate) command: String,
    pub(crate) untracked: Vec<String>,
}

/// Resolves refs to commit ids and rejects empty changes before a model runs.
pub(crate) fn resolve_review(cwd: &Path, target: &ReviewTarget) -> Result<ReviewScope, String> {
    let cwd = cwd.to_string_lossy();
    let git = |args: &[&str]| {
        let mut full = vec!["-C", cwd.as_ref()];
        full.extend_from_slice(args);
        git_output(&full)
    };
    git(&["rev-parse", "--git-dir"])?;
    let commit_id = |rev: &str| {
        git(&[
            "rev-parse",
            "--verify",
            "--quiet",
            &format!("{rev}^{{commit}}"),
        ])
        .map(|id| id.trim().to_string())
        .map_err(|_| format!("unknown git ref: {rev}"))
    };
    let (label, base) = match target {
        ReviewTarget::Commit(rev) => {
            let id = commit_id(rev)?;
            // `--first-parent` shows what a merge commit brought in.
            let files = git(&["show", "--first-parent", "--name-only", "--format=", &id])?;
            if files.trim().is_empty() {
                return Err(format!("nothing to review in commit {rev}"));
            }
            return Ok(ReviewScope {
                label: format!("commit {}", id.get(..12).unwrap_or(&id)),
                command: format!("git show --no-ext-diff --first-parent {id}"),
                untracked: Vec::new(),
            });
        }
        ReviewTarget::Uncommitted => ("uncommitted changes".to_string(), commit_id("HEAD")?),
        ReviewTarget::Branch(branch) => {
            let id = commit_id(branch)?;
            let base = git(&["merge-base", "HEAD", &id])
                .map_err(|_| format!("no common history with {branch}"))?;
            (format!("changes since {branch}"), base.trim().to_string())
        }
    };
    let changed = git(&["diff", "--no-ext-diff", "--name-only", &base])?;
    let untracked: Vec<String> = git(&["ls-files", "--others", "--exclude-standard", ":/"])?
        .lines()
        .map(str::to_string)
        .collect();
    if changed.trim().is_empty() && untracked.is_empty() {
        return Err(format!("nothing to review: no {label}"));
    }
    Ok(ReviewScope {
        label,
        command: format!("git diff --no-ext-diff {base}"),
        untracked,
    })
}

pub(crate) fn git_diff_text() -> String {
    let status = match git_output(&["status", "--short"]) {
        Ok(status) => status,
        Err(error) => return format!("diff: not a git repository ({error})"),
    };
    let stat = git_output(&["diff", "--stat", "--no-ext-diff"]).unwrap_or_default();
    let diff = git_output(&["diff", "--no-ext-diff", "--color=never"]).unwrap_or_default();
    let mut out = String::new();
    if !status.trim().is_empty() {
        out.push_str("status:\n");
        out.push_str(status.trim_end());
        out.push('\n');
    }
    if !stat.trim().is_empty() {
        out.push_str("stat:\n");
        out.push_str(stat.trim_end());
        out.push('\n');
    }
    if !diff.trim().is_empty() {
        out.push_str("diff:\n");
        out.push_str(&cap_text_lines(&diff, 160));
    }
    if out.trim().is_empty() {
        "working tree clean".to_string()
    } else {
        out.trim_end().to_string()
    }
}
