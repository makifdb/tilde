//! TUI tests: app.

use super::*;

#[test]
fn jobs_text_hides_finished_jobs_by_default() {
    let jobs = vec![
        JobInfo {
            id: 1,
            command: "true".to_string(),
            status: "exited 0".to_string(),
            running: false,
            elapsed_secs: 0,
            owner: None,
        },
        JobInfo {
            id: 2,
            command: "sleep 30".to_string(),
            status: "running".to_string(),
            running: true,
            elapsed_secs: 4,
            owner: None,
        },
    ];

    let running_only = jobs_text(&jobs, false);
    assert!(running_only.starts_with("jobs: 1 running · 1 finished"));
    assert!(running_only.contains("#2 running 4s sleep 30"));
    assert!(!running_only.contains("#1 exited"));
    assert!(running_only.contains("finished jobs: /jobs all"));

    let all = jobs_text(&jobs, true);
    assert!(all.contains("#1 exited 0 0s true"));
    assert!(all.contains("#2 running 4s sleep 30"));
    assert!(!all.contains("/jobs all"));

    assert_eq!(jobs_text(&[], false), "no background jobs");
}

#[test]
fn typed_ui_drives_group_actions_and_job_summary() {
    let mut bash = finished_tool(
        "bash",
        "Bash(seq 1 4)",
        true,
        "bash exit 0",
        "exit_code: 0\nstdout:\n1\n2\n3\n4\n",
    );
    bash.ui = Some(ToolUi::Bash {
        command: "seq 1 4".to_string(),
        exit_code: Some(0),
    });
    assert_eq!(
        group_action(&bash),
        ("Run".to_string(), "seq 1 4".to_string())
    );

    let mut read = finished_tool("read", "Read(a.txt)", true, "read a.txt (1 lines)", "alpha");
    read.ui = Some(ToolUi::Read {
        path: "a.txt".to_string(),
        lines: 1,
    });
    assert_eq!(
        group_action(&read),
        ("Read".to_string(), "a.txt".to_string())
    );

    let mut job = finished_tool("job", "Job(output 2)", true, "job 2", "job #2 exited 0\n");
    job.ui = Some(ToolUi::Job {
        id: Some(2),
        status: "exited 0".to_string(),
    });
    let text = lines_text(&tool_card_lines(&job, 80, false, ToolVerbosity::Quiet));
    assert!(text.contains("job #2 exited 0"));
}

#[tokio::test]
async fn ctrl_c_clears_the_composer_before_quitting() {
    let mut app = auth_test_app(None);
    app.input = "draft prompt".to_string();
    app.cursor = app.input.len();
    app.draft_attachments.push(tiny_attachment("one.png"));
    app.on_input(Event::Key(KeyEvent::new(
        KeyCode::Char('c'),
        KeyModifiers::CONTROL,
    )));
    assert!(!app.quit);
    assert!(app.input.is_empty());
    assert!(app.draft_attachments.is_empty());
    assert_eq!(app.cursor, 0);
    assert!(app
        .toast
        .as_ref()
        .is_some_and(|toast| toast.text.contains("input cleared")));

    app.on_input(Event::Key(KeyEvent::new(
        KeyCode::Char('z'),
        KeyModifiers::CONTROL,
    )));
    assert_eq!(app.input, "draft prompt");
    assert_eq!(app.cursor, app.input.len());
}

#[tokio::test]
async fn ctrl_c_closes_the_command_palette() {
    let mut app = auth_test_app(None);
    app.on_input(Event::Key(KeyEvent::new(
        KeyCode::Char('/'),
        KeyModifiers::NONE,
    )));
    assert!(app.palette.is_some());
    app.on_input(Event::Key(KeyEvent::new(
        KeyCode::Char('c'),
        KeyModifiers::CONTROL,
    )));
    assert!(!app.quit);
    assert!(app.input.is_empty());
    assert!(app.palette.is_none());
    assert!(!app.quit_armed);
}

#[tokio::test]
async fn ctrl_c_on_empty_composer_arms_quit_and_disarms_on_typing() {
    let mut app = auth_test_app(None);
    let ctrl_c = || Event::Key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL));
    app.on_input(ctrl_c());
    assert!(!app.quit);
    assert!(app.quit_armed);
    assert!(app
        .toast
        .as_ref()
        .is_some_and(|toast| toast.text.contains("press Ctrl+C again to quit")));

    app.on_input(Event::Key(KeyEvent::new(
        KeyCode::Char('x'),
        KeyModifiers::NONE,
    )));
    assert!(!app.quit_armed);
    app.on_input(ctrl_c());
    assert!(app.input.is_empty());
    assert!(!app.quit_armed);
    app.on_input(ctrl_c());
    assert!(!app.quit);
    assert!(app.quit_armed);
    app.on_input(ctrl_c());
    assert!(app.quit);
}

#[tokio::test]
async fn ctrl_c_aborts_active_run_without_clearing_composer() {
    let mut app = auth_test_app(None);
    app.on_event(AgentEvent::RunStarted);
    app.input = "follow-up".to_string();
    app.cursor = app.input.len();
    app.on_input(Event::Key(KeyEvent::new(
        KeyCode::Char('c'),
        KeyModifiers::CONTROL,
    )));
    assert_eq!(app.state, "aborting");
    assert_eq!(app.input, "follow-up");
    assert!(!app.quit);
    assert!(!app.quit_armed);
}

#[tokio::test]
async fn unmapped_control_chords_do_not_insert_into_composer() {
    let mut app = auth_test_app(None);
    for ch in ['a', 'e', 'g', 'h', 'i', 'l', 'm', 'n', 'p', 'q', 's', 'x'] {
        app.on_input(Event::Key(KeyEvent::new(
            KeyCode::Char(ch),
            KeyModifiers::CONTROL,
        )));
        assert!(app.input.is_empty(), "Ctrl+{ch} inserted {:?}", app.input);
    }
    app.on_input(Event::Key(KeyEvent::new(
        KeyCode::Char('\u{1}'),
        KeyModifiers::NONE,
    )));
    assert!(app.input.is_empty());
    app.on_input(Event::Key(KeyEvent::new(
        KeyCode::Char('@'),
        KeyModifiers::CONTROL | KeyModifiers::ALT,
    )));
    assert_eq!(app.input, "@");
}

#[test]
fn global_actions_map_control_and_alt_keys() {
    let ctrl = |code| map_global_action(&KeyEvent::new(code, KeyModifiers::CONTROL));
    let alt = |code| map_global_action(&KeyEvent::new(code, KeyModifiers::ALT));
    assert_eq!(ctrl(KeyCode::Char('o')), Some(GlobalAction::ToggleTools));
    assert_eq!(ctrl(KeyCode::Char('t')), Some(GlobalAction::ToggleThinking));
    assert_eq!(ctrl(KeyCode::Char('b')), Some(GlobalAction::ToggleTasks));
    assert_eq!(ctrl(KeyCode::Char('z')), Some(GlobalAction::Undo));
    assert_eq!(ctrl(KeyCode::Left), Some(GlobalAction::WordLeft));
    assert_eq!(
        ctrl(KeyCode::Char('w')),
        Some(GlobalAction::DeleteWordBackward)
    );
    assert_eq!(
        alt(KeyCode::Backspace),
        Some(GlobalAction::DeleteWordBackward)
    );
    assert_eq!(alt(KeyCode::Delete), Some(GlobalAction::DeleteWordForward));
    assert_eq!(ctrl(KeyCode::Backspace), None);
    assert_eq!(alt(KeyCode::Char('>')), None);
    assert_eq!(alt(KeyCode::Enter), Some(GlobalAction::FollowUpSubmit));
    assert_eq!(ctrl(KeyCode::Char('q')), Some(GlobalAction::FollowUpSubmit));
    assert_eq!(alt(KeyCode::Up), Some(GlobalAction::Dequeue));
    assert_eq!(ctrl(KeyCode::Up), Some(GlobalAction::Dequeue));
    assert_eq!(
        map_global_action(&KeyEvent::new(KeyCode::Up, KeyModifiers::SHIFT)),
        Some(GlobalAction::Dequeue)
    );
    assert_eq!(alt(KeyCode::Char('t')), Some(GlobalAction::CycleVariant));
    assert_eq!(
        map_global_action(&KeyEvent::new(KeyCode::BackTab, KeyModifiers::SHIFT)),
        Some(GlobalAction::CycleMode)
    );
    assert_eq!(
        map_global_action(&KeyEvent::new(KeyCode::Tab, KeyModifiers::SHIFT)),
        Some(GlobalAction::CycleMode)
    );
    assert!(GLOBAL_ACTIONS
        .iter()
        .any(|spec| spec.action == GlobalAction::CycleMode && spec.keys == "Shift+Tab"));
    assert_eq!(
        map_global_action(&KeyEvent::new(KeyCode::Char('x'), KeyModifiers::NONE)),
        None
    );
}

#[tokio::test]
async fn async_notices_keep_the_palette_and_draft_open() {
    let mut app = auth_test_app(None);
    app.provider = "deepseek".to_string();
    app.model = "deepseek-flash".to_string();
    app.run_command("/models");
    assert_eq!(
        app.palette.as_ref().map(|palette| palette.kind),
        Some(PaletteKind::ModelScopes)
    );

    let mut snapshot = tilde_core::CatalogSnapshot::default();
    snapshot.meta.source = "models.dev".to_string();
    snapshot.models = vec![palette_model("deepseek", "deepseek-flash", "Flash")];
    app.on_catalog_outcome(CatalogOutcome::Refreshed {
        report: CatalogRefreshReport {
            snapshot,
            outcome: CatalogRefreshOutcome::Updated,
            errors: Vec::new(),
        },
        reason: CatalogRefreshReason::Command,
    });
    assert!(
        last_notice_text(&app)
            .unwrap_or_default()
            .contains("model catalog refreshed"),
        "{:?}",
        last_notice_text(&app)
    );
    assert_eq!(
        app.palette.as_ref().map(|palette| palette.kind),
        Some(PaletteKind::ModelScopes),
        "an async notice must not close the picker"
    );

    app.input = "draft".to_string();
    app.push_notice("ping");
    assert_eq!(app.input, "draft");
    app.push_local("pong");
    assert!(app.palette.is_none());
    assert!(app.input.is_empty());
}

#[tokio::test]
async fn submitting_while_active_stages_pending_input_above_composer() {
    let mut app = offline_test_app().await;
    app.on_event(AgentEvent::RunStarted);
    app.commit_pending();

    app.insert_text("steer the run");
    app.on_input(Event::Key(KeyEvent::new(
        KeyCode::Enter,
        KeyModifiers::NONE,
    )));
    app.commit_pending();
    assert_eq!(app.pending_inputs.len(), 1);
    assert_eq!(app.pending_inputs[0].kind, PendingInputKind::Steer);
    assert!(!app.live_cells.iter().any(|cell| matches!(
        cell,
        TranscriptCell::User { text, .. } if text == "steer the run"
    )));
    let screen = render_screen(&mut app, 80, 20);
    assert!(
        screen.iter().any(|row| row.contains("steer the run")),
        "{screen:?}"
    );
    assert!(
        screen.iter().any(|row| row.contains("Alt+Up/click edit")),
        "{screen:?}"
    );

    let id = app.pending_inputs[0].submission_id;
    app.on_event(AgentEvent::UserPromptDelivered {
        submission_id: Some(id),
        kind: tilde_core::UserPromptKind::Steer,
        text: "steer the run".to_string(),
        attachments: Vec::new(),
    });
    app.commit_pending();
    assert!(app.pending_inputs.is_empty());
    assert!(cells_contain_text(&app.live_cells, "steer the run"));
    let screen = render_screen(&mut app, 80, 20);
    assert!(
        !screen.iter().any(|row| row.contains("Alt+Up/click edit")),
        "{screen:?}"
    );
    assert!(
        screen.iter().any(|row| row.contains("steer the run")),
        "{screen:?}"
    );
}

#[tokio::test]
async fn enter_steers_and_alt_enter_queues_follow_up_while_active() {
    let mut app = offline_test_app().await;
    app.on_event(AgentEvent::RunStarted);
    app.commit_pending();
    app.insert_text("steer now");
    app.on_input(Event::Key(KeyEvent::new(
        KeyCode::Enter,
        KeyModifiers::NONE,
    )));
    app.insert_text("after the run");
    app.on_input(Event::Key(KeyEvent::new(KeyCode::Enter, KeyModifiers::ALT)));
    let kinds: Vec<PendingInputKind> = app.pending_inputs.iter().map(|item| item.kind).collect();
    assert_eq!(kinds, [PendingInputKind::Steer, PendingInputKind::FollowUp]);
}

#[tokio::test]
async fn dequeue_restores_queued_prompt_and_attachments_to_composer() {
    let mut app = offline_test_app().await;
    app.on_event(AgentEvent::RunStarted);
    app.commit_pending();
    app.insert_text("queued first");
    app.on_input(Event::Key(KeyEvent::new(
        KeyCode::Enter,
        KeyModifiers::NONE,
    )));
    app.insert_text("draft in progress");
    let id = app.pending_inputs.back().expect("pending").submission_id;
    let attachment = tiny_attachment("shot.png");
    app.on_event(AgentEvent::PromptDequeued {
        submission_id: Some(id),
        kind: UserPromptKind::Prompt,
        text: "queued first".to_string(),
        attachments: vec![attachment],
    });
    app.commit_pending();
    assert!(app.pending_inputs.is_empty());
    assert_eq!(app.input, "queued first\n\ndraft in progress");
    assert_eq!(app.cursor, app.input.len());
    assert_eq!(app.draft_attachments.len(), 1);
    assert!(app.restored_follow_up);
    assert!(app
        .toast
        .as_ref()
        .is_some_and(|toast| toast.text.contains("restored follow-up")));
}

#[tokio::test]
async fn undo_restores_the_last_prompt_to_the_composer() {
    let mut app = offline_test_app().await;
    app.run_command("/undo");
    assert!(app.input.is_empty());
    let attachment = tiny_attachment("shot.png");
    app.on_event(AgentEvent::PromptRestored {
        text: "fix the parser".to_string(),
        attachments: vec![attachment],
    });
    app.commit_pending();
    assert_eq!(app.input, "fix the parser");
    assert_eq!(app.cursor, app.input.len());
    assert_eq!(app.draft_attachments.len(), 1);
    assert!(!app.restored_follow_up);
    assert!(app
        .toast
        .as_ref()
        .is_some_and(|toast| toast.text.contains("restored last message")));
}

#[tokio::test]
async fn dequeued_follow_up_submits_as_follow_up_again() {
    let mut app = offline_test_app().await;
    app.on_event(AgentEvent::RunStarted);
    app.commit_pending();
    app.insert_text("after the run");
    app.on_input(Event::Key(KeyEvent::new(KeyCode::Enter, KeyModifiers::ALT)));
    let id = app.pending_inputs.back().expect("pending").submission_id;
    assert_eq!(
        app.pending_inputs.back().expect("pending").kind,
        PendingInputKind::FollowUp
    );
    app.on_event(AgentEvent::PromptDequeued {
        submission_id: Some(id),
        kind: UserPromptKind::Prompt,
        text: "after the run".to_string(),
        attachments: Vec::new(),
    });
    app.commit_pending();
    assert_eq!(app.input, "after the run");
    app.on_input(Event::Key(KeyEvent::new(
        KeyCode::Enter,
        KeyModifiers::NONE,
    )));
    assert_eq!(
        app.pending_inputs.back().expect("pending").kind,
        PendingInputKind::FollowUp
    );
}

#[tokio::test]
async fn clicking_pending_row_targets_its_submission() {
    let mut app = offline_test_app().await;
    app.on_event(AgentEvent::RunStarted);
    app.commit_pending();
    app.insert_text("first queued");
    app.on_input(Event::Key(KeyEvent::new(
        KeyCode::Enter,
        KeyModifiers::NONE,
    )));
    app.insert_text("second queued");
    app.on_input(Event::Key(KeyEvent::new(
        KeyCode::Enter,
        KeyModifiers::NONE,
    )));
    let _ = render_screen(&mut app, 80, 20);
    assert_eq!(app.pending_row_areas.len(), 2);
    let (first_id, first_area) = app.pending_row_areas[0];
    assert_eq!(
        app.pending_row_at(first_area.x + 1, first_area.y),
        Some(first_id)
    );
    app.on_mouse(MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column: first_area.x + 1,
        row: first_area.y,
        modifiers: KeyModifiers::NONE,
    });
    assert!(app.selection.is_none());
}

#[tokio::test]
async fn queue_command_lists_and_clears_pending_inputs() {
    let mut app = offline_test_app().await;
    app.on_event(AgentEvent::RunStarted);
    app.commit_pending();
    app.insert_text("first steer");
    app.on_input(Event::Key(KeyEvent::new(
        KeyCode::Enter,
        KeyModifiers::NONE,
    )));
    app.insert_text("second follow-up");
    app.on_input(Event::Key(KeyEvent::new(KeyCode::Enter, KeyModifiers::ALT)));
    let ids: Vec<u64> = app
        .pending_inputs
        .iter()
        .map(|item| item.submission_id)
        .collect();

    app.run_command("/queue");
    let listing = last_notice_text(&app).expect("queue listing");
    assert!(listing.contains("queued inputs: 2"), "{listing}");
    assert!(listing.contains("steer: first steer"), "{listing}");
    assert!(listing.contains("after run: second follow-up"), "{listing}");

    app.commit_pending();
    app.run_command("/queue clear");
    app.on_event(AgentEvent::QueueCleared {
        submission_ids: ids,
    });
    assert!(app.pending_inputs.is_empty());
    assert!(app
        .toast
        .as_ref()
        .is_some_and(|toast| toast.text.contains("cleared 2 queued")));
}

#[tokio::test]
async fn session_change_clears_pending_inputs() {
    let mut app = offline_test_app().await;
    app.on_event(AgentEvent::RunStarted);
    app.commit_pending();
    app.insert_text("queued");
    app.on_input(Event::Key(KeyEvent::new(
        KeyCode::Enter,
        KeyModifiers::NONE,
    )));
    assert_eq!(app.pending_inputs.len(), 1);
    app.on_event(AgentEvent::SessionChanged {
        reason: "resume".to_string(),
        path: None,
        title: None,
        variant: None,
        messages: Vec::new(),
        subagent_usage: Usage::default(),
    });
    assert!(app.pending_inputs.is_empty());
}

#[tokio::test]
async fn interrupt_on_steer_setting_toggles_and_persists() {
    let path = temp_config_file("interrupt-on-steer");
    let mut app = auth_test_app(None);
    app.config_path = Some(path.clone());
    assert!(!app.interrupt_on_steer);
    assert!(app
        .settings_items()
        .iter()
        .any(|item| { item.value == "toggle_interrupt_on_steer" && item.detail == "off" }));
    app.set_interrupt_on_steer(true);
    assert!(app.interrupt_on_steer);
    assert!(app
        .settings_items()
        .iter()
        .any(|item| item.value == "toggle_interrupt_on_steer" && item.detail == "on"));
    let text = std::fs::read_to_string(&path).unwrap();
    assert!(text.contains("interrupt_on_steer = true"), "{text}");
    let _ = std::fs::remove_dir_all(path.parent().unwrap());
}

#[tokio::test]
async fn empty_enter_interrupts_active_run_when_input_is_queued() {
    let mut app = offline_test_app().await;
    app.on_event(AgentEvent::RunStarted);
    app.commit_pending();
    app.insert_text("queued steer");
    app.on_input(Event::Key(KeyEvent::new(
        KeyCode::Enter,
        KeyModifiers::NONE,
    )));
    assert_eq!(app.pending_inputs.len(), 1);
    app.on_input(Event::Key(KeyEvent::new(
        KeyCode::Enter,
        KeyModifiers::NONE,
    )));
    assert_eq!(app.state, "aborting");
    assert_eq!(app.pending_inputs.len(), 1);
}

#[tokio::test]
async fn escape_clears_the_draft_and_needs_a_second_press_to_quit() {
    let mut app = auth_test_app(None);
    let esc = || Event::Key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
    app.input = "draft prompt".to_string();
    app.cursor = app.input.len();
    app.on_input(esc());
    assert!(app.input.is_empty());
    assert!(!app.quit && !app.quit_armed);
    app.on_input(Event::Key(KeyEvent::new(
        KeyCode::Char('z'),
        KeyModifiers::CONTROL,
    )));
    assert_eq!(app.input, "draft prompt");
    app.on_input(esc());

    app.on_input(esc());
    assert!(!app.quit && app.quit_armed);
    // The armed state ends with its hint.
    app.toast.as_mut().unwrap().until = Instant::now();
    app.expire_toast();
    app.on_input(esc());
    assert!(!app.quit);
    app.on_input(esc());
    assert!(app.quit);
}

#[tokio::test]
async fn transcript_search_gives_the_draft_back() {
    let mut app = auth_test_app(None);
    let ctrl_f = || Event::Key(KeyEvent::new(KeyCode::Char('f'), KeyModifiers::CONTROL));
    app.on_input(Event::Paste("a\nb\nc\nd\ne".to_string()));
    let draft = app.input.clone();
    app.on_input(ctrl_f());
    assert_eq!(app.input, "/search ");
    app.on_input(ctrl_f());
    assert_eq!(app.stashed_drafts.len(), 1);
    app.on_input(Event::Key(KeyEvent::new(
        KeyCode::Char('x'),
        KeyModifiers::NONE,
    )));
    app.on_input(Event::Key(KeyEvent::new(
        KeyCode::Enter,
        KeyModifiers::NONE,
    )));
    assert_eq!(app.input, draft);
    assert_eq!(app.expand_pasted_texts(&app.input), "a\nb\nc\nd\ne");
    app.on_input(Event::Paste("1\n2\n3\n4\n5".to_string()));
    assert_eq!(
        app.expand_pasted_texts(&app.input),
        "a\nb\nc\nd\ne1\n2\n3\n4\n5"
    );

    app.on_input(ctrl_f());
    app.on_input(Event::Key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)));
    assert!(app.input.starts_with(&draft));
}

#[tokio::test]
async fn idle_run_side_work_redraws_only_on_spinner_frames() {
    let mut app = auth_test_app(None);
    app.spinner_epoch = Instant::now() - Duration::from_secs(5);
    assert!(!app.advance_spinner(), "nothing is spinning");
    app.open_btw(Some("question".to_string()));
    assert!(app.btw_busy() && !app.active);
    let start = Instant::now();
    let mut redraws = 0;
    while start.elapsed() < Duration::from_millis(250) {
        redraws += usize::from(app.advance_spinner());
        std::thread::sleep(Duration::from_millis(5));
    }
    // One 100 ms frame per step, however often the loop ticks.
    let frames = start.elapsed().as_millis() as usize / 100 + 2;
    assert!((2..=frames).contains(&redraws), "{redraws}");
}

#[tokio::test]
async fn file_mentions_open_when_the_background_scan_finishes() {
    let mut app = auth_test_app(None);
    let at = || Event::Key(KeyEvent::new(KeyCode::Char('@'), KeyModifiers::NONE));
    app.on_input(at());
    assert!(app.palette.is_none());
    assert!(std::mem::take(&mut app.files_request));
    app.on_input(Event::Key(KeyEvent::new(
        KeyCode::Char('m'),
        KeyModifiers::NONE,
    )));
    assert!(!app.files_request, "one scan at a time");
    app.on_workspace_files(vec!["lib.rs".to_string(), "main.rs".to_string()]);
    let palette = app.palette.as_ref().expect("first scan opens the list");
    assert_eq!(palette.items.len(), 1);
    assert_eq!(palette.items[0].value, "main.rs");

    // A stale list stays usable while it is refreshed.
    app.files_stale = true;
    app.on_input(Event::Key(KeyEvent::new(
        KeyCode::Char('a'),
        KeyModifiers::NONE,
    )));
    assert!(app.files_request);
    assert!(app.palette.is_some());
}

#[tokio::test]
async fn diff_review_does_not_open_over_a_new_draft() {
    let hunk = || DiffHunk {
        path: "a.rs".to_string(),
        header: "@@ -1 +1 @@".to_string(),
        patch: String::new(),
    };
    let mut app = auth_test_app(None);
    app.run_command("/diff");
    assert_eq!(app.diff_request.take(), Some(DiffView::Review));
    app.input = "r".to_string();
    app.on_diff_outcome(DiffOutcome::Review(Ok(vec![hunk()])));
    assert!(app.palette.is_none());
    assert_eq!(app.input, "r");
    app.input.clear();
    app.on_diff_outcome(DiffOutcome::Review(Ok(vec![hunk()])));
    assert_eq!(app.palette.as_ref().unwrap().kind, PaletteKind::Diff);
}

#[tokio::test]
async fn diff_review_preview_skips_headers_and_shows_changed_lines() {
    // A git patch starts with file headers and a hunk header; the preview pane
    // is only three rows tall, so it must skip them to show changed lines.
    let mut app = auth_test_app(None);
    app.on_diff_outcome(DiffOutcome::Review(Ok(vec![DiffHunk {
        path: "a.rs".to_string(),
        header: "@@ -1 +1 @@".to_string(),
        patch: "--- a/a.rs\n+++ b/a.rs\n@@ -1 +1 @@\n-a\n+b\n".to_string(),
    }])));
    let rows = render_screen(&mut app, 100, 30);
    let screen = rows.join("\n");
    assert!(screen.contains("─ diff hunk ─"), "{screen}");
    assert!(screen.contains("-a"), "{screen}");
    assert!(screen.contains("+b"), "{screen}");
    assert!(!screen.contains("--- a/a.rs"), "{screen}");
}
