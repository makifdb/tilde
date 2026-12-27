//! TUI tests: diagnostics.

use super::*;

#[test]
fn usage_totals_include_assistant_and_tool_usage() {
    let messages = vec![
        Message::assistant(
            "first",
            Usage {
                input: 100,
                output: 20,
                cache_read: 70,
                cache_write: 10,
                cost_usd: None,
            },
            StopReason::Stop,
        ),
        Message::tool(tcode_core::ToolResult {
            call_id: "child".into(),
            content: "task".into(),
            is_error: false,
            usage: Some(Usage {
                input: 40,
                output: 5,
                cache_read: 10,
                cache_write: 0,
                cost_usd: None,
            }),
            attachments: Vec::new(),
        }),
        Message::assistant(
            "second",
            Usage {
                input: 10,
                output: 2,
                cache_read: 3,
                cache_write: 0,
                cost_usd: None,
            },
            StopReason::Stop,
        ),
    ];
    let (total, last) = usage_from_messages(&messages);
    assert_eq!(total.input, 150);
    assert_eq!(total.output, 27);
    assert_eq!(total.cache_read, 83);
    assert_eq!(last.input, 10);
    assert!(local_command("/help").unwrap().contains("/usage"));
    assert!(local_command("/help").unwrap().contains("/doctor"));
    assert!(local_command("hello").is_none());
}

#[tokio::test]
async fn usage_includes_tool_output_breakdown_from_live_events() {
    let mut app = auth_test_app(None);
    let call_id: Arc<str> = Arc::from("c1");
    app.on_event(AgentEvent::ToolStarted {
        call_id: call_id.clone(),
        name: Arc::from("bash"),
        preview: "{\"command\":\"echo\"}".to_string(),
    });
    app.on_event(AgentEvent::ToolOutput {
        call_id: call_id.clone(),
        content: format!(
            "head\n{} 20 bytes omitted]tail\n[full output: blob://abc]",
            tcode_core::TRUNCATION_MARKER
        ),
    });
    app.on_event(AgentEvent::ToolFinished {
        call_id,
        ok: true,
        summary: "bash exit 0".to_string(),
        duration_ms: 0,
        usage: None,
        ui: None,
        attachment_modalities: Vec::new(),
    });
    let stat = app.tool_usage.get("bash").expect("bash stat");
    assert_eq!(stat.calls, 1);
    assert_eq!(stat.truncated, 1);
    assert_eq!(stat.spilled, 1);
    let text = app.usage_text();
    assert!(
        text.contains("tools (estimated, current transcript"),
        "{text}"
    );
    assert!(text.contains("bash 1 call"), "{text}");
    assert!(text.contains("1 truncated"), "{text}");
    assert!(text.contains("1 spilled"), "{text}");
}

#[tokio::test]
async fn usage_command_opens_scrollable_modal_without_notice() {
    let mut app = auth_test_app(None);
    app.session_usage = Usage {
        input: 1200,
        output: 300,
        ..Default::default()
    };
    app.transcript_area = Rect::new(0, 0, 80, 4);
    app.run_command("/usage");
    assert!(app.usage_modal.is_some());
    assert!(!last_notice_text(&app).is_some_and(|text| text.contains("usage · session")));
    let text = modal_text(&app.usage_modal_lines(78));
    assert!(text.contains("input:"), "{text}");
    assert!(text.contains("total:"), "{text}");

    app.on_input(Event::Key(KeyEvent::new(
        KeyCode::Char('x'),
        KeyModifiers::NONE,
    )));
    assert!(app.input.is_empty(), "modal must swallow typed keys");
    app.on_input(Event::Key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE)));
    assert_eq!(app.usage_modal.as_ref().unwrap().scroll, 1);
    app.on_input(Event::Key(KeyEvent::new(KeyCode::End, KeyModifiers::NONE)));
    assert!(app.usage_modal.as_ref().unwrap().scroll > 1);
    app.on_input(Event::Key(KeyEvent::new(KeyCode::Home, KeyModifiers::NONE)));
    assert_eq!(app.usage_modal.as_ref().unwrap().scroll, 0);
    app.on_input(Event::Key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)));
    assert!(app.usage_modal.is_none());

    app.run_command("/usage");
    assert!(app.usage_modal.is_some());
}

#[tokio::test]
async fn usage_modal_renders_session_report() {
    use ratatui::backend::TestBackend;
    let mut app = auth_test_app(None);
    app.session_usage = Usage {
        input: 1200,
        output: 300,
        ..Default::default()
    };
    let lines = app.usage_modal_lines(78);
    let modal = UsageModal { scroll: 0 };
    let backend = TestBackend::new(80, 14);
    let mut terminal = Terminal::new(backend).unwrap();
    terminal
        .draw(|frame| render_usage_modal(frame, Rect::new(0, 0, 80, 14), &modal, &lines))
        .unwrap();
    let buffer = terminal.backend().buffer();
    let screen: String = buffer
        .content
        .chunks(buffer.area.width as usize)
        .map(|row| row.iter().map(|cell| cell.symbol()).collect::<String>())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(screen.contains("Usage · session"), "{screen}");
    assert!(screen.contains("session:"), "{screen}");
    assert!(screen.contains("input:"), "{screen}");
    assert!(screen.contains("total:"), "{screen}");
}

#[tokio::test]
async fn session_change_rebuilds_tool_usage_breakdown() {
    let mut app = auth_test_app(None);
    let messages = vec![
        Message::assistant_blocks(
            vec![tcode_core::ContentBlock::ToolCall(ToolCall {
                id: Arc::from("r1"),
                name: Arc::from("read"),
                arguments: Arc::from("{}"),
            })],
            Usage::default(),
            StopReason::Stop,
        ),
        Message::tool(ToolResult {
            call_id: Arc::from("r1"),
            content: "x".repeat(400),
            is_error: false,
            usage: None,
            attachments: Vec::new(),
        }),
    ];
    app.on_event(AgentEvent::SessionChanged {
        reason: "resume".to_string(),
        path: None,
        title: None,
        variant: None,
        messages,
        subagent_usage: Usage::default(),
    });
    let stat = app.tool_usage.get("read").expect("read stat");
    assert_eq!(stat.calls, 1);
    assert_eq!(stat.tokens(), 100);
    assert!(
        app.usage_text().contains("read 1 call"),
        "{}",
        app.usage_text()
    );
}

#[tokio::test]
async fn context_text_follows_catalog_window_unless_pinned() {
    let mut app = image_test_app("deepseek", "deepseek-flash");
    let text = app.context_text();
    assert!(text.contains("window: 1.0M"), "{text}");
    app.context_window = 128_000;
    app.context_window_pinned = true;
    let text = app.context_text();
    assert!(
        text.contains("window: 128K configured · model 1.0M"),
        "{text}"
    );
}

#[tokio::test]
async fn context_status_segment_shows_usage_and_compaction_headroom() {
    let mut app = image_test_app("deepseek", "deepseek-flash");
    assert!(
        app.status_parts().1.contains("ctx 0%"),
        "{}",
        app.status_parts().1
    );
    assert!(!app.status_parts().1.contains("to compact"));
    app.on_event(AgentEvent::Usage(Usage {
        input: 300_000,
        ..Default::default()
    }));
    assert!(
        app.status_parts().1.contains("ctx 29%"),
        "{}",
        app.status_parts().1
    );
    assert!(!app.status_parts().1.contains("to compact"));
    app.context_window = 128_000;
    app.context_window_pinned = true;
    app.usage.input = 32_000;
    assert_eq!(app.context_status_segment().as_deref(), Some("ctx 25%"));
    app.usage.input = 92_160;
    assert_eq!(
        app.context_status_segment().as_deref(),
        Some("ctx 72% · 8% to compact")
    );
    app.usage.input = 102_400;
    assert_eq!(
        app.context_status_segment().as_deref(),
        Some("ctx 80% · compact due")
    );
    app.context_window = 0;
    assert_eq!(app.context_status_segment(), None);
    assert!(!app.status_parts().1.contains("ctx "));
}

#[tokio::test]
async fn automatic_catalog_refresh_stays_quiet_unless_it_fails() {
    let report = |outcome: CatalogRefreshOutcome, errors: Vec<String>| {
        let mut snapshot = tcode_core::CatalogSnapshot::default();
        snapshot.meta.source = "models.dev+openrouter".to_string();
        snapshot.meta.fetched_at = Some(tcode_core::now_secs());
        CatalogRefreshReport {
            snapshot,
            outcome,
            errors,
        }
    };
    let mut app = auth_test_app(None);
    let before = last_notice_text(&app);

    app.on_catalog_outcome(CatalogOutcome::Refreshed {
        report: report(CatalogRefreshOutcome::Updated, Vec::new()),
        reason: CatalogRefreshReason::Startup,
    });
    assert_eq!(last_notice_text(&app), before);

    app.on_catalog_outcome(CatalogOutcome::Refreshed {
        report: report(CatalogRefreshOutcome::Updated, Vec::new()),
        reason: CatalogRefreshReason::Command,
    });
    assert!(
        last_notice_text(&app)
            .unwrap_or_default()
            .starts_with("model catalog refreshed: 0 model(s)"),
        "{:?}",
        last_notice_text(&app)
    );

    app.on_catalog_outcome(CatalogOutcome::Refreshed {
        report: report(
            CatalogRefreshOutcome::Failed,
            vec!["openrouter: 500".to_string()],
        ),
        reason: CatalogRefreshReason::Startup,
    });
    let failed = last_notice_text(&app).unwrap_or_default();
    assert!(failed.contains("model catalog refresh failed"), "{failed}");
    assert!(failed.contains("warning: openrouter: 500"), "{failed}");

    // A model that vanished from a clean snapshot is called out; one that is
    // still there, or a provider the catalog does not cover, is not.
    let refresh = |app: &mut App, provider: &str, model: &str, ids: &[&str]| {
        app.provider = provider.to_string();
        app.model = model.to_string();
        let before = last_notice_text(app);
        let mut snapshot = tcode_core::CatalogSnapshot::default();
        snapshot.meta.source = "models.dev".to_string();
        snapshot.models = ids
            .iter()
            .map(|id| palette_model(provider, id, id))
            .collect();
        app.on_catalog_outcome(CatalogOutcome::Refreshed {
            report: CatalogRefreshReport {
                snapshot,
                outcome: CatalogRefreshOutcome::Updated,
                errors: Vec::new(),
            },
            reason: CatalogRefreshReason::Startup,
        });
        let after = last_notice_text(app);
        (after != before).then_some(after).flatten()
    };
    // A vanished model also drops the reasoning variant tuned for it.
    app.apply_variant(Some("high".to_string()));
    let gone = refresh(
        &mut app,
        "deepseek",
        "deepseek-retired",
        &["deepseek-flash"],
    );
    assert!(
        gone.as_deref()
            .unwrap_or_default()
            .contains("model deepseek-retired is no longer in the model catalog"),
        "{gone:?}"
    );
    assert_eq!(app.variant, None);

    app.apply_variant(Some("high".to_string()));
    assert_eq!(
        refresh(&mut app, "deepseek", "deepseek-flash", &["deepseek-flash"]),
        None
    );
    assert_eq!(app.variant.as_deref(), Some("high"));
    assert_eq!(refresh(&mut app, "mock", "mock-model", &[]), None);
}

#[tokio::test]
async fn catalog_outcome_replaces_the_tui_snapshot() {
    let mut app = auth_test_app(None);
    app.provider = "deepseek".to_string();
    app.model = "deepseek-flash".to_string();
    let mut snapshot = tcode_core::CatalogSnapshot::default();
    snapshot.meta.source = "models.dev+openrouter".to_string();
    snapshot.meta.fetched_at = Some(tcode_core::now_secs());
    snapshot.models = vec![palette_model("deepseek", "deepseek-flash", "Flash")];
    app.on_catalog_outcome(CatalogOutcome::Refreshed {
        report: CatalogRefreshReport {
            snapshot,
            outcome: CatalogRefreshOutcome::Updated,
            errors: Vec::new(),
        },
        reason: CatalogRefreshReason::Command,
    });

    app.run_command("/models");
    let subtitle = app
        .palette
        .as_ref()
        .and_then(|palette| palette.subtitle.clone());
    assert!(
        subtitle
            .as_deref()
            .is_some_and(|subtitle| subtitle.contains("models.dev+openrouter")),
        "{subtitle:?}"
    );
    assert!(app.doctor_text().contains("catalog: models.dev+openrouter"));
    assert!(app.catalog_model("deepseek", "deepseek-flash").is_some());
    assert!(app.catalog_model("deepseek", "deepseek-retired").is_none());
}

#[tokio::test]
async fn catalog_refresh_request_reaches_an_applied_outcome() {
    let mut app = auth_test_app(None);
    let temp = std::env::temp_dir().join(format!(
        "tcode-tui-catalog-e2e-{}-{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
    ));
    app.catalog = Some(CatalogOptions {
        offline: false,
        cache_path: temp.clone(),
        ..CatalogOptions::default()
    });
    app.run_command("/models refresh");
    let reason = app.take_catalog_refresh_request().expect("refresh request");
    assert_eq!(reason, CatalogRefreshReason::Command);

    // Drive the select-loop glue: spawn with an offline refresh so the task
    // stays off the network, then apply whatever comes back on the channel.
    let (tx, mut rx) = mpsc::unbounded_channel::<CatalogOutcome>();
    spawn_catalog_refresh(
        CatalogOptions {
            offline: true,
            cache_path: temp,
            ..CatalogOptions::default()
        },
        tx,
        reason,
    );
    let outcome = rx.recv().await.expect("catalog outcome");
    app.on_catalog_outcome(outcome);
    let notice = last_notice_text(&app).unwrap_or_default();
    assert!(notice.contains("model catalog up to date"), "{notice}");
    assert!(app.catalog_model("deepseek", "deepseek-flash").is_some());
}

#[tokio::test]
async fn models_refresh_command_requests_refresh_and_respects_offline() {
    let mut app = auth_test_app(None);
    let temp = std::env::temp_dir().join(format!(
        "tcode-tui-catalog-{}-{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
    ));
    app.catalog = Some(CatalogOptions {
        offline: true,
        cache_path: temp.clone(),
        ..CatalogOptions::default()
    });
    app.run_command("/models refresh");
    assert!(
        last_notice_text(&app)
            .unwrap_or_default()
            .contains("offline"),
        "{:?}",
        last_notice_text(&app)
    );
    assert_eq!(app.take_catalog_refresh_request(), None);

    app.catalog = Some(CatalogOptions {
        offline: false,
        cache_path: temp.clone(),
        ..CatalogOptions::default()
    });
    app.run_command("/models refresh");
    assert!(
        last_notice_text(&app)
            .unwrap_or_default()
            .contains("refreshing model catalog"),
        "{:?}",
        last_notice_text(&app)
    );
    assert_eq!(
        app.take_catalog_refresh_request(),
        Some(CatalogRefreshReason::Command)
    );
    assert_eq!(app.take_catalog_refresh_request(), None);

    // The scope picker starts on All models, separates authenticated and
    // unconfigured providers, and skips section headers in navigation.
    app.provider = "deepseek".to_string();
    app.model = "deepseek-flash".to_string();
    app.run_command("/models");
    let palette = app.palette.as_ref().expect("model scope palette");
    assert_eq!(palette.kind, PaletteKind::ModelScopes);
    assert!(
        palette
            .subtitle
            .as_deref()
            .is_some_and(|subtitle| subtitle.contains("catalog bundled")),
        "{:?}",
        palette.subtitle
    );
    assert_eq!(palette.selected, 0, "All models is the default selection");
    assert_eq!(palette.items[0].value, "");
    assert!(!palette.items[0].header);
    assert!(
        palette
            .items
            .first()
            .is_some_and(|item| item.label.contains("All models")),
        "{:?}",
        palette.items.first()
    );
    let header = palette
        .items
        .iter()
        .position(|item| item.header)
        .expect("Not configured header");
    assert_eq!(palette.items[header].label, "Not configured");
    let deepseek_index = palette
        .items
        .iter()
        .position(|item| item.value == "deepseek")
        .expect("deepseek provider row");
    assert_eq!(deepseek_index, header + 1);
    let deepseek = &palette.items[deepseek_index];
    assert!(deepseek.label.starts_with("○ "), "{}", deepseek.label);
    assert!(deepseek.detail.contains("2 models"), "{}", deepseek.detail);
    assert!(deepseek.detail.contains("current"), "{}", deepseek.detail);

    app.move_palette(1);
    assert_eq!(app.palette.as_ref().unwrap().selected, deepseek_index);
    app.move_palette(1);
    assert_eq!(app.palette.as_ref().unwrap().selected, 0);

    app.select_palette();
    assert!(
        last_notice_text(&app)
            .unwrap_or_default()
            .contains("authenticated providers"),
        "{:?}",
        last_notice_text(&app)
    );
    assert!(app.palette.is_none());

    app.run_command("/models");
    app.move_palette(1);
    app.select_palette();
    let palette = app.palette.as_ref().expect("deepseek models palette");
    assert_eq!(palette.kind, PaletteKind::Models);
    assert!(
        palette.subtitle.as_deref().is_some_and(
            |subtitle| subtitle.contains("DeepSeek") && subtitle.contains("catalog bundled")
        ),
        "{:?}",
        palette.subtitle
    );
    assert!(palette.items.iter().any(|item| matches!(
        parse_model_choice(&item.value),
        Some(("deepseek", "deepseek-flash"))
    )));

    app.on_input(Event::Key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)));
    assert_eq!(
        app.palette.as_ref().map(|palette| palette.kind),
        Some(PaletteKind::ModelScopes)
    );
    assert_eq!(app.palette.as_ref().unwrap().selected, deepseek_index);
    app.on_input(Event::Key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)));
    assert!(app.palette.is_none());
}

#[tokio::test]
async fn doctor_and_cache_commands_report_diagnostics() {
    let mut app = auth_test_app(Some(deepseek_test_auth()));
    app.provider = "deepseek".to_string();
    app.model = "deepseek-flash".to_string();
    app.session_usage = Usage {
        input: 1000,
        output: 100,
        cache_read: 400,
        cache_write: 0,
        cost_usd: None,
    };
    app.usage = Usage {
        input: 500,
        output: 50,
        cache_read: 200,
        cache_write: 0,
        cost_usd: None,
    };
    app.run_command("/doctor");
    let doctor = last_notice_text(&app).expect("doctor output");
    assert!(doctor.contains("doctor · tcode"), "{doctor}");
    assert!(doctor.contains("provider: deepseek"), "{doctor}");
    assert!(
        doctor.contains("base url: http://127.0.0.1:1/v1"),
        "{doctor}"
    );
    assert!(
        doctor.contains("tool output budget: 12000 tokens"),
        "{doctor}"
    );
    assert!(doctor.contains("subagents: enabled"), "{doctor}");
    assert!(doctor.contains("sandbox: none"), "{doctor}");
    assert!(doctor.contains("session: in-memory"), "{doctor}");
    assert!(doctor.contains("auth:"), "{doctor}");
    assert!(
        !doctor.contains("sk-"),
        "doctor must not leak keys: {doctor}"
    );

    app.run_command("/cache");
    assert!(app.usage_modal.is_some());
    let cache = modal_text(&app.usage_modal_lines(78));
    assert!(cache.contains("cache · session"), "{cache}");
    assert!(cache.contains("40% hit"), "{cache}");
    assert!(cache.contains("uncached input: 600"), "{cache}");
    assert!(
        cache.contains("last turn: 200 cached of 500 input (40% hit)"),
        "{cache}"
    );
    assert!(cache.contains("provider-managed prefix cache"), "{cache}");
    app.usage_modal = None;
}

#[tokio::test]
async fn cache_diagnostics_show_compaction_drift_and_savings() {
    let mut app = offline_test_app().await;
    app.provider = "deepseek".to_string();
    app.model = "deepseek-flash".to_string();
    app.turn = 1;
    app.on_event(AgentEvent::RequestPrefix {
        fingerprint: "fp1".to_string(),
        model: "deepseek-flash".to_string(),
        system_bytes: 10,
        tools_bytes: 20,
        tools: 2,
        messages: 10,
    });
    app.on_event(AgentEvent::Usage(Usage {
        input: 1_000_000,
        output: 1_000,
        cache_read: 500_000,
        cache_write: 0,
        cost_usd: None,
    }));
    app.turn = 2;
    app.on_event(AgentEvent::CompactionStarted {
        reason: "threshold".to_string(),
    });
    app.on_event(AgentEvent::Usage(Usage {
        input: 200_000,
        output: 4_000,
        cache_read: 190_000,
        cache_write: 0,
        cost_usd: None,
    }));
    app.on_event(AgentEvent::CompactionFinished {
        before: 900_000,
        after: 50_000,
    });
    app.on_event(AgentEvent::RequestPrefix {
        fingerprint: "fp1".to_string(),
        model: "deepseek-flash".to_string(),
        system_bytes: 10,
        tools_bytes: 20,
        tools: 2,
        messages: 4,
    });
    app.on_event(AgentEvent::Usage(Usage {
        input: 40_000,
        output: 500,
        cache_read: 0,
        cache_write: 0,
        cost_usd: None,
    }));
    app.run_command("/cache");
    let cache = modal_text(&app.usage_modal_lines(120));
    assert!(cache.contains("compaction · hit"), "{cache}");
    assert!(cache.contains("compaction rewrote history"), "{cache}");
    assert!(cache.contains("messages 10 → 4"), "{cache}");
    assert!(cache.contains("prefix drift: changed"), "{cache}");
    assert!(cache.contains("saved: $"), "{cache}");
    assert!(cache.contains("saved $"), "{cache}");
    assert_eq!(app.cache_events.len(), 3, "compaction event stays distinct");
    app.usage_modal = None;
}

#[tokio::test]
async fn thinking_commands_work_without_catalog_variants() {
    let mut app = auth_test_app(None);
    app.catalog_snapshot = Arc::new(tcode_core::bundled_snapshot());
    app.provider = "custom".to_string();
    app.model = "custom-model".to_string();
    app.variant = None;

    app.run_command("/thinking off");
    assert_eq!(app.variant.as_deref(), Some("off"));
    app.run_command("/thinking on");
    assert_eq!(app.variant, None);

    app.provider = "deepseek".to_string();
    app.model = "deepseek-flash".to_string();
    app.run_command("/thinking off");
    assert_eq!(app.variant.as_deref(), Some("off"));
    app.run_command("/thinking on");
    assert_eq!(app.variant.as_deref(), Some("high"));
}

#[tokio::test]
async fn session_restore_and_catalog_clear_do_not_persist_selection() {
    let path = temp_config_file("restore");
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

    app.begin_session_change(None, None, Some("low".to_string()));
    assert_eq!(app.variant.as_deref(), Some("low"));
    let text = std::fs::read_to_string(&path).unwrap();
    assert!(text.contains("variant = \"high\""), "{text}");

    app.apply_variant(Some("high".to_string()));
    app.provider = "deepseek".to_string();
    app.model = "deepseek-retired".to_string();
    let mut snapshot = tcode_core::CatalogSnapshot::default();
    snapshot.meta.source = "models.dev".to_string();
    snapshot.models = vec![palette_model("deepseek", "deepseek-flash", "Flash")];
    app.on_catalog_outcome(CatalogOutcome::Refreshed {
        report: CatalogRefreshReport {
            snapshot,
            outcome: CatalogRefreshOutcome::Updated,
            errors: Vec::new(),
        },
        reason: CatalogRefreshReason::Startup,
    });
    assert_eq!(app.variant, None);
    let text = std::fs::read_to_string(&path).unwrap();
    assert!(text.contains("variant = \"high\""), "{text}");

    let _ = std::fs::remove_dir_all(path.parent().unwrap());
}

#[tokio::test]
async fn usage_shows_go_limits_only_for_go_models() {
    let mut app = auth_test_app(None);
    app.provider = "opencode".to_string();
    app.model = "kimi-k3".to_string();
    app.open_usage_modal();
    assert!(!app.plan_usage_requested);
    assert!(!app.usage_report_text().contains("OpenCode Go"));

    app.model = "go/kimi-k3".to_string();
    app.open_usage_modal();
    assert!(app.plan_usage_requested);
    assert!(app.usage_report_text().contains("limits: loading"));
    app.on_plan_usage(Ok(vec![("weekly limit", "40% used".to_string())]));
    let text = modal_text(&app.usage_modal_lines(78));
    assert!(text.contains("weekly limit"), "{text}");
    assert!(text.contains("40% used"), "{text}");
    app.on_plan_usage(Err("HTTP 403: subscription required".to_string()));
    assert!(app
        .usage_report_text()
        .contains("unavailable (HTTP 403: subscription required)"));
}
