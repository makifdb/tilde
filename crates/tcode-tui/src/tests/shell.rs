//! TUI tests: shell.

use super::*;

#[tokio::test]
async fn bang_command_opens_interactive_shell_modal() {
    let mut app = image_test_app("mock", "mock-model");
    app.input = "!echo hi".to_string();
    app.cursor = app.input.len();
    app.submit_with(false);
    assert!(app.input.is_empty());
    assert_eq!(app.message_count, 0, "shell command must not start a turn");
    assert!(app.pending.is_empty(), "output belongs to the modal");
    let request = app.take_shell_request().expect("shell request");
    assert_eq!(request.command, "echo hi");
    {
        let modal = app.shell_modal.as_ref().expect("shell modal");
        assert!(modal.busy());
        assert_eq!(modal.entries.len(), 1);
        assert_eq!(modal.entries[0].command, "echo hi");
        assert_eq!(modal.entries[0].status, ShellEntryStatus::Running);
    }

    app.on_shell_event(ShellEvent::Output {
        modal_id: request.modal_id,
        entry: request.entry,
        stderr: false,
        text: "hi\n".to_string(),
    });
    app.on_shell_event(ShellEvent::Finished {
        modal_id: request.modal_id,
        entry: request.entry,
        result: Ok(ShellResult {
            exit_code: Some(0),
            stdout: "hi\n".to_string(),
            stderr: String::new(),
            cancelled: false,
        }),
    });
    let modal = app
        .shell_modal
        .as_ref()
        .expect("modal stays open after the command finishes");
    assert!(!modal.busy());
    assert_eq!(modal.entries[0].status, ShellEntryStatus::Done(0));
    assert_eq!(modal.entries[0].chunks[0].text, "hi\n");
    assert!(app.pending.is_empty(), "no transcript notice is emitted");
}

#[tokio::test]
async fn bang_command_without_command_prints_usage() {
    let mut app = image_test_app("mock", "mock-model");
    app.input = "!".to_string();
    app.cursor = 1;
    app.submit_with(false);
    assert!(app.shell_modal.is_none());
    assert!(app.take_shell_request().is_none());
    assert!(app.pending.iter().any(|cell| matches!(
        cell,
        TranscriptCell::Notice { text, .. } if text.contains("usage: !<command>")
    )));
}

#[tokio::test]
async fn shell_modal_sends_keys_to_running_pty_without_queueing() {
    let mut app = image_test_app("mock", "mock-model");
    app.input = "!sleep 5".to_string();
    app.cursor = app.input.len();
    app.submit_with(false);
    let mut first = app.take_shell_request().expect("first shell request");
    assert_eq!(first.command, "sleep 5");
    assert_eq!((first.cols, first.rows), (80, 24));

    let key = |app: &mut App, code: KeyCode, modifiers: KeyModifiers| {
        app.on_input(Event::Key(KeyEvent::new(code, modifiers)));
    };
    key(&mut app, KeyCode::Char('y'), KeyModifiers::NONE);
    key(&mut app, KeyCode::Enter, KeyModifiers::NONE);
    key(&mut app, KeyCode::Backspace, KeyModifiers::NONE);
    key(&mut app, KeyCode::Char('c'), KeyModifiers::CONTROL);
    key(&mut app, KeyCode::Up, KeyModifiers::NONE);
    key(&mut app, KeyCode::Tab, KeyModifiers::NONE);
    let sent: Vec<Vec<u8>> = (0..6)
        .map(|_| match first.control.try_recv().expect("pty input") {
            ShellPtyControl::Input(bytes) => bytes,
            other => panic!("expected input, got {other:?}"),
        })
        .collect();
    assert_eq!(
        sent,
        vec![
            b"y".to_vec(),
            b"\r".to_vec(),
            vec![0x7f],
            vec![0x03],
            b"\x1b[A".to_vec(),
            b"\t".to_vec(),
        ]
    );
    assert!(
        !first.cancel.is_cancelled(),
        "Ctrl+C is forwarded to the child, not treated as cancel"
    );
    assert!(app.take_shell_request().is_none(), "no command was queued");
    {
        let modal = app.shell_modal.as_ref().unwrap();
        assert!(modal.input.is_empty());
        assert_eq!(modal.entries.len(), 1);
    }

    app.on_shell_event(ShellEvent::Finished {
        modal_id: first.modal_id,
        entry: first.entry,
        result: Ok(ShellResult {
            exit_code: Some(0),
            ..ShellResult::default()
        }),
    });
    assert!(app.take_shell_request().is_none());
    {
        let modal = app.shell_modal.as_ref().unwrap();
        assert!(!modal.busy());
        assert_eq!(modal.entries.len(), 1);
        assert_eq!(modal.entries[0].status, ShellEntryStatus::Done(0));
    }

    for ch in "echo second".chars() {
        key(&mut app, KeyCode::Char(ch), KeyModifiers::NONE);
    }
    key(&mut app, KeyCode::Enter, KeyModifiers::NONE);
    let second = app.take_shell_request().expect("next command starts");
    assert_eq!(second.command, "echo second");
    assert_eq!(second.entry, 1);
}

#[tokio::test]
async fn escape_cancels_running_shell_then_closes_modal_before_quitting() {
    let mut app = image_test_app("mock", "mock-model");
    app.input = "!sleep 5".to_string();
    app.cursor = app.input.len();
    app.submit_with(false);
    let request = app.take_shell_request().expect("shell request");
    app.on_input(Event::Key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)));
    assert!(request.cancel.is_cancelled());
    assert!(app.shell_modal.as_ref().unwrap().busy());
    assert!(!app.quit);

    app.on_shell_event(ShellEvent::Finished {
        modal_id: request.modal_id,
        entry: request.entry,
        result: Ok(ShellResult {
            cancelled: true,
            ..ShellResult::default()
        }),
    });
    {
        let modal = app.shell_modal.as_ref().unwrap();
        assert!(!modal.busy());
        assert_eq!(modal.entries[0].status, ShellEntryStatus::Cancelled);
    }
    app.on_input(Event::Key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)));
    assert!(app.shell_modal.is_none());
    assert!(!app.quit);
    app.on_input(Event::Key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)));
    assert!(!app.quit, "the first escape only arms quitting");
    app.on_input(Event::Key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)));
    assert!(app.quit, "escape quits again once the modal is closed");
}

#[tokio::test]
async fn shell_modal_reports_non_zero_exit_code() {
    let mut app = image_test_app("mock", "mock-model");
    app.input = "!false".to_string();
    app.cursor = app.input.len();
    app.submit_with(false);
    let request = app.take_shell_request().expect("shell request");
    app.on_shell_event(ShellEvent::Output {
        modal_id: request.modal_id,
        entry: request.entry,
        stderr: true,
        text: "boom\n".to_string(),
    });
    app.on_shell_event(ShellEvent::Finished {
        modal_id: request.modal_id,
        entry: request.entry,
        result: Ok(ShellResult {
            exit_code: Some(2),
            stdout: String::new(),
            stderr: "boom\n".to_string(),
            cancelled: false,
        }),
    });
    let modal = app.shell_modal.as_ref().unwrap();
    assert_eq!(modal.entries[0].status, ShellEntryStatus::Done(2));
    let lines = shell_entry_lines(&modal.entries[0], 80);
    let texts: Vec<String> = lines
        .iter()
        .map(|line| {
            line.spans
                .iter()
                .map(|span| span.content.as_ref())
                .collect::<String>()
        })
        .collect();
    assert!(texts.iter().any(|line| line.contains("boom")), "{texts:?}");
    let status = lines
        .iter()
        .find(|line| {
            line.spans
                .first()
                .is_some_and(|span| span.content.as_ref() == "exit code 2")
        })
        .expect("status line");
    assert_eq!(status.spans[0].style.fg, Some(Color::Red));
}

#[tokio::test]
async fn shell_modal_renders_footer_prompt_and_streamed_output() {
    let mut app = offline_test_app().await;
    app.run_shell("echo hi");
    let request = app.take_shell_request().expect("shell request");
    app.on_shell_event(ShellEvent::Output {
        modal_id: request.modal_id,
        entry: request.entry,
        stderr: false,
        text: "hi there\n".to_string(),
    });
    let screen = render_screen(&mut app, 80, 24);
    let joined = screen.join("\n");
    assert!(joined.contains("! shell"), "{joined}");
    assert!(joined.contains("echo hi"), "{joined}");
    assert!(joined.contains("hi there"), "{joined}");
    assert!(joined.contains("program input"), "{joined}");
    assert!(joined.contains("keys go to the command"), "{joined}");
    assert!(!joined.contains("Enter queues next command"), "{joined}");

    app.on_shell_event(ShellEvent::Finished {
        modal_id: request.modal_id,
        entry: request.entry,
        result: Ok(ShellResult {
            exit_code: Some(0),
            ..ShellResult::default()
        }),
    });
    let screen = render_screen(&mut app, 80, 24);
    let joined = screen.join("\n");
    assert!(app.shell_modal.is_some());
    assert!(joined.contains("ready"), "{joined}");
    assert!(joined.contains("Enter run"), "{joined}");
    assert!(joined.contains("Ctrl+S send to model"), "{joined}");
    assert!(joined.contains("hi there"), "{joined}");
}

#[tokio::test]
async fn shell_modal_renders_program_input_and_syncs_pty_resize() {
    let mut app = offline_test_app().await;
    app.run_shell("read line");
    let mut request = app.take_shell_request().expect("shell request");
    let screen = render_screen(&mut app, 100, 30);
    let joined = screen.join("\n");
    assert!(joined.contains("program input"), "{joined}");
    assert!(joined.contains("keys go to the command"), "{joined}");
    let modal = app.shell_modal.as_ref().unwrap();
    let (cols, rows) = (modal.pty_cols, modal.pty_rows);
    assert!((cols, rows) != (80, 24), "modal body size was not measured");
    assert_eq!(
        request.control.try_recv().expect("resize control"),
        ShellPtyControl::Resize { cols, rows }
    );
    let _ = render_screen(&mut app, 100, 30);
    assert!(
        request.control.try_recv().is_err(),
        "unchanged size must not resend resize"
    );
}

#[tokio::test]
async fn shell_modal_ctrl_s_shares_latest_result_once_and_bounds_output() {
    let mut app = image_test_app("mock", "mock-model");
    app.run_shell("printf output");
    let request = app.take_shell_request().expect("shell request");
    let mut output = String::new();
    for index in 0..(SHELL_SHARE_MAX_LINES + 20) {
        output.push_str(&format!("line {index}\n"));
    }
    app.on_shell_event(ShellEvent::Output {
        modal_id: request.modal_id,
        entry: request.entry,
        stderr: false,
        text: output,
    });
    app.on_shell_event(ShellEvent::Finished {
        modal_id: request.modal_id,
        entry: request.entry,
        result: Ok(ShellResult {
            exit_code: Some(0),
            ..ShellResult::default()
        }),
    });
    let share = |app: &mut App| {
        app.on_input(Event::Key(KeyEvent::new(
            KeyCode::Char('s'),
            KeyModifiers::CONTROL,
        )));
    };
    share(&mut app);
    let modal = app.shell_modal.as_ref().unwrap();
    assert!(modal.entries[0].shared);
    assert!(app
        .toast
        .as_ref()
        .is_some_and(|toast| toast.text.contains("sent shell result to model")));
    let entry_lines = shell_entry_lines(&modal.entries[0], 80);
    assert!(entry_lines.iter().any(|line| line
        .spans
        .iter()
        .any(|span| span.content.contains("shared with model"))));
    let screen = render_screen(&mut app, 100, 30);
    assert!(
        screen.iter().any(|row| row.contains("shared with model")),
        "shared marker did not invalidate the entry cache: {screen:?}"
    );
    let modal = app.shell_modal.as_ref().unwrap();
    let payload = shell_share_payload(&modal.entries[0], &modal.cwd);
    assert!(payload.contains("[user shell command]"), "{payload}");
    assert!(payload.contains("command: printf output"), "{payload}");
    assert!(payload.contains("status: exit_code: 0"), "{payload}");
    assert!(payload.contains("duration_ms:"), "{payload}");
    assert!(payload.contains("earlier lines omitted"), "{payload}");
    assert!(payload.contains("line 119"), "{payload}");
    assert!(!payload.contains("line 0\n"), "{payload}");

    share(&mut app);
    assert!(app
        .toast
        .as_ref()
        .is_some_and(|toast| toast.text.contains("already sent")));
}

#[tokio::test]
async fn shell_modal_scroll_keeps_position_while_output_streams() {
    let mut app = offline_test_app().await;
    app.run_shell("seq 1 100");
    let request = app.take_shell_request().expect("shell request");
    let mut output = String::new();
    for index in 1..=60 {
        output.push_str(&format!("row {index}\n"));
    }
    app.on_shell_event(ShellEvent::Output {
        modal_id: request.modal_id,
        entry: request.entry,
        stderr: false,
        text: output,
    });
    let _ = render_screen(&mut app, 80, 24);
    assert!(app.shell_modal.as_ref().unwrap().scroll_top.is_none());
    app.on_input(Event::Key(KeyEvent::new(
        KeyCode::PageUp,
        KeyModifiers::NONE,
    )));
    let before = render_screen(&mut app, 80, 24);
    assert!(app.shell_modal.as_ref().unwrap().scroll_top.is_some());
    let rows_of = |screen: &[String]| -> Vec<String> {
        screen
            .iter()
            .filter(|row| row.contains("row "))
            .cloned()
            .collect()
    };
    let before_rows = rows_of(&before);
    assert!(!before_rows.is_empty(), "{before:?}");
    assert!(!before_rows.iter().any(|row| row.contains("row 60")));

    let mut more = String::new();
    for index in 61..=100 {
        more.push_str(&format!("row {index}\n"));
    }
    app.on_shell_event(ShellEvent::Output {
        modal_id: request.modal_id,
        entry: request.entry,
        stderr: false,
        text: more,
    });
    let after = render_screen(&mut app, 80, 24);
    assert_eq!(rows_of(&after), before_rows, "streaming moved the viewport");

    for _ in 0..20 {
        app.on_input(Event::Key(KeyEvent::new(
            KeyCode::PageDown,
            KeyModifiers::NONE,
        )));
    }
    assert!(app.shell_modal.as_ref().unwrap().scroll_top.is_none());
    let screen = render_screen(&mut app, 80, 24);
    assert!(
        screen.iter().any(|row| row.contains("row 100")),
        "{screen:?}"
    );
}

#[tokio::test]
async fn shell_modal_editing_history_and_builtins() {
    let mut app = offline_test_app().await;
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let temp =
        std::env::temp_dir().join(format!("tcode-shell-modal-{}-{stamp}", std::process::id()));
    std::fs::create_dir_all(temp.join("sub")).unwrap();
    app.run_shell("pwd");
    let request = app.take_shell_request().expect("shell request");
    app.on_shell_event(ShellEvent::Finished {
        modal_id: request.modal_id,
        entry: request.entry,
        result: Ok(ShellResult {
            exit_code: Some(0),
            ..ShellResult::default()
        }),
    });
    app.shell_modal.as_mut().unwrap().cwd = temp.clone();
    let key = |app: &mut App, code: KeyCode, modifiers: KeyModifiers| {
        app.on_input(Event::Key(KeyEvent::new(code, modifiers)));
    };

    key(&mut app, KeyCode::Up, KeyModifiers::NONE);
    assert_eq!(app.shell_modal.as_ref().unwrap().input, "pwd");
    key(&mut app, KeyCode::Down, KeyModifiers::NONE);
    assert!(app.shell_modal.as_ref().unwrap().input.is_empty());

    for ch in "one".chars() {
        key(&mut app, KeyCode::Char(ch), KeyModifiers::NONE);
    }
    key(&mut app, KeyCode::Enter, KeyModifiers::SHIFT);
    for ch in "two".chars() {
        key(&mut app, KeyCode::Char(ch), KeyModifiers::NONE);
    }
    assert_eq!(app.shell_modal.as_ref().unwrap().input, "one\ntwo");
    key(&mut app, KeyCode::Home, KeyModifiers::NONE);
    assert_eq!(app.shell_modal.as_ref().unwrap().cursor, 4);
    key(&mut app, KeyCode::End, KeyModifiers::NONE);
    key(&mut app, KeyCode::Backspace, KeyModifiers::NONE);
    assert_eq!(app.shell_modal.as_ref().unwrap().input, "one\ntw");
    key(&mut app, KeyCode::Char('u'), KeyModifiers::CONTROL);
    assert!(app.shell_modal.as_ref().unwrap().input.is_empty());

    for ch in "cd sub".chars() {
        key(&mut app, KeyCode::Char(ch), KeyModifiers::NONE);
    }
    key(&mut app, KeyCode::Enter, KeyModifiers::NONE);
    assert!(app.take_shell_request().is_none(), "cd is handled locally");
    let expected = std::fs::canonicalize(temp.join("sub")).unwrap();
    {
        let modal = app.shell_modal.as_ref().unwrap();
        assert_eq!(modal.cwd, expected);
        assert_eq!(modal.entries.len(), 2);
        assert_eq!(modal.entries[1].command, "cd sub");
        assert_eq!(modal.entries[1].status, ShellEntryStatus::Done(0));
    }

    key(&mut app, KeyCode::Up, KeyModifiers::NONE);
    assert_eq!(app.shell_modal.as_ref().unwrap().input, "cd sub");
    key(&mut app, KeyCode::Up, KeyModifiers::NONE);
    assert_eq!(app.shell_modal.as_ref().unwrap().input, "pwd");
    key(&mut app, KeyCode::Down, KeyModifiers::NONE);
    assert_eq!(app.shell_modal.as_ref().unwrap().input, "cd sub");
    key(&mut app, KeyCode::Char('u'), KeyModifiers::CONTROL);

    for ch in "cd missing".chars() {
        key(&mut app, KeyCode::Char(ch), KeyModifiers::NONE);
    }
    key(&mut app, KeyCode::Enter, KeyModifiers::NONE);
    assert!(app.take_shell_request().is_none());
    {
        let modal = app.shell_modal.as_ref().unwrap();
        assert_eq!(modal.cwd, expected);
        let entry = modal.entries.last().unwrap();
        assert_eq!(entry.status, ShellEntryStatus::Done(1));
        assert!(entry
            .chunks
            .iter()
            .any(|chunk| chunk.text.contains("No such file")));
    }

    for ch in "clear".chars() {
        key(&mut app, KeyCode::Char(ch), KeyModifiers::NONE);
    }
    key(&mut app, KeyCode::Enter, KeyModifiers::NONE);
    assert!(app.shell_modal.as_ref().unwrap().entries.is_empty());
    assert!(app.take_shell_request().is_none());

    for ch in "exit".chars() {
        key(&mut app, KeyCode::Char(ch), KeyModifiers::NONE);
    }
    key(&mut app, KeyCode::Enter, KeyModifiers::NONE);
    assert!(app.shell_modal.is_none());
    let _ = std::fs::remove_dir_all(&temp);
}

#[tokio::test]
async fn shell_modal_streams_real_command_output_end_to_end() {
    let mut app = image_test_app("mock", "mock-model");
    app.run_shell("printf 'one\\ntwo\\n'; echo err >&2; exit 3");
    let request = app.take_shell_request().expect("shell request");
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    spawn_shell(request, tx);
    while let Some(event) = rx.recv().await {
        let finished = matches!(event, ShellEvent::Finished { .. });
        app.on_shell_event(event);
        if finished {
            break;
        }
    }
    let modal = app.shell_modal.as_ref().expect("modal stays open");
    assert!(!modal.busy());
    let entry = &modal.entries[0];
    assert_eq!(entry.status, ShellEntryStatus::Done(3));
    let output: String = entry
        .chunks
        .iter()
        .map(|chunk| chunk.text.as_str())
        .collect();
    assert!(output.contains("one\ntwo\n"), "{output:?}");
    assert!(output.contains("err\n"), "{output:?}");
}

#[tokio::test]
async fn shell_modal_real_pty_accepts_typed_confirmation() {
    let mut app = image_test_app("mock", "mock-model");
    app.run_shell("printf 'Continue? '; read answer; echo got=$answer");
    let request = app.take_shell_request().expect("shell request");
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    spawn_shell(request, tx);
    let mut saw_prompt = false;
    tokio::time::timeout(Duration::from_secs(5), async {
        while let Some(event) = rx.recv().await {
            let finished = matches!(event, ShellEvent::Finished { .. });
            let prompt = matches!(
                &event,
                ShellEvent::Output { text, .. } | ShellEvent::Preview { text, .. }
                    if text.contains("Continue?")
            );
            app.on_shell_event(event);
            if prompt && !saw_prompt {
                saw_prompt = true;
                app.on_input(Event::Key(KeyEvent::new(
                    KeyCode::Char('y'),
                    KeyModifiers::NONE,
                )));
                app.on_input(Event::Key(KeyEvent::new(
                    KeyCode::Enter,
                    KeyModifiers::NONE,
                )));
            }
            if finished {
                break;
            }
        }
    })
    .await
    .expect("pty confirmation timed out");
    assert!(saw_prompt, "prompt was never streamed");
    let modal = app.shell_modal.as_ref().expect("modal stays open");
    assert!(!modal.busy());
    let entry = &modal.entries[0];
    assert_eq!(entry.status, ShellEntryStatus::Done(0));
    let output: String = entry
        .chunks
        .iter()
        .map(|chunk| chunk.text.as_str())
        .collect();
    assert!(output.contains("got=y"), "{output:?}");
    assert!(
        !output.contains('\r'),
        "CRLF must be normalized: {output:?}"
    );
}

#[tokio::test]
async fn shell_modal_preview_replaces_live_progress_rows() {
    let mut app = offline_test_app().await;
    app.run_shell("brew upgrade");
    let request = app.take_shell_request().expect("shell request");
    app.on_shell_event(ShellEvent::Preview {
        modal_id: request.modal_id,
        entry: request.entry,
        text: "A 50%\nB 10%".to_string(),
    });
    let screen = render_screen(&mut app, 100, 30);
    let joined = screen.join("\n");
    assert!(joined.contains("A 50%"), "{joined}");
    assert!(joined.contains("B 10%"), "{joined}");

    app.on_shell_event(ShellEvent::Preview {
        modal_id: request.modal_id,
        entry: request.entry,
        text: "A 100%\nB 20%".to_string(),
    });
    let screen = render_screen(&mut app, 100, 30);
    let joined = screen.join("\n");
    assert!(!joined.contains("A 50%"), "{joined}");
    assert!(joined.contains("A 100%"), "{joined}");
    assert!(joined.contains("B 20%"), "{joined}");

    app.on_shell_event(ShellEvent::Output {
        modal_id: request.modal_id,
        entry: request.entry,
        stderr: false,
        text: "A 100%\n".to_string(),
    });
    app.on_shell_event(ShellEvent::Preview {
        modal_id: request.modal_id,
        entry: request.entry,
        text: "B 20%".to_string(),
    });
    let screen = render_screen(&mut app, 100, 30);
    let joined = screen.join("\n");
    assert_eq!(joined.matches("A 100%").count(), 1, "{joined}");
    assert!(joined.contains("B 20%"), "{joined}");

    app.on_shell_event(ShellEvent::Finished {
        modal_id: request.modal_id,
        entry: request.entry,
        result: Ok(ShellResult {
            exit_code: Some(0),
            ..ShellResult::default()
        }),
    });
    let screen = render_screen(&mut app, 100, 30);
    let joined = screen.join("\n");
    assert!(joined.contains("A 100%"), "{joined}");
    assert!(
        !joined.contains("B 20%"),
        "preview must clear on finish: {joined}"
    );
}

#[test]
fn shell_entry_output_handles_partial_lines_progress_and_interleaving() {
    let mut entry = ShellEntry::running("demo".to_string());
    entry.append_output(false, "hel");
    entry.append_output(false, "lo\n");
    entry.append_output(true, "warn\n");
    entry.append_output(false, "10%\r");
    entry.append_output(false, "20%\r");
    assert!(entry
        .chunks
        .iter()
        .any(|chunk| chunk.text == "20%" && !chunk.stderr));
    entry.append_output(false, "done\n");
    let lines = shell_entry_lines(&entry, 40);
    let texts: Vec<String> = lines
        .iter()
        .map(|line| {
            line.spans
                .iter()
                .map(|span| span.content.as_ref())
                .collect::<String>()
        })
        .collect();
    assert!(texts.iter().any(|line| line == "hello"), "{texts:?}");
    assert!(texts.iter().any(|line| line == "warn"), "{texts:?}");
    assert!(texts.iter().any(|line| line == "done"), "{texts:?}");
    assert!(
        !texts.iter().any(|line| line.contains("20%done")),
        "{texts:?}"
    );
}

#[test]
fn parse_cd_command_handles_simple_targets_only() {
    assert!(parse_cd_command("cd").is_some());
    assert_eq!(
        parse_cd_command("cd sub/dir").unwrap().target.as_deref(),
        Some("sub/dir")
    );
    assert_eq!(
        parse_cd_command("cd \"two words\"")
            .unwrap()
            .target
            .as_deref(),
        Some("two words")
    );
    assert!(parse_cd_command("cd ..").is_some());
    assert!(parse_cd_command("cd a && ls").is_none());
    assert!(parse_cd_command("cd a b").is_none());
    assert!(parse_cd_command("cdrom").is_none());
    assert!(parse_cd_command("cd ~other").is_none());
}
