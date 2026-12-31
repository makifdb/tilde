//! Unit tests for session storage.

use super::*;
use crate::message::{StopReason, ToolResult, COMPACTED_SUMMARY_PREFIX};
use std::fs::OpenOptions;

#[test]
fn usage_records_survive_compaction_and_reopen() {
    let path =
        std::env::temp_dir().join(format!("tilde-session-usage-{}.jsonl", std::process::id()));
    let _ = std::fs::remove_file(&path);
    {
        let (mut session, _) = Session::open(&path).unwrap();
        session.append(&Message::user("task")).unwrap();
        session
            .append(&Message::assistant(
                "answer",
                Usage {
                    input: 100,
                    output: 10,
                    cache_read: 4,
                    cache_write: 2,
                    cost_usd: Some(0.25),
                },
                StopReason::Stop,
            ))
            .unwrap();
        session
            .append(&Message::tool(ToolResult {
                call_id: std::sync::Arc::from("c1"),
                content: "ok".to_string(),
                is_error: false,
                usage: Some(Usage {
                    input: 7,
                    output: 3,
                    ..Default::default()
                }),
                attachments: Vec::new(),
            }))
            .unwrap();
        session
            .record_usage(Usage {
                input: 5,
                output: 2,
                cost_usd: Some(0.75),
                ..Default::default()
            })
            .unwrap();
        session
            .record_subagent_usage(Usage {
                input: 11,
                output: 1,
                ..Default::default()
            })
            .unwrap();
        session
            .checkpoint(&format!("{COMPACTED_SUMMARY_PREFIX}## Goal\nsum"), 0)
            .unwrap();
        assert!(session.has_usage_records());
    }
    let (session, messages) = Session::open(&path).unwrap();
    assert_eq!(messages.len(), 1);
    let usage = session.total_usage();
    assert_eq!(usage.input, 100 + 7 + 5 + 11);
    assert_eq!(usage.output, 10 + 3 + 2 + 1);
    assert_eq!(usage.cache_read, 4);
    assert_eq!(usage.cache_write, 2);
    assert_eq!(usage.cost_usd, Some(1.0));
    let _ = crate::session::remove_session_files(&path);
}

#[test]
fn synthetic_messages_do_not_become_the_first_user_prompt() {
    let path = std::env::temp_dir().join(format!(
        "tilde-session-synthetic-{}.jsonl",
        std::process::id()
    ));
    let _ = std::fs::remove_file(&path);
    {
        let (mut session, _) = Session::open(&path).unwrap();
        session
            .append(&Message::synthetic_user(
                MessageKind::WorkspaceNotice,
                "[workspace notice]\nchanged",
            ))
            .unwrap();
        session.append(&Message::user("real task")).unwrap();
        session
            .append(&Message::synthetic_user(
                MessageKind::CompactionSummary,
                "[compacted conversation summary]\n## Goal\nsum",
            ))
            .unwrap();
    }
    let (_title, first_user) = Session::peek_summary(&path).unwrap();
    assert_eq!(first_user.as_deref(), Some("real task"));
    let _ = crate::session::remove_session_files(&path);
}

#[test]
fn session_title_round_trips() {
    let path =
        std::env::temp_dir().join(format!("tilde-session-title-{}.jsonl", std::process::id()));
    let _ = std::fs::remove_file(&path);
    {
        let (mut session, messages) = Session::open(&path).unwrap();
        assert!(messages.is_empty());
        assert_eq!(session.title(), None);
        session.set_title("Release checklist").unwrap();
        assert_eq!(session.title(), Some("Release checklist"));
    }
    let (session, _) = Session::open(&path).unwrap();
    assert_eq!(session.title(), Some("Release checklist"));
    assert_eq!(
        Session::read_title(&path).unwrap().as_deref(),
        Some("Release checklist")
    );
    let _ = std::fs::remove_file(path);
}

#[test]
fn session_records_tool_and_model_changes() {
    let path =
        std::env::temp_dir().join(format!("tilde-session-state-{}.jsonl", std::process::id()));
    let _ = std::fs::remove_file(&path);
    {
        let (mut session, _) = Session::open(&path).unwrap();
        session
            .record_tool_change(&["search".to_string()], &[])
            .unwrap();
        session
            .record_tool_change(&[], &["search".to_string()])
            .unwrap();
        session
            .record_tool_change(&["task".to_string()], &[])
            .unwrap();
        session.record_model("deepseek-chat").unwrap();
        session.record_variant(Some("max")).unwrap();
        assert!(session.recorded_tools().contains("task"));
        assert!(!session.recorded_tools().contains("search"));
        assert_eq!(session.recorded_model(), Some("deepseek-chat"));
        assert_eq!(session.recorded_variant(), Some("max"));
    }
    let (mut session, _) = Session::open(&path).unwrap();
    assert!(session.recorded_tools().contains("task"));
    assert!(!session.recorded_tools().contains("search"));
    assert_eq!(session.recorded_model(), Some("deepseek-chat"));
    assert_eq!(session.recorded_variant(), Some("max"));
    session.record_variant(None).unwrap();
    assert_eq!(session.recorded_variant(), None);
    drop(session);
    let (session, _) = Session::open(&path).unwrap();
    assert_eq!(session.recorded_variant(), None);
    let _ = std::fs::remove_file(path);
}

#[test]
fn sidecar_reuses_cache_and_catches_up_appended_tail() {
    let path = std::env::temp_dir().join(format!(
        "tilde-sidecar-catchup-{}.jsonl",
        std::process::id()
    ));
    let _ = std::fs::remove_file(&path);
    let _ = std::fs::remove_file(sidecar_path(&path));
    {
        let (mut session, _) = Session::open(&path).unwrap();
        session.append(&Message::user("one")).unwrap();
        session
            .append(&Message::assistant(
                "reply",
                Default::default(),
                Default::default(),
            ))
            .unwrap();
        session.set_title("Sidecar").unwrap();
        session
            .record_tool_change(&["search".to_string()], &[])
            .unwrap();
        session.record_model("deepseek-chat").unwrap();
        session.record_variant(Some("max")).unwrap();
        session.sync().unwrap();
    }
    assert!(sidecar_path(&path).exists());
    let scan = load_scan(&path).unwrap();
    assert!(scan.sidecar_current);
    assert_eq!(scan.title.as_deref(), Some("Sidecar"));
    assert_eq!(scan.max_id, 2);
    assert_eq!(scan.leaf, Some(2));
    assert_eq!(scan.index.by_id.len(), 2);
    assert_eq!(scan.model.as_deref(), Some("deepseek-chat"));
    assert_eq!(scan.variant.as_deref(), Some("max"));
    assert!(scan.tools.contains("search"));

    {
        let (mut session, _) = Session::open(&path).unwrap();
        session.set_title("Updated").unwrap();
        session.append(&Message::user("three")).unwrap();
        // No sync: the log grows after the sidecar was persisted.
    }
    let scan = load_scan(&path).unwrap();
    assert!(!scan.sidecar_current);
    assert_eq!(scan.title.as_deref(), Some("Updated"));
    assert_eq!(scan.max_id, 3);
    assert_eq!(scan.leaf, Some(3));
    assert_eq!(scan.index.by_id.len(), 3);
    let messages = scan_active_messages(&path, &scan).unwrap();
    assert_eq!(
        messages.iter().map(Message::text).collect::<Vec<_>>(),
        vec!["one", "reply", "three"]
    );

    let (session, messages) = Session::open(&path).unwrap();
    assert_eq!(messages.len(), 3);
    drop(session);
    let scan = load_scan(&path).unwrap();
    assert!(scan.sidecar_current);
    assert_eq!(scan.max_id, 3);
    let _ = std::fs::remove_file(sidecar_path(&path));
    let _ = std::fs::remove_file(&path);
}

#[test]
fn sidecar_recovers_from_corruption_missing_and_mismatch() {
    let path = std::env::temp_dir().join(format!(
        "tilde-sidecar-recover-{}.jsonl",
        std::process::id()
    ));
    let other =
        std::env::temp_dir().join(format!("tilde-sidecar-other-{}.jsonl", std::process::id()));
    for file in [&path, &other, &sidecar_path(&path), &sidecar_path(&other)] {
        let _ = std::fs::remove_file(file);
    }
    {
        let (mut session, _) = Session::open(&path).unwrap();
        session.append(&Message::user("original")).unwrap();
        session.sync().unwrap();
    }

    // Corrupt sidecar JSON: fallback scans the log.
    std::fs::write(sidecar_path(&path), b"{not json").unwrap();
    let scan = load_scan(&path).unwrap();
    assert!(!scan.sidecar_current);
    assert_eq!(scan.max_id, 1);
    assert_eq!(scan.index.by_id.len(), 1);

    // Opening rebuilds a fresh sidecar.
    drop(Session::open(&path).unwrap());
    let scan = load_scan(&path).unwrap();
    assert!(scan.sidecar_current);

    // Missing sidecar: still works and is recreated on open.
    std::fs::remove_file(sidecar_path(&path)).unwrap();
    assert_eq!(Session::read_title(&path).unwrap(), None);
    assert!(!sidecar_path(&path).exists());
    drop(Session::open(&path).unwrap());
    assert!(sidecar_path(&path).exists());

    // Replaced log with a different session: fingerprint mismatch rebuilds.
    {
        let (mut session, _) = Session::open(&other).unwrap();
        session.append(&Message::user("replacement")).unwrap();
        session.set_title("Other").unwrap();
        session.sync().unwrap();
    }
    std::fs::rename(&other, &path).unwrap();
    let scan = load_scan(&path).unwrap();
    assert!(!scan.sidecar_current);
    assert_eq!(scan.title.as_deref(), Some("Other"));
    assert_eq!(scan.max_id, 1);
    let messages = scan_active_messages(&path, &scan).unwrap();
    assert_eq!(messages.len(), 1);
    assert_eq!(messages[0].text(), "replacement");
    let _ = std::fs::remove_file(sidecar_path(&path));
    let _ = std::fs::remove_file(&other);
    let _ = std::fs::remove_file(&path);
}

#[test]
fn peek_metadata_reads_sidecar_and_tracks_branch_and_tail() {
    let path = std::env::temp_dir().join(format!(
        "tilde-session-metadata-{}.jsonl",
        std::process::id()
    ));
    let _ = remove_session_files(&path);
    {
        let (mut session, _) = Session::open(&path).unwrap();
        session.append(&Message::user("first question")).unwrap();
        session
            .append(&Message::assistant(
                "reply",
                Usage::default(),
                StopReason::Stop,
            ))
            .unwrap();
        session.set_title("cached title").unwrap();
        let metadata = Session::peek_metadata(&path).unwrap();
        assert_eq!(metadata.title.as_deref(), Some("cached title"));
        assert_eq!(metadata.first_user.as_deref(), Some("first question"));
        assert_eq!(metadata.message_count, 2);
        assert!(metadata.updated_at > 0);
        assert_eq!(
            Session::peek_summary(&path).unwrap(),
            (
                Some("cached title".to_string()),
                Some("first question".to_string())
            )
        );

        // Appending grows the log past the sidecar; metadata falls back
        // to scanning the tail and reports the new count.
        session.append(&Message::user("second question")).unwrap();
        let metadata = Session::peek_metadata(&path).unwrap();
        assert_eq!(metadata.message_count, 3);
        assert_eq!(metadata.first_user.as_deref(), Some("first question"));
        session.sync().unwrap();
    }
    let (branch, _) = Session::open_at(&path, 1).unwrap();
    drop(branch);
    let metadata = Session::peek_metadata(&path).unwrap();
    assert_eq!(metadata.message_count, 1);
    assert_eq!(metadata.first_user.as_deref(), Some("first question"));
    let _ = remove_session_files(&path);
}

#[test]
fn session_catalog_tracks_metadata_and_removal() {
    let dir = std::env::temp_dir().join(format!(
        "tilde-session-catalog-{}-{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("topic.jsonl");
    {
        let (mut session, _) = Session::open(&path).unwrap();
        session.append(&Message::user("first")).unwrap();
        session.set_title("Catalog Topic").unwrap();
        session.sync().unwrap();
    }
    let log_len = std::fs::metadata(&path).unwrap().len();
    let catalog = read_session_catalog(&dir);
    let entry = catalog
        .get("topic.jsonl")
        .expect("catalog entry for synced session");
    assert_eq!(entry.file_len, log_len);
    assert_eq!(entry.metadata.title.as_deref(), Some("Catalog Topic"));
    assert_eq!(entry.metadata.first_user.as_deref(), Some("first"));
    assert_eq!(entry.metadata.message_count, 1);
    assert!(entry.metadata.updated_at > 0);

    remove_session(&path).unwrap();
    let catalog = read_session_catalog(&dir);
    assert_eq!(
        catalog.get("topic.jsonl").map(|entry| entry.file_len),
        Some(u64::MAX)
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn catalog_compacts_when_stale_records_dominate() {
    use super::catalog::{append_catalog_record, append_catalog_removal, SESSION_CATALOG_FILE};
    let dir = std::env::temp_dir().join(format!(
        "tilde-session-catalog-compact-{}-{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("topic.jsonl");
    let catalog_path = dir.join(SESSION_CATALOG_FILE);

    for i in 1..=700u64 {
        append_catalog_record(&path, i, Some("Catalog Topic"), Some("first"), 1, i).unwrap();
    }
    let size = std::fs::metadata(&catalog_path).unwrap().len();
    assert!(size < 64 * 1024, "catalog grew unbounded: {size} bytes");
    let catalog = read_session_catalog(&dir);
    assert_eq!(catalog.len(), 1);
    assert_eq!(
        catalog.get("topic.jsonl").map(|entry| entry.file_len),
        Some(700)
    );

    append_catalog_removal(&path);
    let other_path = dir.join("other.jsonl");
    for i in 701..=1400u64 {
        append_catalog_record(&other_path, i, Some("Other Topic"), Some("first"), 1, i).unwrap();
    }
    let catalog = read_session_catalog(&dir);
    assert!(
        !catalog.contains_key("topic.jsonl"),
        "compaction must drop tombstoned entries"
    );
    assert_eq!(
        catalog
            .get("other.jsonl")
            .and_then(|entry| entry.metadata.title.as_deref()),
        Some("Other Topic")
    );
    let size = std::fs::metadata(&catalog_path).unwrap().len();
    assert!(size < 64 * 1024, "catalog grew unbounded: {size} bytes");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn cleanup_sweeps_legacy_root_undo_stores() {
    let root = std::env::temp_dir().join(format!(
        "tilde-legacy-undo-gc-{}-{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let legacy = root.join("blobs.undo-0123456789abcdef");
    let turn = legacy.join("turn-000001");
    std::fs::create_dir_all(&turn).unwrap();
    std::fs::write(turn.join("manifest.json"), vec![b'x'; 4096]).unwrap();
    let current = root.join("blobs");
    std::fs::create_dir_all(&current).unwrap();
    std::fs::write(current.join("live"), b"keep").unwrap();

    let dry = SessionCleanupOptions::default();
    let mut report = SessionCleanupReport::default();
    super::cleanup::sweep_legacy_undo_stores(&root, &dry, &mut report).unwrap();
    assert_eq!(report.derived_removed, 1);
    assert!(report.bytes_reclaimed >= 4096);
    assert!(legacy.exists(), "dry run must keep legacy stores");

    let apply = SessionCleanupOptions { apply: true, ..dry };
    let mut report = SessionCleanupReport::default();
    super::cleanup::sweep_legacy_undo_stores(&root, &apply, &mut report).unwrap();
    assert_eq!(report.derived_removed, 1);
    assert!(!legacy.exists());
    assert!(current.join("live").exists());
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn remove_session_cleans_derived_files_and_refuses_locked_logs() {
    let dir = std::env::temp_dir().join(format!(
        "tilde-session-delete-{}-{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("topic.jsonl");
    let (mut session, _) = Session::open(&path).unwrap();
    session.append(&Message::user("keep")).unwrap();
    session.sync().unwrap();
    let blobs = path.with_extension("blobs");
    std::fs::create_dir_all(&blobs).unwrap();
    std::fs::write(blobs.join("blob"), b"x").unwrap();
    let undo = dir.join("topic.undo-deadbeef");
    std::fs::create_dir_all(&undo).unwrap();
    std::fs::write(undo.join("turn"), b"x").unwrap();

    let error = remove_session(&path).unwrap_err();
    assert_eq!(error.kind(), std::io::ErrorKind::WouldBlock);
    drop(session);
    remove_session(&path).unwrap();
    assert!(!path.exists());
    assert!(!sidecar_path(&path).exists());
    assert!(!blobs.exists());
    assert!(!undo.exists());
    remove_session(&path).unwrap();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn remove_session_files_removes_log_and_sidecar() {
    let path =
        std::env::temp_dir().join(format!("tilde-sidecar-remove-{}.jsonl", std::process::id()));
    let _ = std::fs::remove_file(&path);
    let _ = std::fs::remove_file(sidecar_path(&path));
    {
        let (mut session, _) = Session::open(&path).unwrap();
        session.append(&Message::user("bye")).unwrap();
        session.sync().unwrap();
    }
    assert!(path.exists());
    assert!(sidecar_path(&path).exists());
    remove_session_files(&path).unwrap();
    assert!(!path.exists());
    assert!(!sidecar_path(&path).exists());
    // Removing an already missing session is not an error.
    remove_session_files(&path).unwrap();
}

#[test]
fn appends_and_resumes_messages() {
    let path = std::env::temp_dir().join(format!("tilde-session-{}.jsonl", std::process::id()));
    let _ = std::fs::remove_file(&path);
    {
        let (mut session, messages) = Session::open(&path).unwrap();
        assert!(messages.is_empty());
        session.append(&Message::user("hello")).unwrap();
    }
    let (_session, messages) = Session::open(&path).unwrap();
    assert_eq!(messages.len(), 1);
    assert_eq!(messages[0].text(), "hello");
    let _ = std::fs::remove_file(path);
}

#[test]
fn attachments_survive_append_reopen_and_compaction_checkpoint() {
    use crate::message::{AttachmentBlock, ContentBlock};
    let path = std::env::temp_dir().join(format!(
        "tilde-session-attachment-{}.jsonl",
        std::process::id()
    ));
    let _ = std::fs::remove_file(&path);
    let attachment = AttachmentBlock {
        mime: std::sync::Arc::from("image/png"),
        data: std::sync::Arc::from("QUJD"),
        name: Some(std::sync::Arc::from("shot.png")),
        width: Some(4),
        height: Some(3),
        bytes: 3,
    };
    let message = Message::user_with_attachments("describe", vec![attachment.clone()]);
    {
        let (mut session, _) = Session::open(&path).unwrap();
        session.append(&message).unwrap();
        session.checkpoint("summary", 1).unwrap();
    }
    let (_session, messages) = Session::open(&path).unwrap();
    assert_eq!(messages.len(), 2);
    let loaded = messages.last().unwrap();
    assert_eq!(loaded.text(), "describe");
    assert_eq!(
        loaded.attachments().cloned().collect::<Vec<_>>(),
        vec![attachment]
    );
    assert!(matches!(loaded.blocks.first(), Some(ContentBlock::Text(_))));
    assert!(matches!(
        loaded.blocks.last(),
        Some(ContentBlock::Attachment(_))
    ));
    let _ = std::fs::remove_file(path);
}

#[test]
fn tool_result_attachments_survive_reopen() {
    use crate::message::{AttachmentBlock, ToolResult};
    let path = std::env::temp_dir().join(format!(
        "tilde-session-tool-attachment-{}.jsonl",
        std::process::id()
    ));
    let _ = std::fs::remove_file(&path);
    let attachment = AttachmentBlock {
        mime: std::sync::Arc::from("image/png"),
        data: std::sync::Arc::from("QUJD"),
        name: Some(std::sync::Arc::from("shot.png")),
        width: Some(4),
        height: Some(3),
        bytes: 3,
    };
    {
        let (mut session, _) = Session::open(&path).unwrap();
        session
            .append(&Message::tool(ToolResult {
                call_id: std::sync::Arc::from("call_1"),
                content: "Read image file [image/png]".to_string(),
                is_error: false,
                usage: None,
                attachments: vec![attachment.clone()],
            }))
            .unwrap();
    }
    let (_session, messages) = Session::open(&path).unwrap();
    let result = messages[0].tool_results().next().unwrap();
    assert_eq!(result.attachments, vec![attachment]);
    let _ = std::fs::remove_file(path);
}

#[test]
fn large_attachments_externalize_survive_reopen_fork_and_gc() {
    use crate::message::{AttachmentBlock, ContentBlock, ToolResult};
    use base64::Engine;

    let source = std::env::temp_dir().join(format!(
        "tilde-session-blob-attachment-{}.jsonl",
        std::process::id()
    ));
    let target = std::env::temp_dir().join(format!(
        "tilde-session-blob-attachment-fork-{}.jsonl",
        std::process::id()
    ));
    let _ = std::fs::remove_file(&source);
    let _ = std::fs::remove_file(&target);
    let _ = std::fs::remove_dir_all(source.with_extension("blobs"));
    let _ = std::fs::remove_dir_all(target.with_extension("blobs"));

    let raw = vec![0x5au8; 4096];
    let encoded = base64::engine::general_purpose::STANDARD.encode(&raw);
    let hash = blake3::hash(&raw).to_hex().to_string();
    let attachment = AttachmentBlock {
        mime: std::sync::Arc::from("image/png"),
        data: std::sync::Arc::from(encoded.as_str()),
        name: Some(std::sync::Arc::from("shot.png")),
        width: Some(32),
        height: Some(32),
        bytes: raw.len() as u64,
    };
    {
        let (mut session, _) = Session::open(&source).unwrap();
        session
            .append(&Message::user_with_attachments(
                "describe",
                vec![attachment.clone()],
            ))
            .unwrap();
        session
            .append(&Message::tool(ToolResult {
                call_id: std::sync::Arc::from("call_1"),
                content: "Read image file [image/png]".to_string(),
                is_error: false,
                usage: None,
                attachments: vec![attachment.clone()],
            }))
            .unwrap();
    }

    let blob_dir = source.with_extension("blobs");
    assert_eq!(std::fs::read(blob_dir.join(&hash)).unwrap(), raw);
    let log = std::fs::read_to_string(&source).unwrap();
    assert!(!log.contains(&encoded), "inline base64 leaked into the log");
    assert!(log.contains(&format!("blob://{hash}")));

    let (session, messages) = Session::open(&source).unwrap();
    assert_eq!(session.gc_blobs_all().unwrap(), 0);
    assert!(blob_dir.join(&hash).exists());
    assert!(matches!(
        messages[0].blocks.last(),
        Some(ContentBlock::Attachment(loaded)) if loaded.data.as_ref() == encoded
    ));
    let tool_attachment = &messages[1].tool_results().next().unwrap().attachments[0];
    assert_eq!(tool_attachment.data.as_ref(), encoded);

    let (fork, fork_messages) = Session::fork(&source, &target, Some(1)).unwrap();
    assert_eq!(fork_messages.len(), 1);
    assert_eq!(
        fork_messages[0].attachments().next().unwrap().data.as_ref(),
        encoded
    );
    assert_eq!(
        std::fs::read(target.with_extension("blobs").join(&hash)).unwrap(),
        raw
    );
    assert_eq!(fork.gc_blobs_all().unwrap(), 0);

    let _ = std::fs::remove_dir_all(blob_dir);
    let _ = std::fs::remove_dir_all(target.with_extension("blobs"));
    let _ = std::fs::remove_file(source);
    let _ = std::fs::remove_file(target);
}

#[test]
fn blob_gc_keeps_referenced_and_removes_orphans() {
    let path = std::env::temp_dir().join(format!("tilde-session-gc-{}.jsonl", std::process::id()));
    let _ = std::fs::remove_file(&path);
    let (mut session, _) = Session::open(&path).unwrap();
    let blob_dir = session.blob_dir();
    std::fs::create_dir_all(&blob_dir).unwrap();
    let referenced = "a".repeat(64);
    let orphan = "b".repeat(64);
    std::fs::write(blob_dir.join(&referenced), "keep").unwrap();
    std::fs::write(blob_dir.join(&orphan), "remove").unwrap();
    let messages = vec![Message::tool(crate::message::ToolResult {
        call_id: std::sync::Arc::from("call"),
        content: format!("[full output: blob://{referenced}]"),
        is_error: false,
        usage: None,
        attachments: Vec::new(),
    })];
    session.append(&messages[0]).unwrap();
    assert_eq!(session.gc_blobs(&messages).unwrap(), 1);
    assert!(blob_dir.join(&referenced).exists());
    assert!(!blob_dir.join(&orphan).exists());
    let _ = std::fs::remove_dir_all(blob_dir);
    drop(session);
    let _ = std::fs::remove_file(path);
}

#[test]
fn fork_copies_a_prefix_and_keeps_source_unchanged() {
    let source =
        std::env::temp_dir().join(format!("tilde-session-source-{}.jsonl", std::process::id()));
    let target =
        std::env::temp_dir().join(format!("tilde-session-fork-{}.jsonl", std::process::id()));
    let _ = std::fs::remove_file(&source);
    let _ = std::fs::remove_file(&target);
    {
        let (mut session, _) = Session::open(&source).unwrap();
        session.append(&Message::user("one")).unwrap();
        session
            .append(&Message::assistant(
                "answer",
                Default::default(),
                Default::default(),
            ))
            .unwrap();
        session.append(&Message::user("two")).unwrap();
    }
    let (mut fork, messages) = Session::fork(&source, &target, Some(2)).unwrap();
    assert_eq!(messages.len(), 2);
    assert_eq!(messages[0].text(), "one");
    fork.append(&Message::user("branch")).unwrap();
    drop(fork);
    let (_source, source_messages) = Session::open(&source).unwrap();
    assert_eq!(source_messages.len(), 3);
    drop(_source);
    let (_fork, fork_messages) = Session::open(&target).unwrap();
    assert_eq!(fork_messages.len(), 3);
    assert_eq!(fork_messages[2].text(), "branch");
    let _ = std::fs::remove_file(source);
    let _ = std::fs::remove_file(target);
}

#[test]
fn all_tree_gc_keeps_sibling_branch_blobs() {
    let path = std::env::temp_dir().join(format!(
        "tilde-session-gc-tree-{}.jsonl",
        std::process::id()
    ));
    let _ = std::fs::remove_file(&path);
    let (mut session, _) = Session::open(&path).unwrap();
    let blob_dir = session.blob_dir();
    std::fs::create_dir_all(&blob_dir).unwrap();
    let hashes = ["a".repeat(64), "b".repeat(64), "c".repeat(64)];
    for hash in &hashes {
        std::fs::write(blob_dir.join(hash), "x").unwrap();
    }
    let tool = |hash: &str| {
        Message::tool(crate::message::ToolResult {
            call_id: std::sync::Arc::from("call"),
            content: format!("[full output: blob://{hash}]"),
            is_error: false,
            usage: None,
            attachments: Vec::new(),
        })
    };
    session.append(&tool(&hashes[0])).unwrap(); // id 1
    session.append(&tool(&hashes[1])).unwrap(); // id 2, sibling A
    drop(session);
    let (mut branch, _) = Session::open_at(&path, 1).unwrap();
    branch.append(&tool(&hashes[2])).unwrap(); // id 3, branch B
    drop(branch);
    let (session, _) = Session::open(&path).unwrap();
    assert_eq!(session.gc_blobs_all().unwrap(), 0);
    for hash in &hashes {
        assert!(blob_dir.join(hash).exists());
    }
    let _ = std::fs::remove_dir_all(blob_dir);
    let _ = std::fs::remove_file(path);
}

#[test]
fn checkpoint_references_kept_tail_without_duplicating_entries() {
    let path = std::env::temp_dir().join(format!(
        "tilde-session-checkpoint-{}.jsonl",
        std::process::id()
    ));
    let _ = std::fs::remove_file(&path);
    let (mut session, _) = Session::open(&path).unwrap();
    session.append(&Message::user("one")).unwrap();
    session
        .append(&Message::assistant(
            "answer",
            Default::default(),
            Default::default(),
        ))
        .unwrap();
    session.append(&Message::user("kept")).unwrap();
    let root = session.checkpoint("[compacted summary]", 1).unwrap();
    assert_eq!(root, 4);
    drop(session);

    let (reopened, messages) = Session::open(&path).unwrap();
    assert_eq!(messages.len(), 2);
    drop(reopened);
    assert!(messages[0].text().contains("compacted summary"));
    assert_eq!(messages[1].text(), "kept");

    let raw = std::fs::read_to_string(&path).unwrap();
    let message_records = raw
        .lines()
        .filter(|line| {
            serde_json::from_str::<serde_json::Value>(line)
                .is_ok_and(|record| record["type"] == "message")
        })
        .count();
    assert_eq!(message_records, 4, "kept tail must not be copied");

    let tree = Session::tree(&path).unwrap();
    assert!(tree.contains("active: Some(3)"), "{tree}");
    assert!(tree.contains("checkpoint: summary=4 kept_from=3"), "{tree}");
    assert!(tree.contains("leaves:"), "{tree}");
    let (_, old_branch) = Session::open_at(&path, 2).unwrap();
    assert_eq!(old_branch.len(), 2);
    assert_eq!(old_branch[0].text(), "one");
    let _ = std::fs::remove_file(path);
}

#[test]
fn checkpoint_with_retained_messages_survives_reopen_and_resume() {
    let path = std::env::temp_dir().join(format!(
        "tilde-session-checkpoint-retained-{}.jsonl",
        std::process::id()
    ));
    let _ = std::fs::remove_file(&path);
    let _ = std::fs::remove_file(sidecar_path(&path));
    let (mut session, _) = Session::open(&path).unwrap();
    session.append(&Message::user("first request")).unwrap();
    session
        .append(&Message::assistant(
            "a1",
            Default::default(),
            Default::default(),
        ))
        .unwrap();
    session.append(&Message::user("second request")).unwrap();
    session
        .append(&Message::assistant(
            "a2",
            Default::default(),
            Default::default(),
        ))
        .unwrap();
    session.append(&Message::user("recent")).unwrap();
    // Active branch is 0..5; keep the last message (index 4) and retain
    // the two real user requests from the summarized prefix (0 and 2).
    session
        .checkpoint_with_retained("summary", 1, &[0, 2])
        .unwrap();
    session.append(&Message::user("after")).unwrap();
    drop(session);

    let (reopened, messages) = Session::open(&path).unwrap();
    let texts: Vec<String> = messages.iter().map(|message| message.text()).collect();
    assert_eq!(
        texts,
        [
            "summary",
            "first request",
            "second request",
            "recent",
            "after"
        ]
    );
    assert_eq!(reopened.compaction_boundary(), Some(4));
    drop(reopened);
    let _ = std::fs::remove_file(path);
}

#[test]
fn messages_carry_timestamps_and_compaction_records_round_trip() {
    let path =
        std::env::temp_dir().join(format!("tilde-session-timing-{}.jsonl", std::process::id()));
    let _ = std::fs::remove_file(&path);
    let _ = std::fs::remove_file(sidecar_path(&path));
    let (mut session, _) = Session::open(&path).unwrap();
    session.append(&Message::user("one")).unwrap();
    session
        .append_timed(&Message::user("timed"), Some(1234))
        .unwrap();
    session.checkpoint("[compacted summary]", 0).unwrap();
    session
        .append_compaction("threshold", 150_000, 40_000, 19, false)
        .unwrap();
    session.append(&Message::user("after")).unwrap();
    drop(session);

    let raw = std::fs::read_to_string(&path).unwrap();
    let records: Vec<serde_json::Value> = raw
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    let messages: Vec<&serde_json::Value> = records
        .iter()
        .filter(|record| record["type"] == "message")
        .collect();
    assert!(
        messages
            .iter()
            .all(|record| record["ts_ms"].as_u64().is_some()),
        "{raw}"
    );
    let timed = messages
        .iter()
        .find(|record| record["duration_ms"] == 1234)
        .expect("duration_ms recorded");
    assert!(timed["message"].is_object());
    let compaction = records
        .iter()
        .find(|record| record["type"] == "compaction")
        .expect("compaction record");
    assert_eq!(compaction["reason"], "threshold");
    assert_eq!(compaction["tokens_before"], 150_000);
    assert_eq!(compaction["tokens_after"], 40_000);
    assert_eq!(compaction["kept"], 19);
    assert!(compaction.get("fallback").is_none());

    let (reopened, branch) = Session::open(&path).unwrap();
    assert_eq!(branch.len(), 2);
    assert_eq!(branch[1].text(), "after");
    assert_eq!(reopened.message_count, 2);
    drop(reopened);
    let _ = std::fs::remove_file(path);
}

#[test]
fn fallback_compaction_record_serializes_flag() {
    let path = std::env::temp_dir().join(format!(
        "tilde-session-compaction-fallback-{}.jsonl",
        std::process::id()
    ));
    let _ = std::fs::remove_file(&path);
    let _ = std::fs::remove_file(sidecar_path(&path));
    let (mut session, _) = Session::open(&path).unwrap();
    session
        .append_compaction("critical", 10_000, 2_000, 1, true)
        .unwrap();
    drop(session);

    let raw = std::fs::read_to_string(&path).unwrap();
    let records: Vec<serde_json::Value> = raw
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    let compaction = records
        .iter()
        .find(|record| record["type"] == "compaction")
        .expect("compaction record");
    assert_eq!(compaction["reason"], "critical");
    assert_eq!(compaction["fallback"], true);
    let _ = std::fs::remove_file(path);
}

#[test]
fn checkpoint_preserves_first_user_across_sidecar_and_rescan() {
    let path = std::env::temp_dir().join(format!(
        "tilde-session-checkpoint-first-user-{}.jsonl",
        std::process::id()
    ));
    let _ = std::fs::remove_file(&path);
    let _ = std::fs::remove_file(sidecar_path(&path));
    let (mut session, _) = Session::open(&path).unwrap();
    session.append(&Message::user("actual task")).unwrap();
    session
        .append(&Message::assistant(
            "answer",
            Default::default(),
            Default::default(),
        ))
        .unwrap();
    let summary = format!("{COMPACTED_SUMMARY_PREFIX}## Goal\nold");
    session.checkpoint(&summary, 1).unwrap();
    assert_eq!(session.first_user.as_deref(), Some("actual task"));
    let metadata = Session::peek_metadata(&path).unwrap();
    assert_eq!(metadata.first_user.as_deref(), Some("actual task"));
    drop(session);

    let _ = std::fs::remove_file(sidecar_path(&path));
    let metadata = Session::peek_metadata(&path).unwrap();
    assert_eq!(metadata.first_user.as_deref(), Some("actual task"));
    let (reopened, messages) = Session::open(&path).unwrap();
    assert_eq!(reopened.first_user.as_deref(), Some("actual task"));
    assert!(messages[0].text().starts_with(COMPACTED_SUMMARY_PREFIX));
    drop(reopened);
    let _ = std::fs::remove_file(&path);
    let _ = std::fs::remove_file(sidecar_path(&path));
}

#[test]
fn legacy_compacted_log_recovers_original_first_user() {
    let path = std::env::temp_dir().join(format!(
        "tilde-session-legacy-compaction-{}.jsonl",
        std::process::id()
    ));
    let _ = std::fs::remove_file(&path);
    let _ = std::fs::remove_file(sidecar_path(&path));
    // Old-format log without a FirstUser record, with the summary as active root.
    let summary = format!("{COMPACTED_SUMMARY_PREFIX}## Goal\nold");
    let mut file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
        .unwrap();
    let records = [
        SessionRecord::Meta {
            version: 1,
            created_at: 0,
        },
        SessionRecord::Message {
            id: 1,
            parent: None,
            message: Message::user("original prompt"),
            ts_ms: None,
            duration_ms: None,
        },
        SessionRecord::Leaf { id: Some(1) },
        SessionRecord::Message {
            id: 2,
            parent: Some(1),
            message: Message::assistant("answer", Default::default(), Default::default()),
            ts_ms: None,
            duration_ms: None,
        },
        SessionRecord::Leaf { id: Some(2) },
        SessionRecord::Message {
            id: 3,
            parent: None,
            message: Message::user(summary),
            ts_ms: None,
            duration_ms: None,
        },
        SessionRecord::Leaf { id: Some(3) },
    ];
    for record in &records {
        serde_json::to_writer(&mut file, record).unwrap();
        file.write_all(b"\n").unwrap();
    }
    drop(file);
    let _ = std::fs::remove_file(sidecar_path(&path));
    let metadata = Session::peek_metadata(&path).unwrap();
    assert_eq!(metadata.first_user.as_deref(), Some("original prompt"));
    let (session, _) = Session::open(&path).unwrap();
    assert_eq!(session.first_user.as_deref(), Some("original prompt"));
    drop(session);
    let _ = std::fs::remove_file(&path);
    let _ = std::fs::remove_file(sidecar_path(&path));
}

#[test]
fn leaf_switch_creates_a_new_branch() {
    let path =
        std::env::temp_dir().join(format!("tilde-session-leaf-{}.jsonl", std::process::id()));
    let _ = std::fs::remove_file(&path);
    {
        let (mut session, _) = Session::open(&path).unwrap();
        session.append(&Message::user("one")).unwrap();
        session
            .append(&Message::assistant(
                "answer",
                Default::default(),
                Default::default(),
            ))
            .unwrap();
        session.append(&Message::user("two")).unwrap();
    }
    let (mut branch, messages) = Session::open_at(&path, 1).unwrap();
    assert_eq!(messages.len(), 1);
    branch.append(&Message::user("branch")).unwrap();
    drop(branch);
    let (_, reopened) = Session::open(&path).unwrap();
    assert_eq!(reopened.len(), 2);
    assert_eq!(reopened[0].text(), "one");
    assert_eq!(reopened[1].text(), "branch");
    let tree = Session::tree(&path).unwrap();
    assert!(
        tree.contains("leaves: [3, 4]") || tree.contains("leaves: [4, 3]"),
        "{tree}"
    );
    assert!(tree.contains("active: Some(4)"), "{tree}");
    let _ = std::fs::remove_file(path);
}

#[test]
fn entry_fork_copies_the_parent_path() {
    let source = std::env::temp_dir().join(format!(
        "tilde-session-entry-source-{}.jsonl",
        std::process::id()
    ));
    let target = std::env::temp_dir().join(format!(
        "tilde-session-entry-target-{}.jsonl",
        std::process::id()
    ));
    let _ = std::fs::remove_file(&source);
    let _ = std::fs::remove_file(&target);
    {
        let (mut session, _) = Session::open(&source).unwrap();
        session.append(&Message::user("one")).unwrap();
        session
            .append(&Message::assistant(
                "answer",
                Default::default(),
                Default::default(),
            ))
            .unwrap();
        session.append(&Message::user("two")).unwrap();
    }
    let (mut fork, messages) = Session::fork_entry(&source, &target, 2).unwrap();
    assert_eq!(messages.len(), 2);
    assert_eq!(messages[1].text(), "answer");
    fork.append(&Message::user("branch")).unwrap();
    drop(fork);
    let (_source, source_messages) = Session::open(&source).unwrap();
    assert_eq!(source_messages.len(), 3);
    let (_fork, fork_messages) = Session::open(&target).unwrap();
    assert_eq!(fork_messages.len(), 3);
    assert_eq!(fork_messages[2].text(), "branch");
    let _ = std::fs::remove_file(source);
    let _ = std::fs::remove_file(target);
}

#[test]
fn subagent_usage_is_persisted_and_restored() {
    let path =
        std::env::temp_dir().join(format!("tilde-subagent-usage-{}.jsonl", std::process::id()));
    let _ = std::fs::remove_file(&path);
    let usage = Usage {
        input: 5,
        output: 3,
        cache_read: 1,
        cache_write: 0,
        cost_usd: Some(0.01),
    };
    {
        let (mut session, _) = Session::open(&path).unwrap();
        session.record_subagent_usage(usage).unwrap();
        assert_eq!(session.subagent_usage(), usage);
    }
    let (session, _) = Session::open(&path).unwrap();
    assert_eq!(session.subagent_usage(), usage);
    drop(session);
    let _ = std::fs::remove_file(path);
}

#[test]
fn prompt_state_is_persisted_and_restored() {
    let dir = std::env::temp_dir().join(format!(
        "tilde-prompt-state-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("session.jsonl");
    let sections = PromptSections {
        base: "base".to_string(),
        mode: Some("plan".to_string()),
        ..Default::default()
    };
    {
        let (mut session, _) = Session::open(&path).unwrap();
        session
            .record_prompt_baseline(Some(sections.clone()))
            .unwrap();
        session.record_prompt_sent(Some(sections.clone())).unwrap();
        assert_eq!(session.prompt_baseline(), Some(&sections));
        assert_eq!(session.prompt_sent(), Some(&sections));
    }
    {
        let (session, _) = Session::open(&path).unwrap();
        assert_eq!(session.prompt_baseline(), Some(&sections));
        assert_eq!(session.prompt_sent(), Some(&sections));
    }
    // Force a full log scan instead of the sidecar cache.
    std::fs::remove_file(sidecar_path(&path)).unwrap();
    {
        let (mut session, _) = Session::open(&path).unwrap();
        assert_eq!(session.prompt_baseline(), Some(&sections));
        assert_eq!(session.prompt_sent(), Some(&sections));
        session.record_prompt_baseline(None).unwrap();
        session.record_prompt_sent(None).unwrap();
    }
    let (session, _) = Session::open(&path).unwrap();
    assert!(session.prompt_baseline().is_none());
    assert!(session.prompt_sent().is_none());
    drop(session);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn sessions_root_prefers_override_then_xdg_then_home() {
    assert_eq!(
        sessions_root_from(
            Some(PathBuf::from("/override")),
            Some(PathBuf::from("/xdg")),
            Some(PathBuf::from("/home")),
        ),
        Some(PathBuf::from("/override"))
    );
    assert_eq!(
        sessions_root_from(
            None,
            Some(PathBuf::from("/xdg")),
            Some(PathBuf::from("/home"))
        ),
        Some(PathBuf::from("/xdg/tilde/sessions"))
    );
    assert_eq!(
        sessions_root_from(None, None, Some(PathBuf::from("/home"))),
        Some(PathBuf::from("/home/.local/share/tilde/sessions"))
    );
    assert_eq!(sessions_root_from(None, None, None), None);
}

#[test]
fn project_session_dir_is_stable_and_distinct() {
    let base = std::env::temp_dir().join(format!(
        "tilde-project-dir-{}-{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let first = base.join("My Project");
    let second = base.join("My-Project");
    std::fs::create_dir_all(&first).unwrap();
    std::fs::create_dir_all(&second).unwrap();

    let name = project_dir_name(&first);
    assert!(name.starts_with("my-project-"));
    assert_eq!(name.len(), "my-project-".len() + 8);
    assert_eq!(project_session_dir(&first), project_session_dir(&first));
    assert_ne!(project_session_dir(&first), project_session_dir(&second));
    assert_eq!(project_session_dir(&first), sessions_root().join(&name));

    let path = new_session_path(&first);
    assert_eq!(path.parent(), Some(project_session_dir(&first).as_path()));
    assert!(path
        .file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name.starts_with("session-") && name.ends_with(".jsonl")));

    let _ = std::fs::remove_dir_all(base);
}

#[test]
fn second_writer_is_refused() {
    let path =
        std::env::temp_dir().join(format!("tilde-session-lock-{}.jsonl", std::process::id()));
    let _ = std::fs::remove_file(&path);
    let (first, _) = Session::open(&path).unwrap();
    let error = match Session::open(&path) {
        Ok(_) => panic!("second open must refuse"),
        Err(error) => error,
    };
    assert_eq!(error.kind(), std::io::ErrorKind::WouldBlock);
    drop(first);
    let (second, _) = Session::open(&path).unwrap();
    drop(second);
    let _ = std::fs::remove_file(path);
}

#[test]
fn truncated_tail_is_ignored() {
    let path = std::env::temp_dir().join(format!(
        "tilde-session-truncated-{}.jsonl",
        std::process::id()
    ));
    let _ = std::fs::remove_file(&path);
    {
        let (mut session, _) = Session::open(&path).unwrap();
        session.append(&Message::user("one")).unwrap();
        session.append(&Message::user("two")).unwrap();
        session.sync().unwrap();
    }
    // A crash mid-append leaves a partial JSON line behind.
    let mut file = OpenOptions::new().append(true).open(&path).unwrap();
    file.write_all(b"{\"type\":\"message\",\"id\":9,\"mess")
        .unwrap();
    file.flush().unwrap();
    drop(file);

    let (session, messages) = Session::open(&path).unwrap();
    assert_eq!(messages.len(), 2);
    assert_eq!(messages[1].text(), "two");
    drop(session);
    let _ = std::fs::remove_file(path);
}

#[test]
fn peek_reads_without_locking() {
    let path =
        std::env::temp_dir().join(format!("tilde-session-peek-{}.jsonl", std::process::id()));
    let _ = std::fs::remove_file(&path);
    let (mut session, _) = Session::open(&path).unwrap();
    session.append(&Message::user("hello")).unwrap();
    session.set_title("greeting").unwrap();
    let (title, messages) = Session::peek(&path).unwrap();
    assert_eq!(title.as_deref(), Some("greeting"));
    assert_eq!(messages.len(), 1);
    drop(session);
    let _ = std::fs::remove_file(path);
}

#[test]
fn peek_summary_reads_title_and_first_user_message() {
    let path = std::env::temp_dir().join(format!(
        "tilde-session-summary-{}.jsonl",
        std::process::id()
    ));
    let _ = std::fs::remove_file(&path);
    let (mut session, _) = Session::open(&path).unwrap();
    session
        .append(&Message::assistant(
            "preface",
            Usage::default(),
            StopReason::Stop,
        ))
        .unwrap();
    session.append(&Message::user("first question")).unwrap();
    session.append(&Message::user("second question")).unwrap();
    session.set_title("greeting").unwrap();
    let (title, first_user) = Session::peek_summary(&path).unwrap();
    assert_eq!(title.as_deref(), Some("greeting"));
    assert_eq!(first_user.as_deref(), Some("first question"));
    drop(session);
    let _ = std::fs::remove_file(path);
}

#[test]
fn history_page_reads_backward_from_disk_at_user_boundaries() {
    let path = std::env::temp_dir().join(format!(
        "tilde-session-history-{}.jsonl",
        std::process::id()
    ));
    let _ = std::fs::remove_file(&path);
    {
        let (mut session, _) = Session::open(&path).unwrap();
        for turn in 0..6 {
            session
                .append(&Message::user(format!("question {turn}")))
                .unwrap();
            session
                .append(&Message::assistant(
                    format!("answer {turn}"),
                    Usage::default(),
                    StopReason::Stop,
                ))
                .unwrap();
        }
        session.sync().unwrap();
    }

    let (mut session, messages) = Session::open(&path).unwrap();
    assert_eq!(messages.len(), 12);

    let page = session.history_page(12, 5).unwrap();
    assert_eq!(page.total, 12);
    assert_eq!(page.end_index, 12);
    assert_eq!(page.start_index, 6, "page must start at a user boundary");
    assert!(page.has_more);
    let texts: Vec<String> = page.messages.iter().map(Message::text).collect();
    assert_eq!(
        texts,
        vec![
            "question 3",
            "answer 3",
            "question 4",
            "answer 4",
            "question 5",
            "answer 5"
        ]
    );

    let older = session.history_page(page.start_index, 5).unwrap();
    assert_eq!(older.start_index, 0);
    assert_eq!(older.end_index, 6);
    assert!(!older.has_more);
    assert_eq!(older.messages.len(), 6);
    assert_eq!(older.messages[0].text(), "question 0");

    let beyond = session.history_page(99, 5).unwrap();
    assert!(beyond.messages.is_empty());
    assert!(!beyond.has_more);
    assert_eq!(beyond.end_index, 99);

    session.append(&Message::user("question 6")).unwrap();
    session
        .append(&Message::assistant(
            "answer 6",
            Usage::default(),
            StopReason::Stop,
        ))
        .unwrap();
    let latest = session.history_page(14, 4).unwrap();
    assert_eq!(
        (latest.start_index, latest.end_index, latest.total),
        (10, 14, 14)
    );
    assert!(latest.has_more);
    assert_eq!(
        latest
            .messages
            .iter()
            .map(Message::text)
            .collect::<Vec<_>>(),
        vec!["question 5", "answer 5", "question 6", "answer 6"]
    );

    drop(session);
    let _ = std::fs::remove_file(path);
}

#[test]
fn history_pages_align_both_edges_to_turn_boundaries() {
    use crate::message::{ContentBlock, ToolCall, ToolResult};
    let path = std::env::temp_dir().join(format!(
        "tilde-session-page-bounds-{}.jsonl",
        std::process::id()
    ));
    let _ = std::fs::remove_file(&path);
    let call = Message::assistant_blocks(
        vec![ContentBlock::ToolCall(ToolCall {
            id: std::sync::Arc::from("call_1"),
            name: std::sync::Arc::from("read"),
            arguments: std::sync::Arc::from("{}"),
        })],
        Usage::default(),
        StopReason::Stop,
    );
    let result = Message::tool(ToolResult {
        call_id: std::sync::Arc::from("call_1"),
        content: "tool result".to_string(),
        is_error: false,
        usage: None,
        attachments: Vec::new(),
    });
    let messages = vec![
        Message::user("q0"),
        Message::assistant("a0", Usage::default(), StopReason::Stop),
        Message::user("q1"),
        call,
        result,
        Message::assistant("a1", Usage::default(), StopReason::Stop),
        Message::user("q2"),
        Message::assistant("a2", Usage::default(), StopReason::Stop),
    ];
    {
        let (mut session, _) = Session::open(&path).unwrap();
        for message in &messages {
            session.append(message).unwrap();
        }
        session.sync().unwrap();
    }
    let (session, _) = Session::open(&path).unwrap();

    // A forward reload requested mid-turn must extend to the next user
    // boundary and keep the whole tool-call turn in one page.
    let page = session.history_page(4, 2).unwrap();
    assert_eq!((page.start_index, page.end_index, page.total), (2, 6, 8));
    assert!(page.has_more);
    assert_eq!(page.messages.len(), 4);
    assert_eq!(page.messages[0].text(), "q1");
    assert!(page.messages[1].tool_calls().next().is_some());
    assert_eq!(
        page.messages[2].tool_results().next().unwrap().content,
        "tool result"
    );
    assert_eq!(page.messages[3].text(), "a1");
    let memory = history_page_from_messages(&messages, 4, 2);
    assert_eq!(
        (memory.start_index, memory.end_index, memory.total),
        (2, 6, 8)
    );
    assert_eq!(memory.messages.len(), page.messages.len());

    // A backward request ending on an existing boundary is unchanged.
    let older = session.history_page(2, 2).unwrap();
    assert_eq!((older.start_index, older.end_index), (0, 2));
    assert_eq!(older.messages.len(), 2);
    let memory_older = history_page_from_messages(&messages, 2, 2);
    assert_eq!((memory_older.start_index, memory_older.end_index), (0, 2));

    // The next forward reload starts at the previous aligned end.
    let newer = session.history_page(8, 2).unwrap();
    assert_eq!((newer.start_index, newer.end_index), (6, 8));
    assert_eq!(newer.messages.len(), 2);
    assert_eq!(newer.messages[0].text(), "q2");

    drop(session);
    let _ = std::fs::remove_file(path);
}

#[test]
fn fork_copies_metadata_and_referenced_blobs() {
    use crate::message::{ContentBlock, ToolCall, ToolResult};
    let source = std::env::temp_dir().join(format!(
        "tilde-session-fork-meta-source-{}.jsonl",
        std::process::id()
    ));
    let target = std::env::temp_dir().join(format!(
        "tilde-session-fork-meta-target-{}.jsonl",
        std::process::id()
    ));
    let entry_target = std::env::temp_dir().join(format!(
        "tilde-session-fork-meta-entry-{}.jsonl",
        std::process::id()
    ));
    let files = [
        source.clone(),
        target.clone(),
        entry_target.clone(),
        sidecar_path(&source),
        sidecar_path(&target),
        sidecar_path(&entry_target),
    ];
    for file in &files {
        let _ = std::fs::remove_file(file);
    }
    for path in [&source, &target, &entry_target] {
        let _ = std::fs::remove_dir_all(path.with_extension("blobs"));
    }
    let hash = "a".repeat(64);
    let source_blob_dir = source.with_extension("blobs");
    std::fs::create_dir_all(&source_blob_dir).unwrap();
    std::fs::write(source_blob_dir.join(&hash), "full tool output").unwrap();
    let usage = Usage {
        input: 7,
        output: 3,
        ..Usage::default()
    };
    {
        let (mut session, _) = Session::open(&source).unwrap();
        session.set_title("source title").unwrap();
        session.record_model("model-a").unwrap();
        session.record_variant(Some("high")).unwrap();
        session
            .record_tool_change(&["search".to_string()], &[])
            .unwrap();
        session.record_subagent_usage(usage).unwrap();
        session.append(&Message::user("question")).unwrap();
        session
            .append(&Message::assistant_blocks(
                vec![ContentBlock::ToolCall(ToolCall {
                    id: std::sync::Arc::from("call_1"),
                    name: std::sync::Arc::from("read"),
                    arguments: std::sync::Arc::from(format!(r#"{{"path":"blob://{hash}"}}"#)),
                })],
                Usage::default(),
                StopReason::Stop,
            ))
            .unwrap();
        session
            .append(&Message::tool(ToolResult {
                call_id: std::sync::Arc::from("call_1"),
                content: format!("head [full output: blob://{hash}]"),
                is_error: false,
                usage: None,
                attachments: Vec::new(),
            }))
            .unwrap();
        session
            .append(&Message::assistant(
                "answer",
                Usage::default(),
                StopReason::Stop,
            ))
            .unwrap();
    }

    let (fork, messages) = Session::fork(&source, &target, None).unwrap();
    assert_eq!(messages.len(), 4);
    assert_eq!(fork.title(), Some("source title"));
    assert_eq!(fork.recorded_model(), Some("model-a"));
    assert_eq!(fork.recorded_variant(), Some("high"));
    assert!(fork.recorded_tools().contains("search"));
    assert_eq!(fork.subagent_usage(), usage);
    assert_eq!(
        std::fs::read_to_string(target.with_extension("blobs").join(&hash)).unwrap(),
        "full tool output"
    );
    drop(fork);

    let (reopened, loaded) = Session::open(&target).unwrap();
    assert_eq!(loaded.len(), 4);
    assert_eq!(reopened.title(), Some("source title"));
    assert_eq!(reopened.recorded_model(), Some("model-a"));
    assert_eq!(reopened.recorded_variant(), Some("high"));
    assert!(reopened.recorded_tools().contains("search"));
    assert_eq!(reopened.subagent_usage(), usage);
    drop(reopened);

    let (entry_fork, entry_messages) = Session::fork_entry(&source, &entry_target, 3).unwrap();
    assert_eq!(entry_messages.len(), 3);
    assert_eq!(entry_fork.recorded_variant(), Some("high"));
    assert_eq!(
        std::fs::read_to_string(entry_target.with_extension("blobs").join(&hash)).unwrap(),
        "full tool output"
    );
    drop(entry_fork);

    for file in &files {
        let _ = std::fs::remove_file(file);
    }
    for path in [&source, &target, &entry_target] {
        let _ = std::fs::remove_dir_all(path.with_extension("blobs"));
    }
}

#[test]
fn history_page_follows_active_branch_after_compaction() {
    let path = std::env::temp_dir().join(format!(
        "tilde-session-history-compact-{}.jsonl",
        std::process::id()
    ));
    let _ = std::fs::remove_file(&path);
    let (mut session, _) = Session::open(&path).unwrap();
    session.append(&Message::user("old question")).unwrap();
    session
        .append(&Message::assistant(
            "old answer",
            Usage::default(),
            StopReason::Stop,
        ))
        .unwrap();
    session.append(&Message::user("kept question")).unwrap();
    session
        .append(&Message::assistant(
            "kept answer",
            Usage::default(),
            StopReason::Stop,
        ))
        .unwrap();
    session.checkpoint("summary so far", 2).unwrap();

    let page = session.history_page(3, 10).unwrap();
    assert_eq!(page.total, 3);
    assert_eq!(page.start_index, 0);
    assert!(!page.has_more);
    let texts: Vec<String> = page.messages.iter().map(Message::text).collect();
    assert_eq!(
        texts,
        vec!["summary so far", "kept question", "kept answer"]
    );

    drop(session);
    let _ = std::fs::remove_file(path);
}

#[test]
fn fresh_session_log_is_within_empty_threshold_until_first_message() {
    let path = std::env::temp_dir().join(format!(
        "tilde-empty-threshold-{}-{}.jsonl",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let (mut session, _) = Session::open(&path).unwrap();
    let empty_len = std::fs::metadata(&path).unwrap().len();
    assert!(
        empty_len <= EMPTY_SESSION_MAX_BYTES,
        "empty meta-only log was {empty_len} bytes"
    );
    session.append(&Message::user("hi")).unwrap();
    let nonempty_len = std::fs::metadata(&path).unwrap().len();
    assert!(
        nonempty_len > EMPTY_SESSION_MAX_BYTES,
        "message log was only {nonempty_len} bytes"
    );
    drop(session);
    let _ = remove_session_files(&path);
}

fn set_log_age(path: &Path, seconds_ago: u64) {
    let when = SystemTime::now() - std::time::Duration::from_secs(seconds_ago);
    let file = OpenOptions::new().write(true).open(path).unwrap();
    file.set_modified(when).unwrap();
}

fn cleanup_test_root(label: &str) -> PathBuf {
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let root = std::env::temp_dir().join(format!(
        "tilde-cleanup-{label}-{}-{stamp}",
        std::process::id()
    ));
    std::fs::create_dir_all(&root).unwrap();
    root
}

#[test]
fn cleanup_sessions_prunes_stale_logs_and_derived_files() {
    let root = cleanup_test_root("prune");
    let bucket = root.join("tmp-smoke-deadbeef");
    std::fs::create_dir_all(&bucket).unwrap();

    let empty = bucket.join("session-empty.jsonl");
    {
        let (_session, _) = Session::open(&empty).unwrap();
    }
    set_log_age(&empty, 48 * 3_600);

    let old = bucket.join("session-old.jsonl");
    {
        let (mut session, _) = Session::open(&old).unwrap();
        session.append(&Message::user("old test task")).unwrap();
    }
    set_log_age(&old, 48 * 3_600);

    let fresh = bucket.join("session-fresh.jsonl");
    {
        let (mut session, _) = Session::open(&fresh).unwrap();
        session.append(&Message::user("fresh task")).unwrap();
    }
    let blobs = fresh.with_extension("blobs");
    std::fs::create_dir_all(&blobs).unwrap();
    let orphan_blob = blobs.join("a".repeat(64));
    std::fs::write(&orphan_blob, b"orphan").unwrap();

    let active = bucket.join("session-active.jsonl");
    let open_active = {
        let (mut session, _) = Session::open(&active).unwrap();
        session.append(&Message::user("active task")).unwrap();
        session
    };
    set_log_age(&active, 40 * 86_400);

    let orphan_idx = bucket.join("ghost.idx");
    let orphan_blobs = bucket.join("ghost.blobs");
    let orphan_undo = bucket.join("ghost.undo-deadbeef");
    std::fs::write(&orphan_idx, b"{}").unwrap();
    std::fs::create_dir_all(&orphan_blobs).unwrap();
    std::fs::create_dir_all(&orphan_undo).unwrap();

    let report = cleanup_sessions_at(
        &root,
        SessionCleanupOptions {
            apply: true,
            max_age_days: 30,
            empty_age_hours: 24,
            tmp_age_hours: 24,
        },
    )
    .unwrap();
    drop(open_active);

    assert_eq!(report.scanned_sessions, 4);
    assert_eq!(report.sessions_removed, 2);
    assert_eq!(report.empty_sessions_removed, 1);
    assert_eq!(report.expired_sessions_removed, 1);
    assert_eq!(report.skipped_active, 1);
    assert_eq!(report.blobs_removed, 1);
    assert_eq!(report.derived_removed, 3);
    assert!(!empty.exists());
    assert!(!old.exists());
    assert!(fresh.exists());
    assert!(active.exists());
    assert!(!orphan_blob.exists());
    assert!(!orphan_idx.exists());
    assert!(!orphan_blobs.exists());
    assert!(!orphan_undo.exists());
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn cleanup_sessions_dry_run_keeps_files_and_empty_bucket_is_removed_on_apply() {
    let root = cleanup_test_root("dry");
    let bucket = root.join("project-deadbeef");
    std::fs::create_dir_all(&bucket).unwrap();
    let expired = bucket.join("session-expired.jsonl");
    {
        let (mut session, _) = Session::open(&expired).unwrap();
        session.append(&Message::user("old work")).unwrap();
    }
    set_log_age(&expired, 31 * 86_400);

    let options = SessionCleanupOptions {
        apply: false,
        max_age_days: 30,
        empty_age_hours: 24,
        tmp_age_hours: 24,
    };
    let dry = cleanup_sessions_at(&root, options).unwrap();
    assert_eq!(dry.sessions_removed, 1);
    assert!(expired.exists());
    assert!(bucket.exists());

    let applied = cleanup_sessions_at(
        &root,
        SessionCleanupOptions {
            apply: true,
            ..options
        },
    )
    .unwrap();
    assert_eq!(applied.sessions_removed, 1);
    assert_eq!(applied.project_dirs_removed, 1);
    assert!(!expired.exists());
    assert!(!bucket.exists());
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn latest_session_picks_the_newest_file() {
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let root = std::env::temp_dir().join(format!("tilde-latest-{}-{stamp}", std::process::id()));
    let cwd = root.join("project");
    std::fs::create_dir_all(&cwd).unwrap();
    // Point the session root at a scratch directory for this test.
    let previous = std::env::var_os(SESSION_DIR_ENV);
    std::env::set_var(SESSION_DIR_ENV, root.join("sessions"));
    let bucket = project_session_dir(&cwd);
    std::fs::create_dir_all(&bucket).unwrap();
    let older = bucket.join("session-1.jsonl");
    let newer = bucket.join("session-2.jsonl");
    {
        let (mut session, _) = Session::open(&older).unwrap();
        session.append(&Message::user("older")).unwrap();
    }
    std::thread::sleep(std::time::Duration::from_millis(10));
    {
        let (mut session, _) = Session::open(&newer).unwrap();
        session.append(&Message::user("newer")).unwrap();
    }
    assert_eq!(latest_session(&cwd), Some(newer.clone()));
    let empty = bucket.join("session-3.jsonl");
    {
        let (_session, _) = Session::open(&empty).unwrap();
    }
    assert_eq!(latest_session(&cwd), Some(newer));
    match previous {
        Some(value) => std::env::set_var(SESSION_DIR_ENV, value),
        None => std::env::remove_var(SESSION_DIR_ENV),
    }
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn torn_tail_is_backed_up_truncated_and_next_append_survives_reopen() {
    let path = std::env::temp_dir().join(format!(
        "tilde-session-torn-{}-{}.jsonl",
        std::process::id(),
        crate::storage::random_token()
    ));
    let backup = path.with_extension("jsonl.bak");
    let files = [path.clone(), sidecar_path(&path), backup.clone()];
    for file in &files {
        let _ = std::fs::remove_file(file);
    }
    {
        let (mut session, _) = Session::open(&path).unwrap();
        session.append(&Message::user("first")).unwrap();
    }
    // Simulate a crash mid-record: append an unterminated JSON line.
    {
        use std::io::Write as _;
        let mut file = std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap();
        file.write_all(br#"{"type":"message","id":9,"parent":1,"message":{"role":"user""#)
            .unwrap();
    }
    let (mut session, messages) = Session::open(&path).unwrap();
    assert_eq!(messages.len(), 1);
    assert_eq!(messages[0].text(), "first");
    let notice = session.take_recovery_notice().expect("recovery notice");
    assert!(notice.contains("torn tail"), "{notice}");
    let saved = std::fs::read_to_string(&backup).unwrap();
    assert!(saved.contains("\"type\":\"message\""), "{saved}");
    assert!(saved.ends_with("\"role\":\"user\""), "{saved}");
    session.append(&Message::user("second")).unwrap();
    drop(session);

    let (mut reopened, messages) = Session::open(&path).unwrap();
    assert!(reopened.take_recovery_notice().is_none());
    let texts: Vec<String> = messages
        .iter()
        .map(|message| message.text().to_string())
        .collect();
    assert_eq!(texts, ["first", "second"]);
    for file in &files {
        let _ = std::fs::remove_file(file);
    }
}

#[test]
fn invalid_utf8_tail_is_repaired_instead_of_hiding_records() {
    let path = std::env::temp_dir().join(format!(
        "tilde-session-utf8-{}-{}.jsonl",
        std::process::id(),
        crate::storage::random_token()
    ));
    let backup = path.with_extension("corrupt.jsonl");
    let files = [path.clone(), sidecar_path(&path), backup.clone()];
    for file in &files {
        let _ = std::fs::remove_file(file);
    }
    {
        let (mut session, _) = Session::open(&path).unwrap();
        session.append(&Message::user("kept")).unwrap();
    }
    {
        use std::io::Write as _;
        let mut file = std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap();
        file.write_all(b"\xff\xfe\n").unwrap();
    }
    let (mut session, messages) = Session::open(&path).unwrap();
    assert_eq!(messages.len(), 1);
    assert_eq!(messages[0].text(), "kept");
    assert!(session.take_recovery_notice().is_some());
    assert_eq!(std::fs::read(&backup).unwrap(), b"\xff\xfe\n");
    for file in &files {
        let _ = std::fs::remove_file(file);
    }
}

#[test]
fn corrupt_middle_line_is_skipped_without_truncating_the_log() {
    let path = std::env::temp_dir().join(format!(
        "tilde-session-corrupt-{}-{}.jsonl",
        std::process::id(),
        crate::storage::random_token()
    ));
    let corrupt_backup = path.with_extension("corrupt.jsonl");
    let torn_backup = path.with_extension("jsonl.bak");
    let files = [
        path.clone(),
        sidecar_path(&path),
        corrupt_backup.clone(),
        torn_backup.clone(),
    ];
    for file in &files {
        let _ = std::fs::remove_file(file);
    }
    {
        let (mut session, _) = Session::open(&path).unwrap();
        session.append(&Message::user("first")).unwrap();
    }
    // Insert a complete but unparseable record in the middle of the log.
    {
        use std::io::Write as _;
        let mut file = std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap();
        file.write_all(b"{not json}\n").unwrap();
        file.write_all(b"{\"type\":\"future_record_type\",\"x\":1}\n")
            .unwrap();
    }
    {
        let (mut session, messages) = Session::open(&path).unwrap();
        assert_eq!(messages.len(), 1);
        let notice = session.take_recovery_notice().expect("recovery notice");
        assert!(notice.contains("corrupt record"), "{notice}");
        session.append(&Message::user("second")).unwrap();
    }
    let (_session, messages) = Session::open(&path).unwrap();
    let texts: Vec<String> = messages.iter().map(|m| m.text()).collect();
    assert_eq!(texts, ["first", "second"]);
    assert_eq!(std::fs::read(&corrupt_backup).unwrap(), b"{not json}\n");
    assert!(!torn_backup.exists());
    for file in &files {
        let _ = std::fs::remove_file(file);
    }
}

#[test]
fn session_dir_log_sidecar_and_copied_blobs_are_owner_only() {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let base = std::env::temp_dir().join(format!(
            "tilde-session-perms-{}-{}",
            std::process::id(),
            crate::storage::random_token()
        ));
        let bucket = base.join("sessions").join("project-12345678");
        let path = bucket.join("session-1.jsonl");
        let (mut session, _) = Session::open(&path).unwrap();
        session.append(&Message::user("hello")).unwrap();
        drop(session);

        let hash = "a".repeat(64);
        let source_blob_dir = base.join("source.blobs");
        std::fs::create_dir_all(&source_blob_dir).unwrap();
        std::fs::write(source_blob_dir.join(&hash), "full tool output").unwrap();
        let target_blob_dir = base.join("target.blobs");
        let messages = vec![Message::user(format!("[full output: blob://{hash}]"))];
        copy_referenced_blobs(&messages, &source_blob_dir, &target_blob_dir).unwrap();

        let mode = |path: &Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&bucket), 0o700);
        assert_eq!(mode(&path), 0o600);
        assert_eq!(mode(&sidecar_path(&path)), 0o600);
        assert_eq!(mode(&bucket.join(SESSION_CATALOG_FILE)), 0o600);
        assert_eq!(mode(&target_blob_dir), 0o700);
        assert_eq!(mode(&target_blob_dir.join(&hash)), 0o600);
        let _ = std::fs::remove_dir_all(&base);
    }
}

#[test]
fn goal_records_roundtrip_clear_and_branch() {
    let path = std::env::temp_dir().join(format!(
        "tilde-session-goal-{}-{}.jsonl",
        std::process::id(),
        crate::storage::random_token()
    ));
    let goal_a = Goal::new("branch a", Some(100)).unwrap();
    let goal_b = Goal::new("branch b", None).unwrap();
    {
        let (mut session, _) = Session::open(&path).unwrap();
        session.append(&Message::user("first")).unwrap();
        session.record_goal(Some(&goal_a)).unwrap();
        session.append(&Message::user("second")).unwrap();
        session.record_goal(Some(&goal_b)).unwrap();
    }
    {
        let (mut session, _) = Session::open(&path).unwrap();
        assert_eq!(session.goal(), Some(&goal_b));
        // Switching to the first message's leaf restores the earlier goal.
        let leaf = session
            .index
            .by_id
            .iter()
            .min_by_key(|(id, _)| **id)
            .map(|(id, _)| *id)
            .unwrap();
        session.switch_leaf(leaf).unwrap();
        assert_eq!(session.goal(), Some(&goal_a));
        session.record_goal(None).unwrap();
    }
    {
        let (session, _) = Session::open(&path).unwrap();
        assert!(session.goal().is_none());
    }
    let _ = crate::session::remove_session_files(&path);
}

#[test]
fn todo_records_roundtrip_and_branch() {
    let path = std::env::temp_dir().join(format!(
        "tilde-session-todo-{}-{}.jsonl",
        std::process::id(),
        crate::storage::random_token()
    ));
    let first = vec![crate::tool::TodoItem {
        id: 1,
        text: "step one".to_string(),
        status: crate::tool::TodoStatus::InProgress,
        evidence: None,
        waiting_on: None,
    }];
    let second = vec![
        crate::tool::TodoItem {
            id: 1,
            text: "step one".to_string(),
            status: crate::tool::TodoStatus::Done,
            evidence: Some("tests passed".to_string()),
            waiting_on: None,
        },
        crate::tool::TodoItem {
            id: 2,
            text: "step two".to_string(),
            status: crate::tool::TodoStatus::Pending,
            evidence: None,
            waiting_on: Some(vec!["job:7".to_string()]),
        },
    ];
    {
        let (mut session, _) = Session::open(&path).unwrap();
        session.append(&Message::user("first")).unwrap();
        session.record_todos(&first).unwrap();
        session.append(&Message::user("second")).unwrap();
        session.record_todos(&second).unwrap();
    }
    {
        let (mut session, _) = Session::open(&path).unwrap();
        assert_eq!(session.todos(), second.as_slice());
        let first_leaf = session
            .index
            .by_id
            .iter()
            .min_by_key(|(id, _)| **id)
            .map(|(id, _)| *id)
            .unwrap();
        session.switch_leaf(first_leaf).unwrap();
        assert_eq!(session.todos(), first.as_slice());
    }
    let _ = crate::session::remove_session_files(&path);
}

#[test]
fn goal_survives_session_fork() {
    let source = std::env::temp_dir().join(format!(
        "tilde-session-goal-fork-{}-{}.jsonl",
        std::process::id(),
        crate::storage::random_token()
    ));
    let target = std::env::temp_dir().join(format!(
        "tilde-session-goal-fork-target-{}-{}.jsonl",
        std::process::id(),
        crate::storage::random_token()
    ));
    let goal = Goal::new("fork me", Some(50)).unwrap();
    {
        let (mut session, _) = Session::open(&source).unwrap();
        session.append(&Message::user("work")).unwrap();
        session.record_goal(Some(&goal)).unwrap();
    }
    let (forked, _) = Session::fork(&source, &target, None).unwrap();
    assert_eq!(forked.goal(), Some(&goal));
    let _ = crate::session::remove_session_files(&source);
    let _ = crate::session::remove_session_files(&target);
}

#[test]
fn rewind_leaf_reuses_log_and_supports_leaf_reset() {
    let path = std::env::temp_dir().join(format!(
        "tilde-session-rewind-{}-{}.jsonl",
        std::process::id(),
        crate::storage::random_token()
    ));
    {
        let (mut session, _) = Session::open(&path).unwrap();
        session.append(&Message::user("first")).unwrap();
        session
            .append(&Message::assistant(
                "answer one",
                Usage::default(),
                StopReason::Stop,
            ))
            .unwrap();
        session.append(&Message::user("second")).unwrap();
        session
            .append(&Message::assistant(
                "answer two",
                Usage::default(),
                StopReason::Stop,
            ))
            .unwrap();
    }
    let full_len = std::fs::metadata(&path).unwrap().len();
    let (mut session, _) = Session::open(&path).unwrap();
    let kept = session.rewind_leaf(2).unwrap();
    assert_eq!(
        kept.iter().map(Message::text).collect::<Vec<_>>(),
        vec!["first", "answer one"]
    );
    let rewound_len = std::fs::metadata(&path).unwrap().len();
    assert!(
        rewound_len - full_len < 512,
        "rewind copied history: {full_len} -> {rewound_len}"
    );

    assert!(session.rewind_leaf(0).unwrap().is_empty());
    drop(session);
    let (mut session, messages) = Session::open(&path).unwrap();
    assert!(messages.is_empty());
    assert_eq!(session.goal(), None);

    // Appending after an explicit leaf reset starts a new root branch while
    // the old messages stay reachable in the same append-only log.
    session.append(&Message::user("fresh")).unwrap();
    drop(session);
    let (reopened, messages) = Session::open(&path).unwrap();
    assert_eq!(messages.len(), 1);
    assert_eq!(messages[0].text(), "fresh");
    drop(reopened);
    let (_old, old_messages) = Session::open_at(&path, 1).unwrap();
    assert_eq!(old_messages[0].text(), "first");

    let _ = crate::session::remove_session_files(&path);
}

#[test]
fn append_record_serializes_and_writes_in_one_call() {
    struct CountingWriter {
        bytes: Vec<u8>,
        writes: usize,
    }
    impl std::io::Write for CountingWriter {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.writes += 1;
            self.bytes.extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let mut writer = CountingWriter {
        bytes: Vec::new(),
        writes: 0,
    };
    write_record(&mut writer, &SessionRecord::Leaf { id: Some(7) }).unwrap();
    assert_eq!(writer.writes, 1);
    assert!(writer.bytes.ends_with(b"\n"));
    let value: serde_json::Value = serde_json::from_slice(&writer.bytes).unwrap();
    assert_eq!(value["type"], "leaf");
    assert_eq!(value["id"], 7);
}

#[test]
fn metadata_mutations_defer_sidecar_writes_until_sync() {
    let path = std::env::temp_dir().join(format!(
        "tilde-sidecar-defer-{}-{}.jsonl",
        std::process::id(),
        crate::storage::random_token()
    ));
    let sidecar = sidecar_path(&path);
    for file in [&path, &sidecar] {
        let _ = std::fs::remove_file(file);
    }
    let (mut session, _) = Session::open(&path).unwrap();
    session.append(&Message::user("one")).unwrap();
    session.sync().unwrap();
    let before = std::fs::metadata(&sidecar).unwrap().len();

    // Metadata-only updates must not rewrite the sidecar every time.
    session.record_model("deepseek-chat").unwrap();
    session.record_variant(Some("max")).unwrap();
    session
        .record_usage(Usage {
            input: 10,
            output: 5,
            ..Usage::default()
        })
        .unwrap();
    session
        .record_todos(&[crate::tool::TodoItem {
            id: 1,
            text: "task".to_string(),
            status: crate::tool::TodoStatus::Pending,
            evidence: None,
            waiting_on: None,
        }])
        .unwrap();
    assert_eq!(
        std::fs::metadata(&sidecar).unwrap().len(),
        before,
        "metadata updates must not rewrite the sidecar before sync"
    );

    // sync() folds the accumulated metadata into one sidecar write.
    session.sync().unwrap();
    let scan = load_scan(&path).unwrap();
    assert!(scan.sidecar_current);
    assert_eq!(scan.model.as_deref(), Some("deepseek-chat"));
    assert_eq!(scan.variant.as_deref(), Some("max"));
    assert_eq!(scan.total_usage.input, 10);
    assert_eq!(scan.todos.len(), 1);
    drop(session);
    for file in [&path, &sidecar] {
        let _ = std::fs::remove_file(file);
    }
}
