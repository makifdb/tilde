//! TUI tests: btw.

use super::*;

#[tokio::test]
async fn btw_modal_streaming_keeps_a_scrolled_reader_in_place() {
    use ratatui::backend::TestBackend;

    let mut app = offline_test_app().await;
    app.run_command("/btw q");
    let id = app.btw_modal.as_ref().unwrap().id;
    let wrapped = |event: AgentEvent| AgentEvent::Btw {
        id,
        event: Box::new(event),
    };
    app.on_event(wrapped(AgentEvent::RunStarted));
    for index in 0..30 {
        app.on_event(wrapped(AgentEvent::MessageDelta {
            delta: Arc::from(format!("modal row {index}\n\n")),
        }));
    }
    let draw = |app: &mut App| -> Vec<String> {
        let area = Rect::new(0, 0, 80, 24);
        let backend = TestBackend::new(area.width, area.height);
        let mut terminal = Terminal::new(backend).unwrap();
        let mut rows = Vec::new();
        terminal
            .draw(|frame| {
                let modal = app.btw_modal.as_mut().unwrap();
                rows = render_btw_modal(
                    frame,
                    area,
                    modal,
                    "⠋",
                    false,
                    ToolVerbosity::Quiet,
                    true,
                    tcode_core::EditDiffStyle::Classic,
                    false,
                )
                .1;
            })
            .unwrap();
        rows
    };
    let wheel_up = || {
        Event::Mouse(MouseEvent {
            kind: MouseEventKind::ScrollUp,
            column: 20,
            row: 8,
            modifiers: KeyModifiers::NONE,
        })
    };
    let bottom = draw(&mut app);
    app.on_input(wheel_up());
    app.on_input(wheel_up());
    let before = draw(&mut app);
    assert!(!app.btw_modal.as_ref().unwrap().scroll.is_latest());
    assert_ne!(before, bottom);
    assert!(
        before.iter().any(|row| row.contains("modal row")),
        "{before:?}"
    );

    for index in 30..40 {
        app.on_event(wrapped(AgentEvent::MessageDelta {
            delta: Arc::from(format!("modal row {index}\n\n")),
        }));
    }
    assert_eq!(draw(&mut app), before, "streaming moved the modal viewport");

    app.on_event(wrapped(AgentEvent::MessageCompleted {
        stop: StopReason::Stop,
    }));
    assert_eq!(
        draw(&mut app),
        before,
        "completion moved the modal viewport"
    );
    assert!(!app.btw_modal.as_ref().unwrap().scroll.is_latest());
}

#[tokio::test]
async fn btw_modal_pages_older_history_from_snapshot() {
    let mut app = offline_test_app().await;
    app.run_command("/btw");
    let id = app.btw_modal.as_ref().expect("btw modal").id;
    let mut messages = Vec::new();
    for turn in 0..80 {
        messages.push(Message::user(format!("question {turn}")));
        messages.push(Message::assistant(
            format!("answer {turn}"),
            Usage::default(),
            StopReason::Stop,
        ));
    }
    let wrapped = |event: AgentEvent| AgentEvent::Btw {
        id,
        event: Box::new(event),
    };
    app.on_event(wrapped(AgentEvent::HistoryPage {
        request_id: HISTORY_SNAPSHOT_REQUEST_ID,
        start_index: 40,
        end_index: 160,
        total: 160,
        has_more: true,
        messages: messages[40..].to_vec(),
    }));
    {
        let modal = app.btw_modal.as_ref().unwrap();
        assert_eq!(modal.history.start_index, 40);
        assert!(!modal.history.exhausted);
        assert!(modal.history.request.is_none());
        assert!(cells_contain_text(&modal.history.cells, "question 20"));
        assert!(cells_contain_text(&modal.history.cells, "answer 79"));
        assert!(!cells_contain_text(&modal.history.cells, "question 0"));
    }

    app.maybe_request_btw_history(id, false);
    assert!(app.btw_modal.as_ref().unwrap().history.request.is_none());
    app.maybe_request_btw_history(id, true);
    let request_id = app
        .btw_modal
        .as_ref()
        .unwrap()
        .history
        .request
        .expect("modal history request");
    assert_ne!(request_id, HISTORY_SNAPSHOT_REQUEST_ID);
    let base_before = app.btw_modal.as_ref().unwrap().history.cache.base_id();
    let len_before = app.btw_modal.as_ref().unwrap().history.cells.len();

    app.on_event(wrapped(AgentEvent::HistoryPage {
        request_id,
        start_index: 0,
        end_index: 40,
        total: 160,
        has_more: false,
        messages: messages[..40].to_vec(),
    }));
    {
        let modal = app.btw_modal.as_ref().unwrap();
        assert_eq!(modal.history.start_index, 0);
        assert!(modal.history.exhausted);
        assert!(modal.history.request.is_none());
        let added = modal.history.cells.len() - len_before;
        assert!(added > 0);
        assert_eq!(base_before - modal.history.cache.base_id(), added as u64);
        assert!(cells_contain_text(&modal.history.cells, "question 0"));
        assert!(cells_contain_text(&modal.history.cells, "answer 79"));
    }
    app.maybe_request_btw_history(id, true);
    assert!(app.btw_modal.as_ref().unwrap().history.request.is_none());
}

#[tokio::test]
async fn btw_modal_history_budget_evicts_and_reloads_gap() {
    let mut app = offline_test_app().await;
    app.run_command("/btw");
    let id = app.btw_modal.as_ref().unwrap().id;
    let wrapped = |event: AgentEvent| AgentEvent::Btw {
        id,
        event: Box::new(event),
    };
    app.on_event(wrapped(AgentEvent::HistoryPage {
        request_id: HISTORY_SNAPSHOT_REQUEST_ID,
        start_index: 20,
        end_index: 21,
        total: 21,
        has_more: true,
        messages: vec![Message::user("recent modal message")],
    }));
    for (page, request_id) in (0..9).zip(200u64..) {
        let end = app.btw_modal.as_ref().unwrap().history.start_index;
        let start = end.saturating_sub(1);
        app.btw_modal.as_mut().unwrap().history.request = Some(request_id);
        app.on_event(wrapped(AgentEvent::HistoryPage {
            request_id,
            start_index: start,
            end_index: end,
            total: 21,
            has_more: start > 0,
            messages: vec![Message::user(format!("modal old page {page}"))],
        }));
    }
    {
        let modal = app.btw_modal.as_mut().unwrap();
        assert!(modal.history.chunks.len() > MAX_LOADED_HISTORY_CHUNKS);
        let base = modal.history.cache.base_id();
        assert!(modal.history.enforce_budget(&[(0, base, base)]));
        assert!(modal.history.chunks.len() <= MAX_LOADED_HISTORY_CHUNKS);
        assert!(modal.history.end_index < modal.history.total);
        assert!(!modal.history.placeholder_cells.is_empty());
        assert_eq!(
            modal
                .history
                .chunks
                .iter()
                .map(|chunk| chunk.cell_count)
                .sum::<usize>(),
            modal.history.cells.len()
        );
    }
    app.maybe_request_btw_newer_history(id, true);
    let pending_id = app
        .btw_modal
        .as_ref()
        .unwrap()
        .history
        .request
        .expect("modal newer page request");
    let old_end = app.btw_modal.as_ref().unwrap().history.end_index;
    let end_index = (old_end + HISTORY_PAGE_MESSAGES).min(21);
    let messages: Vec<Message> = (old_end..end_index)
        .map(|index| Message::user(format!("modal reloaded {index}")))
        .collect();
    app.on_event(wrapped(AgentEvent::HistoryPage {
        request_id: pending_id,
        start_index: old_end,
        end_index,
        total: 21,
        has_more: false,
        messages,
    }));
    let modal = app.btw_modal.as_ref().unwrap();
    assert_eq!(modal.history.end_index, 21);
    assert!(modal.history.placeholder_cells.is_empty());
    assert_eq!(
        modal
            .history
            .chunks
            .iter()
            .map(|chunk| chunk.cell_count)
            .sum::<usize>(),
        modal.history.cells.len()
    );
}

#[tokio::test]
async fn btw_command_streams_side_fork_events_without_touching_main_transcript() {
    let mut app = offline_test_app().await;
    assert!(local_command("/help").unwrap().contains("/btw"));
    app.run_command("/btw what changed?");
    let id = app.btw_modal.as_ref().expect("btw modal").id;
    {
        let modal = app.btw_modal.as_ref().unwrap();
        assert_eq!(modal.phase, BtwPhase::Running);
        assert!(modal.awaiting_first);
        assert!(matches!(
            modal.cells.first(),
            Some(TranscriptCell::User { text, .. }) if text == "what changed?"
        ));
    }

    let wrapped = |event: AgentEvent| AgentEvent::Btw {
        id,
        event: Box::new(event),
    };
    app.on_event(wrapped(AgentEvent::SessionChanged {
        reason: "btw-fork".to_string(),
        path: None,
        title: None,
        variant: None,
        messages: vec![
            Message::user("old question"),
            Message::assistant("old answer", Usage::default(), StopReason::Stop),
        ],
        subagent_usage: Usage::default(),
    }));
    {
        let modal = app.btw_modal.as_ref().unwrap();
        assert!(modal.history.cells.iter().any(
            |cell| matches!(cell, TranscriptCell::User { text, .. } if text == "old question")
        ));
        assert!(modal.history.cells.iter().any(
            |cell| matches!(cell, TranscriptCell::Markdown { text, .. } if text == "old answer")
        ));
        assert_eq!(
            modal
                .cells
                .iter()
                .filter(|cell| matches!(cell, TranscriptCell::User { .. }))
                .count(),
            1
        );
    }
    app.on_event(wrapped(AgentEvent::RunStarted));
    app.on_event(wrapped(AgentEvent::ToolStarted {
        call_id: Arc::from("c1"),
        name: Arc::from("read"),
        preview: r#"{"path":"src/lib.rs"}"#.to_string(),
    }));
    app.on_event(wrapped(AgentEvent::ToolFinished {
        call_id: Arc::from("c1"),
        ok: true,
        summary: "read src/lib.rs".to_string(),
        duration_ms: 12,
        usage: None,
        ui: None,
        attachment_modalities: Vec::new(),
    }));
    app.on_event(wrapped(AgentEvent::MessageDelta {
        delta: Arc::from("side "),
    }));
    app.on_event(wrapped(AgentEvent::MessageDelta {
        delta: Arc::from("answer"),
    }));
    app.on_event(wrapped(AgentEvent::MessageCompleted {
        stop: StopReason::Stop,
    }));
    app.on_event(wrapped(AgentEvent::RunFinished {
        reason: RunEnd::Completed,
    }));

    {
        let modal = app.btw_modal.as_ref().unwrap();
        assert_eq!(modal.phase, BtwPhase::Done);
        assert!(modal.cells.iter().any(
            |cell| matches!(cell, TranscriptCell::Markdown { text, .. } if text == "side answer")
        ));
        assert!(modal.cells.iter().any(|cell| matches!(
            cell,
            TranscriptCell::ToolCard(_) | TranscriptCell::ToolGroup(_)
        )));
    }
    assert!(app.history.cells.is_empty());
    assert!(app.pending.is_empty());
    assert!(app.live.is_empty());
    assert!(app.last_assistant_text.is_empty());

    for ch in "more".chars() {
        app.on_input(Event::Key(KeyEvent::new(
            KeyCode::Char(ch),
            KeyModifiers::NONE,
        )));
    }
    app.on_input(Event::Key(KeyEvent::new(
        KeyCode::Enter,
        KeyModifiers::NONE,
    )));
    {
        let modal = app.btw_modal.as_ref().unwrap();
        assert_eq!(modal.phase, BtwPhase::Running);
        assert_eq!(modal.input, "");
        let users = modal
            .cells
            .iter()
            .filter(|cell| matches!(cell, TranscriptCell::User { .. }))
            .count();
        assert_eq!(users, 2);
    }
    app.on_input(Event::Key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)));
    assert_eq!(app.btw_modal.as_ref().unwrap().phase, BtwPhase::Cancelling);
    app.on_event(wrapped(AgentEvent::RunFinished {
        reason: RunEnd::Aborted,
    }));
    assert_eq!(app.btw_modal.as_ref().unwrap().phase, BtwPhase::Done);
    app.on_input(Event::Key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)));
    assert!(app.btw_modal.is_none());
    assert!(app.history.cells.is_empty() && app.pending.is_empty());
}

#[tokio::test]
async fn btw_ctrl_s_saves_the_side_fork_as_a_new_session() {
    let mut app = offline_test_app().await;
    app.run_command("/btw");
    app.on_input(Event::Key(KeyEvent::new(
        KeyCode::Char('s'),
        KeyModifiers::CONTROL,
    )));
    assert_eq!(app.btw_modal.as_ref().unwrap().phase, BtwPhase::Compose);

    app.run_command("/btw saved question");
    let id = app.btw_modal.as_ref().expect("btw modal").id;
    let wrapped = |event: AgentEvent| AgentEvent::Btw {
        id,
        event: Box::new(event),
    };
    app.on_event(wrapped(AgentEvent::RunStarted));
    app.on_event(wrapped(AgentEvent::MessageDelta {
        delta: Arc::from("saved answer"),
    }));
    app.on_event(wrapped(AgentEvent::MessageCompleted {
        stop: StopReason::Stop,
    }));
    app.on_event(wrapped(AgentEvent::RunFinished {
        reason: RunEnd::Completed,
    }));
    assert_eq!(app.btw_modal.as_ref().unwrap().phase, BtwPhase::Done);

    app.on_input(Event::Key(KeyEvent::new(
        KeyCode::Char('s'),
        KeyModifiers::CONTROL,
    )));
    {
        let modal = app.btw_modal.as_ref().expect("saving modal");
        assert_eq!(modal.phase, BtwPhase::Saving);
        assert!(!modal.input_enabled());
    }
    app.on_input(Event::Key(KeyEvent::new(
        KeyCode::Char('x'),
        KeyModifiers::NONE,
    )));
    assert!(app.btw_modal.as_ref().unwrap().input.is_empty());

    app.on_event(wrapped(AgentEvent::BtwSaved {
        path: "/tmp/main-btw-123.jsonl".to_string(),
        title: Some("base (btw)".to_string()),
    }));
    assert!(app.btw_modal.is_none());
    assert_eq!(
        app.toast.as_ref().map(|toast| toast.text.as_str()),
        Some("saved fork · base (btw)")
    );
    assert!(app.history.cells.is_empty() && app.pending.is_empty());
}

#[tokio::test]
async fn btw_modal_compose_editing_and_start_failure_recovery() {
    let mut app = offline_test_app().await;
    app.run_command("/btw");
    assert_eq!(app.btw_modal.as_ref().unwrap().phase, BtwPhase::Compose);
    for ch in "hi".chars() {
        app.on_input(Event::Key(KeyEvent::new(
            KeyCode::Char(ch),
            KeyModifiers::NONE,
        )));
    }
    app.on_input(Event::Key(KeyEvent::new(
        KeyCode::Enter,
        KeyModifiers::SHIFT,
    )));
    app.on_input(Event::Key(KeyEvent::new(
        KeyCode::Char('x'),
        KeyModifiers::NONE,
    )));
    {
        let modal = app.btw_modal.as_ref().unwrap();
        assert_eq!(modal.input, "hi\nx");
        assert_eq!(modal.cursor, 4);
    }
    app.on_input(Event::Key(KeyEvent::new(
        KeyCode::Backspace,
        KeyModifiers::NONE,
    )));
    app.on_input(Event::Paste("!".to_string()));
    app.on_input(Event::Key(KeyEvent::new(KeyCode::Home, KeyModifiers::NONE)));
    app.on_input(Event::Key(KeyEvent::new(
        KeyCode::Delete,
        KeyModifiers::NONE,
    )));
    app.on_input(Event::Key(KeyEvent::new(KeyCode::End, KeyModifiers::NONE)));
    assert_eq!(app.btw_modal.as_ref().unwrap().input, "hi\n");
    app.on_input(Event::Key(KeyEvent::new(
        KeyCode::Enter,
        KeyModifiers::NONE,
    )));
    let id = app.btw_modal.as_ref().unwrap().id;
    assert_eq!(app.btw_modal.as_ref().unwrap().phase, BtwPhase::Running);
    assert!(app.btw_modal.as_ref().unwrap().awaiting_first);
    app.on_event(AgentEvent::Btw {
        id,
        event: Box::new(AgentEvent::Error {
            message: "boom".to_string(),
            retryable: false,
        }),
    });
    {
        let modal = app.btw_modal.as_ref().unwrap();
        assert_eq!(modal.phase, BtwPhase::Compose);
        assert!(!modal.started);
        assert!(!modal.awaiting_first);
        assert!(modal.cells.iter().any(
            |cell| matches!(cell, TranscriptCell::Notice { text, .. } if text.contains("boom"))
        ));
    }
    app.on_input(Event::Key(KeyEvent::new(
        KeyCode::Char('c'),
        KeyModifiers::CONTROL,
    )));
    assert!(app.btw_modal.is_none());
}

#[tokio::test]
async fn btw_modal_mouse_drag_selects_and_copies_text() {
    use ratatui::backend::TestBackend;
    let mut app = offline_test_app().await;
    app.run_command("/btw q");
    let id = app.btw_modal.as_ref().unwrap().id;
    let wrapped = |event: AgentEvent| AgentEvent::Btw {
        id,
        event: Box::new(event),
    };
    app.on_event(wrapped(AgentEvent::RunStarted));
    app.on_event(wrapped(AgentEvent::MessageDelta {
        delta: Arc::from("copy this selection"),
    }));
    app.on_event(wrapped(AgentEvent::MessageCompleted {
        stop: StopReason::Stop,
    }));
    app.on_event(wrapped(AgentEvent::RunFinished {
        reason: RunEnd::Completed,
    }));
    let mut modal = app.btw_modal.clone().unwrap();
    let area = Rect::new(0, 0, 100, 30);
    let backend = TestBackend::new(area.width, area.height);
    let mut terminal = Terminal::new(backend).unwrap();
    let mut body = Rect::new(0, 0, 0, 0);
    let mut rows = Vec::new();
    terminal
        .draw(|frame| {
            let rendered = render_btw_modal(
                frame,
                area,
                &mut modal,
                "⠋",
                false,
                ToolVerbosity::Quiet,
                true,
                tcode_core::EditDiffStyle::Classic,
                false,
            );
            body = rendered.0;
            rows = rendered.1;
        })
        .unwrap();
    app.btw_body_area = body;
    app.btw_screen_rows = rows.clone();
    let (row_index, line) = rows
        .iter()
        .enumerate()
        .find(|(_, line)| line.contains("copy this selection"))
        .expect("rendered answer row");
    let start_col = body.x + line.find("copy this").unwrap() as u16;
    let end_col = start_col + "copy this".len() as u16 - 1;
    let row = body.y + row_index as u16;
    let mouse = |kind, column| {
        Event::Mouse(MouseEvent {
            kind,
            column,
            row,
            modifiers: KeyModifiers::NONE,
        })
    };
    app.on_input(mouse(MouseEventKind::Down(MouseButton::Left), start_col));
    app.on_input(mouse(MouseEventKind::Drag(MouseButton::Left), end_col));
    assert!(app.btw_modal.as_ref().unwrap().selection.is_some());
    app.on_input(mouse(MouseEventKind::Up(MouseButton::Left), end_col));
    assert!(app.btw_modal.as_ref().unwrap().selection.is_none());
    assert_eq!(app.pending_copy.take().as_deref(), Some("copy this"));
    app.on_clipboard_outcome(ClipboardOutcome::Copied(Some(9)));
    assert_eq!(app.toast.as_ref().unwrap().text, "copied 9 chars");

    app.on_input(mouse(MouseEventKind::Down(MouseButton::Left), start_col));
    app.on_input(mouse(MouseEventKind::Drag(MouseButton::Left), end_col));
    app.on_input(Event::Mouse(MouseEvent {
        kind: MouseEventKind::ScrollUp,
        column: start_col,
        row,
        modifiers: KeyModifiers::NONE,
    }));
    let modal = app.btw_modal.as_ref().unwrap();
    assert!(modal.selection.is_none());
    assert!(modal.scroll.is_latest());
}

#[tokio::test]
async fn btw_modal_mouse_wheel_scrolls_conversation_only() {
    use ratatui::backend::TestBackend;
    let mut app = offline_test_app().await;
    app.run_command("/btw q");
    app.btw_modal.as_mut().unwrap().history.cells = (0..60)
        .map(|index| TranscriptCell::Markdown {
            text: format!("history line {index}"),
            dim: false,
        })
        .collect();
    fn render_rows(app: &mut App) -> Vec<String> {
        let area = Rect::new(0, 0, 100, 24);
        let backend = TestBackend::new(area.width, area.height);
        let mut terminal = Terminal::new(backend).unwrap();
        let mut rows = Vec::new();
        terminal
            .draw(|frame| {
                let modal = app.btw_modal.as_mut().unwrap();
                rows = render_btw_modal(
                    frame,
                    area,
                    modal,
                    "⠋",
                    false,
                    ToolVerbosity::Quiet,
                    true,
                    tcode_core::EditDiffStyle::Classic,
                    false,
                )
                .1;
            })
            .unwrap();
        rows
    }
    let wheel = |kind| {
        Event::Mouse(MouseEvent {
            kind,
            column: 20,
            row: 8,
            modifiers: KeyModifiers::NONE,
        })
    };
    let bottom = render_rows(&mut app);
    assert!(bottom.iter().any(|line| line.contains("history line 59")));
    app.on_input(wheel(MouseEventKind::ScrollUp));
    app.on_input(wheel(MouseEventKind::ScrollUp));
    let scrolled = render_rows(&mut app);
    assert!(!app.btw_modal.as_ref().unwrap().scroll.is_latest());
    assert_ne!(scrolled, bottom);
    assert!(app.transcript_scroll.is_latest());
    app.on_input(wheel(MouseEventKind::ScrollDown));
    app.on_input(wheel(MouseEventKind::ScrollDown));
    let back = render_rows(&mut app);
    assert!(app.btw_modal.as_ref().unwrap().scroll.is_latest());
    assert_eq!(back, bottom);
    assert!(app.transcript_scroll.is_latest());
}

#[tokio::test]
async fn btw_promote_wait_can_be_cancelled_while_main_runs() {
    let mut app = offline_test_app().await;
    app.run_command("/btw q");
    let id = app.btw_modal.as_ref().unwrap().id;
    app.on_event(AgentEvent::Btw {
        id,
        event: Box::new(AgentEvent::RunFinished {
            reason: RunEnd::Completed,
        }),
    });
    app.active = true;
    app.on_input(Event::Key(KeyEvent::new(
        KeyCode::Char('p'),
        KeyModifiers::CONTROL,
    )));
    assert_eq!(app.btw_modal.as_ref().unwrap().phase, BtwPhase::Promoting);
    app.on_input(Event::Key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)));
    assert!(app.btw_modal.is_none());
}

#[test]
fn btw_modal_large_history_only_lays_out_visible_chunks() {
    use ratatui::backend::TestBackend;
    let mut modal = BtwModal::new(1);
    modal.phase = BtwPhase::Done;
    modal.started = true;
    modal.history.cells = (0..5_000)
        .map(|index| TranscriptCell::Markdown {
            text: format!("history row {index}"),
            dim: false,
        })
        .collect();
    let area = Rect::new(0, 0, 100, 30);
    let draw = |modal: &mut BtwModal| -> Vec<String> {
        let backend = TestBackend::new(area.width, area.height);
        let mut terminal = Terminal::new(backend).unwrap();
        let mut rows = Vec::new();
        terminal
            .draw(|frame| {
                rows = render_btw_modal(
                    frame,
                    area,
                    modal,
                    "⠋",
                    false,
                    ToolVerbosity::Quiet,
                    true,
                    tcode_core::EditDiffStyle::Classic,
                    false,
                )
                .1;
            })
            .unwrap();
        rows
    };
    let bottom = draw(&mut modal);
    assert!(bottom.iter().any(|row| row.contains("history row 4999")));
    assert!(
        modal.history.cache.cached_chunk_count() <= 4,
        "modal laid out {} chunks for latest viewport",
        modal.history.cache.cached_chunk_count()
    );
    assert!(modal.history.cache.cached_line_count() < 250);

    modal.scroll.up(40);
    let scrolled = draw(&mut modal);
    assert!(!modal.scroll.is_latest());
    assert_ne!(scrolled, bottom);
    assert!(modal.history.cache.cached_chunk_count() <= 6);
    assert!(modal.history.cache.cached_line_count() < 400);
}

#[test]
fn btw_modal_renders_large_centered_screen() {
    use ratatui::backend::TestBackend;
    let mut modal = BtwModal::new(1);
    modal.started = true;
    modal.phase = BtwPhase::Done;
    modal.history.cells = vec![
        TranscriptCell::User {
            text: "earlier question".to_string(),
            attachments: Vec::new(),
        },
        TranscriptCell::Blank,
        TranscriptCell::Markdown {
            text: "earlier answer".to_string(),
            dim: false,
        },
        TranscriptCell::Blank,
    ];
    modal.cells = vec![
        TranscriptCell::User {
            text: "what changed?".to_string(),
            attachments: Vec::new(),
        },
        TranscriptCell::Blank,
        TranscriptCell::Markdown {
            text: "The **answer** is 42.".to_string(),
            dim: false,
        },
        TranscriptCell::Blank,
    ];
    modal.input = "follow up".to_string();
    modal.cursor = modal.input.len();
    modal.usage.input = 1200;
    modal.usage.output = 80;
    assert!(btw_modal_footer(&modal).contains("Ctrl+P"));
    assert!(btw_modal_footer(&modal).contains("Ctrl+S"));
    let backend = TestBackend::new(120, 36);
    let mut terminal = Terminal::new(backend).unwrap();
    terminal
        .draw(|frame| {
            let _ = render_btw_modal(
                frame,
                Rect::new(0, 0, 120, 36),
                &mut modal,
                "⠋",
                false,
                ToolVerbosity::Quiet,
                true,
                tcode_core::EditDiffStyle::Classic,
                false,
            );
        })
        .unwrap();
    let buffer = terminal.backend().buffer();
    let screen: String = buffer
        .content
        .chunks(buffer.area.width as usize)
        .map(|row| row.iter().map(|cell| cell.symbol()).collect::<String>())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        screen.contains("/btw · side fork · ready for follow-up"),
        "{screen}"
    );
    assert!(screen.contains("earlier question"), "{screen}");
    assert!(screen.contains("earlier answer"), "{screen}");
    assert!(screen.contains("what changed?"), "{screen}");
    assert!(screen.contains("answer is 42"), "{screen}");
    assert!(screen.contains("follow-up question"), "{screen}");
    assert!(screen.contains("follow up"), "{screen}");
    assert!(
        !screen.contains("forked branch · tools enabled"),
        "{screen}"
    );
    assert!(
        !screen.contains("Ask a side question. The fork copies"),
        "{screen}"
    );
    let top = screen
        .lines()
        .find(|line| line.contains("/btw · side fork"))
        .expect("title line");
    assert!(top.starts_with(' '), "modal is not centered: {top:?}");
    assert!(
        top.trim_end().chars().count() >= 116,
        "modal should fill almost the full width: {top:?}"
    );
    assert!(buffer
        .content
        .iter()
        .any(|cell| cell.bg == theme::overlay_bg() && cell.fg == theme::overlay_fg()));
    assert_ne!(buffer.cell((0, 0)).unwrap().bg, theme::overlay_bg());
    assert_eq!(buffer.cell((119, 8)).unwrap().bg, Color::Reset);
    assert_eq!(buffer.cell((20, 35)).unwrap().bg, Color::Reset);

    let mut running = modal.clone();
    running.phase = BtwPhase::Running;
    running.input.clear();
    running.cursor = 0;
    let backend = TestBackend::new(120, 36);
    let mut terminal = Terminal::new(backend).unwrap();
    terminal
        .draw(|frame| {
            let _ = render_btw_modal(
                frame,
                Rect::new(0, 0, 120, 36),
                &mut running,
                "⠋",
                false,
                ToolVerbosity::Quiet,
                true,
                tcode_core::EditDiffStyle::Classic,
                false,
            );
        })
        .unwrap();
    let buffer = terminal.backend().buffer();
    let screen: String = buffer
        .content
        .chunks(buffer.area.width as usize)
        .map(|row| row.iter().map(|cell| cell.symbol()).collect::<String>())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(screen.contains("running… Esc cancels"), "{screen}");
    assert!(screen.contains("/btw · side fork · ⠋ running"), "{screen}");
}

#[tokio::test]
async fn side_fork_approver_tags_prompts_and_shares_the_channel() {
    let mode = ModeState::new(ApprovalMode::Manual);
    let (approver, mut rx) = approval_channel_with_cwd(
        mode,
        SessionGrants::default(),
        RuleStore::default(),
        BlockedActions::default(),
        None,
        std::env::temp_dir(),
    );
    let side = approver
        .for_side_fork("btw")
        .expect("TUI approver supports side forks");
    let request = bash_request("echo hi");
    let task = tokio::spawn(async move { side.approve(request, CancellationToken::new()).await });
    let prompt = rx.recv().await.expect("approval prompt");
    assert_eq!(prompt.source.as_deref(), Some("btw"));
    prompt.reply.send(ApprovalDecision::Allow).unwrap();
    assert!(task.await.unwrap().is_allowed());
}
