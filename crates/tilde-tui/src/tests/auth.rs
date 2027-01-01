//! TUI tests: auth.

use super::*;

#[test]
fn auth_picker_lists_authenticated_providers_first() {
    let statuses = vec![
        test_provider_status("openai", false, None),
        test_provider_status("deepseek", false, Some("sk-deepseek-secret-1234")),
        test_provider_status("openrouter", true, None),
    ];
    let rows = auth_pick_rows(&statuses, "deepseek");
    assert!(matches!(
        rows.first(),
        Some(AuthPickRow::Header("Authenticated"))
    ));
    let headers: Vec<&str> = rows
        .iter()
        .filter_map(|row| match row {
            AuthPickRow::Header(header) => Some(*header),
            AuthPickRow::Provider { .. } => None,
        })
        .collect();
    assert_eq!(headers, ["Authenticated", "Not configured"]);
    let providers: Vec<&str> = rows
        .iter()
        .filter_map(|row| match row {
            AuthPickRow::Provider { spec, .. } => Some(spec.id),
            AuthPickRow::Header(_) => None,
        })
        .collect();
    assert_eq!(providers, ["deepseek", "openrouter", "openai"]);
    let detail = rows
        .iter()
        .find_map(|row| match row {
            AuthPickRow::Provider { spec, detail, .. } if spec.id == "deepseek" => {
                Some(detail.clone())
            }
            _ => None,
        })
        .unwrap();
    assert!(detail.contains("current"), "{detail}");
    assert!(!detail.contains("sk-deepseek-secret-1234"), "{detail}");
    assert!(detail.contains("••••1234"), "{detail}");

    let selected = auth_pick_select(&rows, Some("deepseek"));
    let mut picker = AuthPicker { rows, selected };
    assert_eq!(auth_pick_selected_spec(&picker).unwrap().id, "deepseek");
    auth_pick_move(&mut picker, 1);
    assert_eq!(auth_pick_selected_spec(&picker).unwrap().id, "openrouter");
    auth_pick_move(&mut picker, 1);
    assert_eq!(auth_pick_selected_spec(&picker).unwrap().id, "openai");
    auth_pick_move(&mut picker, 1);
    assert_eq!(auth_pick_selected_spec(&picker).unwrap().id, "deepseek");
}

#[test]
fn auth_key_modal_renders_masked_key_and_url() {
    use ratatui::backend::TestBackend;
    let modal = AuthModal::Key(AuthKeyPrompt {
        provider: auth_spec("deepseek").unwrap(),
        key: "sk-secret-123456".to_string(),
        error: None,
        verifying: false,
        submitted: false,
        no_verify: false,
        return_to: AuthReturn::Close,
    });
    let backend = TestBackend::new(80, 8);
    let mut terminal = Terminal::new(backend).unwrap();
    terminal
        .draw(|frame| render_auth_modal(frame, Rect::new(0, 0, 80, 8), &modal, "⠋"))
        .unwrap();
    let buffer = terminal.backend().buffer();
    let screen: String = buffer
        .content
        .chunks(buffer.area.width as usize)
        .map(|row| row.iter().map(|cell| cell.symbol()).collect::<String>())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        screen.contains("platform.deepseek.com/api_keys"),
        "{screen}"
    );
    assert!(screen.contains("••••"), "{screen}");
    assert!(!screen.contains("sk-secret-123456"), "{screen}");
}

#[tokio::test]
async fn auth_modal_accepts_masked_key_and_builds_request() {
    let mut app = auth_test_app(Some(deepseek_test_auth()));
    app.run_command("/auth login deepseek --no-browser --no-verify");
    assert!(matches!(app.auth_modal, Some(AuthModal::Key(_))));
    for ch in "sk-secret-123456".chars() {
        app.on_input(Event::Key(KeyEvent::new(
            KeyCode::Char(ch),
            KeyModifiers::NONE,
        )));
    }
    assert!(app.input.is_empty(), "secret must not reach composer input");
    match &app.auth_modal {
        Some(AuthModal::Key(prompt)) => {
            assert_eq!(prompt.key, "sk-secret-123456");
            assert!(!prompt.verifying);
        }
        _ => panic!("expected key modal"),
    }
    app.on_input(Event::Key(KeyEvent::new(
        KeyCode::Backspace,
        KeyModifiers::NONE,
    )));
    match &app.auth_modal {
        Some(AuthModal::Key(prompt)) => assert_eq!(prompt.key, "sk-secret-12345"),
        _ => panic!("expected key modal"),
    }
    app.on_input(Event::Key(KeyEvent::new(
        KeyCode::Enter,
        KeyModifiers::NONE,
    )));
    let request = app.take_auth_request().expect("auth request");
    assert_eq!(request.provider, "deepseek");
    assert_eq!(request.key, "sk-secret-12345");
    assert!(!request.verify);
    assert!(request.apply_to_current);
    assert!(app.take_auth_request().is_none());
    assert!(app.auth_verifying());

    app.on_auth_outcome(AuthOutcome::Rejected {
        provider: "deepseek",
        status: 401,
        message: "invalid key".to_string(),
    });
    match &app.auth_modal {
        Some(AuthModal::Key(prompt)) => {
            assert!(!prompt.verifying);
            assert!(prompt.error.as_deref().unwrap_or("").contains("401"));
        }
        _ => panic!("modal should stay open after rejection"),
    }
    app.on_input(Event::Key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)));
    assert!(app.auth_modal.is_none());
}

#[tokio::test]
async fn auth_saved_outcome_closes_modal_and_reports_masked_key() {
    let mut app = auth_test_app(Some(deepseek_test_auth()));
    app.run_command("/auth login deepseek --no-browser --no-verify");
    for ch in "sk-secret-123456".chars() {
        app.on_input(Event::Key(KeyEvent::new(
            KeyCode::Char(ch),
            KeyModifiers::NONE,
        )));
    }
    app.on_input(Event::Key(KeyEvent::new(
        KeyCode::Enter,
        KeyModifiers::NONE,
    )));
    let _ = app.take_auth_request().unwrap();
    app.on_auth_outcome(AuthOutcome::Saved {
        provider: "deepseek",
        display_name: "DeepSeek",
        masked: mask_key("sk-secret-123456"),
        path: PathBuf::from("/tmp/auth.json"),
        backend: "file".to_string(),
        warning: None,
        applied: true,
        api_key: "sk-secret-123456".to_string(),
    });
    assert!(app.auth_modal.is_none());
    let notices: Vec<&str> = app
        .pending
        .iter()
        .filter_map(|cell| match cell {
            TranscriptCell::Notice { text, .. } => Some(text.as_str()),
            _ => None,
        })
        .collect();
    let joined = notices.join("\n");
    assert!(joined.contains("Saved DeepSeek key"), "{joined}");
    assert!(joined.contains("••••3456"), "{joined}");
    assert!(!joined.contains("sk-secret-123456"), "{joined}");
    assert!(joined.contains("next turn uses it"), "{joined}");
}

#[tokio::test]
async fn auth_login_without_provider_uses_current_provider_and_escape_cancels() {
    let mut app = auth_test_app(Some(deepseek_test_auth()));
    app.run_command("/auth login --no-browser");
    match &app.auth_modal {
        Some(AuthModal::Key(prompt)) => {
            assert_eq!(prompt.provider.id, "deepseek");
            assert_eq!(prompt.return_to, AuthReturn::Close);
        }
        _ => panic!("expected key modal"),
    }
    app.on_input(Event::Key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)));
    assert!(app.auth_modal.is_none());
}

#[tokio::test]
async fn auth_login_saves_key_and_hot_swaps_the_session_provider() {
    use std::io::{Read, Write};
    use std::net::TcpListener;

    let stamp = SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!("tilde-tui-auth-{}-{stamp}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let auth_path = dir.join("auth.json");

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let server = std::thread::spawn(move || {
        let (mut socket, _) = listener.accept().unwrap();
        let mut buffer = [0u8; 8192];
        let read = socket.read(&mut buffer).unwrap_or(0);
        let request = String::from_utf8_lossy(&buffer[..read]).to_string();
        let body = "{\"error\":\"stop\"}";
        let response = format!(
            "HTTP/1.1 400 Bad Request\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        let _ = socket.write_all(response.as_bytes());
        let _ = socket.flush();
        request
    });

    let slot = ProviderSlot::new(Arc::new(tilde_providers::MockProvider::new("ok")));
    let request = AuthRequest {
        provider: "deepseek",
        key: "sk-new-session-secret-9876".to_string(),
        base_url: format!("http://{address}/v1"),
        verify: false,
        apply_to_current: true,
        slot: Some(slot.clone()),
        store_mode: AuthStoreMode::File,
    };
    let outcome = process_auth_request_at(request, Some(&auth_path)).await;
    match outcome {
        AuthOutcome::Saved {
            provider,
            masked,
            applied,
            warning,
            ..
        } => {
            assert_eq!(provider, "deepseek");
            assert_eq!(masked, "••••9876");
            assert!(applied);
            assert!(warning.is_none(), "{warning:?}");
        }
        _ => panic!("expected saved outcome"),
    }
    let saved = CredentialStore::load(&auth_path).unwrap();
    assert_eq!(
        saved.get_api_key("deepseek").as_deref(),
        Some("sk-new-session-secret-9876")
    );

    let stream = slot
        .current()
        .stream(
            tilde_core::CompletionRequest {
                model: "deepseek-flash".to_string(),
                ..Default::default()
            },
            CancellationToken::new(),
        )
        .await;
    assert!(
        matches!(
            stream,
            Err(tilde_core::ProviderError::Status { status: 400, .. })
        ),
        "swapped provider should reach the mock server"
    );
    let captured = server.join().unwrap();
    assert!(
        captured
            .to_lowercase()
            .contains("authorization: bearer sk-new-session-secret-9876"),
        "{captured}"
    );
    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test]
async fn cancelling_inline_model_auth_returns_to_scope_picker() {
    let mut app = auth_test_app(Some(deepseek_test_auth()));
    app.provider = "deepseek".to_string();
    app.model = "deepseek-flash".to_string();
    app.palette = Some(unauthenticated_scope_palette(
        "deepseek",
        PaletteItem {
            label: "○ DeepSeek".to_string(),
            detail: "deepseek · 2 models · current · Enter to connect".to_string(),
            value: "deepseek".to_string(),
            header: false,
        },
    ));

    app.select_palette();
    assert!(matches!(app.auth_modal, Some(AuthModal::Key(_))));
    app.on_input(Event::Key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)));
    assert!(app.auth_modal.is_none());
    let palette = app.palette.as_ref().expect("scope palette restored");
    assert_eq!(palette.kind, PaletteKind::ModelScopes);
    assert_eq!(palette.items[palette.selected].value, "deepseek");
}

#[tokio::test]
async fn saving_openrouter_key_enables_catalog_refresh() {
    let mut app = auth_test_app(None);
    app.catalog = Some(CatalogOptions {
        openrouter_base_url: None,
        offline: false,
        cache_path: std::env::temp_dir().join("tilde-test-catalog-unused.json"),
        ..CatalogOptions::default()
    });
    app.on_auth_outcome(AuthOutcome::Saved {
        provider: "openrouter",
        display_name: "OpenRouter",
        masked: "••••1234".to_string(),
        path: PathBuf::from("/tmp/auth.json"),
        backend: "file".to_string(),
        warning: None,
        applied: false,
        api_key: "sk-or-test".to_string(),
    });
    let catalog = app.catalog.as_ref().expect("catalog");
    assert_eq!(
        catalog.openrouter_base_url.as_deref(),
        Some("https://openrouter.ai/api/v1")
    );
    assert_eq!(
        app.take_catalog_refresh_request(),
        Some(CatalogRefreshReason::AuthSaved)
    );
}

#[tokio::test]
async fn saving_fireworks_key_enables_authenticated_catalog_refresh() {
    let mut app = auth_test_app(None);
    app.catalog = Some(CatalogOptions {
        offline: false,
        cache_path: std::env::temp_dir().join("tilde-test-catalog-unused.json"),
        ..CatalogOptions::default()
    });
    app.on_auth_outcome(AuthOutcome::Saved {
        provider: "fireworks",
        display_name: "Fireworks",
        masked: "••••1234".to_string(),
        path: PathBuf::from("/tmp/auth.json"),
        backend: "file".to_string(),
        warning: None,
        applied: false,
        api_key: "fw_secret_1234".to_string(),
    });
    let catalog = app.catalog.as_ref().expect("catalog");
    let fireworks = catalog
        .fireworks
        .as_ref()
        .expect("fireworks catalog config");
    assert_eq!(fireworks.base_url, "https://api.fireworks.ai");
    assert_eq!(fireworks.api_key, "fw_secret_1234");
    assert!(!format!("{catalog:?}").contains("fw_secret_1234"));
    assert_eq!(
        app.take_catalog_refresh_request(),
        Some(CatalogRefreshReason::AuthSaved)
    );
}

#[tokio::test]
async fn saving_gateway_key_enables_catalog_refresh() {
    type BaseUrl = fn(&CatalogOptions) -> Option<&str>;
    let cases: [(&'static str, &'static str, BaseUrl, &str); 3] = [
        (
            "opengateway",
            "OpenGateway",
            |catalog| catalog.opengateway_base_url.as_deref(),
            "https://apis.opengateway.ai/v1",
        ),
        (
            "flyrouter",
            "FlyRouter",
            |catalog| catalog.flyrouter_base_url.as_deref(),
            "https://api.flyrouter.ai/v1",
        ),
        (
            "opencode",
            "OpenCode",
            |catalog| catalog.opencode_base_url.as_deref(),
            "https://opencode.ai/inference",
        ),
    ];
    for (provider, display_name, base_url, expected) in cases {
        let mut app = auth_test_app(None);
        app.catalog = Some(CatalogOptions {
            offline: false,
            cache_path: std::env::temp_dir().join("tilde-test-catalog-unused.json"),
            ..CatalogOptions::default()
        });
        app.on_auth_outcome(AuthOutcome::Saved {
            provider,
            display_name,
            masked: "••••1234".to_string(),
            path: PathBuf::from("/tmp/auth.json"),
            backend: "file".to_string(),
            warning: None,
            applied: false,
            api_key: "sk-gateway-test".to_string(),
        });
        let catalog = app.catalog.as_ref().expect("catalog");
        assert_eq!(base_url(catalog), Some(expected));
        assert_eq!(
            app.take_catalog_refresh_request(),
            Some(CatalogRefreshReason::AuthSaved)
        );
    }
}

#[tokio::test]
async fn auth_status_cache_serves_repeated_queries_and_invalidates_on_save() {
    let mut app = auth_test_app(Some(deepseek_test_auth()));
    let first = app.provider_statuses_cached().expect("statuses");
    assert!(!first.is_empty());
    assert!(app.auth_statuses_cache.is_some());
    // A second read reuses the cached vector instead of probing the store.
    let second = app.provider_statuses_cached().expect("statuses");
    assert_eq!(first.len(), second.len());
    app.on_auth_outcome(AuthOutcome::Saved {
        provider: "deepseek",
        display_name: "DeepSeek",
        masked: "••••1234".to_string(),
        path: PathBuf::from("/tmp/auth.json"),
        backend: "file".to_string(),
        warning: None,
        applied: false,
        api_key: "sk-saved-test-key".to_string(),
    });
    assert!(
        app.auth_statuses_cache.is_none(),
        "saving a credential must drop the cached statuses"
    );
}
