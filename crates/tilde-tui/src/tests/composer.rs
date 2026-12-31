//! TUI tests: composer.

use super::*;

#[test]
fn composer_cursor_tracks_newlines_and_width() {
    assert_eq!(composer_cursor_at("", 0, 80), (0, 0));
    assert_eq!(composer_cursor_at("hello", 5, 80), (0, 5));
    assert_eq!(composer_cursor_at("one\ntwo", 7, 80), (1, 3));
    assert_eq!(composer_cursor_at("ab\n漢字", 9, 80), (1, 4));
}

#[test]
fn composer_wraps_at_the_right_edge() {
    // A single long line becomes several visual rows.
    assert_eq!(
        composer_rows("abcdefghij", 4),
        vec![(0, 4), (4, 8), (8, 10)]
    );
    // Words stay together while they fit.
    assert_eq!(composer_rows("hello world", 7), vec![(0, 6), (6, 11)]);
    // A word wider than the row is split.
    assert_eq!(composer_rows("abcdefgh", 3), vec![(0, 3), (3, 6), (6, 8)]);
    // Display width, not char count.
    assert_eq!(
        composer_rows("漢字漢字", 4),
        vec![(0, 6), (6, 12), (12, 12)]
    );
    // Explicit newlines start a row; trailing blanks still render.
    assert_eq!(composer_rows("a\n\nb", 10), vec![(0, 1), (2, 2), (3, 4)]);
}

#[test]
fn composer_cursor_wraps_with_the_text() {
    // A row filled to the last column hands the cursor to the next row.
    assert_eq!(composer_cursor_at("abcdefgh", 4, 4), (1, 0));
    assert_eq!(composer_cursor_at("abcdefgh", 8, 4), (2, 0));
    assert_eq!(composer_cursor_at("abcdefgh", 5, 4), (1, 1));
    // Cursor past a soft break follows the wrapped row.
    assert_eq!(composer_cursor_at("hello world", 6, 7), (1, 0));
    assert_eq!(composer_cursor_at("hello world", 11, 7), (1, 5));
}

#[test]
fn composer_screen_wraps_long_input_inside_the_border() {
    // 14 columns of screen: 2 borders plus the 2-column prompt marker leave 10.
    let screen = composer_screen("wrap me at the edge", Rect::new(0, 0, 14, 5), 0);
    assert_eq!(screen[1], "│› wrap me at│");
    // The overflow continues on the next row instead of running off the right edge.
    assert_eq!(screen[2], "│  the edge  │");
    assert_eq!(screen[3], "│            │");
    for row in &screen {
        assert_eq!(UnicodeWidthStr::width(row.as_str()), 14, "{row}");
    }
}

#[test]
fn composer_wraps_and_follows_the_cursor_in_a_real_layout() {
    let input = "x".repeat(30);
    // 12 columns of screen: 2 borders and the 2-column prompt marker.
    let width = composer_text_width(12);
    assert_eq!(width, 8);
    let rows = composer_rows(&input, width);
    assert_eq!(rows.len(), 4);
    assert_eq!(
        composer_area_height(&input, width, 40),
        rows.len() as u16 + 2
    );
    assert_eq!(composer_cursor_at(&input, input.len(), width), (3, 6));
}

#[test]
fn word_boundaries_move_by_whitespace_runs() {
    assert_eq!(prev_word_boundary("hello world", 11), 6);
    assert_eq!(prev_word_boundary("hello world", 6), 0);
    assert_eq!(prev_word_boundary("hello   ", 8), 0);
    assert_eq!(next_word_boundary("hello world", 0), 6);
    assert_eq!(next_word_boundary("hello world", 5), 6);
    assert_eq!(next_word_boundary("hello world", 6), 11);
    assert_eq!(next_word_boundary("   next", 0), 3);
}

#[test]
fn composer_cursor_at_tracks_editing_position() {
    let input = "one\ntwo\nthree";
    assert_eq!(composer_cursor_at(input, 0, 80), (0, 0));
    assert_eq!(composer_cursor_at(input, 5, 80), (1, 1));
    assert_eq!(composer_cursor_at(input, input.len(), 80), (2, 5));
}

#[test]
fn cursor_navigation_stays_on_char_boundaries() {
    assert_eq!(prev_boundary("a漢b", 4), 1);
    assert_eq!(next_boundary("a漢b", 1), 4);
    assert_eq!(cursor_line_bounds("one\ntwo", 5), (4, 7));
    assert_eq!(cursor_vertical("one\ntwo\nthree", 6, 80, -1), 2);
    assert_eq!(cursor_vertical("one\ntwo\nthree", 2, 80, 1), 6);
    assert_eq!(cursor_vertical("one\ntwo", 0, 80, -1), 0);
    assert_eq!(cursor_vertical("one\ntwo", 7, 80, 1), 7);
    // Wrapped rows move like real rows.
    assert_eq!(cursor_vertical("abcdefgh", 2, 4, 1), 6);
    assert_eq!(cursor_vertical("abcdefgh", 6, 4, -1), 2);
    assert_eq!(cursor_vertical("abcdefgh", 8, 4, -1), 4);
    assert_eq!(cursor_vertical("abcdefgh", 2, 4, -1), 2);
}

#[test]
fn composer_scroll_waits_for_the_viewport_edge() {
    // Moving inside the visible window keeps the viewport still.
    assert_eq!(composer_scroll_adjust(4, 10, 6, 9), 4);
    assert_eq!(composer_scroll_adjust(4, 10, 6, 4), 4);
    // Crossing an edge scrolls by one line.
    assert_eq!(composer_scroll_adjust(4, 10, 6, 3), 3);
    assert_eq!(composer_scroll_adjust(0, 10, 6, 6), 1);
    // Typing new lines at the bottom follows the cursor.
    assert_eq!(composer_scroll_adjust(0, 7, 6, 6), 1);
    // Shrinking content or the viewport clamps the offset.
    assert_eq!(composer_scroll_adjust(4, 5, 6, 4), 0);
    assert_eq!(composer_scroll_adjust(4, 10, 3, 9), 7);
}

#[test]
fn bracketed_paste_keeps_lines_and_normalizes_carriage_returns() {
    assert_eq!(normalize_paste("one\ntwo").as_ref(), "one\ntwo");
    assert_eq!(
        normalize_paste("one\r\ntwo\rthree").as_ref(),
        "one\ntwo\nthree"
    );
    assert_eq!(normalize_paste("plain").as_ref(), "plain");
    assert_eq!(normalize_paste("").as_ref(), "");
}

#[test]
fn large_pastes_collapse_to_placeholders() {
    assert!(!should_collapse_paste("hello world"));
    assert!(!should_collapse_paste("one\ntwo\nthree"));
    assert!(should_collapse_paste("one\ntwo\nthree\nfour"));
    assert!(!should_collapse_paste(&"x".repeat(800)));
    assert!(should_collapse_paste(&"x".repeat(801)));
    let pasted = (1..=300)
        .map(|index| format!("line {index}"))
        .collect::<Vec<_>>()
        .join("\n");
    assert_eq!(paste_placeholder(1, &pasted), "[Pasted text #1 +300 lines]");
    assert_eq!(paste_placeholder(2, &"x".repeat(900)), "[Pasted text #2]");
}

#[test]
fn mention_span_finds_the_active_file_token() {
    assert_eq!(
        mention_span("hello @src/li", 13),
        Some((6, 13, "src/li".to_string()))
    );
    assert_eq!(mention_span("x @abc", 4), Some((2, 6, "a".to_string())));
    assert_eq!(mention_span("@file", 5), Some((0, 5, "file".to_string())));
    assert_eq!(mention_span("email a@b", 9), None);
    assert_eq!(mention_span("no mention", 10), None);
    // Non-ASCII whitespace must not split a UTF-8 character boundary.
    assert_eq!(
        mention_span("x\u{a0}@abc", 7),
        Some((3, 7, "abc".to_string()))
    );
}

#[test]
fn cleared_drafts_are_capped_and_stay_session_only() {
    let dir = history_temp_dir("drafts");
    let path = dir.join("history.jsonl");
    let cwd = dir.join("work");
    std::fs::create_dir_all(&cwd).unwrap();

    let mut history = InputHistory::load(path.clone(), cwd);
    for index in 0..INPUT_HISTORY_DRAFT_MAX + 2 {
        history.record_draft(&format!("draft {index}"));
    }
    assert_eq!(history.entries.len(), INPUT_HISTORY_DRAFT_MAX);
    assert_eq!(history.entries[0], "draft 2");
    assert_eq!(
        history.entries.last().unwrap(),
        &format!("draft {}", INPUT_HISTORY_DRAFT_MAX + 1)
    );
    assert!(tilde_core::history::load(&path).is_empty());
    assert_eq!(
        history
            .reverse_search("draft 3", None)
            .map(|(_, text)| text),
        Some("draft 3".to_string())
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn cleared_draft_is_recalled_by_up_arrow() {
    let mut app = auth_test_app(None);
    app.input = "half typed draft".to_string();
    app.cursor = app.input.len();
    app.on_input(Event::Key(KeyEvent::new(
        KeyCode::Char('c'),
        KeyModifiers::CONTROL,
    )));
    assert!(app.input.is_empty());
    app.on_input(Event::Key(KeyEvent::new(KeyCode::Up, KeyModifiers::NONE)));
    assert_eq!(app.input, "half typed draft");
    assert_eq!(app.cursor, app.input.len());
    app.on_input(Event::Key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE)));
    assert_eq!(app.input, "");
}

#[tokio::test]
async fn submitted_cleared_draft_is_persisted_once() {
    let dir = history_temp_dir("promote");
    let path = dir.join("history.jsonl");
    let cwd = dir.join("work");
    std::fs::create_dir_all(&cwd).unwrap();
    let mut app = auth_test_app(None);
    app.load_input_history(path.clone(), &cwd);

    app.input = "draft prompt".to_string();
    app.cursor = app.input.len();
    app.on_input(Event::Key(KeyEvent::new(
        KeyCode::Char('c'),
        KeyModifiers::CONTROL,
    )));
    assert!(tilde_core::history::load(&path).is_empty());

    app.input = "draft prompt".to_string();
    app.cursor = app.input.len();
    app.on_input(Event::Key(KeyEvent::new(
        KeyCode::Enter,
        KeyModifiers::NONE,
    )));
    let entries = tilde_core::history::load(&path);
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].text, "draft prompt");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn composer_height_counts_lines_and_caps() {
    assert_eq!(composer_area_height("hello", 40, 40), 3);
    assert_eq!(composer_area_height("a\nb", 40, 40), 4);
    assert_eq!(
        composer_area_height(&"\n".repeat(9), 40, 40),
        COMPOSER_MAX_LINES as u16 + 2
    );
    assert_eq!(composer_area_height("a\nb", 40, 3), 3);
    // Wrapped rows count as lines and stay capped.
    assert_eq!(composer_area_height(&"x".repeat(30), 10, 40), 6);
    assert_eq!(
        composer_area_height(&"x".repeat(300), 10, 40),
        COMPOSER_MAX_LINES as u16 + 2
    );
}

#[test]
fn user_message_is_padded_and_indented() {
    let lines = user_message_lines("hello world this wraps", 20);
    assert!(lines[0].starts_with("› "));
    for line in &lines {
        assert_eq!(UnicodeWidthStr::width(line.as_str()), 20);
    }
    if lines.len() > 1 {
        assert!(lines[1].starts_with("  "));
    }
}

#[tokio::test]
async fn pasted_text_collapses_to_placeholder_and_expands_on_submit() {
    let pasted = (1..=300)
        .map(|index| format!("line {index}"))
        .collect::<Vec<_>>()
        .join("\n");
    let mut app = offline_test_app().await;
    app.on_event(AgentEvent::RunStarted);
    app.commit_pending();
    app.insert_text("review this: ");
    app.on_input(Event::Paste(pasted.clone()));
    assert_eq!(app.input, "review this: [Pasted text #1 +300 lines]");
    assert_eq!(composer_rows(&app.input, 80).len(), 1);
    let screen = render_screen(&mut app, 80, 20);
    assert!(
        screen
            .iter()
            .any(|row| row.contains("[Pasted text #1 +300 lines]")),
        "{screen:?}"
    );

    app.submit_with(false);
    assert_eq!(app.pending_inputs.len(), 1);
    assert_eq!(app.pending_inputs[0].text, format!("review this: {pasted}"));
    assert!(app.pasted_texts.is_empty());
    assert!(app.input.is_empty());
}

#[tokio::test]
async fn paste_placeholder_deletes_and_moves_as_one_token() {
    let pasted = (1..=12)
        .map(|index| format!("row {index}"))
        .collect::<Vec<_>>()
        .join("\n");
    let token = "[Pasted text #1 +12 lines]";
    let mut app = image_test_app("mock", "mock-model");
    app.insert_text("before ");
    app.on_input(Event::Paste(pasted.clone()));
    assert_eq!(app.input, format!("before {token}"));

    let token_start = "before ".len();
    app.move_cursor(-1, 0);
    assert_eq!(app.cursor, token_start, "left arrow skips the whole token");
    app.move_cursor(1, 0);
    assert_eq!(app.cursor, app.input.len(), "right arrow skips it back");

    app.delete_backward();
    assert_eq!(app.input, "before ");
    assert_eq!(app.cursor, token_start);

    app.undo();
    assert_eq!(app.input, format!("before {token}"));
    assert_eq!(
        app.expand_pasted_texts(&app.input),
        format!("before {pasted}")
    );

    app.move_cursor(-1, 0);
    assert_eq!(app.cursor, token_start);
    app.delete_forward();
    assert_eq!(app.input, "before ");
}

#[tokio::test]
async fn multiple_pastes_expand_in_place() {
    let first = (1..=5)
        .map(|index| format!("row {index}"))
        .collect::<Vec<_>>()
        .join("\n");
    let second = "y".repeat(900);
    let mut app = image_test_app("mock", "mock-model");
    app.on_input(Event::Paste(first.clone()));
    app.insert_text(" then ");
    app.on_input(Event::Paste(second.clone()));
    assert_eq!(app.input, "[Pasted text #1 +5 lines] then [Pasted text #2]");
    assert_eq!(
        app.expand_pasted_texts(&app.input),
        format!("{first} then {second}")
    );
}

#[tokio::test]
async fn pasted_placeholder_records_expanded_text_in_history() {
    let dir = history_temp_dir("paste-history");
    let path = dir.join("history.jsonl");
    let cwd = dir.join("work");
    std::fs::create_dir_all(&cwd).unwrap();
    let mut app = auth_test_app(None);
    app.load_input_history(path.clone(), &cwd);
    let pasted = (1..=5)
        .map(|index| format!("row {index}"))
        .collect::<Vec<_>>()
        .join("\n");
    app.on_input(Event::Paste(pasted.clone()));
    assert_eq!(app.input, "[Pasted text #1 +5 lines]");
    app.on_input(Event::Key(KeyEvent::new(
        KeyCode::Enter,
        KeyModifiers::NONE,
    )));
    let entries = tilde_core::history::load(&path);
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].text, pasted);
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn cleared_paste_draft_recalls_expanded_text_and_undo_restores_placeholder() {
    let mut app = image_test_app("mock", "mock-model");
    let pasted = (1..=5)
        .map(|index| format!("row {index}"))
        .collect::<Vec<_>>()
        .join("\n");
    app.on_input(Event::Paste(pasted.clone()));
    assert_eq!(app.input, "[Pasted text #1 +5 lines]");
    app.on_input(Event::Key(KeyEvent::new(
        KeyCode::Char('c'),
        KeyModifiers::CONTROL,
    )));
    assert!(app.input.is_empty());
    app.undo();
    assert_eq!(app.input, "[Pasted text #1 +5 lines]");
    assert_eq!(app.expand_pasted_texts(&app.input), pasted);
    app.on_input(Event::Key(KeyEvent::new(
        KeyCode::Char('c'),
        KeyModifiers::CONTROL,
    )));
    app.on_input(Event::Key(KeyEvent::new(KeyCode::Up, KeyModifiers::NONE)));
    assert_eq!(app.input, pasted);
}

#[tokio::test]
async fn clipboard_text_fallback_and_errors_use_the_composer() {
    let mut app = image_test_app("mock", "mock-model");
    app.on_clipboard_outcome(ClipboardOutcome::Text("pasted text".to_string()));
    assert_eq!(app.input, "pasted text");
    app.on_clipboard_outcome(ClipboardOutcome::Empty);
    assert!(app
        .toast
        .as_ref()
        .is_some_and(|toast| toast.text.contains("no image")));
    app.on_clipboard_outcome(ClipboardOutcome::Failed("denied".to_string()));
    assert!(app
        .toast
        .as_ref()
        .is_some_and(|toast| toast.text.contains("clipboard unavailable")));
}

#[tokio::test]
async fn ctrl_v_requests_a_clipboard_read() {
    let mut app = image_test_app("mock", "mock-model");
    app.on_input(Event::Key(KeyEvent::new(
        KeyCode::Char('v'),
        KeyModifiers::CONTROL,
    )));
    assert!(app.take_clipboard_request());
    assert!(!app.take_clipboard_request());
}

#[test]
fn grapheme_clusters_move_and_wrap_as_one_character() {
    let family = "👨\u{200d}👩\u{200d}👧";
    let flag = "🇹🇷";
    let accented = "g\u{306}";
    for cluster in [family, flag, accented] {
        let text = format!("a{cluster}b");
        let end = 1 + cluster.len();
        assert_eq!(next_boundary(&text, 1), end, "{cluster}");
        assert_eq!(prev_boundary(&text, end), 1, "{cluster}");
    }
    // The family is two columns wide, so it fits and never splits.
    assert_eq!(composer_rows(&format!("ab{family}"), 5).len(), 1);
    let text = format!("abc{family}d");
    for (start, end) in composer_rows(&text, 4) {
        assert!(start <= 3 || start >= 3 + family.len(), "{start}..{end}");
    }
    let text = format!("{family}x\nab");
    assert_eq!(cursor_vertical(&text, text.len() - 1, 20, -1), 0);
    assert_eq!(cursor_vertical(&text, text.len(), 20, -1), family.len());
}

#[tokio::test]
async fn readline_chords_move_and_delete_in_the_composer() {
    let mut app = auth_test_app(None);
    app.input = "one two three".to_string();
    app.cursor = app.input.len();
    let mut chord = |ch, modifiers| {
        app.on_input(Event::Key(KeyEvent::new(KeyCode::Char(ch), modifiers)));
        (app.cursor, app.input.clone())
    };
    assert_eq!(chord('b', KeyModifiers::ALT).0, 8);
    assert_eq!(chord('a', KeyModifiers::CONTROL).0, 0);
    assert_eq!(chord('f', KeyModifiers::ALT).0, 4);
    assert_eq!(chord('d', KeyModifiers::ALT).1, "one three");
    assert_eq!(chord('e', KeyModifiers::CONTROL).0, 9);
}
