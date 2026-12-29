//! TUI tests: attachments.

use super::*;

#[test]
fn attachment_cards_render_in_user_cells_and_preserve_width() {
    let attachment = tiny_attachment("shot.png");
    let cells = vec![TranscriptCell::User {
        text: "describe".to_string(),
        attachments: vec![attachment.clone()],
    }];
    let narrow = render_cells(&cells, 30);
    let wide = render_cells(&cells, 80);
    assert!(wide.contains("[attachment 1: shot.png 1×1 67 B]"), "{wide}");
    assert!(narrow
        .lines()
        .all(|line| UnicodeWidthStr::width(line) <= 30));
    assert!(wide.lines().all(|line| UnicodeWidthStr::width(line) == 80));

    let image_only = user_message_lines_with_attachments("", &[attachment], 40);
    assert!(image_only[0].starts_with("› [attachment 1: shot.png"));
    assert!(image_only
        .iter()
        .all(|line| UnicodeWidthStr::width(line.as_str()) == 40));
    let strip = attachments_strip(&[tiny_attachment("shot.png")]).unwrap();
    assert!(
        strip.starts_with("attachments: [1] shot.png 1×1 67 B"),
        "{strip}"
    );
}

#[test]
fn composer_height_accounts_for_the_attachment_strip() {
    assert_eq!(composer_area_height("hello", 40, 40), 3);
    assert_eq!(
        composer_area_height_with_attachments("hello", 40, 40, true),
        4
    );
    assert_eq!(
        composer_area_height_with_attachments("hello", 40, 4, true),
        3
    );
}

#[tokio::test]
async fn clipboard_image_adds_a_draft_attachment_and_submit_sends_it() {
    let mut app = image_test_app("mock", "mock-model");
    let normalized = tcode_media::normalize_image(TINY_PNG, Some("shot.png")).unwrap();
    let attachment = normalized.block.clone();
    app.on_clipboard_outcome(ClipboardOutcome::Image(Ok(normalized)));
    assert_eq!(app.draft_attachments.len(), 1);
    assert!(app
        .toast
        .as_ref()
        .is_some_and(|toast| toast.text.contains("attached shot.png")));

    app.input = "what is this".to_string();
    app.cursor = app.input.len();
    app.submit_with(false);
    assert!(app.draft_attachments.is_empty());
    assert!(app.input.is_empty());
    deliver_prompt(&mut app, "what is this", vec![attachment]);
    let (text, attachments) = first_user_cell(&app.live_cells).expect("user cell");
    assert_eq!(text, "what is this");
    assert_eq!(attachments.len(), 1);
    assert_eq!(attachments[0].name.as_deref(), Some("shot.png"));
}

#[tokio::test]
async fn image_only_prompt_is_accepted() {
    let mut app = image_test_app("mock", "mock-model");
    let attachment = tiny_attachment("shot.png");
    app.draft_attachments.push(attachment.clone());
    app.submit_with(false);
    assert!(app.draft_attachments.is_empty());
    deliver_prompt(&mut app, "", vec![attachment]);
    let (text, attachments) = first_user_cell(&app.live_cells).expect("user cell");
    assert!(text.is_empty());
    assert_eq!(attachments.len(), 1);
}

#[tokio::test]
async fn vision_guard_blocks_known_non_vision_model_and_keeps_draft() {
    let mut app = image_test_app("deepseek", "deepseek-v4-pro");
    app.draft_attachments.push(tiny_attachment("shot.png"));
    app.input = "look".to_string();
    app.cursor = 4;
    app.submit_with(false);
    assert_eq!(app.draft_attachments.len(), 1);
    assert_eq!(app.input, "look");
    assert!(app.pending.iter().any(|cell| matches!(
        cell,
        TranscriptCell::Notice { text, .. } if text.contains("does not accept image")
    )));
}

#[tokio::test]
async fn backspace_on_empty_composer_removes_the_last_attachment() {
    let mut app = image_test_app("mock", "mock-model");
    app.draft_attachments.push(tiny_attachment("one.png"));
    app.draft_attachments.push(tiny_attachment("two.png"));
    assert!(App::command_items("/")
        .iter()
        .all(|item| item.label != "/attach"));

    app.delete_backward();
    assert_eq!(app.draft_attachments.len(), 1);
    assert_eq!(app.draft_attachments[0].name.as_deref(), Some("one.png"));
    assert!(app
        .toast
        .as_ref()
        .is_some_and(|toast| toast.text.contains("removed two.png")));

    app.delete_backward();
    assert!(app.draft_attachments.is_empty());
    app.delete_backward();
    assert!(app.draft_attachments.is_empty());
}

#[tokio::test]
async fn pasted_image_path_attaches_while_text_and_text_files_stay_text() {
    let path = temp_png("a b.png");
    let mut app = image_test_app("mock", "mock-model");
    app.on_input(Event::Paste(format!("\"{}\"", path.display())));
    app.resolve_pending_pastes();
    assert_eq!(app.draft_attachments.len(), 1);
    assert!(app.input.is_empty());

    app.on_input(Event::Paste("hello world".to_string()));
    assert_eq!(app.input, "hello world");

    let text_path = path.with_file_name("note.txt");
    std::fs::write(&text_path, "hello\n").unwrap();
    app.on_input(Event::Paste(text_path.to_string_lossy().into_owned()));
    app.resolve_pending_pastes();
    assert!(app.input.contains("note.txt"));
    assert_eq!(app.draft_attachments.len(), 1);

    let broken = path.with_file_name("broken.png");
    std::fs::write(&broken, b"not an image").unwrap();
    app.input.clear();
    app.on_input(Event::Paste(broken.to_string_lossy().into_owned()));
    app.resolve_pending_pastes();
    assert!(app.input.is_empty());
    assert_eq!(app.draft_attachments.len(), 1);
    assert!(app.pending.iter().any(|cell| matches!(
        cell,
        TranscriptCell::Notice { text, .. } if text.contains("invalid attachment")
    )));
    let _ = std::fs::remove_file(&path);
    let _ = std::fs::remove_file(&text_path);
    let _ = std::fs::remove_file(&broken);
}

#[tokio::test]
async fn pasted_pdf_attaches_and_guard_blocks_documentless_model() {
    let path = temp_pdf("spec.pdf");
    let mut app = image_test_app("mock", "mock-model");
    app.on_input(Event::Paste(path.to_string_lossy().into_owned()));
    app.resolve_pending_pastes();
    assert_eq!(app.draft_attachments.len(), 1);
    assert_eq!(app.draft_attachments[0].modality(), Modality::Document);
    assert!(app.input.is_empty());
    let _ = std::fs::remove_file(&path);

    let mut guarded = image_test_app("deepseek", "deepseek-flash");
    guarded.draft_attachments.push(
        tcode_media::normalize_attachment(b"%PDF-1.7\n", Some("spec.pdf"))
            .unwrap()
            .block,
    );
    guarded.input = "summarize".to_string();
    guarded.cursor = 9;
    guarded.submit_with(false);
    assert_eq!(guarded.draft_attachments.len(), 1);
    assert!(guarded.pending.iter().any(|cell| matches!(
        cell,
        TranscriptCell::Notice { text, .. } if text.contains("does not accept document")
    )));
}

#[test]
fn tool_card_warns_when_model_cannot_consume_attachments() {
    let mut tool = finished_tool(
        "read",
        "Read(shot.png)",
        true,
        "read shot.png (1×1)",
        "Read image file [image/png]",
    );
    let normal = lines_text(&tool_card_lines(&tool, 100, false, ToolVerbosity::Quiet));
    assert!(!normal.contains("not sent"), "{normal}");
    tool.omitted_attachment = Some(Modality::Image);
    let warned = lines_text(&tool_card_lines(&tool, 100, false, ToolVerbosity::Quiet));
    assert!(warned.contains("shot.png (1×1)"), "{warned}");
    assert!(
        warned.contains("image not sent (model has no vision)"),
        "{warned}"
    );
    tool.omitted_attachment = Some(Modality::Document);
    let warned = lines_text(&tool_card_lines(&tool, 100, false, ToolVerbosity::Quiet));
    assert!(
        warned.contains("document not sent (model has no document support)"),
        "{warned}"
    );
}

#[tokio::test]
async fn tool_finished_event_marks_unsupported_attachments_for_current_model() {
    let run = |provider: &str, model: &str| {
        let mut app = image_test_app(provider, model);
        let call_id: std::sync::Arc<str> = std::sync::Arc::from("c1");
        app.on_event(AgentEvent::ToolStarted {
            call_id: call_id.clone(),
            name: std::sync::Arc::from("read"),
            preview: "{\"path\":\"shot.png\"}".to_string(),
        });
        app.on_event(AgentEvent::ToolOutput {
            call_id: call_id.clone(),
            content: "Read image file [image/png]".to_string(),
        });
        app.on_event(AgentEvent::ToolFinished {
            call_id,
            ok: true,
            summary: "read shot.png (1×1)".to_string(),
            duration_ms: 0,
            usage: None,
            ui: None,
            attachment_modalities: vec![Modality::Image],
        });
        app.live_cells.iter().find_map(|cell| match cell {
            TranscriptCell::ToolCard(tool) => tool.omitted_attachment,
            TranscriptCell::ToolGroup(tools) => {
                tools.first().and_then(|tool| tool.omitted_attachment)
            }
            _ => None,
        })
    };
    assert_eq!(run("deepseek", "deepseek-v4-pro"), Some(Modality::Image));
    assert_eq!(run("deepseek", "deepseek-flash"), None);

    let mut app = image_test_app("deepseek", "deepseek-v4-pro");
    let call_id: std::sync::Arc<str> = std::sync::Arc::from("c2");
    app.on_event(AgentEvent::ToolStarted {
        call_id: call_id.clone(),
        name: std::sync::Arc::from("read"),
        preview: "{\"path\":\"shot.png\"}".to_string(),
    });
    app.on_event(AgentEvent::ToolFinished {
        call_id,
        ok: true,
        summary: "read shot.png (1×1)".to_string(),
        duration_ms: 0,
        usage: None,
        ui: None,
        attachment_modalities: vec![Modality::Image],
    });
    let rendered = render_cells(&app.live_cells, 120);
    assert!(
        rendered.contains("image not sent (model has no vision)"),
        "{rendered}"
    );
}

#[tokio::test]
async fn at_palette_image_selection_attaches_and_removes_the_mention() {
    let path = temp_png("shot.png");
    let mut app = image_test_app("mock", "mock-model");
    app.input = "look @sh".to_string();
    app.cursor = app.input.len();
    app.palette = Some(Palette::new(
        PaletteKind::Files,
        "Files",
        vec![PaletteItem {
            label: "shot.png".to_string(),
            detail: String::new(),
            value: path.to_string_lossy().into_owned(),
            header: false,
        }],
        0,
    ));
    app.select_palette();
    assert_eq!(app.draft_attachments.len(), 1);
    assert_eq!(app.input, "look ");
    let _ = std::fs::remove_file(&path);
}
