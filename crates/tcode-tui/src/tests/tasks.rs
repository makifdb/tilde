//! TUI tests: tasks.

use super::*;

#[test]
fn tasks_panel_formats_running_and_finished() {
    let manager = SubagentManager::new();
    let (id, _steering) = manager.register(
        tcode_tools::subagent::SubagentRole::Worker,
        "worker-1".to_string(),
        "fix parser".to_string(),
        true,
        "deepseek-flash".to_string(),
        Some("high".to_string()),
        tokio_util::sync::CancellationToken::new(),
    );
    manager.set_running(id);
    manager.set_turn(id, 2);
    manager.set_tool(id, Some("read: src/a.rs".to_string()));
    manager.add_usage(
        id,
        Usage {
            input: 1000,
            output: 500,
            ..Default::default()
        },
    );
    let entries = manager.list();
    assert_eq!(task_counts(&entries), (1, 0, 0));
    let rows = filtered_tasks(&entries, false);
    let row = modal_text(&[tasks_list_row(&rows[0], true, "⠋", 120)]);
    assert!(row.contains("#1 worker-1"), "{row}");
    assert!(row.contains("running"), "{row}");
    assert!(row.contains("turn 2"), "{row}");
    assert!(row.contains("read: src/a.rs"), "{row}");
    let detail = modal_text(&task_detail_lines(
        &manager.get(id).unwrap(),
        manager.steps(id).as_deref(),
        "⠋",
        100,
    ));
    assert!(detail.contains("status: running"), "{detail}");
    assert!(detail.contains("model: deepseek-flash:high"), "{detail}");
    assert!(detail.contains("current tool: read: src/a.rs"), "{detail}");

    manager.complete(
        id,
        tcode_tools::subagents::SubagentResult {
            content: "found it".to_string(),
            summary: "worker: 2 turns · 1.5K tokens".to_string(),
            trailer: "files changed: src/a.rs".to_string(),
            usage: Usage {
                input: 1000,
                output: 500,
                ..Default::default()
            },
            changed_files: vec!["src/a.rs".to_string()],
            worktree: Some("/tmp/wt".to_string()),
            partial: false,
        },
    );
    let entries = manager.list();
    assert_eq!(task_counts(&entries), (0, 0, 1));
    let rows = filtered_tasks(&entries, true);
    assert_eq!(rows.len(), 1);
    let row = modal_text(&[tasks_list_row(&rows[0], false, "⠋", 120)]);
    assert!(row.contains("#1 worker-1"), "{row}");
    assert!(row.contains("completed"), "{row}");
    let detail = modal_text(&task_detail_lines(
        &manager.get(id).unwrap(),
        manager.steps(id).as_deref(),
        "⠋",
        100,
    ));
    assert!(detail.contains("files changed: src/a.rs"), "{detail}");
    assert!(detail.contains("worktree: /tmp/wt"), "{detail}");
    assert!(detail.contains("found it"), "{detail}");
}

#[test]
fn tasks_panel_shows_interrupted_tasks_without_counting_active() {
    let interrupted = SubagentEntry {
        id: 1,
        role: tcode_tools::subagent::SubagentRole::Explorer,
        label: "task-1".to_string(),
        prompt: "audit".to_string(),
        status: tcode_tools::subagents::SubagentStatus::Interrupted,
        background: true,
        turns: 2,
        current_tool: None,
        usage: Usage {
            input: 5,
            output: 2,
            ..Usage::default()
        },
        result: None,
        error: Some(
            "interrupted when the previous session ended; not restarted automatically".to_string(),
        ),
        started_at: std::time::Instant::now(),
        finished_at: Some(std::time::Instant::now()),
        model: "model".to_string(),
        variant: None,
    };
    assert_eq!(task_counts(std::slice::from_ref(&interrupted)), (0, 1, 0));
    assert!(task_visible(&interrupted, false));
    let row = modal_text(&[tasks_list_row(&interrupted, false, "⠋", 120)]);
    assert!(row.contains("#1 task-1"), "{row}");
    assert!(row.contains("interrupted"), "{row}");
    let steps = vec![SubagentStep {
        turn: 0,
        kind: SubagentStepKind::User {
            text: "audit".to_string(),
        },
    }];
    let detail = modal_text(&task_detail_lines(&interrupted, Some(&steps), "⠋", 100));
    assert!(detail.contains("status: interrupted"), "{detail}");
    assert!(detail.contains("audit"), "{detail}");
    assert!(detail.contains("not restarted automatically"), "{detail}");
}

#[test]
fn tasks_modal_renders_list_and_detail_screen() {
    use ratatui::backend::TestBackend;
    let manager = SubagentManager::new();
    let (id, _) = manager.register(
        tcode_tools::subagent::SubagentRole::Explorer,
        "task-1".to_string(),
        "audit crates".to_string(),
        true,
        "model".to_string(),
        None,
        tokio_util::sync::CancellationToken::new(),
    );
    manager.set_running(id);
    manager.set_turn(id, 3);
    let entries = manager.list();
    let mut list_modal = TasksModal::list(false);
    let backend = TestBackend::new(100, 12);
    let mut terminal = Terminal::new(backend).unwrap();
    terminal
        .draw(|frame| {
            render_tasks_modal(
                frame,
                Rect::new(0, 0, 100, 12),
                &mut list_modal,
                &entries,
                None,
                "⠋",
            )
        })
        .unwrap();
    let buffer = terminal.backend().buffer();
    let screen: String = buffer
        .content
        .chunks(buffer.area.width as usize)
        .map(|row| row.iter().map(|cell| cell.symbol()).collect::<String>())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(screen.contains("Tasks · 1 active"), "{screen}");
    assert!(screen.contains("#1 task-1"), "{screen}");
    assert!(screen.contains("running"), "{screen}");

    let entry = manager.get(id).unwrap();
    let steps = vec![SubagentStep {
        turn: 1,
        kind: SubagentStepKind::Tool {
            call_id: "c1".to_string(),
            name: "read".to_string(),
            preview: r#"{"path":"src/lib.rs"}"#.to_string(),
            output: Some("fn main() {}".to_string()),
            ok: Some(true),
            summary: Some("read src/lib.rs".to_string()),
            duration_ms: Some(120),
        },
    }];
    let mut detail_modal = TasksModal::detail(id);
    let backend = TestBackend::new(100, 16);
    let mut terminal = Terminal::new(backend).unwrap();
    terminal
        .draw(|frame| {
            render_tasks_modal(
                frame,
                Rect::new(0, 0, 100, 16),
                &mut detail_modal,
                &entries,
                Some(&steps),
                "⠋",
            )
        })
        .unwrap();
    let buffer = terminal.backend().buffer();
    let screen: String = buffer
        .content
        .chunks(buffer.area.width as usize)
        .map(|row| row.iter().map(|cell| cell.symbol()).collect::<String>())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(screen.contains("Subagent #1"), "{screen}");
    assert!(screen.contains("prompt: audit crates"), "{screen}");
    assert!(screen.contains("Read(src/lib.rs)"), "{screen}");
    assert!(screen.contains("fn main() {}"), "{screen}");
    assert_eq!(entry.status, SubagentStatus::Running);
    assert_eq!(detail_modal.detail, Some(id));
}

#[test]
fn tasks_modal_detail_renders_live_steps_and_strip_overflow() {
    let manager = SubagentManager::new();
    let (id, _) = manager.register(
        tcode_tools::subagent::SubagentRole::Explorer,
        "task-1".to_string(),
        "audit crates".to_string(),
        true,
        "model".to_string(),
        None,
        tokio_util::sync::CancellationToken::new(),
    );
    manager.set_running(id);
    let entry = manager.get(id).unwrap();
    let steps = vec![
        SubagentStep {
            turn: 0,
            kind: SubagentStepKind::User {
                text: "audit crates".to_string(),
            },
        },
        SubagentStep {
            turn: 1,
            kind: SubagentStepKind::Tool {
                call_id: "c1".to_string(),
                name: "read".to_string(),
                preview: r#"{"path":"src/lib.rs"}"#.to_string(),
                output: Some("fn main() {}".to_string()),
                ok: Some(true),
                summary: Some("read src/lib.rs".to_string()),
                duration_ms: Some(120),
            },
        },
        SubagentStep {
            turn: 2,
            kind: SubagentStepKind::Assistant {
                text: "Found the issue.".to_string(),
            },
        },
    ];
    let text = modal_text(&task_detail_lines(&entry, Some(&steps), "⠋", 80));
    assert!(text.contains("Read(src/lib.rs)"), "{text}");
    assert!(text.contains("fn main() {}"), "{text}");
    assert!(text.contains("Found the issue."), "{text}");
    for index in 2..=5 {
        manager.register(
            tcode_tools::subagent::SubagentRole::Explorer,
            format!("extra-{index}"),
            "extra".to_string(),
            true,
            "model".to_string(),
            None,
            tokio_util::sync::CancellationToken::new(),
        );
        manager.set_running(index);
    }
    let strip = modal_text(&task_strip_lines(&manager.list(), "⠋", 100, 3));
    assert!(strip.contains("+3 more"), "{strip}");
    assert!(strip.contains("Ctrl+B"), "{strip}");
    let compact = modal_text(&task_strip_lines(&manager.list(), "⠋", 100, 1));
    assert_eq!(compact.lines().count(), 1, "{compact}");
    assert!(!compact.contains("more"), "{compact}");
}

#[tokio::test]
async fn subagent_usage_event_updates_session_total_without_last_turn() {
    let mut app = auth_test_app(None);
    app.on_event(AgentEvent::SubagentUsage(Usage {
        input: 7,
        output: 3,
        ..Usage::default()
    }));
    assert_eq!(app.session_usage.input, 7);
    assert_eq!(app.session_usage.output, 3);
    assert_eq!(app.usage.input, 0);
    app.on_event(AgentEvent::SessionChanged {
        reason: "resume".to_string(),
        path: None,
        title: None,
        variant: None,
        messages: vec![Message::assistant(
            "answer",
            Usage {
                input: 2,
                output: 1,
                ..Usage::default()
            },
            StopReason::Stop,
        )],
        subagent_usage: Usage {
            input: 7,
            output: 3,
            ..Usage::default()
        },
    });
    assert_eq!(app.session_usage.input, 9);
    assert_eq!(app.session_usage.output, 4);
    assert_eq!(app.usage.input, 2);
}

#[tokio::test]
async fn tasks_send_resumes_finished_task_through_launcher() {
    let mut app = auth_test_app(None);
    let launched = Arc::new(std::sync::Mutex::new(Vec::new()));
    app.tasks.set_launcher(
        "task".to_string(),
        Arc::new(RecordingLauncher {
            launched: Arc::clone(&launched),
        }),
    );
    let (id, _) = app.tasks.register(
        tcode_tools::subagent::SubagentRole::Explorer,
        "task-1".to_string(),
        "audit".to_string(),
        false,
        "model".to_string(),
        None,
        tokio_util::sync::CancellationToken::new(),
    );
    app.tasks.set_running(id);
    app.tasks.complete_partial(
        id,
        tcode_tools::subagents::SubagentResult {
            content: "partial findings".to_string(),
            summary: "task: 2 turns (partial)".to_string(),
            trailer: "partial: max turns reached; resume with task resume=1".to_string(),
            usage: Usage::default(),
            changed_files: Vec::new(),
            worktree: None,
            partial: true,
        },
    );
    app.run_command("/tasks all");
    let modal = app.tasks_modal.as_ref().expect("tasks modal");
    assert!(modal.show_all);
    assert!(modal.detail.is_none());
    let detail = modal_text(&task_detail_lines(
        &app.tasks.get(1).unwrap(),
        app.tasks.steps(1).as_deref(),
        "⠋",
        100,
    ));
    assert!(detail.contains("#1"), "{detail}");
    assert!(detail.contains("status: partial"), "{detail}");
    assert!(detail.contains("partial findings"), "{detail}");
    app.run_command("/tasks 1");
    assert_eq!(
        app.tasks_modal.as_ref().and_then(|modal| modal.detail),
        Some(1)
    );
    app.tasks_modal = None;
    app.run_command("/tasks send 1 continue the audit");
    let resumed = last_notice_text(&app).expect("resume output");
    assert!(
        resumed.contains("resumed task #1 in background"),
        "{resumed}"
    );
    assert_eq!(
        launched.lock().unwrap().as_slice(),
        &[(1, "continue the audit".to_string())]
    );
}

#[tokio::test]
async fn background_result_session_message_renders_as_notice() {
    let mut app = auth_test_app(None);
    let synthetic = "[background-job-result]\nBackground job #1 finished with status killed after 31s.\nThis is an automated event, not a user message.\ncommand: grep -o 'pattern' /Users/makifdb/.local/share/tcode/sessions/freeride/session-1797501452060.jsonl | head -3\nrecent output:\npartial line\nUse job action output id=1 to read the captured stdout/stderr.\nContinue the user's work using this report; do not ask the user to re-run the command.\n[/background-job-result]";
    app.on_event(AgentEvent::SessionChanged {
        reason: "session".to_string(),
        path: None,
        title: None,
        variant: None,
        messages: vec![Message::user(synthetic)],
        subagent_usage: Usage::default(),
    });
    let notice = last_notice_text(&app).expect("background notice");
    assert!(
        notice.starts_with("background job #1 killed · 31s · grep -o 'pattern'"),
        "{notice}"
    );
    assert!(notice.ends_with("..."), "{notice}");
    assert!(!notice.contains("[background-job-result]"), "{notice}");
    assert!(!notice.contains("automated event"), "{notice}");
    assert!(!notice.contains("Use job action"), "{notice}");
    assert!(
        !app.pending
            .iter()
            .any(|cell| matches!(cell, TranscriptCell::User { .. })),
        "synthetic background message must not render as a user bubble"
    );

    let task = "[background-task-result]\nBackground subagent task #1 (worker, scope) finished with status completed.\nThis is an automated event, not a user message.\nreport:\nall done\n[/background-task-result]";
    app.on_event(AgentEvent::SessionChanged {
        reason: "session".to_string(),
        path: None,
        title: None,
        variant: None,
        messages: vec![Message::user(task)],
        subagent_usage: Usage::default(),
    });
    let notice = last_notice_text(&app).expect("task notice");
    assert_eq!(
        notice,
        "background subagent task #1 (worker, scope) completed"
    );
}

#[tokio::test]
async fn tasks_command_lists_steers_and_stops() {
    let mut app = auth_test_app(None);
    let (id, steering) = app.tasks.register(
        tcode_tools::subagent::SubagentRole::Worker,
        "worker-1".to_string(),
        "fix parser".to_string(),
        true,
        "model".to_string(),
        None,
        tokio_util::sync::CancellationToken::new(),
    );
    app.tasks.set_running(id);
    app.run_command("/tasks");
    assert!(app
        .tasks_modal
        .as_ref()
        .is_some_and(|modal| modal.detail.is_none()));
    assert_eq!(app.modal_task_target(), Some(id));
    app.tasks_modal = None;
    app.on_input(Event::Key(KeyEvent::new(
        KeyCode::Char('b'),
        KeyModifiers::CONTROL,
    )));
    assert!(app.tasks_modal.is_some());
    app.tasks_modal = None;
    app.run_command("/tasks");
    app.on_input(Event::Key(KeyEvent::new(
        KeyCode::Enter,
        KeyModifiers::NONE,
    )));
    assert_eq!(
        app.tasks_modal.as_ref().and_then(|modal| modal.detail),
        Some(id)
    );
    app.on_input(Event::Key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)));
    assert!(app
        .tasks_modal
        .as_ref()
        .is_some_and(|modal| modal.detail.is_none()));
    app.on_input(Event::Key(KeyEvent::new(
        KeyCode::Char('m'),
        KeyModifiers::NONE,
    )));
    assert!(app.tasks_modal.is_none());
    assert_eq!(app.input, format!("/tasks send {id} "));

    app.run_command("/tasks send 1 focus on parser");
    let sent = last_notice_text(&app).expect("send output");
    assert!(sent.contains("sent message to task #1"), "{sent}");
    assert_eq!(steering.lock().unwrap()[0].text, "focus on parser");

    app.run_command("/tasks 1");
    assert_eq!(
        app.tasks_modal.as_ref().and_then(|modal| modal.detail),
        Some(id)
    );
    app.tasks_modal = None;

    app.run_command("/tasks stop 1");
    let stopped = last_notice_text(&app).expect("stop output");
    assert!(stopped.contains("cancelling task #1"), "{stopped}");
    assert!(app.tasks.get(id).unwrap().status.is_finished());
}

fn register_running_task(app: &App, label: &str) -> u64 {
    let (id, _) = app.tasks.register(
        tcode_tools::subagent::SubagentRole::Explorer,
        label.to_string(),
        "audit".to_string(),
        true,
        "model".to_string(),
        None,
        tokio_util::sync::CancellationToken::new(),
    );
    app.tasks.set_running(id);
    id
}

fn finish_task(app: &App, id: u64, content: &str) {
    app.tasks.complete(
        id,
        tcode_tools::subagents::SubagentResult {
            content: content.to_string(),
            summary: String::new(),
            trailer: String::new(),
            usage: Usage::default(),
            changed_files: Vec::new(),
            worktree: None,
            partial: false,
        },
    );
}

fn press(app: &mut App, code: KeyCode) {
    app.on_input(Event::Key(KeyEvent::new(code, KeyModifiers::NONE)));
}

fn draw_screen(app: &mut App) -> String {
    let mut terminal = Terminal::new(ratatui::backend::TestBackend::new(100, 20)).unwrap();
    terminal.draw(|frame| app.render_frame(frame)).unwrap();
    let buffer = terminal.backend().buffer();
    buffer
        .content
        .chunks(buffer.area.width as usize)
        .map(|row| row.iter().map(|cell| cell.symbol()).collect::<String>())
        .collect::<Vec<_>>()
        .join("\n")
}

fn numbered_lines(count: usize) -> String {
    (0..count)
        .map(|index| format!("row-{index:03}"))
        .collect::<Vec<_>>()
        .join("\n")
}

#[tokio::test]
async fn tasks_selection_follows_task_when_earlier_one_finishes() {
    let mut app = auth_test_app(None);
    let first = register_running_task(&app, "first");
    let second = register_running_task(&app, "second");
    let third = register_running_task(&app, "third");
    app.run_command("/tasks");
    draw_screen(&mut app);
    press(&mut app, KeyCode::Down);
    assert_eq!(app.modal_task_target(), Some(second));

    finish_task(&app, first, "done");
    let screen = draw_screen(&mut app);
    let row = screen.lines().find(|row| row.contains("› "));
    assert!(row.is_some_and(|row| row.contains("#2 second")), "{screen}");
    assert_eq!(app.modal_task_target(), Some(second));
    press(&mut app, KeyCode::Char('x'));
    assert_eq!(
        app.tasks.get(second).unwrap().status,
        SubagentStatus::Cancelled
    );
    assert_eq!(
        app.tasks.get(third).unwrap().status,
        SubagentStatus::Running
    );
}

#[tokio::test]
async fn tasks_stop_never_hits_a_neighbour_the_user_has_not_seen_selected() {
    let mut app = auth_test_app(None);
    let first = register_running_task(&app, "first");
    let second = register_running_task(&app, "second");
    app.run_command("/tasks");
    draw_screen(&mut app);
    // The highlighted task finishes between the last frame and the key press.
    finish_task(&app, first, "done");
    press(&mut app, KeyCode::Char('x'));
    assert_eq!(
        app.tasks.get(second).unwrap().status,
        SubagentStatus::Running
    );
    draw_screen(&mut app);
    assert_eq!(app.modal_task_target(), Some(second));
}

#[tokio::test]
async fn tasks_show_all_toggle_keeps_selected_task() {
    let mut app = auth_test_app(None);
    let first = register_running_task(&app, "first");
    let second = register_running_task(&app, "second");
    finish_task(&app, first, "done");
    app.run_command("/tasks");
    draw_screen(&mut app);
    assert_eq!(app.modal_task_target(), Some(second));
    press(&mut app, KeyCode::Char('a'));
    draw_screen(&mut app);
    assert_eq!(app.modal_task_target(), Some(second));
}

#[tokio::test]
async fn tasks_detail_scroll_is_bounded_at_both_ends() {
    let mut app = auth_test_app(None);
    let id = register_running_task(&app, "first");
    finish_task(&app, id, &numbered_lines(60));
    app.run_command("/tasks 1");
    let bottom = draw_screen(&mut app);
    assert!(bottom.contains("row-059"), "{bottom}");

    press(&mut app, KeyCode::Home);
    let top = draw_screen(&mut app);
    assert!(top.contains("status: completed"), "{top}");
    press(&mut app, KeyCode::Down);
    let moved = draw_screen(&mut app);
    assert_ne!(top, moved, "Down after Home must scroll");

    // Overscrolling must not bank presses that Down has to undo first.
    for _ in 0..200 {
        press(&mut app, KeyCode::Up);
        draw_screen(&mut app);
    }
    assert_eq!(draw_screen(&mut app), top);
    press(&mut app, KeyCode::Down);
    assert_eq!(draw_screen(&mut app), moved);
    press(&mut app, KeyCode::End);
    assert_eq!(draw_screen(&mut app), bottom);
}

#[test]
fn tasks_detail_view_stays_put_while_new_steps_arrive() {
    let manager = SubagentManager::new();
    let (id, _) = manager.register(
        tcode_tools::subagent::SubagentRole::Explorer,
        "first".to_string(),
        "audit".to_string(),
        true,
        "model".to_string(),
        None,
        tokio_util::sync::CancellationToken::new(),
    );
    manager.set_running(id);
    let step = |index: usize| SubagentStep {
        turn: 1,
        kind: SubagentStepKind::Assistant {
            text: format!("step-{index:03}"),
        },
    };
    let mut steps: Vec<SubagentStep> = (0..20).map(step).collect();
    let mut modal = TasksModal::detail(id);
    let draw = |modal: &mut TasksModal, steps: &[SubagentStep]| -> Vec<String> {
        let mut terminal = Terminal::new(ratatui::backend::TestBackend::new(60, 12)).unwrap();
        terminal
            .draw(|frame| {
                render_tasks_modal(
                    frame,
                    Rect::new(0, 0, 60, 12),
                    modal,
                    &manager.list(),
                    Some(steps),
                    "⠋",
                )
            })
            .unwrap();
        let buffer = terminal.backend().buffer();
        buffer
            .content
            .chunks(60)
            .map(|row| row.iter().map(|cell| cell.symbol()).collect::<String>())
            .filter(|row| row.contains("step-"))
            .collect()
    };
    let following = draw(&mut modal, &steps);
    modal.scroll_detail_up(9);
    let before = draw(&mut modal, &steps);
    assert_ne!(following, before);
    steps.extend((20..25).map(step));
    assert_eq!(draw(&mut modal, &steps), before);
    manager.set_tool(id, Some("read: src/a.rs".to_string()));
    assert_eq!(draw(&mut modal, &steps), before);
    modal.scroll_detail_down(1000);
    let latest = draw(&mut modal, &steps);
    assert!(latest.last().unwrap().contains("step-024"), "{latest:?}");
}

#[tokio::test]
async fn tasks_modal_handles_mouse_wheel() {
    let mut app = auth_test_app(None);
    for index in 0..5 {
        register_running_task(&app, &format!("t{index}"));
    }
    let wheel = |kind| {
        Event::Mouse(MouseEvent {
            kind,
            column: 5,
            row: 5,
            modifiers: KeyModifiers::NONE,
        })
    };
    app.run_command("/tasks");
    draw_screen(&mut app);
    app.on_input(wheel(MouseEventKind::ScrollDown));
    assert_eq!(app.modal_task_target(), Some(2));
    app.on_input(wheel(MouseEventKind::ScrollUp));
    assert_eq!(app.modal_task_target(), Some(1));

    finish_task(&app, 1, &numbered_lines(60));
    app.run_command("/tasks 1");
    let bottom = draw_screen(&mut app);
    app.on_input(wheel(MouseEventKind::ScrollUp));
    assert_ne!(draw_screen(&mut app), bottom);
}

#[tokio::test]
async fn approval_over_tasks_modal_receives_the_keys() {
    let mut app = auth_test_app(None);
    let id = register_running_task(&app, "first");
    app.run_command("/tasks");
    let (reply, mut decision) = oneshot::channel();
    open_settled_approval(
        &mut app,
        ApprovalPrompt {
            request: bash_request("cargo test"),
            reply,
            source: None,
        },
    );
    draw_screen(&mut app);
    press(&mut app, KeyCode::Char('x'));
    assert_eq!(app.tasks.get(id).unwrap().status, SubagentStatus::Running);
    press(&mut app, KeyCode::Char('y'));
    assert!(decision.try_recv().is_ok(), "approval must be answered");
    assert!(app.tasks_modal.is_some());
}

#[tokio::test]
async fn tasks_detail_steps_between_listed_tasks() {
    let mut app = auth_test_app(None);
    for label in ["first", "second", "third"] {
        register_running_task(&app, label);
    }
    app.run_command("/tasks");
    press(&mut app, KeyCode::Enter);
    press(&mut app, KeyCode::Left);
    assert_eq!(app.modal_task_target(), Some(1));
    press(&mut app, KeyCode::Right);
    assert_eq!(app.modal_task_target(), Some(2));
    // Finishing hides the open task from the list; stepping still works.
    finish_task(&app, 2, "done");
    let screen = draw_screen(&mut app);
    assert!(screen.contains("Subagent #2"), "{screen}");
    press(&mut app, KeyCode::Right);
    assert_eq!(app.modal_task_target(), Some(3));
    press(&mut app, KeyCode::Right);
    assert_eq!(app.modal_task_target(), Some(3));
    press(&mut app, KeyCode::Left);
    assert_eq!(app.modal_task_target(), Some(1));
    press(&mut app, KeyCode::Right);
    press(&mut app, KeyCode::Esc);
    draw_screen(&mut app);
    assert!(app.tasks_modal.as_ref().unwrap().detail.is_none());
    assert_eq!(app.modal_task_target(), Some(3));
}

#[tokio::test]
async fn tasks_message_key_brings_the_draft_back() {
    let mut app = auth_test_app(None);
    let id = register_running_task(&app, "first");
    let open_message = |app: &mut App| {
        app.open_tasks_modal(false);
        press(app, KeyCode::Char('m'));
        assert_eq!(app.input, format!("/tasks send {id} "));
    };
    let paste = "pasted line\n".repeat(40);
    app.on_input(Event::Paste(paste.clone()));
    for ch in "half".chars() {
        press(&mut app, KeyCode::Char(ch));
    }
    let draft = app.input.clone();
    assert!(!app.pasted_texts.is_empty());

    // Sent: the draft returns with its paste intact.
    open_message(&mut app);
    // Pressing `m` again must not stash the untouched prompt.
    open_message(&mut app);
    for ch in "go".chars() {
        press(&mut app, KeyCode::Char(ch));
    }
    press(&mut app, KeyCode::Enter);
    let sent = last_notice_text(&app).expect("send output");
    assert!(sent.contains("sent message to task #1"), "{sent}");
    assert_eq!(app.input, draft);
    assert_eq!(app.cursor, draft.len());
    assert!(app.expand_pasted_texts(&draft).contains(paste.trim_end()));

    // Erased instead of sent.
    open_message(&mut app);
    for _ in 0..app.input.len() {
        press(&mut app, KeyCode::Backspace);
    }
    assert_eq!(app.input, draft);
    assert!(app.stashed_drafts.is_empty());
}
