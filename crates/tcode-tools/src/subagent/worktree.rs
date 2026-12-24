//! Git worktree isolation for write-capable subagents.

use super::*;

#[derive(Debug, Clone)]
pub(super) struct GitWorkspace {
    pub(super) repo_root: PathBuf,
    pub(super) base_sha: String,
    pub(super) main_dirty: bool,
}

pub(super) struct WorktreeSpec {
    pub(super) git: GitWorkspace,
    pub(super) blob_dir: PathBuf,
    pub(super) output_budget: OutputBudget,
    pub(super) scope: Option<WriteScope>,
}

pub(super) struct WorktreeSession {
    pub(super) path: PathBuf,
    pub(super) repo_root: PathBuf,
    pub(super) base_sha: String,
    pub(super) main_dirty: bool,
    pub(super) finished: bool,
}

#[derive(Debug, Clone)]
pub(super) struct WorktreeOutcome {
    pub(super) path: Option<String>,
    pub(super) trailer: Option<String>,
    pub(super) changed_files: Option<Vec<String>>,
}

fn git_output(cwd: &Path, args: &[&str]) -> Result<String, String> {
    let output = std::process::Command::new("git")
        .arg("-C")
        .arg(cwd)
        .args(args)
        .output()
        .map_err(|error| format!("git failed to start: {error}"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
        return Err(if stderr.is_empty() { stdout } else { stderr });
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

pub(super) fn git_workspace(cwd: &Path) -> Result<GitWorkspace, ToolError> {
    let inside = git_output(cwd, &["rev-parse", "--is-inside-work-tree"]).map_err(|error| {
        ToolError::Message(format!(
            "worktree isolation requires a git repository: {error}"
        ))
    })?;
    if inside != "true" {
        return Err(ToolError::Message(
            "worktree isolation requires a git repository".to_string(),
        ));
    }
    let repo_root = PathBuf::from(
        git_output(cwd, &["rev-parse", "--show-toplevel"])
            .map_err(|error| ToolError::Message(format!("worktree repository root: {error}")))?,
    );
    let base_sha = git_output(&repo_root, &["rev-parse", "HEAD"]).map_err(|error| {
        ToolError::Message(format!(
            "worktree isolation requires a git repository with a HEAD commit: {error}"
        ))
    })?;
    let status = git_output(&repo_root, &["status", "--porcelain"]).unwrap_or_default();
    Ok(GitWorkspace {
        repo_root,
        base_sha,
        main_dirty: !status.trim().is_empty(),
    })
}

impl WorktreeSession {
    pub(super) fn resume(path: PathBuf, info: ResumeWorktree) -> Self {
        Self {
            path,
            repo_root: info.repo_root,
            base_sha: info.base_sha,
            main_dirty: info.main_dirty,
            finished: false,
        }
    }

    pub(super) fn create(
        spec: WorktreeSpec,
        label: &str,
        id: u64,
    ) -> Result<(ToolContext, Self), ToolError> {
        let hash = blake3::hash(spec.git.repo_root.as_os_str().as_encoded_bytes()).to_hex();
        let root = std::env::temp_dir().join("tcode-worktrees");
        std::fs::create_dir_all(&root).map_err(|error| {
            ToolError::Message(format!(
                "cannot create worktree root {}: {error}",
                root.display()
            ))
        })?;
        let path = root.join(format!("{}-{}-{}", &hash[..12], std::process::id(), id));
        if path.exists() {
            let _ = std::fs::remove_dir_all(&path);
        }
        let path_text = path.to_string_lossy().to_string();
        if let Err(error) = git_output(
            &spec.git.repo_root,
            &[
                "worktree",
                "add",
                "--detach",
                &path_text,
                &spec.git.base_sha,
            ],
        ) {
            return Err(ToolError::Message(format!(
                "cannot create worktree at {}: {error}",
                path.display()
            )));
        }
        let mut context = match ToolContext::new_with_blob_dir(&path, &[], &spec.blob_dir) {
            Ok(context) => context
                .with_output_budget(spec.output_budget)
                .with_agent_name(label),
            Err(error) => {
                let _ = git_output(
                    &spec.git.repo_root,
                    &["worktree", "remove", "--force", &path_text],
                );
                return Err(ToolError::Message(format!("worktree context: {error}")));
            }
        };
        if let Some(scope) = spec.scope {
            context = context.with_write_scope(scope);
        }
        Ok((
            context,
            Self {
                path,
                repo_root: spec.git.repo_root,
                base_sha: spec.git.base_sha,
                main_dirty: spec.git.main_dirty,
                finished: false,
            },
        ))
    }

    pub(super) fn finish(&mut self) -> WorktreeOutcome {
        if self.finished {
            return WorktreeOutcome {
                path: None,
                trailer: None,
                changed_files: None,
            };
        }
        self.finished = true;
        let path_text = self.path.to_string_lossy().to_string();
        match git_output(&self.path, &["status", "--porcelain"]) {
            Ok(status) if status.trim().is_empty() => {
                let _ = git_output(
                    &self.repo_root,
                    &["worktree", "remove", "--force", &path_text],
                );
                WorktreeOutcome {
                    path: None,
                    trailer: None,
                    changed_files: Some(Vec::new()),
                }
            }
            Ok(status) => {
                let changed_files = status
                    .lines()
                    .filter_map(|line| {
                        let trimmed = line.trim_start();
                        let (_, path) = trimmed.split_once(char::is_whitespace)?;
                        let path = path.trim();
                        let path = path.rsplit(" -> ").next().unwrap_or(path);
                        let path = path.trim_matches('"').to_string();
                        (!path.is_empty()).then_some(path)
                    })
                    .collect::<Vec<_>>();
                let mut lines = vec![
                    format!("worktree: {}", self.path.display()),
                    format!("base: {}", self.base_sha),
                ];
                if self.main_dirty {
                    lines.push(
                        "note: worktree branched from HEAD; uncommitted main-checkout changes were not included"
                            .to_string(),
                    );
                }
                WorktreeOutcome {
                    path: Some(self.path.display().to_string()),
                    trailer: Some(lines.join("\n")),
                    changed_files: Some(changed_files),
                }
            }
            Err(error) => WorktreeOutcome {
                path: Some(self.path.display().to_string()),
                trailer: Some(format!(
                    "worktree: {}\nbase: {}\nnote: git status failed: {error}",
                    self.path.display(),
                    self.base_sha
                )),
                changed_files: None,
            },
        }
    }
}

impl Drop for WorktreeSession {
    fn drop(&mut self) {
        if self.finished {
            return;
        }
        let path_text = self.path.to_string_lossy().to_string();
        if let Ok(status) = git_output(&self.path, &["status", "--porcelain"]) {
            if status.trim().is_empty() {
                let _ = git_output(
                    &self.repo_root,
                    &["worktree", "remove", "--force", &path_text],
                );
            }
        }
    }
}
