//! TUI tests: the `/review` command.

use super::*;

struct TestRepo(PathBuf);

impl Drop for TestRepo {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

impl TestRepo {
    fn new(tag: &str) -> Self {
        let root =
            std::env::temp_dir().join(format!("tilde-tui-review-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let repo = Self(root);
        repo.git(&["init", "-q", "-b", "main"]);
        repo
    }

    fn git(&self, args: &[&str]) -> String {
        let output = Command::new("git")
            .arg("-C")
            .arg(&self.0)
            .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
            .args(["-c", "commit.gpgsign=false"])
            .args(args)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8_lossy(&output.stdout).trim().to_string()
    }

    fn write(&self, name: &str, text: &str) {
        std::fs::write(self.0.join(name), text).unwrap();
    }

    fn commit(&self, name: &str, text: &str) -> String {
        self.write(name, text);
        self.git(&["add", name]);
        self.git(&["commit", "-q", "-m", name]);
        self.git(&["rev-parse", "HEAD"])
    }

    fn resolve(&self, target: ReviewTarget) -> Result<ReviewScope, String> {
        resolve_review(&self.0, &target)
    }
}

#[test]
fn review_target_parses_and_rejects_options() {
    assert_eq!(parse_review_target(""), Ok(ReviewTarget::Uncommitted));
    assert_eq!(
        parse_review_target(" main "),
        Ok(ReviewTarget::Branch("main".to_string()))
    );
    assert_eq!(
        parse_review_target("commit HEAD~1"),
        Ok(ReviewTarget::Commit("HEAD~1".to_string()))
    );
    for bad in ["commit", "main extra", "--output=x", "commit --output=x"] {
        assert_eq!(parse_review_target(bad), Err(REVIEW_USAGE.to_string()));
    }
}

#[test]
fn review_resolves_uncommitted_branch_and_commit_targets() {
    let repo = TestRepo::new("targets");
    assert!(repo.resolve(ReviewTarget::Uncommitted).is_err());
    let base = repo.commit("a.txt", "one\n");
    let error = repo.resolve(ReviewTarget::Uncommitted).unwrap_err();
    assert!(error.contains("nothing to review"), "{error}");

    repo.write("a.txt", "two\n");
    repo.write("new.txt", "new\n");
    let scope = repo.resolve(ReviewTarget::Uncommitted).unwrap();
    assert_eq!(scope.untracked, ["new.txt"]);
    let prompt = review_prompt(&scope);
    assert!(prompt.contains(&format!("git diff --no-ext-diff {base}")));
    assert!(prompt.contains("- new.txt"), "{prompt}");

    repo.git(&["switch", "-q", "-c", "feature"]);
    let head = repo.commit("b.txt", "feature\n");
    // Commits on main after the fork point are not part of the review.
    repo.git(&["stash", "-q", "-u"]);
    repo.git(&["switch", "-q", "main"]);
    repo.commit("c.txt", "main\n");
    repo.git(&["switch", "-q", "feature"]);
    let scope = repo
        .resolve(ReviewTarget::Branch("main".to_string()))
        .unwrap();
    assert!(scope.command.ends_with(&base), "{}", scope.command);

    let scope = repo
        .resolve(ReviewTarget::Commit("HEAD".to_string()))
        .unwrap();
    assert!(scope.command.ends_with(&head), "{}", scope.command);
    let error = repo
        .resolve(ReviewTarget::Branch("missing".to_string()))
        .unwrap_err();
    assert_eq!(error, "unknown git ref: missing");
}

#[test]
fn review_commands_pass_the_subagent_shell_policy() {
    let repo = TestRepo::new("policy");
    repo.commit("a.txt", "one\n");
    repo.write("a.txt", "two\n");
    for target in [
        ReviewTarget::Uncommitted,
        ReviewTarget::Commit("HEAD".to_string()),
    ] {
        let command = repo.resolve(target).unwrap().command;
        for command in [command.clone(), format!("{command} -- a.txt")] {
            assert!(auto_exec_allowed_in(&command, Some(&repo.0)), "{command}");
        }
    }
}

#[tokio::test]
async fn review_is_refused_in_plan_mode_and_inline_without_subagents() {
    let repo = TestRepo::new("modes");
    repo.commit("a.txt", "one\n");
    repo.write("a.txt", "two\n");

    let mut app = auth_test_app(None);
    app.start_review(&repo.0, "");
    assert!(!app.active, "a subagent review leaves the main agent idle");

    app.mode_state.set(ApprovalMode::Plan);
    app.subagents = false;
    app.start_review(&repo.0, "");
    assert!(!app.active);

    app.mode_state.set(ApprovalMode::Manual);
    app.start_review(&repo.0, "");
    assert!(app.active, "without subagents the main agent reviews");
}
