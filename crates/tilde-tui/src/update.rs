//! In-session `/update`: install the latest release and restart into it.

use super::*;

/// How the TUI ended, so the CLI can relaunch the replaced binary.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TuiExit {
    Quit,
    /// The binary was replaced. The CLI relaunches it with `from` recorded in
    /// the environment and resumes `session` when there is one.
    Restart {
        from: String,
        session: Option<String>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UpdateOutcome {
    UpToDate { current: String },
    Updated { from: String, to: String },
    Failed(String),
}

/// Installs the latest release. Implemented by the CLI, which owns the
/// download, checksum verification and binary replacement.
#[async_trait]
pub trait Updater: Send + Sync {
    async fn install(&self) -> UpdateOutcome;
}

pub(crate) fn spawn_update(updater: Arc<dyn Updater>, tx: mpsc::UnboundedSender<UpdateOutcome>) {
    tokio::spawn(async move {
        let outcome = updater.install().await;
        let _ = tx.send(outcome);
    });
}

impl App {
    pub(crate) fn handle_update_command(&mut self, text: &str) -> bool {
        if text != "/update" && !text.starts_with("/update ") {
            return false;
        }
        if text != "/update" {
            self.push_local("usage: /update");
            return true;
        }
        if self.update_in_progress {
            self.push_local("an update is already in progress");
            return true;
        }
        if let Some(blocker) = self.update_blocker() {
            self.push_local(&format!("cannot update in place: {blocker}"));
            return true;
        }
        // An update that finished while work was running only needs the
        // restart now; the binary on disk is already the new release.
        if let Some(from) = self.restart_pending.take() {
            self.restart_from = Some(from);
            self.quit = true;
            self.dirty = true;
            return true;
        }
        if self.update.is_none() {
            self.push_local("updates are unavailable in this session");
            return true;
        }
        self.update_requested = true;
        self.push_local("checking for updates…");
        true
    }

    /// Names why restarting now would lose work, if anything would.
    fn update_blocker(&self) -> Option<String> {
        if self.active {
            return Some("abort the active run first (Esc)".to_string());
        }
        let jobs = self.jobs.running_len();
        if jobs > 0 {
            return Some(format!(
                "{jobs} background job(s) running; wait or stop them with /jobs kill <id>"
            ));
        }
        let tasks = self.tasks.running_count();
        if tasks > 0 {
            return Some(format!(
                "{tasks} task(s) running; wait or stop them with /tasks stop <id>"
            ));
        }
        if self.shell_busy() {
            return Some("a ! shell command is running; wait for it to finish".to_string());
        }
        if self.btw_busy() {
            return Some("a /btw side question is running; wait for it to finish".to_string());
        }
        if self.btw_modal.is_some() {
            return Some(
                "close the /btw modal first (Esc); restarting would discard it".to_string(),
            );
        }
        if self.goal.as_ref().is_some_and(|goal| goal.is_active()) {
            return Some("a goal is active; pause it with /goal pause first".to_string());
        }
        if self.message_count > 0 && self.session_path.is_none() {
            return Some(
                "this conversation is not saved (--no-session); restarting would lose it"
                    .to_string(),
            );
        }
        None
    }

    pub(crate) fn take_update_request(&mut self) -> Option<Arc<dyn Updater>> {
        if !self.update_requested {
            return None;
        }
        self.update_requested = false;
        let updater = self.update.clone()?;
        self.update_in_progress = true;
        self.state = "updating";
        self.dirty = true;
        Some(updater)
    }

    pub(crate) fn on_update_outcome(&mut self, outcome: UpdateOutcome) {
        self.update_in_progress = false;
        if self.state == "updating" {
            self.state = "ready";
        }
        match outcome {
            UpdateOutcome::UpToDate { current } => {
                self.push_notice(&format!("tilde {current} is up to date"));
            }
            UpdateOutcome::Failed(error) => {
                self.push_notice(&format!("update failed: {error}"));
            }
            UpdateOutcome::Updated { from, to } => {
                // A run or job started while the download was in flight would
                // be killed by the restart; keep the new binary on disk and
                // let the user restart once the work finished.
                if let Some(blocker) = self.update_blocker() {
                    self.push_notice(&format!(
                        "updated tilde {from} -> {to}; restart postponed: {blocker}. Run /update once idle to restart"
                    ));
                    self.restart_pending = Some(from);
                } else {
                    self.push_notice(&format!("updated tilde {from} -> {to}; restarting…"));
                    self.restart_from = Some(from);
                    self.quit = true;
                }
            }
        }
        self.dirty = true;
    }
}
