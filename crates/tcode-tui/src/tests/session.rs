//! TUI tests: session.

use super::*;

#[test]
fn reverse_history_search_walks_backwards() {
    let mut history = InputHistory::default();
    history.record("cargo test");
    history.record("fix parser");
    history.record("run cargo fmt");
    let newest = history.reverse_search("cargo", None).expect("newest match");
    assert_eq!(newest.0, 2);
    assert_eq!(newest.1, "run cargo fmt");
    let older = history
        .reverse_search("cargo", Some(newest.0))
        .expect("older match");
    assert_eq!(older.0, 0);
    assert_eq!(older.1, "cargo test");
    assert!(history.reverse_search("missing", None).is_none());
}

#[test]
fn input_history_restores_draft_and_deduplicates() {
    let mut history = InputHistory::default();
    assert_eq!(history.previous("draft", 5), None);
    history.record("first");
    history.record("first");
    history.record("  second  ");
    assert_eq!(history.entries, ["first".to_string(), "second".to_string()]);

    assert_eq!(
        history.previous("draft", 5),
        Some(("second".to_string(), 6))
    );
    assert_eq!(
        history.previous("second", 6),
        Some(("first".to_string(), 5))
    );
    assert_eq!(history.previous("first", 5), None);
    assert_eq!(history.next(), Some(("second".to_string(), 6)));
    assert_eq!(history.next(), Some(("draft".to_string(), 5)));
    assert_eq!(history.next(), None);
}

#[test]
fn input_history_caps_old_entries() {
    let mut history = InputHistory::default();
    for index in 0..INPUT_HISTORY_MAX + 5 {
        history.record(&format!("entry {index}"));
    }
    assert_eq!(history.entries.len(), INPUT_HISTORY_MAX);
    assert_eq!(history.entries[0], "entry 5");
    assert_eq!(
        history.entries[INPUT_HISTORY_MAX - 1],
        format!("entry {}", INPUT_HISTORY_MAX + 4)
    );
}

#[test]
fn input_history_loads_only_current_workspace_for_recall() {
    let dir = history_temp_dir("load");
    let path = dir.join("history.jsonl");
    let first = dir.join("first");
    let second = dir.join("second");
    std::fs::create_dir_all(&first).unwrap();
    std::fs::create_dir_all(&second).unwrap();
    tcode_core::history::append(&path, &first, "first prompt").unwrap();
    tcode_core::history::append(&path, &second, "second project prompt").unwrap();
    tcode_core::history::append(&path, &first, "reply to review").unwrap();

    let mut history = InputHistory::load(path, first);
    assert_eq!(
        history.previous("draft", 5),
        Some(("reply to review".to_string(), 15))
    );
    assert_eq!(
        history.previous("reply to review", 15),
        Some(("first prompt".to_string(), 12))
    );
    assert_eq!(history.previous("first prompt", 12), None);
    // Ctrl+R searches every workspace.
    let found = history
        .reverse_search("second project", None)
        .expect("cross-workspace match");
    assert_eq!(found.1, "second project prompt");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn input_history_records_new_prompts_to_disk() {
    let dir = history_temp_dir("record");
    let path = dir.join("history.jsonl");
    let cwd = dir.join("work");
    std::fs::create_dir_all(&cwd).unwrap();

    let mut history = InputHistory::load(path.clone(), cwd.clone());
    history.record("persisted prompt");
    history.record("persisted prompt");
    let entries = tcode_core::history::load(&path);
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].text, "persisted prompt");
    assert_eq!(entries[0].cwd, tcode_core::history::project_key(&cwd));

    let mut reloaded = InputHistory::load(path, cwd);
    assert_eq!(
        reloaded.previous("", 0),
        Some(("persisted prompt".to_string(), 16))
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn history_navigation_is_edge_gated() {
    assert!(cursor_on_first_row("", 0, 80));
    assert!(cursor_on_last_row("", 0, 80));
    let input = "one\ntwo";
    assert!(cursor_on_first_row(input, 0, 80));
    assert!(cursor_on_first_row(input, 2, 80));
    assert!(!cursor_on_first_row(input, 4, 80));
    assert!(!cursor_on_last_row(input, 2, 80));
    assert!(cursor_on_last_row(input, 4, 80));
    assert!(cursor_on_last_row(input, input.len(), 80));
    // Soft-wrapped rows gate history recall too.
    let wrapped = "abcdefgh";
    assert!(cursor_on_first_row(wrapped, 3, 4));
    assert!(!cursor_on_first_row(wrapped, 4, 4));
    assert!(!cursor_on_last_row(wrapped, 3, 4));
    assert!(!cursor_on_last_row(wrapped, 4, 4));
    assert!(cursor_on_last_row(wrapped, wrapped.len(), 4));
}

#[test]
fn session_dir_falls_back_to_the_project_bucket() {
    let cwd = std::env::temp_dir().join(format!(
        "tcode-session-dir-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&cwd).unwrap();
    assert_eq!(
        session_dir_at(None, &cwd),
        tcode_core::session::project_session_dir(&cwd)
    );
    let current = cwd.join("current.jsonl");
    assert_eq!(session_dir_at(Some(current.to_str().unwrap()), &cwd), cwd);
    assert_eq!(
        session_dir_at(Some("current.jsonl"), &cwd),
        PathBuf::from(".")
    );
    let _ = std::fs::remove_dir_all(cwd);
}

#[tokio::test]
async fn session_attached_event_updates_path_without_clearing_state() {
    let mut app = offline_test_app().await;
    app.session_path = None;
    app.session_title = None;
    app.push_local("kept notice");
    app.commit_pending();
    app.on_event(AgentEvent::SessionAttached {
        path: "/tmp/session-attached.jsonl".to_string(),
        title: None,
    });
    assert_eq!(
        app.session_path.as_deref(),
        Some("/tmp/session-attached.jsonl")
    );
    assert!(cells_contain_text(&app.live_cells, "kept notice"));
}

#[test]
fn session_palette_label_collapses_newlines() {
    let metadata = tcode_core::SessionMetadata {
        title: None,
        first_user: Some("[compacted conversation summary]\n## Goal\nfix bug".to_string()),
        message_count: 2,
        updated_at: 0,
    };
    let mut item = PaletteItem {
        label: String::new(),
        detail: String::new(),
        value: String::new(),
        header: false,
    };
    fill_session_palette_item(&mut item, &metadata);
    assert_eq!(
        item.label,
        "[compacted conversation summary] ## Goal fix bug"
    );
}

#[tokio::test]
async fn session_window_uses_host_metadata_and_visible_plus_window() {
    let mut app = offline_test_app().await;
    let messages = vec![
        Message::user("question 20"),
        Message::assistant("answer 20", Usage::default(), StopReason::Stop),
    ];
    let mut tool_usage = BTreeMap::new();
    tool_usage.insert(
        "read".to_string(),
        ToolUsageStat {
            calls: 1,
            bytes: 400,
            truncated: 0,
            spilled: 0,
        },
    );
    app.on_event(AgentEvent::SessionWindow {
        reason: "resume".to_string(),
        path: Some("/tmp/session.jsonl".to_string()),
        title: Some("Long session".to_string()),
        variant: Some("high".to_string()),
        messages,
        history_start_index: 40,
        total_messages: 160,
        session_usage: Usage {
            input: 12,
            output: 6,
            ..Usage::default()
        },
        last_usage: Usage {
            input: 8,
            output: 4,
            ..Usage::default()
        },
        tool_usage,
        last_assistant_text: "answer 20".to_string(),
        subagent_usage: Usage {
            input: 2,
            output: 1,
            ..Usage::default()
        },
    });
    assert_eq!(app.history.start_index, 40);
    assert_eq!(app.message_count, 160);
    assert!(!app.history.exhausted);
    assert_eq!(app.session_usage.input, 12);
    assert_eq!(app.session_usage.output, 6);
    assert_eq!(app.usage.input, 8);
    assert_eq!(app.usage.output, 4);
    assert_eq!(app.tool_usage.get("read").map(|stat| stat.calls), Some(1));
    assert_eq!(app.last_assistant_text, "answer 20");
    assert_eq!(app.session_path.as_deref(), Some("/tmp/session.jsonl"));
    assert_eq!(app.session_title.as_deref(), Some("Long session"));
    assert!(cells_contain_text(&app.history.cells, "question 20"));
    assert!(cells_contain_text(&app.history.cells, "answer 20"));
}

#[tokio::test]
async fn session_change_windows_history_and_pages_prepend_without_renumbering() {
    let mut app = offline_test_app().await;
    let mut messages = Vec::new();
    for turn in 0..80 {
        messages.push(Message::user(format!("question {turn}")));
        messages.push(Message::assistant(
            format!("answer {turn}"),
            Usage::default(),
            StopReason::Stop,
        ));
    }
    app.on_event(AgentEvent::SessionChanged {
        reason: "session".to_string(),
        path: None,
        title: None,
        variant: None,
        messages: messages.clone(),
        subagent_usage: Usage::default(),
    });
    assert_eq!(app.message_count, 160);
    assert_eq!(app.history.start_index, 40);
    assert!(!app.history.exhausted);
    assert!(app.history.request.is_none());
    assert!(!cells_contain_text(&app.history.cells, "question 0"));
    assert!(cells_contain_text(&app.history.cells, "question 20"));
    assert!(cells_contain_text(&app.history.cells, "answer 79"));

    let base_before = app.history.cache.base_id();
    let len_before = app.history.cells.len();
    app.history.request = Some(5);
    app.on_event(AgentEvent::HistoryPage {
        request_id: 5,
        start_index: 20,
        end_index: 40,
        total: 160,
        has_more: true,
        messages: messages[20..40].to_vec(),
    });
    assert_eq!(app.history.start_index, 20);
    assert!(!app.history.exhausted);
    assert!(app.history.request.is_none());
    let added = app.history.cells.len() - len_before;
    assert!(added > 0);
    assert_eq!(
        base_before - app.history.cache.base_id(),
        added as u64,
        "prepending must renumber only the new cells"
    );
    assert!(cells_contain_text(&app.history.cells, "question 10"));
    assert!(cells_contain_text(&app.history.cells, "answer 79"));

    let before_stale = app.history.cells.len();
    app.on_event(AgentEvent::HistoryPage {
        request_id: 5,
        start_index: 10,
        end_index: 20,
        total: 160,
        has_more: true,
        messages: messages[10..20].to_vec(),
    });
    assert_eq!(
        app.history.cells.len(),
        before_stale,
        "stale page must be ignored"
    );

    app.history.request = Some(6);
    app.on_event(AgentEvent::HistoryPage {
        request_id: 6,
        start_index: 0,
        end_index: 20,
        total: 160,
        has_more: false,
        messages: messages[..20].to_vec(),
    });
    assert_eq!(app.history.start_index, 0);
    assert!(app.history.exhausted);
    assert!(cells_contain_text(&app.history.cells, "question 0"));
    assert!(cells_contain_text(&app.history.cells, "answer 79"));

    app.maybe_request_history(true);
    assert!(
        app.history.request.is_none(),
        "exhausted history must not issue another request"
    );
}

#[tokio::test]
async fn history_budget_evicts_lru_chunks_and_reloads_forward_gap() {
    let mut app = offline_test_app().await;
    app.on_event(AgentEvent::SessionWindow {
        reason: "resume".to_string(),
        path: None,
        title: None,
        variant: None,
        messages: vec![Message::user("recent message")],
        history_start_index: 20,
        total_messages: 21,
        session_usage: Usage::default(),
        last_usage: Usage::default(),
        tool_usage: BTreeMap::new(),
        last_assistant_text: String::new(),
        subagent_usage: Usage::default(),
    });
    // Load nine single-message older pages, pushing the chunk cache over
    // its configured bound.
    for (page, request_id) in (0..9).zip(100u64..) {
        let end = app.history.start_index;
        let start = end.saturating_sub(1);
        app.history.request = Some(request_id);
        app.on_event(AgentEvent::HistoryPage {
            request_id,
            start_index: start,
            end_index: end,
            total: app.history.total,
            has_more: start > 0,
            messages: vec![Message::user(format!("old page {page}"))],
        });
    }
    assert!(app.history.chunks.len() > MAX_LOADED_HISTORY_CHUNKS);
    let cells_before = app.history.cells.len();
    let base = app.history.cache.base_id();
    let visible_front = [(0usize, base, base)];
    assert!(app.history.enforce_budget(&visible_front));
    assert!(app.history.chunks.len() <= MAX_LOADED_HISTORY_CHUNKS);
    assert!(app.history.cells.len() < cells_before);
    assert!(app.history.end_index < app.history.total);
    assert!(!app.history.placeholder_cells.is_empty());
    assert_eq!(
        app.history
            .chunks
            .iter()
            .map(|chunk| chunk.cell_count)
            .sum::<usize>(),
        app.history.cells.len()
    );
    assert_eq!(
        app.history.chunks.front().map(|chunk| chunk.start_index),
        Some(app.history.start_index)
    );
    assert_eq!(
        app.history.chunks.back().map(|chunk| chunk.end_index),
        Some(app.history.end_index)
    );

    // Reaching the placeholder requests the next newer page.
    app.maybe_request_newer_history(true);
    let request_id = app.history.request.expect("newer page request");
    let old_end = app.history.end_index;
    let end_index = (old_end + HISTORY_PAGE_MESSAGES).min(app.history.total);
    let messages: Vec<Message> = (old_end..end_index)
        .map(|index| Message::user(format!("reloaded {index}")))
        .collect();
    app.on_event(AgentEvent::HistoryPage {
        request_id,
        start_index: old_end,
        end_index,
        total: app.history.total,
        has_more: false,
        messages,
    });
    assert_eq!(app.history.end_index, end_index);
    if app.history.end_index == app.history.total {
        assert!(app.history.placeholder_cells.is_empty());
    }
    assert_eq!(
        app.history
            .chunks
            .iter()
            .map(|chunk| chunk.cell_count)
            .sum::<usize>(),
        app.history.cells.len()
    );

    // Viewing the back of history evicts front chunks instead; reloading
    // older pages later advances the start cursor correctly.
    let back_cell_id = base + app.history.cells.len() as u64 - 1;
    let before_start = app.history.start_index;
    let before_base = app.history.cache.base_id();
    assert!(app
        .history
        .enforce_budget(&[(0, back_cell_id, back_cell_id)]));
    assert!(app.history.start_index >= before_start);
    assert!(app.history.cache.base_id() >= before_base);
    assert!(app.history.chunks.len() <= MAX_LOADED_HISTORY_CHUNKS);
}

#[tokio::test]
async fn forward_history_reload_keeps_tool_turns_with_their_results() {
    let mut app = offline_test_app().await;
    let mut messages = Vec::new();
    for turn in 0..8 {
        let call_id = format!("call_{turn}");
        messages.push(Message::user(format!("question {turn}")));
        messages.push(Message::assistant_blocks(
            vec![tcode_core::ContentBlock::ToolCall(ToolCall {
                id: Arc::from(call_id.as_str()),
                name: Arc::from("read"),
                arguments: Arc::from("{}"),
            })],
            Usage::default(),
            StopReason::Stop,
        ));
        messages.push(Message::tool(ToolResult {
            call_id: Arc::from(call_id.as_str()),
            content: format!("result {turn}"),
            is_error: false,
            usage: None,
            attachments: Vec::new(),
        }));
        messages.push(Message::assistant(
            format!("answer {turn}"),
            Usage::default(),
            StopReason::Stop,
        ));
    }
    let cells = history_cells_from_messages(&messages[16..20], &app.provider, &app.model);
    let cell_count = cells.len();
    app.history.cells = cells;
    app.live_cells.clear();
    app.history.placeholder_cells.clear();
    app.history.cache.reset();
    app.history.chunks.clear();
    app.history.chunks.push_back(HistoryChunk {
        start_index: 16,
        end_index: 20,
        cell_count,
        last_used: 0,
    });
    app.history.start_index = 16;
    app.history.end_index = 20;
    app.history.total = messages.len();
    app.history.exhausted = false;

    // The forward request lands mid-turn (index 25); the host extends it to
    // the next user boundary and the TUI appends the whole aligned slice.
    let page = tcode_core::history_page_from_messages(&messages, 25, 5);
    assert_eq!((page.start_index, page.end_index), (20, 28));
    app.history.request = Some(77);
    app.on_event(AgentEvent::HistoryPage {
        request_id: 77,
        start_index: page.start_index,
        end_index: page.end_index,
        total: page.total,
        has_more: page.has_more,
        messages: page.messages,
    });

    assert_eq!(app.history.end_index, 28);
    assert_eq!(
        app.history.chunks.back().map(|chunk| chunk.end_index),
        Some(28)
    );
    assert!(cells_contain_text(&app.history.cells, "answer 5"));
    assert!(cells_contain_text(&app.history.cells, "answer 6"));
    let mut tool_entries = 0;
    let mut missing_results = 0;
    for cell in &app.history.cells {
        match cell {
            TranscriptCell::ToolCard(tool) => {
                tool_entries += 1;
                missing_results += usize::from(tool.result.is_none());
            }
            TranscriptCell::ToolGroup(tools) => {
                tool_entries += tools.len();
                missing_results += tools.iter().filter(|tool| tool.result.is_none()).count();
            }
            TranscriptCell::Group(inner) => {
                for cell in inner {
                    if let TranscriptCell::ToolCard(tool) = cell {
                        tool_entries += 1;
                        missing_results += usize::from(tool.result.is_none());
                    }
                }
            }
            _ => {}
        }
    }
    assert_eq!(tool_entries, 3);
    assert_eq!(missing_results, 0, "tool calls must not lose their results");
}

#[tokio::test]
async fn history_requests_require_near_top_and_no_overlay() {
    let mut app = offline_test_app().await;
    app.history.start_index = 10;
    app.history.exhausted = false;
    app.maybe_request_history(false);
    assert!(app.history.request.is_none());
    app.maybe_request_history(true);
    let request_id = app.history.request.expect("near-top request");
    app.maybe_request_history(true);
    assert_eq!(app.history.request, Some(request_id));
    app.history.request = None;
    app.btw_modal = Some(BtwModal::new(1));
    app.maybe_request_history(true);
    assert!(app.history.request.is_none());
    app.btw_modal = None;
    app.history.exhausted = true;
    app.maybe_request_history(true);
    assert!(app.history.request.is_none());
}
