//! TUI tests: in-session `/update`.

use super::*;

struct MockUpdater {
    outcome: UpdateOutcome,
    calls: Arc<std::sync::atomic::AtomicUsize>,
}

#[async_trait]
impl Updater for MockUpdater {
    async fn install(&self) -> UpdateOutcome {
        self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        self.outcome.clone()
    }
}

fn app_with_updater(outcome: UpdateOutcome) -> (App, Arc<std::sync::atomic::AtomicUsize>) {
    let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let mut app = auth_test_app(None);
    app.update = Some(Arc::new(MockUpdater {
        outcome,
        calls: calls.clone(),
    }));
    (app, calls)
}

#[tokio::test]
async fn update_without_an_updater_reports_unavailable() {
    let mut app = auth_test_app(None);
    app.run_command("/update");
    let notice = last_notice_text(&app).expect("notice");
    assert!(notice.contains("updates are unavailable"), "{notice}");
}

#[tokio::test]
async fn update_rejects_arguments_and_starts_a_request() {
    let (mut app, _) = app_with_updater(UpdateOutcome::UpToDate {
        current: "0.2.1".to_string(),
    });
    app.run_command("/update now");
    assert_eq!(last_notice_text(&app).unwrap(), "usage: /update");
    assert!(app.take_update_request().is_none());

    app.run_command("/update");
    assert!(
        last_notice_text(&app)
            .unwrap()
            .contains("checking for updates"),
        "{:?}",
        last_notice_text(&app)
    );
    let updater = app.take_update_request().expect("update request");
    assert_eq!(app.state, "updating");
    assert!(app.take_update_request().is_none(), "request is one-shot");
    assert!(app.update_in_progress);
    // A second /update while the first is in flight does not queue another.
    app.run_command("/update");
    assert!(last_notice_text(&app)
        .unwrap()
        .contains("already in progress"));
    let _ = updater;
}

#[tokio::test]
async fn update_blocks_while_work_is_running_or_unsaved() {
    let (mut app, _) = app_with_updater(UpdateOutcome::UpToDate {
        current: "0.2.1".to_string(),
    });

    app.active = true;
    app.run_command("/update");
    assert!(last_notice_text(&app)
        .unwrap()
        .contains("abort the active run first"));
    app.active = false;

    app.jobs.start(&app.cwd, "sleep 5").expect("background job");
    app.run_command("/update");
    assert!(last_notice_text(&app)
        .unwrap()
        .contains("background job(s) running"));
    for job in app.jobs.running() {
        let _ = app.jobs.kill(job.id);
    }

    app.message_count = 2;
    app.session_path = None;
    app.run_command("/update");
    assert!(last_notice_text(&app).unwrap().contains("not saved"));
    assert!(app.take_update_request().is_none());
}

#[tokio::test]
async fn update_outcomes_report_and_restart_only_after_an_update() {
    let (mut app, _) = app_with_updater(UpdateOutcome::UpToDate {
        current: "0.2.1".to_string(),
    });
    app.on_update_outcome(UpdateOutcome::UpToDate {
        current: "0.2.1".to_string(),
    });
    assert_eq!(last_notice_text(&app).unwrap(), "tilde 0.2.1 is up to date");
    assert!(!app.quit);
    assert_eq!(app.state, "ready");

    app.on_update_outcome(UpdateOutcome::Failed("network down".to_string()));
    assert!(last_notice_text(&app)
        .unwrap()
        .contains("update failed: network down"));
    assert!(!app.quit);

    app.session_path = Some("/tmp/session.jsonl".to_string());
    app.on_update_outcome(UpdateOutcome::Updated {
        from: "0.2.1".to_string(),
        to: "0.3.0".to_string(),
    });
    assert!(last_notice_text(&app)
        .unwrap()
        .contains("updated tilde 0.2.1 -> 0.3.0; restarting"));
    assert!(app.quit);
    assert_eq!(app.restart_from.as_deref(), Some("0.2.1"));
}

#[tokio::test]
async fn update_postpones_restart_when_a_run_started_during_the_download() {
    let (mut app, _) = app_with_updater(UpdateOutcome::Updated {
        from: "0.2.1".to_string(),
        to: "0.3.0".to_string(),
    });
    app.active = true;
    app.on_update_outcome(UpdateOutcome::Updated {
        from: "0.2.1".to_string(),
        to: "0.3.0".to_string(),
    });
    assert!(!app.quit, "an active run must not be killed by a restart");
    assert!(app.restart_from.is_none());
    let notice = last_notice_text(&app).unwrap();
    assert!(notice.contains("restart postponed"), "{notice}");
    assert!(notice.contains("abort the active run first"), "{notice}");

    // Once the run ends, /update restarts into the already-installed binary
    // without downloading again.
    app.active = false;
    app.run_command("/update");
    assert!(app.quit, "postponed update restarts once idle");
    assert_eq!(app.restart_from.as_deref(), Some("0.2.1"));
    assert!(app.take_update_request().is_none(), "no second download");
}

#[tokio::test]
async fn update_command_is_listed_and_needs_idle() {
    assert!(local_command("/help").unwrap().contains("/update"));
    assert!(command_needs_idle("/update"));
    assert!(App::command_items("/update")
        .iter()
        .any(|item| item.label == "/update"));
}
