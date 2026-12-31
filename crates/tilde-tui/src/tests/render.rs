//! TUI tests: render.

use super::*;
use crate::markdown::LineLink;
use ratatui::buffer::Buffer;

#[test]
fn git_status_parse_reads_branch_and_dirty_state() {
    assert_eq!(
        parse_git_status("# branch.oid (initial)\n# branch.head main\n"),
        Some(("main".to_string(), false))
    );
    assert_eq!(
        parse_git_status(
            "# branch.oid abcdef1234567890\n# branch.head feature/x\n1 .M N... 100644 100644 100644 a b c\n"
        ),
        Some(("feature/x".to_string(), true))
    );
    assert_eq!(
        parse_git_status("# branch.oid (initial)\n# branch.head main\n? a\n"),
        Some(("main".to_string(), true))
    );
    assert_eq!(
        parse_git_status("# branch.oid abcdef1234567890\n# branch.head (detached)\n"),
        Some(("@abcdef1".to_string(), false))
    );
    assert_eq!(parse_git_status(""), None);
}

#[test]
fn probe_git_info_reads_work_tree_and_folder() {
    if std::process::Command::new("git")
        .arg("--version")
        .output()
        .is_err()
    {
        return;
    }
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!("tilde-tui-git-{}-{stamp}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let folder = dir.file_name().unwrap().to_string_lossy().into_owned();
    let info = probe_git_info(&dir);
    assert_eq!(info.folder, folder);
    assert_eq!(info.branch, None);
    assert!(!info.dirty);

    let git = |args: &[&str]| {
        let status = std::process::Command::new("git")
            .arg("-C")
            .arg(&dir)
            .args(args)
            .status()
            .unwrap();
        assert!(status.success(), "git {args:?}");
    };
    git(&["init", "-q", "-b", "main"]);
    let info = probe_git_info(&dir);
    assert_eq!(info.branch.as_deref(), Some("main"));
    assert!(!info.dirty);

    std::fs::write(dir.join("draft.txt"), "x").unwrap();
    let info = probe_git_info(&dir);
    assert_eq!(info.branch.as_deref(), Some("main"));
    assert!(info.dirty);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn status_model_label_uses_effective_variant() {
    assert_eq!(
        status_model_label("deepseek", "deepseek-flash", None),
        " deepseek-flash:high "
    );
    assert_eq!(
        status_model_label("deepseek", "deepseek-flash", Some("off")),
        " deepseek-flash:off "
    );
    assert_eq!(
        status_model_label("mock", "mock-model", Some("high")),
        " mock-model "
    );
}

#[test]
fn selection_text_respects_rows_and_columns() {
    let rows = vec![
        "hello world          ".to_string(),
        "second line          ".to_string(),
    ];
    let area = Rect::new(0, 0, 21, 2);
    let one = selected_text(
        &rows,
        &[],
        area,
        TextSelection {
            anchor: (0, 0),
            focus: (4, 0),
        },
    )
    .unwrap();
    assert_eq!(one, "hello");
    let multi = selected_text(
        &rows,
        &[],
        area,
        TextSelection {
            anchor: (6, 0),
            focus: (2, 1),
        },
    )
    .unwrap();
    assert_eq!(multi, "world\nsec");
    assert_eq!(slice_cells("漢a", 0, 3), "漢a");
}

#[tokio::test]
async fn streaming_tokens_leave_a_scrolled_reader_in_place() {
    let mut app = offline_test_app().await;
    app.on_event(AgentEvent::RunStarted);
    app.commit_pending();
    for index in 0..30 {
        stream_text(&mut app, &format!("stream row {index}\n\n"));
    }
    let _ = render_screen(&mut app, 60, 20);
    app.on_input(page_up());
    let screen = render_screen(&mut app, 60, 20);
    let before = transcript_rows(&app, &screen);
    assert!(!app.transcript_scroll.is_latest());
    assert!(
        before.iter().any(|row| row.contains("stream row")),
        "{before:?}"
    );
    assert!(
        screen.iter().any(|row| row.contains("back to bottom")),
        "{screen:?}"
    );

    for index in 30..40 {
        stream_text(&mut app, &format!("stream row {index}\n\n"));
    }
    let screen = render_screen(&mut app, 60, 20);
    assert_eq!(transcript_rows(&app, &screen), before);
    assert!(
        screen.iter().any(|row| row.contains("new activity")),
        "{screen:?}"
    );

    app.on_input(Event::Key(KeyEvent::new(
        KeyCode::End,
        KeyModifiers::CONTROL,
    )));
    assert!(app.transcript_scroll.is_latest());
    let screen = render_screen(&mut app, 60, 20);
    let after = transcript_rows(&app, &screen);
    assert!(!screen.iter().any(|row| row.contains("back to bottom")));
    assert!(
        after.iter().any(|row| row.contains("stream row 39")),
        "{after:?}"
    );
}

#[tokio::test]
async fn back_to_bottom_chip_click_and_escape_return_to_latest() {
    let mut app = offline_test_app().await;
    app.on_event(AgentEvent::RunStarted);
    app.commit_pending();
    for index in 0..30 {
        stream_text(&mut app, &format!("stream row {index}\n\n"));
    }
    let _ = render_screen(&mut app, 60, 20);
    app.on_input(page_up());
    let screen = render_screen(&mut app, 60, 20);
    assert!(
        screen.iter().any(|row| row.contains("back to bottom")),
        "{screen:?}"
    );
    assert!(!app.transcript_scroll.is_latest());

    let pointer = |kind, column: u16, row: u16| {
        Event::Mouse(MouseEvent {
            kind,
            column,
            row,
            modifiers: KeyModifiers::NONE,
        })
    };
    let hint = app.follow_hint_area;
    assert!(hint.width > 0, "chip rect should be tracked");
    let chip_column = hint.x + hint.width / 2;
    // Hovering the chip never scrolls on its own.
    app.on_input(pointer(MouseEventKind::Moved, chip_column, hint.y));
    assert!(!app.transcript_scroll.is_latest());
    // Activation waits for release inside the chip.
    app.on_input(pointer(
        MouseEventKind::Down(MouseButton::Left),
        chip_column,
        hint.y,
    ));
    assert!(!app.transcript_scroll.is_latest());
    app.on_input(pointer(
        MouseEventKind::Up(MouseButton::Left),
        chip_column,
        hint.y,
    ));
    assert!(app.transcript_scroll.is_latest());
    let screen = render_screen(&mut app, 60, 20);
    assert!(
        !screen.iter().any(|row| row.contains("back to bottom")),
        "{screen:?}"
    );

    // Releasing outside the chip cancels the click.
    app.on_input(page_up());
    let _ = render_screen(&mut app, 60, 20);
    assert!(!app.transcript_scroll.is_latest());
    let hint = app.follow_hint_area;
    app.on_input(pointer(
        MouseEventKind::Down(MouseButton::Left),
        chip_column,
        hint.y,
    ));
    app.on_input(pointer(
        MouseEventKind::Up(MouseButton::Left),
        chip_column,
        hint.y.saturating_sub(1),
    ));
    assert!(!app.transcript_scroll.is_latest());

    // Esc while scrolled returns to latest instead of aborting or quitting.
    app.on_input(Event::Key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)));
    assert!(app.transcript_scroll.is_latest());
    assert!(!app.quit);
    assert_ne!(app.state, "aborting");

    // Ctrl+Enter jumps back without submitting the composer draft.
    app.insert_text("still drafting");
    app.on_input(page_up());
    let _ = render_screen(&mut app, 60, 20);
    assert!(!app.transcript_scroll.is_latest());
    app.on_input(Event::Key(KeyEvent::new(
        KeyCode::Enter,
        KeyModifiers::CONTROL,
    )));
    assert!(app.transcript_scroll.is_latest());
    assert_eq!(app.input, "still drafting");
}

#[tokio::test]
async fn pressing_in_transcript_does_not_show_follow_hint() {
    let mut app = offline_test_app().await;
    app.on_event(AgentEvent::RunStarted);
    app.commit_pending();
    for index in 0..30 {
        stream_text(&mut app, &format!("stream row {index}\n\n"));
    }
    let _ = render_screen(&mut app, 60, 20);
    assert!(app.transcript_scroll.is_latest());
    let pointer = |kind, column: u16, row: u16| {
        Event::Mouse(MouseEvent {
            kind,
            column,
            row,
            modifiers: KeyModifiers::NONE,
        })
    };
    let area = app.transcript_area;
    let column = area.x + 1;
    let row = area.y + 1;

    app.on_input(pointer(
        MouseEventKind::Down(MouseButton::Left),
        column,
        row,
    ));
    let screen = render_screen(&mut app, 60, 20);
    assert!(
        !screen.iter().any(|line| line.contains("back to bottom")),
        "{screen:?}"
    );
    assert_eq!(app.follow_hint_area.width, 0);

    // Streaming while the button is held must not flash the unseen hint.
    stream_text(&mut app, "stream row 30\n\n");
    let screen = render_screen(&mut app, 60, 20);
    assert!(
        !screen.iter().any(|line| line.contains("new activity")),
        "{screen:?}"
    );

    app.on_input(pointer(
        MouseEventKind::Drag(MouseButton::Left),
        column + 4,
        row,
    ));
    let screen = render_screen(&mut app, 60, 20);
    assert!(
        !screen.iter().any(|line| line.contains("back to bottom")),
        "{screen:?}"
    );

    app.on_input(pointer(
        MouseEventKind::Up(MouseButton::Left),
        column + 4,
        row,
    ));
    assert!(app.transcript_scroll.is_latest());
    let screen = render_screen(&mut app, 60, 20);
    assert!(!screen.iter().any(|line| line.contains("back to bottom")));
}

#[tokio::test]
async fn follow_hint_label_degrades_to_fit_the_status_line() {
    let mut app = offline_test_app().await;
    assert_eq!(app.follow_hint_label(60), Some(" ↓ back to bottom · Esc "));
    assert_eq!(app.follow_hint_label(20), Some(" ↓ back to bottom "));
    assert_eq!(app.follow_hint_label(11), Some(" ↓ bottom "));
    assert_eq!(app.follow_hint_label(3), Some(" ↓ "));
    assert_eq!(app.follow_hint_label(2), None);
    app.scroll_unseen = true;
    assert_eq!(app.follow_hint_label(60), Some(" ↓ new activity · Esc "));
    assert_eq!(app.follow_hint_label(18), Some(" ↓ new activity "));
    assert_eq!(app.follow_hint_label(8), Some(" ↓ new "));
    assert_eq!(app.follow_hint_label(3), Some(" ↓ "));
    assert_eq!(app.follow_hint_label(2), None);
}

#[tokio::test]
async fn status_line_shows_folder_branch_and_dirty_marker() {
    let mut app = offline_test_app().await;
    assert_eq!(app.git_status_segment(), None);
    app.on_git_info(GitInfo {
        folder: "tilde".to_string(),
        branch: Some("main".to_string()),
        dirty: false,
    });
    assert!(app.status_parts().1.ends_with(" · tilde:main"));
    app.on_git_info(GitInfo {
        folder: "tilde".to_string(),
        branch: Some("main".to_string()),
        dirty: true,
    });
    assert!(app.status_parts().1.ends_with(" · tilde:main*"));
    let screen = render_screen(&mut app, 100, 20);
    assert!(
        screen.iter().any(|row| row.contains("tilde:main*")),
        "{screen:?}"
    );
    let narrow = render_screen(&mut app, 24, 20);
    assert!(narrow.iter().any(|row| row.contains("ready")), "{narrow:?}");
    assert!(
        !narrow.iter().any(|row| row.contains("tilde:main*")),
        "{narrow:?}"
    );
    app.on_git_info(GitInfo {
        folder: "tilde".to_string(),
        branch: None,
        dirty: false,
    });
    assert!(app.status_parts().1.ends_with(" · tilde"));
    app.dirty = false;
    app.on_git_info(GitInfo {
        folder: "tilde".to_string(),
        branch: None,
        dirty: false,
    });
    assert!(!app.dirty);
}

#[test]
fn status_segments_drop_low_priority_when_narrow() {
    let mut segments = vec![
        (" idle".to_string(), 0),
        (" · auto".to_string(), 1),
        (" · tilde:main".to_string(), 4),
        (" · sandbox: on".to_string(), 5),
    ];
    assert_eq!(fit_status_segments(&mut segments, 12), " idle · auto");
    let mut only_state = vec![(" idle".to_string(), 0), (" · tilde:main".to_string(), 4)];
    assert_eq!(fit_status_segments(&mut only_state, 3), " idle");
}

#[tokio::test]
async fn ctrl_enter_still_submits_at_the_latest_output() {
    let mut app = offline_test_app().await;
    app.on_event(AgentEvent::RunStarted);
    for index in 0..30 {
        stream_text(&mut app, &format!("stream row {index}\n\n"));
    }
    app.on_event(AgentEvent::MessageCompleted {
        stop: StopReason::Stop,
    });
    app.commit_pending();
    app.on_event(AgentEvent::RunFinished {
        reason: RunEnd::Completed,
    });
    app.commit_pending();
    let _ = render_screen(&mut app, 60, 20);
    assert!(app.transcript_scroll.is_latest());

    app.insert_text("ctrl enter prompt");
    app.on_input(Event::Key(KeyEvent::new(
        KeyCode::Enter,
        KeyModifiers::CONTROL,
    )));
    deliver_prompt(&mut app, "ctrl enter prompt", Vec::new());
    app.commit_pending();
    let screen = render_screen(&mut app, 60, 20);
    assert!(
        screen.iter().any(|row| row.contains("ctrl enter prompt")),
        "{screen:?}"
    );
    assert!(app.input.is_empty());
}

#[tokio::test]
async fn completion_keeps_the_reader_on_the_streamed_rows() {
    let mut app = offline_test_app().await;
    app.on_event(AgentEvent::RunStarted);
    for index in 0..20 {
        stream_text(&mut app, &format!("history row {index}\n\n"));
    }
    app.on_event(AgentEvent::MessageCompleted {
        stop: StopReason::Stop,
    });
    app.commit_pending();
    app.on_event(AgentEvent::RunFinished {
        reason: RunEnd::Completed,
    });
    app.commit_pending();

    app.on_event(AgentEvent::RunStarted);
    for index in 0..20 {
        stream_text(&mut app, &format!("answer row {index}\n\n"));
    }
    let _ = render_screen(&mut app, 60, 24);
    app.on_input(page_up());
    let screen = render_screen(&mut app, 60, 24);
    let before = transcript_rows(&app, &screen);
    assert!(
        before.iter().any(|row| row.contains("answer row")),
        "{before:?}"
    );

    app.on_event(AgentEvent::MessageCompleted {
        stop: StopReason::Stop,
    });
    app.commit_pending();
    app.on_event(AgentEvent::RunFinished {
        reason: RunEnd::Completed,
    });
    app.commit_pending();
    let screen = render_screen(&mut app, 60, 24);
    let after = transcript_rows(&app, &screen);
    assert!(!app.transcript_scroll.is_latest());
    assert_eq!(after, before, "completing the message moved the viewport");
}

#[tokio::test]
async fn submitting_prompt_returns_to_the_latest_output() {
    let mut app = offline_test_app().await;
    app.on_event(AgentEvent::RunStarted);
    for index in 0..30 {
        stream_text(&mut app, &format!("stream row {index}\n\n"));
    }
    app.on_event(AgentEvent::MessageCompleted {
        stop: StopReason::Stop,
    });
    app.commit_pending();
    app.on_event(AgentEvent::RunFinished {
        reason: RunEnd::Completed,
    });
    app.commit_pending();
    let _ = render_screen(&mut app, 60, 20);
    app.on_input(page_up());
    let screen = render_screen(&mut app, 60, 20);
    let before = transcript_rows(&app, &screen);
    assert!(!app.transcript_scroll.is_latest());

    app.insert_text("next prompt");
    app.on_input(Event::Key(KeyEvent::new(
        KeyCode::Enter,
        KeyModifiers::NONE,
    )));
    deliver_prompt(&mut app, "next prompt", Vec::new());
    app.commit_pending();
    assert!(app.transcript_scroll.is_latest());
    let screen = render_screen(&mut app, 60, 20);
    let after = transcript_rows(&app, &screen);
    assert_ne!(after, before);
    assert!(
        after.iter().any(|row| row.contains("next prompt")),
        "{after:?}"
    );
}

#[test]
fn selection_copy_skips_code_label_and_joins_wrapped_rows() {
    let rows = vec![
        "rust                ".to_string(),
        "alpha be            ".to_string(),
        "ta gamma            ".to_string(),
    ];
    let copy = vec![
        CopyMeta {
            skip_row: true,
            skip_cols: 0,
            join_prev: false,
        },
        CopyMeta {
            skip_row: false,
            skip_cols: 0,
            join_prev: false,
        },
        CopyMeta {
            skip_row: false,
            skip_cols: 0,
            join_prev: true,
        },
    ];
    let area = Rect::new(0, 0, 20, 3);
    let text = selected_text(
        &rows,
        &copy,
        area,
        TextSelection {
            anchor: (0, 0),
            focus: (19, 2),
        },
    )
    .unwrap();
    assert_eq!(text, "alpha beta gamma");
}

#[test]
fn mark_hyperlinks_wraps_link_cells_with_osc8() {
    use ratatui::buffer::CellWidth;
    let area = Rect::new(0, 0, 10, 1);
    let mut buf = Buffer::empty(area);
    buf.set_string(0, 0, "docs here", Style::default());
    let links = vec![vec![
        LineLink {
            start: 0,
            end: 4,
            dest: "https://example.com".to_string(),
        },
        LineLink {
            start: 5,
            end: 9,
            dest: "not a link".to_string(),
        },
    ]];
    mark_hyperlinks(&mut buf, area, &links);
    let first = buf[(0, 0)].symbol().to_string();
    assert!(
        first.starts_with("\x1b]8;;https://example.com\x1b\\"),
        "first={first:?}"
    );
    assert!(first.ends_with("\x1b]8;;\x1b\\"), "first={first:?}");
    assert!(first.contains('d'), "first={first:?}");
    assert_eq!(buf[(0, 0)].cell_width(), 1);
    assert_eq!(buf[(4, 0)].symbol(), " ");
    assert_eq!(buf[(5, 0)].symbol(), "h");
}

#[tokio::test]
async fn todo_strip_aligns_with_status_chip_and_composer_left_edge() {
    let mut app = offline_test_app().await;
    app.todos = vec![TodoItem {
        id: 1,
        text: "step".to_string(),
        status: TodoStatus::Pending,
        evidence: None,
        waiting_on: None,
    }];
    let screen = render_screen(&mut app, 80, 20);
    let todo_row = screen
        .iter()
        .find(|row| row.contains("Todos 0/1"))
        .expect("todo strip row");
    assert!(
        todo_row.starts_with("Todos 0/1 · [ ] 1. step"),
        "{todo_row:?}"
    );
    let status_row = screen
        .iter()
        .find(|row| row.contains("mock-model"))
        .expect("status row");
    assert!(status_row.starts_with(" mock-model"), "{status_row:?}");
    let composer_row = screen
        .iter()
        .find(|row| row.contains('\u{250c}'))
        .expect("composer frame row");
    assert!(composer_row.starts_with('\u{250c}'), "{composer_row:?}");
}

#[tokio::test]
async fn tiny_and_resized_terminals_render_without_panicking() {
    let mut app = auth_test_app(None);
    app.input = "hello composer\nwith two lines".to_string();
    app.cursor = app.input.len();
    for (width, height) in [
        (1, 1),
        (2, 3),
        (3, 4),
        (10, 2),
        (20, 4),
        (40, 10),
        (120, 40),
    ] {
        let rows = render_screen(&mut app, width, height);
        assert_eq!(rows.len(), usize::from(height));
        for row in &rows {
            assert_eq!(
                UnicodeWidthStr::width(row.as_str()),
                usize::from(width),
                "row width must match the terminal width at {width}x{height}: {row:?}"
            );
        }
    }
}

#[tokio::test]
async fn resize_keeps_the_composer_cursor_inside_the_screen() {
    let mut app = auth_test_app(None);
    app.input = "wide 你好 text".to_string();
    app.cursor = app.input.len();
    let _ = render_screen(&mut app, 80, 24);
    let _ = render_screen(&mut app, 12, 6);
    let (line, column) = composer_cursor_at(&app.input, app.cursor, composer_text_width(12));
    assert!(column < composer_text_width(12));
    assert!(line < composer_rows(&app.input, composer_text_width(12)).len());
    // A narrower width never increases the row count of a wrapped line.
    let wide_rows = composer_rows(&app.input, composer_text_width(80)).len();
    let narrow_rows = composer_rows(&app.input, composer_text_width(12)).len();
    assert!(narrow_rows >= wide_rows);
}

#[test]
fn truncate_text_respects_display_width_for_wide_characters() {
    let text = "你好世界你好世界你好世界";
    let truncated = truncate_text(text, 10);
    assert!(
        UnicodeWidthStr::width(truncated.as_str()) <= 10,
        "{truncated:?} is {} columns",
        UnicodeWidthStr::width(truncated.as_str())
    );
    assert!(truncated.ends_with('…'), "{truncated:?}");
    assert_eq_truncate_short();
}

fn assert_eq_truncate_short() {
    assert_eq!(truncate_text("abc", 10), "abc");
    assert_eq!(truncate_text("", 10), "");
}
