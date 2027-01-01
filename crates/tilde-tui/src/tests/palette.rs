//! TUI tests: palette.

use super::*;

#[test]
fn file_items_rank_prefixes_then_substrings() {
    let files = ["src/lib.rs", "src/main.rs", "README.md", "tests/mod.rs"]
        .into_iter()
        .map(String::from)
        .collect::<Vec<_>>();
    let readme = file_items(&files, "read");
    assert_eq!(readme[0].value, "README.md");
    let main = file_items(&files, "main");
    assert_eq!(main[0].value, "src/main.rs");
    assert!(file_items(&files, "mod")
        .iter()
        .any(|item| item.value == "tests/mod.rs"));
    assert!(file_items(&files, "missing").is_empty());
}

#[test]
fn command_palette_filters_and_keeps_models_single() {
    let all = App::command_items("/");
    let headers: Vec<&str> = all
        .iter()
        .filter(|item| item.header)
        .map(|item| item.label.as_str())
        .collect();
    assert_eq!(
        headers,
        ["Session", "Model & auth", "Tools", "Diagnostics", "Help"]
    );
    let labels: Vec<&str> = all
        .iter()
        .filter(|item| !item.header)
        .map(|item| item.label.as_str())
        .collect();
    assert_eq!(
        labels,
        [
            "/new",
            "/resume",
            "/undo",
            "/retry",
            "/fork",
            "/btw",
            "/rename",
            "/compact",
            "/queue",
            "/export",
            "/copy",
            "/init",
            "/goal",
            "/models",
            "/variant",
            "/thinking",
            "/notify",
            "/mode",
            "/plan",
            "/auth",
            "/diff",
            "/review",
            "/search",
            "/mcp",
            "/skills",
            "/commands",
            "/bg",
            "/jobs",
            "/loop",
            "/todos",
            "/tasks",
            "/theme",
            "/settings",
            "/usage",
            "/context",
            "/doctor",
            "/update",
            "/help",
            "/keys"
        ]
    );
    let filtered = App::command_items("/us");
    assert_eq!(filtered.len(), 1);
    assert_eq!(filtered[0].label, "/usage");
    assert_eq!(App::command_items("/settings")[0].label, "/settings");
    assert_eq!(App::command_items("/mode")[0].label, "/mode");
    assert_eq!(App::command_items("/models")[0].label, "/models");
    assert_eq!(App::command_items("/variant")[0].label, "/variant");
    assert!(App::command_items("/model")
        .iter()
        .all(|item| item.label != "/model"));
    assert!(App::command_items("/token")
        .iter()
        .any(|item| item.label == "/usage"));
}

#[test]
fn command_completion_follows_the_selected_row() {
    let mut palette = Palette::new(
        PaletteKind::Commands,
        "Commands",
        App::command_items("/co"),
        0,
    );
    assert_eq!(
        command_completion("/co", &palette).unwrap().label,
        "/commands"
    );
    assert_eq!(command_completion_suffix("/co", &palette), Some("mmands"));
    palette.selected = 1;
    assert_eq!(
        command_completion("/co", &palette).unwrap().label,
        "/compact"
    );
    palette.selected = 2;
    assert_eq!(
        command_completion("/co", &palette).unwrap().label,
        "/context"
    );
    palette.selected = 3;
    assert_eq!(command_completion("/co", &palette).unwrap().label, "/copy");
    assert_eq!(command_completion_suffix("/CO", &palette), Some("py"));
    palette.selected = 0;
    assert!(command_completion_suffix("/copy", &palette).is_none());
    assert!(command_completion_suffix("/co ", &palette).is_none());
}

#[test]
fn command_items_complete_subcommands_and_skip_hidden() {
    let items = App::command_items("/plan ");
    assert_eq!(
        items
            .iter()
            .map(|item| item.label.as_str())
            .collect::<Vec<_>>(),
        ["approve", "discard", "off", "review"]
    );
    assert_eq!(items[0].value, "/plan approve");
    let items = App::command_items("/jobs k");
    assert_eq!(items.len(), 1);
    assert_eq!(items[0].label, "kill");
    assert_eq!(items[0].value, "/jobs kill ");
    let items = App::command_items("/auth u");
    assert_eq!(items.len(), 1);
    assert_eq!(items[0].label, "use");
    assert_eq!(items[0].value, "/auth use ");
    assert!(App::command_items("/rename title").is_empty());
    assert!(App::command_items("/tree")
        .iter()
        .any(|item| item.label == "/tree"));
    assert!(App::command_items("/cache")
        .iter()
        .any(|item| item.label == "/cache"));
    assert_eq!(App::command_items("/cache ")[0].label, "clear");
    let palette = Palette::new(
        PaletteKind::Commands,
        "Commands",
        App::command_items("/plan ap"),
        0,
    );
    assert_eq!(
        command_completion_suffix("/plan ap", &palette),
        Some("prove")
    );
}

#[tokio::test]
async fn command_palette_opens_on_subcommands_and_inserts_arg_commands() {
    let mut app = auth_test_app(None);
    app.input = "/".to_string();
    app.cursor = app.input.len();
    app.update_palette();
    let palette = app.palette.as_ref().expect("command palette");
    assert!(palette.items[0].header);
    assert_eq!(palette.selected, 1);
    assert_eq!(palette.items[1].label, "/new");

    app.input = "/thinking sh".to_string();
    app.cursor = app.input.len();
    app.update_palette();
    let palette = app.palette.as_ref().expect("subcommand palette");
    assert_eq!(palette.items.len(), 1);
    assert_eq!(palette.items[0].label, "show");
    app.select_palette();
    assert!(app.palette.is_none());
    assert!(app.input.is_empty());
    assert!(app.show_reasoning);

    app.input = "/jobs k".to_string();
    app.cursor = app.input.len();
    app.update_palette();
    app.select_palette();
    assert_eq!(app.input, "/jobs kill ");
    assert!(app.palette.is_none());
}

#[test]
fn help_lists_commands_grouped_by_category() {
    let help = local_command("/help").unwrap();
    assert!(help.contains("Session\n"), "{help}");
    assert!(help.contains("Model & auth\n"), "{help}");
    assert!(help.contains("Tools\n"), "{help}");
    assert!(help.contains("Diagnostics\n"), "{help}");
    assert!(help.contains("Help\n"), "{help}");
    assert!(help.contains("Show session token"), "{help}");
    assert!(help.contains("/tree"), "{help}");
    assert!(help.contains("key bindings: /keys"), "{help}");
}

#[test]
fn completion_ignores_non_command_palettes() {
    let palette = Palette::new(
        PaletteKind::Files,
        "Files",
        vec![PaletteItem {
            label: "/compact".to_string(),
            detail: "file".to_string(),
            value: "/compact".to_string(),
            header: false,
        }],
        0,
    );
    assert!(command_completion("/co", &palette).is_none());
    assert!(command_completion_suffix("/co", &palette).is_none());
}

#[test]
fn session_palette_lists_other_sessions_in_the_same_folder() {
    let dir = std::env::temp_dir().join(format!(
        "tilde-sessions-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let current = dir.join("current.jsonl");
    std::fs::write(&current, "").unwrap();
    {
        let (mut other, _) = tilde_core::Session::open(dir.join("other.jsonl")).unwrap();
        other.append(&Message::user("other topic")).unwrap();
    }
    let (empty, _) = tilde_core::Session::open(dir.join("session-empty.jsonl")).unwrap();
    drop(empty);
    std::fs::write(dir.join("ignore.txt"), "").unwrap();
    let mut palette = Palette::new(
        PaletteKind::Sessions,
        "Sessions",
        session_palette_items(Some(current.to_str().unwrap())),
        0,
    );
    assert_eq!(palette.items.len(), 1);
    assert!(palette.items[0].label.is_empty());
    palette.load_visible_items(0, 1);
    assert_eq!(palette.items[0].label, "other topic");
    assert!(!palette.items[0].detail.contains(&dir.display().to_string()));
    assert_eq!(
        palette.items[0].value,
        dir.join("other.jsonl").display().to_string()
    );
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn session_palette_lists_more_than_fifty_sessions() {
    let dir = std::env::temp_dir().join(format!(
        "tilde-sessions-many-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let current = dir.join("current.jsonl");
    std::fs::write(&current, "").unwrap();
    for index in 0..60 {
        let (mut session, _) =
            tilde_core::Session::open(dir.join(format!("session-{index:02}.jsonl"))).unwrap();
        session
            .append(&Message::user(format!("topic {index:02}")))
            .unwrap();
    }
    let mut palette = Palette::new(
        PaletteKind::Sessions,
        "Sessions",
        session_palette_items(Some(current.to_str().unwrap())),
        0,
    );
    assert_eq!(palette.items.len(), 60);
    palette.load_visible_items(0, palette.items.len());
    assert!(palette.items.iter().any(|item| item.label == "topic 00"));
    assert!(palette.items.iter().any(|item| item.label == "topic 59"));
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn session_palette_loads_only_visible_labels() {
    let dir = std::env::temp_dir().join(format!(
        "tilde-sessions-lazy-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let current = dir.join("current.jsonl");
    std::fs::write(&current, "").unwrap();
    for index in 0..5 {
        let (mut session, _) =
            tilde_core::Session::open(dir.join(format!("lazy-{index}.jsonl"))).unwrap();
        session
            .append(&Message::user(format!("lazy topic {index}")))
            .unwrap();
    }
    let mut palette = Palette::new(
        PaletteKind::Sessions,
        "Sessions",
        session_palette_items(Some(current.to_str().unwrap())),
        4,
    );
    assert_eq!(palette.items.len(), 5);
    assert!(palette.items.iter().all(|item| item.label.is_empty()));
    palette_screen(&mut palette, 40, 3);
    assert!(palette.items[4].label.starts_with("lazy topic"));
    assert!(palette.items[..4].iter().all(|item| item.label.is_empty()));
    palette.load_visible_items(0, 4);
    assert!(palette.items.iter().all(|item| !item.label.is_empty()));
    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test]
async fn session_palette_filters_by_title_and_restores_list() {
    let dir = test_session_dir("filter");
    let current = dir.join("current.jsonl");
    std::fs::write(&current, "").unwrap();
    for (name, topic) in [
        ("alpha.jsonl", "alpha launch notes"),
        ("beta.jsonl", "beta release plan"),
        ("gamma.jsonl", "gamma bug triage"),
    ] {
        let (mut session, _) = tilde_core::Session::open(dir.join(name)).unwrap();
        session.append(&Message::user(topic)).unwrap();
        session.sync().unwrap();
    }
    let mut app = offline_test_app().await;
    app.palette = Some(Palette::new(
        PaletteKind::Sessions,
        "Sessions",
        session_palette_items(Some(current.to_str().unwrap())),
        0,
    ));
    let press = |app: &mut App, code| {
        app.on_input(Event::Key(KeyEvent::new(code, KeyModifiers::NONE)));
    };
    for ch in "beta".chars() {
        press(&mut app, KeyCode::Char(ch));
    }
    while app.advance_session_filter() {}
    let palette = app.palette.as_ref().unwrap();
    assert!(palette.session_filter.as_ref().unwrap().done);
    assert_eq!(palette.items.len(), 1);
    assert!(palette.items[0].label.contains("beta release plan"));
    for _ in 0..4 {
        press(&mut app, KeyCode::Backspace);
    }
    let palette = app.palette.as_ref().unwrap();
    assert!(palette.session_filter.is_none());
    assert_eq!(palette.items.len(), 3);

    for ch in "zzz".chars() {
        press(&mut app, KeyCode::Char(ch));
    }
    while app.advance_session_filter() {}
    assert!(app.palette.as_ref().unwrap().items.is_empty());
    press(&mut app, KeyCode::Enter);
    assert!(
        app.palette.is_some(),
        "Enter with no matches closed palette"
    );
    press(&mut app, KeyCode::Esc);
    assert!(app.palette.is_none());
    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test]
async fn session_palette_shows_metadata_without_preview_pane() {
    let dir = test_session_dir("preview");
    let current = dir.join("current.jsonl");
    std::fs::write(&current, "").unwrap();
    let target = dir.join("target.jsonl");
    {
        let (mut session, _) = tilde_core::Session::open(&target).unwrap();
        session.append(&Message::user("q1")).unwrap();
        session
            .append(&Message::assistant(
                "a1",
                Usage::default(),
                StopReason::Stop,
            ))
            .unwrap();
        session.append(&Message::user("q2")).unwrap();
        session
            .append(&Message::assistant(
                "a2",
                Usage::default(),
                StopReason::Stop,
            ))
            .unwrap();
        session.set_title("preview topic").unwrap();
        session.sync().unwrap();
    }
    let mut palette = Palette::new(
        PaletteKind::Sessions,
        "Sessions",
        session_palette_items(Some(current.to_str().unwrap())),
        0,
    );
    let screen = palette_screen(&mut palette, 100, 12);
    assert!(screen.contains("preview topic"), "{screen}");
    assert!(screen.contains("4 msgs"), "{screen}");
    assert!(!screen.contains("preview ·"), "{screen}");
    assert!(!screen.contains("user: q1"), "{screen}");
    assert!(!screen.contains("assistant: a1"), "{screen}");
    assert!(!screen.contains("assistant: a2"), "{screen}");
    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test]
async fn session_palette_delete_requires_second_press() {
    let dir = test_session_dir("delete");
    let current = dir.join("current.jsonl");
    std::fs::write(&current, "").unwrap();
    let target = dir.join("doomed.jsonl");
    {
        let (mut session, _) = tilde_core::Session::open(&target).unwrap();
        session.append(&Message::user("delete me")).unwrap();
        session.sync().unwrap();
    }
    let mut app = offline_test_app().await;
    app.palette = Some(Palette::new(
        PaletteKind::Sessions,
        "Sessions",
        session_palette_items(Some(current.to_str().unwrap())),
        0,
    ));
    let press = |app: &mut App, code| {
        app.on_input(Event::Key(KeyEvent::new(code, KeyModifiers::NONE)));
    };
    press(&mut app, KeyCode::Delete);
    assert!(target.exists());
    assert!(app.palette.as_ref().unwrap().delete_armed.is_some());
    let mut palette = app.palette.clone().unwrap();
    let screen = palette_screen(&mut palette, 100, 12);
    assert!(screen.contains("Delete again to remove"), "{screen}");
    press(&mut app, KeyCode::Delete);
    assert!(!target.exists());
    assert!(app.palette.is_none());
    assert_eq!(
        app.toast.as_ref().map(|toast| toast.text.as_str()),
        Some("session deleted")
    );
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn palette_scrolls_to_keep_the_selected_item_visible() {
    let items: Vec<PaletteItem> = (0..12)
        .map(|index| PaletteItem {
            label: format!("session {index:02}"),
            detail: "now".to_string(),
            value: format!("session-{index:02}.jsonl"),
            header: false,
        })
        .collect();
    let mut bottom = Palette::new(PaletteKind::Sessions, "Sessions", items.clone(), 11);
    let screen = palette_screen(&mut bottom, 40, 6);
    assert!(screen.contains("› session 11"), "{screen}");
    assert!(screen.contains("12/12"), "{screen}");
    assert!(screen.contains("session 08"), "{screen}");
    assert!(!screen.contains("session 07"), "{screen}");

    let mut top = Palette::new(PaletteKind::Sessions, "Sessions", bottom.items.clone(), 0);
    let screen = palette_screen(&mut top, 40, 6);
    assert!(screen.contains("› session 00"), "{screen}");
    assert!(screen.contains("1/12"), "{screen}");
    assert!(screen.contains("session 03"), "{screen}");
    assert!(!screen.contains("session 04"), "{screen}");
}

#[tokio::test]
async fn palette_page_keys_clamp_to_ends() {
    let mut app = offline_test_app().await;
    app.transcript_area = Rect::new(0, 0, 80, 12);
    app.palette = Some(Palette::new(
        PaletteKind::Sessions,
        "Sessions",
        (0..100)
            .map(|index| PaletteItem {
                label: format!("session {index}"),
                detail: String::new(),
                value: format!("session-{index}.jsonl"),
                header: false,
            })
            .collect(),
        0,
    ));
    let press = |app: &mut App, code| {
        app.on_input(Event::Key(KeyEvent::new(code, KeyModifiers::NONE)));
    };
    // 80x12 leaves 10 list rows now that the session preview pane is gone.
    press(&mut app, KeyCode::PageDown);
    assert_eq!(app.palette.as_ref().unwrap().selected, 10);
    press(&mut app, KeyCode::End);
    assert_eq!(app.palette.as_ref().unwrap().selected, 99);
    press(&mut app, KeyCode::PageDown);
    assert_eq!(app.palette.as_ref().unwrap().selected, 99);
    press(&mut app, KeyCode::Home);
    assert_eq!(app.palette.as_ref().unwrap().selected, 0);
    press(&mut app, KeyCode::PageUp);
    assert_eq!(app.palette.as_ref().unwrap().selected, 0);
}

#[tokio::test]
async fn model_picker_connects_missing_provider_inline_and_opens_models_after_save() {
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
    assert!(app.palette.is_none());
    match &app.auth_modal {
        Some(AuthModal::Key(prompt)) => {
            assert_eq!(prompt.provider.id, "deepseek");
            assert_eq!(prompt.return_to, AuthReturn::Models);
        }
        other => panic!("expected key modal, got {other:?}"),
    }

    app.on_auth_outcome(AuthOutcome::Saved {
        provider: "deepseek",
        display_name: "DeepSeek",
        masked: "••••3456".to_string(),
        path: PathBuf::from("/tmp/auth.json"),
        backend: "file".to_string(),
        warning: None,
        applied: true,
        api_key: "sk-secret-3456".to_string(),
    });
    assert!(app.auth_modal.is_none());
    let palette = app.palette.as_ref().expect("provider model list");
    assert_eq!(palette.kind, PaletteKind::Models);
    assert_eq!(palette.items.len(), 2);
    assert!(palette.items.iter().any(|item| matches!(
        parse_model_choice(&item.value),
        Some(("deepseek", "deepseek-flash"))
    )));
    assert!(
        last_notice_text(&app)
            .unwrap_or_default()
            .contains("Saved DeepSeek key"),
        "{:?}",
        last_notice_text(&app)
    );
}

#[tokio::test]
async fn command_palette_opens_during_a_run_and_holds_idle_commands() {
    let mut app = auth_test_app(None);
    app.active = true;
    for ch in "/new".chars() {
        press(&mut app, KeyCode::Char(ch));
    }
    let screen = render_screen(&mut app, 90, 24).join("\n");
    assert!(screen.contains("available when the run ends"), "{screen}");
    press(&mut app, KeyCode::Enter);
    assert_eq!(app.input, "/new", "a blocked command keeps the input");
    assert!(app.palette.is_some());

    app.input.clear();
    app.cursor = 0;
    for ch in "/tasks".chars() {
        press(&mut app, KeyCode::Char(ch));
    }
    press(&mut app, KeyCode::Enter);
    assert!(app.tasks_modal.is_some());
    assert!(app.active);
}

#[tokio::test]
async fn dimmed_commands_match_the_ones_a_run_refuses() {
    for spec in COMMANDS {
        let subcommands = spec.subcommands.iter().map(|sub| format!(" {}", sub.name));
        for suffix in std::iter::once(String::new()).chain(subcommands) {
            let command = format!("{}{suffix}", spec.name);
            if !command_needs_idle(&command) {
                continue;
            }
            let refused = [command.clone(), format!("{command} x")]
                .iter()
                .any(|text| {
                    let mut app = auth_test_app(None);
                    app.active = true;
                    app.run_command(text);
                    last_notice_text(&app).is_some_and(|text| text.contains("abort the active run"))
                });
            assert!(refused, "{command} runs while the agent is active");
        }
    }
}
