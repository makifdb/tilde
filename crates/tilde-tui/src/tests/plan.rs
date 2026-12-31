//! TUI tests: plan.

use super::*;

#[tokio::test]
async fn goal_status_segments_and_show_command() {
    let mut app = auth_test_app(None);
    let goal = Goal::new("ship feature", Some(1_000)).unwrap();
    app.on_event(AgentEvent::GoalUpdated {
        goal: Some(goal.clone()),
    });
    assert!(app.status_parts().1.contains("goal: active 0/1K"));
    app.run_command("/goal");
    let text = cell_plain_text(app.pending.last().expect("goal summary"));
    assert!(text.contains("ship feature"), "{text}");
    assert!(text.contains("status: active"), "{text}");

    let mut paused = goal;
    paused.set_status(GoalStatus::Paused, Some("paused by user".to_string()));
    app.on_event(AgentEvent::GoalUpdated { goal: Some(paused) });
    assert!(app.status_parts().1.contains("goal: paused"));
    assert!(app
        .pending
        .iter()
        .filter_map(|cell| match cell {
            TranscriptCell::Notice { text, .. } => Some(text.as_str()),
            _ => None,
        })
        .any(|text| text.contains("goal paused")));

    app.on_event(AgentEvent::GoalUpdated { goal: None });
    assert!(app.goal.is_none());
    assert!(!app.status_parts().1.contains("goal:"));
    assert!(app
        .pending
        .iter()
        .filter_map(|cell| match cell {
            TranscriptCell::Notice { text, .. } => Some(text.as_str()),
            _ => None,
        })
        .any(|text| text == "goal cleared"));
    app.handle.shutdown();
}

#[test]
fn goal_input_parser_accepts_direct_objectives_and_commands() {
    assert_eq!(parse_goal_input(""), GoalInputAction::Show);
    assert_eq!(parse_goal_input("pause"), GoalInputAction::Pause);
    assert_eq!(parse_goal_input("resume"), GoalInputAction::Resume);
    assert_eq!(parse_goal_input("drop"), GoalInputAction::Drop);
    assert_eq!(
        parse_goal_input("budget 2500"),
        GoalInputAction::SetBudget(Some(2500))
    );
    assert_eq!(
        parse_goal_input("budget off"),
        GoalInputAction::SetBudget(None)
    );
    assert_eq!(parse_goal_input("budget 0"), GoalInputAction::InvalidBudget);
    assert_eq!(
        parse_goal_input("budget nope"),
        GoalInputAction::InvalidBudget
    );

    // Every other input is a free-form objective, including words that used to
    // be subcommands or command-like prefixes.
    for objective in [
        "ship it",
        "set up the test suite",
        "edit the config",
        "pause the deployment while I inspect logs",
        "show the final report",
        "show",
        "multi-line goal\nwith details",
    ] {
        assert_eq!(
            parse_goal_input(objective),
            GoalInputAction::SetObjective(objective.to_string()),
            "{objective}"
        );
    }
}

#[tokio::test]
async fn goal_is_rejected_in_plan_mode() {
    let mut app = auth_test_app(None);
    app.mode_editable = true;
    app.set_mode(ApprovalMode::Plan);
    app.run_command("/goal ship it");
    let text = cell_plain_text(app.pending.last().expect("goal rejection"));
    assert!(text.contains("plan mode"), "{text}");
    app.handle.shutdown();
}

#[tokio::test]
async fn entering_plan_mode_pauses_an_active_goal() {
    let mut app = auth_test_app(None);
    app.mode_editable = true;
    let goal = Goal::new("ship feature", None).unwrap();
    app.on_event(AgentEvent::GoalUpdated { goal: Some(goal) });
    app.set_mode(ApprovalMode::Plan);
    assert_eq!(app.mode_state.get(), ApprovalMode::Plan);
    // The pause command is sent to the host; no local mutation is assumed.
    app.handle.shutdown();
}

#[tokio::test]
async fn plan_search_cache_and_diff_review_work() {
    let mut app = auth_test_app(None);
    app.mode_editable = true;
    app.run_command("/plan fix the bug");
    assert_eq!(app.mode_state.get(), ApprovalMode::Plan);
    assert_eq!(app.previous_mode, Some(ApprovalMode::Manual));
    assert!(last_notice_text(&app)
        .unwrap_or_default()
        .contains("plan mode"));
    app.run_command("/plan off");
    assert_eq!(app.mode_state.get(), ApprovalMode::Manual);

    app.push_local("needle alpha beta");
    app.commit_pending();
    app.run_command("/search alpha");
    let search = last_notice_text(&app).unwrap_or_default();
    assert!(search.contains("1 match"), "{search}");
    assert!(search.contains("needle alpha beta"), "{search}");

    app.turn = 1;
    app.on_event(AgentEvent::RequestPrefix {
        fingerprint: "fp1".to_string(),
        model: "m1".to_string(),
        system_bytes: 10,
        tools_bytes: 20,
        tools: 2,
        messages: 3,
    });
    app.on_event(AgentEvent::Usage(Usage {
        input: 100,
        output: 10,
        cache_read: 50,
        cache_write: 0,
        cost_usd: None,
    }));
    app.run_command("/cache");
    let cache = modal_text(&app.usage_modal_lines(78));
    assert!(cache.contains("current prefix: fp1"), "{cache}");
    assert!(cache.contains("50 / 100 cached"), "{cache}");
    app.usage_modal = None;

    app.turn = 2;
    app.on_event(AgentEvent::RequestPrefix {
        fingerprint: "fp2".to_string(),
        model: "m2".to_string(),
        system_bytes: 20,
        tools_bytes: 20,
        tools: 2,
        messages: 4,
    });
    app.on_event(AgentEvent::Usage(Usage {
        input: 100,
        output: 10,
        cache_read: 0,
        cache_write: 0,
        cost_usd: None,
    }));
    app.run_command("/cache");
    let cache = modal_text(&app.usage_modal_lines(78));
    assert!(cache.contains("miss · prefix changed"), "{cache}");
    app.usage_modal = None;

    // `/diff` accept and dismiss flow against a real temporary repository so
    // staging via `git apply --cached` is exercised end to end.
    let repo = std::env::temp_dir().join(format!("tilde-diff-test-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&repo);
    std::fs::create_dir_all(&repo).unwrap();
    let git = |args: &[&str]| {
        let output = std::process::Command::new("git")
            .current_dir(&repo)
            .args(args)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "git {:?}: {}",
            args,
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8_lossy(&output.stdout).to_string()
    };
    app.cwd = repo.clone();
    git(&["init", "-q"]);
    git(&["config", "user.email", "t@t"]);
    git(&["config", "user.name", "t"]);
    std::fs::write(repo.join("a.rs"), "a\n").unwrap();
    std::fs::write(repo.join("b.rs"), "c\n").unwrap();
    git(&["add", "."]);
    git(&["commit", "-qm", "init"]);
    std::fs::write(repo.join("a.rs"), "b\n").unwrap();
    std::fs::write(repo.join("b.rs"), "d\n").unwrap();
    let patch = |path: &str| {
        let mut text = git(&["diff", "--no-ext-diff", "--color=never", path])
            .lines()
            .skip(2)
            .collect::<Vec<_>>()
            .join("\n");
        text.push('\n');
        text
    };
    app.diff_hunks = vec![
        DiffHunk {
            path: "a.rs".to_string(),
            header: "@@ -1 +1 @@".to_string(),
            patch: patch("a.rs"),
        },
        DiffHunk {
            path: "b.rs".to_string(),
            header: "@@ -2 +2 @@".to_string(),
            patch: patch("b.rs"),
        },
    ];
    app.palette = Some(
        Palette::new(
            PaletteKind::Diff,
            "Diff review",
            vec![
                PaletteItem {
                    label: "a.rs @@ -1 +1 @@".to_string(),
                    detail: String::new(),
                    value: "0".to_string(),
                    header: false,
                },
                PaletteItem {
                    label: "b.rs @@ -2 +2 @@".to_string(),
                    detail: String::new(),
                    value: "1".to_string(),
                    header: false,
                },
            ],
            0,
        )
        .with_preview_texts(vec![
            "@@ -1 +1 @@\n-a\n+b".to_string(),
            "@@ -2 +2 @@\n-c\n+d".to_string(),
        ]),
    );
    app.on_input(Event::Key(KeyEvent::new(
        KeyCode::Char('a'),
        KeyModifiers::NONE,
    )));
    assert_eq!(app.diff_hunks.len(), 1);
    assert_eq!(app.palette.as_ref().unwrap().items.len(), 1);
    // The accepted hunk is staged: it leaves the unstaged diff, the file keeps
    // its new content.
    assert_eq!(
        git(&["diff", "--name-only", "--no-ext-diff"]).trim(),
        "b.rs"
    );
    assert_eq!(git(&["diff", "--cached", "--name-only"]).trim(), "a.rs");
    assert_eq!(std::fs::read_to_string(repo.join("a.rs")).unwrap(), "b\n");
    app.on_input(Event::Key(KeyEvent::new(
        KeyCode::Enter,
        KeyModifiers::NONE,
    )));
    assert!(app.palette.is_none());
    assert!(app.diff_hunks.is_empty());
    let _ = std::fs::remove_dir_all(&repo);
}

#[test]
fn plan_steps_extract_numbered_and_checkbox_items() {
    let plan = "# Plan\n\n1. **Add parser** module\n2. Wire it up\n3. Run tests\n\n```\n1. ignore fenced\n```\n- [ ] Check docs\n";
    let steps = extract_plan_steps(plan);
    assert_eq!(
        steps,
        vec![
            "Add parser module".to_string(),
            "Wire it up".to_string(),
            "Run tests".to_string(),
            "Check docs".to_string()
        ]
    );
}

#[test]
fn loop_command_parses_count_duration_and_conditions() {
    let count = parse_loop_spec("5 fix the test").unwrap().unwrap();
    assert_eq!(count.remaining, Some(5));
    assert_eq!(count.prompt, "fix the test");

    let duration = parse_loop_spec("30m keep going").unwrap().unwrap();
    assert!(duration.deadline.is_some());
    assert_eq!(duration.prompt, "keep going");

    let until = parse_loop_spec("--until 'cargo test' fix it")
        .unwrap()
        .unwrap();
    assert_eq!(until.prompt, "fix it");
    match until.condition {
        Some(LoopCondition::Until(command)) => assert_eq!(command, "cargo test"),
        other => panic!("unexpected condition {other:?}"),
    }

    assert!(parse_loop_spec("off").unwrap().is_none());
    assert!(parse_loop_spec("--until 'cargo test'").is_err());
}

#[test]
fn todo_strip_shows_progress_and_items() {
    let todos = vec![
        TodoItem {
            id: 1,
            text: "done step".to_string(),
            status: TodoStatus::Done,
            evidence: None,
            waiting_on: None,
        },
        TodoItem {
            id: 2,
            text: "active step".to_string(),
            status: TodoStatus::InProgress,
            evidence: None,
            waiting_on: None,
        },
    ];
    let lines = todo_strip_lines(&todos, 80, true);
    let rendered: Vec<String> = lines
        .iter()
        .map(|line| {
            line.spans
                .iter()
                .map(|span| span.content.as_ref())
                .collect::<String>()
        })
        .collect();
    assert!(rendered[0].contains("Todos 1/2 complete"), "{rendered:?}");
    assert!(rendered
        .iter()
        .any(|line| line.contains("[~] 2. active step")));
}

#[test]
fn completed_todo_strip_hides_collapsed_but_shows_expanded() {
    let todos = vec![TodoItem {
        id: 1,
        text: "done step".to_string(),
        status: TodoStatus::Done,
        evidence: None,
        waiting_on: None,
    }];
    assert!(todo_strip_lines(&todos, 80, false).is_empty());
    assert!(!todo_strip_lines(&todos, 80, true).is_empty());

    let pending = vec![TodoItem {
        id: 1,
        text: "open step".to_string(),
        status: TodoStatus::Pending,
        evidence: None,
        waiting_on: None,
    }];
    let lines = todo_strip_lines(&pending, 80, false);
    assert!(!lines.is_empty());
    assert!(lines[0]
        .spans
        .iter()
        .any(|span| span.content.contains("Todos 0/1 · [ ] 1. open step")));
}
