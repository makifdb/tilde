//! TUI tests: settings.

use super::*;

#[test]
fn recent_models_section_sits_at_top_and_skips_duplicates() {
    let models = vec![
        palette_model("deepseek", "flash", "Flash"),
        palette_model("deepseek", "pro", "Pro"),
        palette_model("openrouter", "vendor/x", "X"),
    ];
    let auth = BTreeMap::from([
        ("deepseek".to_string(), true),
        ("openrouter".to_string(), true),
    ]);
    let recent = vec![
        "openrouter/vendor/x".to_string(),
        "deepseek/pro".to_string(),
        "deepseek/missing".to_string(),
        "openrouter/vendor/x".to_string(),
    ];

    let (scopes, selected) = model_scope_items(&models, "deepseek", "flash", &auth, &recent);
    assert!(scopes[0].header);
    assert_eq!(scopes[0].label, "Recent");
    assert!(!scopes[1].header);
    assert_eq!(
        parse_model_choice(&scopes[1].value),
        Some(("openrouter", "vendor/x"))
    );
    assert_eq!(
        parse_model_choice(&scopes[2].value),
        Some(("deepseek", "pro"))
    );
    assert_eq!(scopes[selected].label, "  All models");
    assert_eq!(selected, 3);

    let (items, selected) = model_list_items(&models, true, "deepseek", "flash", &recent);
    assert_eq!(items[0].label, "Recent");
    assert_eq!(
        parse_model_choice(&items[1].value),
        Some(("openrouter", "vendor/x"))
    );
    assert_eq!(
        parse_model_choice(&items[2].value),
        Some(("deepseek", "pro"))
    );
    assert_eq!(items.len(), 4);
    assert_eq!(
        parse_model_choice(&items[3].value),
        Some(("deepseek", "flash"))
    );
    assert!(items[3].label.starts_with("● "));
    assert_eq!(selected, 3);
}

#[test]
fn model_palettes_group_by_provider_and_keep_duplicate_ids() {
    let models = vec![
        palette_model("deepseek", "shared-model", "Shared DeepSeek"),
        palette_model("openrouter", "shared-model", "Shared OpenRouter"),
        palette_model("openrouter", "anthropic/claude-x", "Claude X"),
    ];
    let only_deepseek = BTreeMap::from([
        ("deepseek".to_string(), true),
        ("openrouter".to_string(), false),
    ]);
    let (scopes, selected) =
        model_scope_items(&models, "deepseek", "shared-model", &only_deepseek, &[]);
    assert_eq!(selected, 0);
    assert_eq!(scopes[0].value, "");
    assert!(scopes[0].detail.contains("1 model"), "{}", scopes[0].detail);
    assert!(
        scopes[0].detail.contains("1 provider"),
        "{}",
        scopes[0].detail
    );
    assert!(scopes[1].header);
    assert_eq!(scopes[1].label, "Authenticated");
    assert_eq!(scopes[2].value, "deepseek");
    assert!(
        scopes[2].label.contains("● DeepSeek"),
        "{}",
        scopes[2].label
    );
    assert!(scopes[2].detail.contains("current"), "{}", scopes[2].detail);
    assert!(scopes[3].header);
    assert_eq!(scopes[3].label, "Not configured");
    assert_eq!(scopes[4].value, "openrouter");
    assert!(
        scopes[4].label.contains("○ OpenRouter"),
        "{}",
        scopes[4].label
    );
    assert!(
        scopes[4].detail.contains("2 models"),
        "{}",
        scopes[4].detail
    );
    assert!(
        scopes[4].detail.contains("Enter to connect"),
        "{}",
        scopes[4].detail
    );

    let both = BTreeMap::from([
        ("deepseek".to_string(), true),
        ("openrouter".to_string(), true),
    ]);
    let (scopes, selected) = model_scope_items(&models, "openrouter", "shared-model", &both, &[]);
    assert_eq!(selected, 0);
    assert!(
        scopes[0].detail.contains("3 models"),
        "{}",
        scopes[0].detail
    );
    assert!(
        scopes[0].detail.contains("2 providers"),
        "{}",
        scopes[0].detail
    );
    assert!(scopes.iter().all(|item| item.label != "Not configured"));
    assert!(scopes
        .iter()
        .all(|item| !item.detail.contains("Enter to connect")));
    assert_eq!(scopes[3].value, "openrouter");
    assert!(scopes[3].detail.contains("current"), "{}", scopes[3].detail);

    let (all_items, all_selected) =
        model_list_items(&models, true, "deepseek", "shared-model", &[]);
    assert_eq!(all_selected, 0);
    assert_eq!(all_items.len(), 3);
    assert!(all_items[0].label.contains("deepseek/shared-model"));
    assert!(all_items[0].label.starts_with("● "));
    assert!(all_items[1].label.contains("openrouter/shared-model"));
    assert!(all_items[1].label.starts_with("  "));
    assert_eq!(
        parse_model_choice(&all_items[0].value),
        Some(("deepseek", "shared-model"))
    );
    assert_eq!(
        parse_model_choice(&all_items[1].value),
        Some(("openrouter", "shared-model"))
    );

    let mut palette = Palette::new(PaletteKind::Models, "Models", all_items, 0);
    palette.set_model_query("openrouter claude".to_string());
    assert_eq!(palette.items.len(), 1);
    assert_eq!(
        parse_model_choice(&palette.items[0].value),
        Some(("openrouter", "anthropic/claude-x"))
    );
    assert_eq!(palette.model_query(), "openrouter claude");
    palette.set_model_query(String::new());
    assert_eq!(palette.items.len(), 3);
    assert_eq!(palette.model_query(), "");

    let openrouter_models: Vec<tcode_core::ModelInfo> = models
        .iter()
        .filter(|model| model.provider == "openrouter")
        .cloned()
        .collect();
    let (provider_items, provider_selected) =
        model_list_items(&openrouter_models, false, "openrouter", "shared-model", &[]);
    assert_eq!(provider_selected, 0);
    assert_eq!(provider_items[0].label, "● shared-model");
    assert_eq!(provider_items[1].label, "  anthropic/claude-x");
    assert_eq!(
        parse_model_choice(&provider_items[1].value),
        Some(("openrouter", "anthropic/claude-x"))
    );
}

#[tokio::test]
async fn model_palette_type_filter_narrows_models_and_clears_on_esc() {
    let mut app = auth_test_app(None);
    app.provider = "deepseek".to_string();
    app.model = "deepseek-flash".to_string();
    app.run_command("/models");
    for ch in "deep".chars() {
        app.on_input(Event::Key(KeyEvent::new(
            KeyCode::Char(ch),
            KeyModifiers::NONE,
        )));
    }
    let palette = app.palette.as_ref().expect("filtered scope palette");
    assert_eq!(palette.kind, PaletteKind::ModelScopes);
    assert_eq!(palette.model_query(), "deep");
    assert!(palette.items.iter().all(|item| !item.header));
    assert_eq!(palette.items.len(), 1);
    assert_eq!(palette.items[0].value, "deepseek");

    app.select_palette();
    let palette = app.palette.as_ref().expect("deepseek models palette");
    assert_eq!(palette.kind, PaletteKind::Models);
    assert_eq!(palette.items.len(), 2);
    for ch in "pro".chars() {
        app.on_input(Event::Key(KeyEvent::new(
            KeyCode::Char(ch),
            KeyModifiers::NONE,
        )));
    }
    let palette = app.palette.as_ref().expect("filtered models palette");
    assert_eq!(palette.model_query(), "pro");
    assert_eq!(palette.items.len(), 1);
    assert!(
        palette.items[0].label.contains("deepseek-v4-pro"),
        "{}",
        palette.items[0].label
    );

    app.on_input(Event::Key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)));
    let palette = app.palette.as_ref().expect("models palette after clear");
    assert_eq!(palette.kind, PaletteKind::Models);
    assert_eq!(palette.model_query(), "");
    assert_eq!(palette.items.len(), 2);
    app.on_input(Event::Key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)));
    assert_eq!(
        app.palette.as_ref().map(|palette| palette.kind),
        Some(PaletteKind::ModelScopes)
    );
}

#[tokio::test]
async fn selecting_unauthenticated_provider_model_does_not_switch() {
    let mut auth = deepseek_test_auth();
    auth.store_mode = AuthStoreMode::Ephemeral;
    let mut app = auth_test_app(Some(auth));
    app.provider = "deepseek".to_string();
    app.model = "deepseek-flash".to_string();
    app.provider_endpoints.insert(
        "openrouter".to_string(),
        (
            "http://127.0.0.1:1/v1".to_string(),
            "TCODE_TEST_MISSING_OPENROUTER_KEY".to_string(),
        ),
    );

    app.select_model("deepseek", "deepseek-other".to_string());
    assert_eq!(app.provider, "deepseek");
    assert_eq!(app.model, "deepseek-other");

    app.select_model("openrouter", "vendor/model".to_string());
    assert_eq!(app.provider, "deepseek");
    assert_eq!(app.model, "deepseek-other");
    assert_eq!(app.auth.as_ref().expect("auth").provider, "deepseek");
    assert!(
        last_notice_text(&app)
            .unwrap_or_default()
            .contains("/auth login openrouter"),
        "{:?}",
        last_notice_text(&app)
    );
}

#[tokio::test]
async fn selecting_authenticated_provider_model_switches_session_provider() {
    let mut auth = deepseek_test_auth();
    auth.store_mode = AuthStoreMode::Ephemeral;
    auth.helper = Some("printf test-openrouter-key".to_string());
    let mut app = auth_test_app(Some(auth));
    app.provider = "deepseek".to_string();
    app.model = "deepseek-flash".to_string();
    app.provider_endpoints.insert(
        "openrouter".to_string(),
        (
            "http://127.0.0.1:1/v1".to_string(),
            "TCODE_TEST_OPENROUTER_KEY".to_string(),
        ),
    );

    app.select_model("openrouter", "vendor/model".to_string());
    assert_eq!(app.provider, "openrouter");
    assert_eq!(app.model, "vendor/model");
    let auth = app.auth.as_ref().expect("auth");
    assert_eq!(auth.provider, "openrouter");
    assert_eq!(auth.base_url, "http://127.0.0.1:1/v1");
    assert_eq!(auth.env_var, "TCODE_TEST_OPENROUTER_KEY");
    assert!(
        last_notice_text(&app)
            .unwrap_or_default()
            .contains("provider set to openrouter"),
        "{:?}",
        last_notice_text(&app)
    );
}

#[tokio::test]
async fn variant_commands_persist_to_user_config() {
    let path = temp_config_file("variant");
    let mut app = auth_test_app(None);
    app.provider = "deepseek".to_string();
    app.model = "deepseek-flash".to_string();
    app.catalog_snapshot = Arc::new(tcode_core::bundled_snapshot());
    app.config_path = Some(path.clone());

    app.run_command("/variant high");
    assert_eq!(app.variant.as_deref(), Some("high"));
    let text = std::fs::read_to_string(&path).unwrap();
    assert!(text.contains("variant = \"high\""), "{text}");
    assert!(!text.contains("provider"), "{text}");
    assert!(!text.contains("model"), "{text}");
    assert!(!text.contains("thinking"), "{text}");

    app.run_command("/thinking off");
    assert_eq!(app.variant.as_deref(), Some("off"));
    let text = std::fs::read_to_string(&path).unwrap();
    assert!(text.contains("variant = \"high\""), "{text}");
    assert!(text.contains("thinking = false"), "{text}");

    app.run_command("/thinking on");
    assert_eq!(app.variant.as_deref(), Some("high"));
    let text = std::fs::read_to_string(&path).unwrap();
    assert!(text.contains("variant = \"high\""), "{text}");
    assert!(!text.contains("thinking"), "{text}");

    app.run_command("/variant default");
    assert_eq!(app.variant, None);
    let text = std::fs::read_to_string(&path).unwrap();
    assert!(!text.contains("variant"), "{text}");
    assert!(!text.contains("thinking"), "{text}");

    app.disable_thinking();
    let text = std::fs::read_to_string(&path).unwrap();
    assert!(text.contains("thinking = false"), "{text}");
    assert!(!text.contains("variant"), "{text}");

    let _ = std::fs::remove_dir_all(path.parent().unwrap());
}

#[tokio::test]
async fn app_new_restores_config_mode_and_reasoning_visibility() {
    let provider: Arc<dyn tcode_core::Provider> =
        Arc::new(tcode_providers::MockProvider::new("ok"));
    let handle = test_host(provider);
    let mut config = test_tui_config(None);
    config.mode = "plan".to_string();
    config.mode_state = ModeState::new(ApprovalMode::Plan);
    config.show_reasoning = false;
    config.notify = false;
    config.edit_diff_style = tcode_core::EditDiffStyle::GutterInline;
    let app = App::new(handle, config);
    assert_eq!(app.mode, "plan");
    assert_eq!(app.mode_state.get(), ApprovalMode::Plan);
    assert!(!app.show_reasoning);
    assert!(!app.notify);
    assert_eq!(app.edit_diff_style, tcode_core::EditDiffStyle::GutterInline);
}

#[tokio::test]
async fn select_model_records_and_persists_recent_models() {
    let path = temp_config_file("recent-models");
    let mut app = auth_test_app(None);
    app.provider = "deepseek".to_string();
    app.model = "deepseek-flash".to_string();
    app.catalog_snapshot = Arc::new(tcode_core::bundled_snapshot());
    app.config_path = Some(path.clone());
    app.recent_models = vec!["openrouter/vendor/x".to_string()];

    app.select_model("deepseek", "deepseek-v4-pro".to_string());
    assert_eq!(
        app.recent_models.first().map(String::as_str),
        Some("deepseek/deepseek-v4-pro")
    );
    let text = std::fs::read_to_string(&path).unwrap();
    assert!(
        text.contains("recent_models = [\"deepseek/deepseek-v4-pro\", \"openrouter/vendor/x\"]"),
        "{text}"
    );

    app.open_model_list(Some("deepseek"));
    let palette = app.palette.as_ref().expect("deepseek models palette");
    assert!(palette.items[0].header);
    assert_eq!(palette.items[0].label, "Recent");
    assert_eq!(
        parse_model_choice(&palette.items[1].value),
        Some(("deepseek", "deepseek-v4-pro"))
    );

    for index in 0..6 {
        app.select_model("deepseek", format!("model-{index}"));
    }
    assert_eq!(app.recent_models.len(), tcode_core::RECENT_MODELS_MAX);
    assert_eq!(app.recent_models[0], "deepseek/model-5");
    assert_eq!(app.recent_models[1], "deepseek/model-4");
    let _ = std::fs::remove_dir_all(path.parent().unwrap());
}

#[tokio::test]
async fn model_selection_persists_provider_model_and_variant() {
    let path = temp_config_file("model");
    tcode_core::save_user_selection(
        &path,
        &tcode_core::SelectionUpdate {
            provider: Some("deepseek"),
            model: Some("deepseek-flash"),
            variant: tcode_core::VariantUpdate::Set("high"),
            thinking: tcode_core::ToggleUpdate::Keep,
            mode: None,
            show_reasoning: tcode_core::ToggleUpdate::Keep,
            notify: tcode_core::ToggleUpdate::Keep,
            interrupt_on_steer: tcode_core::ToggleUpdate::Keep,
            edit_diff_style: None,
            recent_models: None,
        },
    )
    .unwrap();
    let mut app = auth_test_app(None);
    app.provider = "deepseek".to_string();
    app.model = "deepseek-flash".to_string();
    app.variant = Some("high".to_string());
    app.catalog_snapshot = Arc::new(tcode_core::bundled_snapshot());
    app.config_path = Some(path.clone());

    app.select_model("deepseek", "deepseek-v4-pro".to_string());
    assert_eq!(app.model, "deepseek-v4-pro");
    assert_eq!(app.variant.as_deref(), Some("high"));
    let text = std::fs::read_to_string(&path).unwrap();
    assert!(text.contains("provider = \"deepseek\""), "{text}");
    assert!(text.contains("model = \"deepseek-v4-pro\""), "{text}");
    assert!(text.contains("variant = \"high\""), "{text}");

    app.disable_thinking();
    app.select_model("deepseek", "deepseek-flash".to_string());
    assert_eq!(app.variant.as_deref(), Some("off"));
    let text = std::fs::read_to_string(&path).unwrap();
    assert!(text.contains("model = \"deepseek-flash\""), "{text}");
    assert!(text.contains("variant = \"high\""), "{text}");
    assert!(text.contains("thinking = false"), "{text}");

    let _ = std::fs::remove_dir_all(path.parent().unwrap());
}

#[tokio::test]
async fn notify_command_persists_to_user_config() {
    let path = temp_config_file("notify");
    let mut app = auth_test_app(None);
    app.config_path = Some(path.clone());

    app.run_command("/notify");
    assert!(app.notify);
    assert!(!path.exists());

    app.run_command("/notify off");
    assert!(!app.notify);
    let text = std::fs::read_to_string(&path).unwrap();
    assert!(text.contains("notify = false"), "{text}");
    assert!(!text.contains("provider"), "{text}");
    assert!(!text.contains("model"), "{text}");

    app.run_command("/notify on");
    assert!(app.notify);
    let text = std::fs::read_to_string(&path).unwrap();
    assert!(text.contains("notify = true"), "{text}");

    app.run_command("/notify maybe");
    assert!(app.notify);
    app.run_command("/notify");
    assert!(app.notify);

    let _ = std::fs::remove_dir_all(path.parent().unwrap());
}

#[tokio::test]
async fn settings_palette_selects_and_persists_edit_diff_style() {
    let path = temp_config_file("edit-diff-style");
    let mut app = auth_test_app(None);
    app.config_path = Some(path.clone());

    app.run_command("/settings");
    let palette = app.palette.as_ref().expect("settings palette");
    assert_eq!(palette.kind, PaletteKind::Settings);
    let style_index = palette
        .items
        .iter()
        .position(|item| !item.header && item.value == "edit_diff_style")
        .expect("style row");
    assert_eq!(palette.items[style_index].detail, "Gutter + inline");
    app.set_palette_selected(style_index);
    app.select_palette();

    let palette = app.palette.as_ref().expect("style palette");
    assert_eq!(palette.kind, PaletteKind::EditDiffStyles);
    let gutter_index = palette
        .items
        .iter()
        .position(|item| item.value == "gutter")
        .expect("gutter style");
    app.set_palette_selected(gutter_index);
    app.select_palette();
    assert_eq!(app.edit_diff_style, tcode_core::EditDiffStyle::GutterBar);
    assert_eq!(
        app.palette.as_ref().map(|palette| palette.kind),
        Some(PaletteKind::Settings)
    );
    let palette = app.palette.as_ref().expect("settings palette");
    let style_row = palette
        .items
        .iter()
        .find(|item| !item.header && item.value == "edit_diff_style")
        .expect("style row");
    assert_eq!(style_row.detail, "Gutter bar");
    let text = std::fs::read_to_string(&path).unwrap();
    assert!(text.contains("edit_diff_style = \"gutter\""), "{text}");
    assert!(!text.contains("provider"), "{text}");
    assert!(!text.contains("model"), "{text}");

    app.open_edit_diff_style_palette();
    app.on_input(Event::Key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)));
    assert_eq!(
        app.palette.as_ref().map(|palette| palette.kind),
        Some(PaletteKind::Settings)
    );
    app.on_input(Event::Key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)));
    assert!(app.palette.is_none());

    app.run_command("/settings");
    let palette = app.palette.as_ref().expect("settings palette");
    let reasoning_index = palette
        .items
        .iter()
        .position(|item| !item.header && item.value == "toggle_reasoning")
        .expect("reasoning row");
    app.set_palette_selected(reasoning_index);
    app.select_palette();
    assert!(!app.show_reasoning);
    let palette = app.palette.as_ref().expect("settings palette remains open");
    let reasoning_row = palette
        .items
        .iter()
        .find(|item| !item.header && item.value == "toggle_reasoning")
        .expect("reasoning row");
    assert_eq!(reasoning_row.detail, "hidden");
    let text = std::fs::read_to_string(&path).unwrap();
    assert!(text.contains("show_reasoning = false"), "{text}");
    assert!(text.contains("edit_diff_style = \"gutter\""), "{text}");

    let _ = std::fs::remove_dir_all(path.parent().unwrap());
}

#[test]
fn edit_diff_style_preview_modal_renders_the_selected_style() {
    use ratatui::backend::TestBackend;
    let backend = TestBackend::new(80, 24);
    let mut terminal = Terminal::new(backend).unwrap();
    terminal
        .draw(|frame| {
            render_diff_style_preview(
                frame,
                Rect::new(0, 0, 80, 24),
                Rect::new(0, 16, 80, 8),
                tcode_core::EditDiffStyle::GutterBar,
            );
        })
        .unwrap();
    let buffer = terminal.backend().buffer();
    let screen = buffer
        .content
        .chunks(buffer.area.width as usize)
        .map(|row| row.iter().map(|cell| cell.symbol()).collect::<String>())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(screen.contains("Preview · Gutter bar"), "{screen}");
    assert!(screen.contains("▌"), "{screen}");
    assert!(screen.contains("let timeout = 30"), "{screen}");
    assert!(screen.contains("let timeout = 60"), "{screen}");
}

#[test]
fn transcript_cell_lines_use_the_selected_edit_diff_style() {
    let detail =
        "applied 1 edit(s) to src/a.rs\n\n--- before\n+++ after\n@@ -1,1 +1,1 @@\n-old\n+new";
    let mut tool = finished_tool("edit", "Edit(src/a.rs)", true, "edited src/a.rs", detail);
    tool.detail = Some(detail.to_string());
    let cell = TranscriptCell::ToolCard(Box::new(tool));
    let current = lines_text(&cell_lines(
        &cell,
        80,
        false,
        ToolVerbosity::Quiet,
        tcode_core::EditDiffStyle::Classic,
        false,
    ));
    let gutter = lines_text(&cell_lines(
        &cell,
        80,
        false,
        ToolVerbosity::Quiet,
        tcode_core::EditDiffStyle::GutterBar,
        false,
    ));
    assert!(current.contains("-old"), "{current}");
    assert!(gutter.contains("▌"), "{gutter}");
    assert!(gutter.contains("1 -old"), "{gutter}");
}

#[tokio::test]
async fn run_finished_queues_notification_only_for_completed_runs() {
    let mut app = auth_test_app(None);
    app.notify = true;
    app.session_title = Some("demo".to_string());

    app.on_event(AgentEvent::RunFinished {
        reason: RunEnd::Completed,
    });
    assert_eq!(
        app.take_notification(),
        Some(("demo".to_string(), "Complete".to_string()))
    );
    assert!(app.take_notification().is_none());

    let mut notice = String::new();
    for reason in [
        RunEnd::Aborted,
        RunEnd::Budget,
        RunEnd::MaxTurns,
        RunEnd::Error,
    ] {
        app.on_event(AgentEvent::RunFinished { reason });
        if let Some((_, body)) = app.take_notification() {
            notice = format!("unexpected notification for {reason:?}: {body}");
        }
        assert!(notice.is_empty(), "{notice}");
    }

    app.session_title = None;
    app.git = None;
    app.on_event(AgentEvent::RunFinished {
        reason: RunEnd::Completed,
    });
    assert_eq!(
        app.take_notification(),
        Some(("tcode".to_string(), "Complete".to_string()))
    );

    app.git = Some(GitInfo {
        folder: "repo".to_string(),
        branch: None,
        dirty: false,
    });
    app.on_event(AgentEvent::RunFinished {
        reason: RunEnd::Completed,
    });
    assert_eq!(
        app.take_notification(),
        Some(("repo".to_string(), "Complete".to_string()))
    );

    app.notify = false;
    app.on_event(AgentEvent::RunFinished {
        reason: RunEnd::Completed,
    });
    assert!(app.take_notification().is_none());
}

#[tokio::test]
async fn theme_command_applies_persists_and_palette_selects() {
    let path = temp_config_file("theme");
    let mut app = auth_test_app(None);
    app.config_path = Some(path.clone());
    app.run_command("/theme light");
    assert_eq!(app.theme_choice, "light");
    assert_eq!(theme::current_theme_name(), "light");
    assert_eq!(theme::accent_color(), Color::Blue);
    let text = std::fs::read_to_string(&path).unwrap();
    assert!(text.contains("theme = \"light\""), "{text}");

    app.run_command("/theme");
    assert!(app
        .palette
        .as_ref()
        .is_some_and(|palette| palette.kind == PaletteKind::Themes));
    // Items are auto, dark, light, contrast; choose dark.
    app.palette.as_mut().unwrap().selected = 1;
    app.select_palette();
    assert_eq!(app.theme_choice, "dark");
    assert_eq!(theme::current_theme_name(), "dark");
    let text = std::fs::read_to_string(&path).unwrap();
    assert!(text.contains("theme = \"dark\""), "{text}");
    let _ = std::fs::remove_dir_all(path.parent().unwrap());
}

#[tokio::test]
async fn model_variant_and_thinking_commands_are_allowed_during_a_run() {
    assert!(!command_needs_idle("/models"));
    assert!(!command_needs_idle("/variant"));
    assert!(!command_needs_idle("/thinking on"));
    assert!(!command_needs_idle("/theme light"));
    let mut app = auth_test_app(None);
    app.active = true;
    app.run_command("/models");
    assert!(
        app.palette
            .as_ref()
            .is_some_and(|palette| palette.kind == PaletteKind::ModelScopes),
        "model picker should open while active"
    );
}

#[tokio::test]
async fn mcp_command_lists_configured_servers() {
    let mut app = auth_test_app(None);
    app.mcp = Some(Arc::new(tcode_tools::mcp::McpRuntime::new()));
    let text = app.mcp_status_text();
    assert!(text.contains("no MCP servers configured"), "{text}");
    app.run_command("/mcp");
    app.commit_pending();
    let rows = render_screen(&mut app, 100, 30);
    let transcript = transcript_rows(&app, &rows).join("\n");
    assert!(
        transcript.contains("no MCP servers configured"),
        "{transcript}"
    );
}
