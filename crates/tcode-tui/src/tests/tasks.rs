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
    let list_modal = TasksModal {
        show_all: false,
        selected: 0,
        detail: None,
        detail_from_list: false,
        detail_scroll_back: 0,
    };
    let backend = TestBackend::new(100, 12);
    let mut terminal = Terminal::new(backend).unwrap();
    terminal
        .draw(|frame| {
            render_tasks_modal(
                frame,
                Rect::new(0, 0, 100, 12),
                &list_modal,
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
    let detail_modal = TasksModal {
        show_all: false,
        selected: 0,
        detail: Some(id),
        detail_from_list: true,
        detail_scroll_back: 0,
    };
    let backend = TestBackend::new(100, 16);
    let mut terminal = Terminal::new(backend).unwrap();
    terminal
        .draw(|frame| {
            render_tasks_modal(
                frame,
                Rect::new(0, 0, 100, 16),
                &detail_modal,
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
