pub mod bash;
pub mod bash_review;
pub mod diagnostics;
pub mod edit;
mod glob;
pub mod goal;
mod grep;
pub mod helpers;
mod index;
pub mod jobs;
pub mod mcp;
pub mod minimizer;
mod oauth;
pub mod plan;
pub mod read;
pub mod sandbox;
mod search;
pub mod skills;
pub mod subagent;
pub mod subagents;
mod todo;
pub mod tool_search;
mod web;
mod write;

use jobs::{JobManager, JobTool};
use sandbox::Sandbox;
use std::sync::Arc;
use tilde_core::ToolRegistry;

pub use web::WebService;

pub fn default_registry() -> ToolRegistry {
    default_registry_with_sandbox_and_search(None, false)
}

/// Tools available to a read-only explorer subagent. No mutation, shell,
/// todo, or nested task tools.
pub fn read_only_registry(search: bool) -> ToolRegistry {
    read_only_registry_with_web(search, None)
}

pub fn read_only_registry_with_web(search: bool, web: Option<Arc<WebService>>) -> ToolRegistry {
    let mut registry = ToolRegistry::new();
    registry.register(read::ReadTool);
    registry.register(glob::GlobTool);
    registry.register(grep::GrepTool);
    registry.register(index::IndexTool);
    registry.register(skills::SkillTool);
    if search {
        registry.register(search::SearchTool::default());
    }
    register_web_tools(&mut registry, web);
    tool_search::register_tool_search_if_needed(&mut registry);
    registry
}

fn register_web_tools(registry: &mut ToolRegistry, web: Option<Arc<WebService>>) {
    let web = web.unwrap_or_else(|| Arc::new(WebService::new()));
    registry.register(web::WebSearchTool::with_service(web.clone()));
    registry.register(web::WebFetchTool::with_service(web));
}

/// Tools available to a write-capable worker subagent: the read-only set plus
/// `write`/`edit` and `bash` (safe build/test commands only via its approver).
pub fn worker_registry(search: bool) -> ToolRegistry {
    worker_registry_with_shell(search, None, None)
}

/// Worker registry with an optional OS sandbox and background job manager for
/// its shell tool.
pub fn worker_registry_with_shell(
    search: bool,
    sandbox: Option<Sandbox>,
    jobs: Option<Arc<JobManager>>,
) -> ToolRegistry {
    worker_registry_with_shell_web(search, sandbox, jobs, None)
}

pub fn worker_registry_with_shell_web(
    search: bool,
    sandbox: Option<Sandbox>,
    jobs: Option<Arc<JobManager>>,
    web: Option<Arc<WebService>>,
) -> ToolRegistry {
    let mut registry = read_only_registry_with_web(search, web);
    registry.register(write::WriteTool);
    registry.register(edit::EditTool);
    if let Some(jobs) = jobs {
        registry.register(bash::BashTool::with_jobs(sandbox, jobs.clone()));
        registry.register(JobTool::new(jobs));
    } else {
        registry.register(bash::BashTool::new(sandbox));
    }
    registry
}

pub fn default_registry_with_sandbox_and_search(
    sandbox: Option<Sandbox>,
    search: bool,
) -> ToolRegistry {
    default_registry_with_sandbox_search_jobs(sandbox, search, None)
}

pub fn default_registry_with_sandbox_search_jobs(
    sandbox: Option<Sandbox>,
    search: bool,
    jobs: Option<Arc<JobManager>>,
) -> ToolRegistry {
    default_registry_with_sandbox_search_jobs_web(
        sandbox,
        search,
        jobs,
        Arc::new(WebService::new()),
    )
}

pub fn default_registry_with_sandbox_search_jobs_web(
    sandbox: Option<Sandbox>,
    search: bool,
    jobs: Option<Arc<JobManager>>,
    web: Arc<WebService>,
) -> ToolRegistry {
    let mut registry = ToolRegistry::new();
    registry.register(read::ReadTool);
    registry.register(glob::GlobTool);
    registry.register(grep::GrepTool);
    registry.register(index::IndexTool);
    registry.register(write::WriteTool);
    registry.register(edit::EditTool);
    registry.register(if let Some(jobs) = jobs.clone() {
        bash::BashTool::with_jobs(sandbox, jobs)
    } else {
        bash::BashTool::new(sandbox)
    });
    registry.register(todo::TodoTool);
    registry.register(goal::GoalTool::default());
    registry.register(plan::PlanTool);
    registry.register(skills::SkillTool);
    if search {
        registry.register(search::SearchTool::default());
    }
    register_web_tools(&mut registry, Some(web));
    if let Some(jobs) = jobs {
        registry.register(JobTool::new(jobs));
    }
    registry
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::path::Path;
    use tilde_core::{TodoStatus, Tool, ToolContext, WriteScope};
    use tokio_util::sync::CancellationToken;

    async fn run(
        tool: &dyn Tool,
        ctx: &ToolContext,
        args: serde_json::Value,
    ) -> Result<tilde_core::ToolOutput, tilde_core::ToolError> {
        tool.execute(ctx, args, CancellationToken::new()).await
    }

    #[tokio::test]
    async fn read_write_edit_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = ToolContext::new(dir.path(), &[]).unwrap();
        let write = write::WriteTool;
        let read = read::ReadTool;
        let edit = edit::EditTool;

        run(
            &write,
            &ctx,
            json!({"path": "a.txt", "content": "hello\nworld\n"}),
        )
        .await
        .unwrap();
        let out = run(&read, &ctx, json!({"path": "a.txt"})).await.unwrap();
        assert_eq!(out.content, "hello\nworld");
        run(
            &edit,
            &ctx,
            json!({"path": "a.txt", "edits": [{"oldText": "world", "newText": "rust"}]}),
        )
        .await
        .unwrap();
        let out = run(&read, &ctx, json!({"path": "a.txt"})).await.unwrap();
        assert_eq!(out.content, "hello\nrust");
    }

    #[tokio::test]
    async fn empty_file_reads_as_end_of_file() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("empty.txt"), "").unwrap();
        let ctx = ToolContext::new(dir.path(), &[]).unwrap();

        let out = run(&read::ReadTool, &ctx, json!({"path": "empty.txt"}))
            .await
            .unwrap();
        assert_eq!(out.content, "");
        run(
            &write::WriteTool,
            &ctx,
            json!({"path": "empty.txt", "content": "filled\n"}),
        )
        .await
        .unwrap();
        assert_eq!(
            std::fs::read_to_string(dir.path().join("empty.txt")).unwrap(),
            "filled\n"
        );
    }

    #[tokio::test]
    async fn write_creates_missing_parent_directories() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = ToolContext::new(dir.path(), &[]).unwrap();
        let write = write::WriteTool;

        run(
            &write,
            &ctx,
            json!({"path": "a/b/c.txt", "content": "hi\n"}),
        )
        .await
        .unwrap();
        assert_eq!(
            std::fs::read_to_string(dir.path().join("a/b/c.txt")).unwrap(),
            "hi\n"
        );

        let error = run(
            &write,
            &ctx,
            json!({"path": "../../escape/c.txt", "content": "no"}),
        )
        .await
        .unwrap_err();
        assert!(error.to_string().contains("outside"), "{error}");
    }

    #[tokio::test]
    async fn large_rewrite_reports_a_short_diff() {
        let dir = tempfile::tempdir().unwrap();
        let body: String = (0..200)
            .map(|index| format!("old line {index}\n"))
            .collect();
        std::fs::write(dir.path().join("a.rs"), &body).unwrap();
        let ctx = ToolContext::new(dir.path(), &[]).unwrap();
        let out = run(
            &write::WriteTool,
            &ctx,
            json!({"path": "a.rs", "content": "new line\n"}),
        )
        .await
        .unwrap();
        assert!(
            out.content
                .contains("replaced 200 lines with 1 line (diff omitted)"),
            "{}",
            out.content
        );
        assert!(!out.content.contains("old line 0"), "{}", out.content);
    }

    #[tokio::test]
    async fn write_overwrites_without_prior_read() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.txt"), "old").unwrap();
        let ctx = ToolContext::new(dir.path(), &[]).unwrap();
        let write = write::WriteTool;

        run(&write, &ctx, json!({"path": "a.txt", "content": "new"}))
            .await
            .unwrap();
        assert_eq!(
            std::fs::read_to_string(dir.path().join("a.txt")).unwrap(),
            "new"
        );

        std::fs::write(dir.path().join("a.txt"), "changed outside").unwrap();
        run(&write, &ctx, json!({"path": "a.txt", "content": "again"}))
            .await
            .unwrap();
        assert_eq!(
            std::fs::read_to_string(dir.path().join("a.txt")).unwrap(),
            "again"
        );
    }

    #[tokio::test]
    async fn write_scope_denies_outside_paths_and_allows_inside() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("src")).unwrap();
        std::fs::write(dir.path().join("README.md"), "hello\n").unwrap();
        let reader = ToolContext::new(dir.path(), &[]).unwrap();
        let scoped = reader
            .child_context("worker-1")
            .with_write_scope(WriteScope::new(&["src/**".to_string()]).unwrap());

        run(&read::ReadTool, &scoped, json!({"path": "README.md"}))
            .await
            .unwrap();
        let error = run(
            &write::WriteTool,
            &scoped,
            json!({"path": "README.md", "content": "nope"}),
        )
        .await
        .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("outside this subagent's write scope"),
            "{error}"
        );
        assert_eq!(
            std::fs::read_to_string(dir.path().join("README.md")).unwrap(),
            "hello\n"
        );
        run(
            &write::WriteTool,
            &scoped,
            json!({"path": "src/a.rs", "content": "ok"}),
        )
        .await
        .unwrap();
        assert_eq!(
            std::fs::read_to_string(dir.path().join("src/a.rs")).unwrap(),
            "ok"
        );
    }

    #[tokio::test]
    async fn child_agents_share_undo_and_detect_peer_changes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.txt");
        std::fs::write(&path, "hello\n").unwrap();
        let ctx = ToolContext::new(dir.path(), &[]).unwrap();
        ctx.snapshots().begin_turn();
        let reader = ctx.child_context("worker-1");
        let writer = ctx.child_context("worker-2");

        run(&read::ReadTool, &reader, json!({"path": "a.txt"}))
            .await
            .unwrap();
        run(&read::ReadTool, &writer, json!({"path": "a.txt"}))
            .await
            .unwrap();
        run(
            &edit::EditTool,
            &writer,
            json!({"path": "a.txt", "edits": [{"oldText": "hello", "newText": "changed"}]}),
        )
        .await
        .unwrap();

        let notices = reader.take_workspace_notices();
        assert_eq!(notices.len(), 1, "{notices:?}");
        assert!(
            notices[0].contains("agent worker-2 edited a.txt"),
            "{notices:?}"
        );
        assert!(writer.take_workspace_notices().is_empty());

        let error = run(
            &edit::EditTool,
            &reader,
            json!({"path": "a.txt", "edits": [{"oldText": "hello", "newText": "stale"}]}),
        )
        .await
        .unwrap_err();
        assert!(error.to_string().contains("oldText not found"), "{error}");
        assert!(
            error.to_string().contains("last edited by agent worker-2"),
            "{error}"
        );

        run(&read::ReadTool, &reader, json!({"path": "a.txt"}))
            .await
            .unwrap();
        run(
            &edit::EditTool,
            &reader,
            json!({"path": "a.txt", "edits": [{"oldText": "changed", "newText": "final"}]}),
        )
        .await
        .unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "final\n");

        assert_eq!(ctx.snapshots().undo_last_turn(), 1);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "hello\n");
    }

    /// Offset advertised by the read trailer for continuing a capped read.
    fn next_offset(out: &tilde_core::ToolOutput) -> Option<usize> {
        let rest = out.trailer.split("continue with offset ").nth(1)?;
        rest.trim_end_matches(']').parse().ok()
    }

    #[tokio::test]
    async fn byte_capped_reads_report_next_offset() {
        let dir = tempfile::tempdir().unwrap();
        // 2000 lines of this width overflow the default 48 KiB budget, so
        // every chunk of the default window gets capped by bytes.
        let body = (0..3000)
            .map(|index| format!("line {index} {}", "x".repeat(40)))
            .collect::<Vec<_>>()
            .join("\n");
        std::fs::write(dir.path().join("wide.txt"), &body).unwrap();
        let ctx = ToolContext::new(dir.path(), &[]).unwrap();

        let mut offset = 1;
        let mut reads = 0;
        let mut spilled = false;
        while reads < 10 {
            let out = run(
                &read::ReadTool,
                &ctx,
                json!({"path": "wide.txt", "offset": offset, "limit": 2000}),
            )
            .await
            .unwrap();
            reads += 1;
            let footer = &out.trailer;
            assert!(
                footer.starts_with("[showing lines "),
                "{footer} (content footer moved to trailer)"
            );
            assert!(out.content.len() <= ctx.output_budget().bytes());
            spilled |= out.full.is_some();
            match next_offset(&out) {
                Some(next) => {
                    assert!(next > offset, "offset did not advance: {footer}");
                    offset = next;
                }
                None => break,
            }
        }
        assert!(spilled, "capped read pages should spill their window");
        assert_eq!(reads, 4);

        // Every chunk was capped, yet the tail stays editable.
        run(
            &edit::EditTool,
            &ctx,
            json!({"path": "wide.txt", "edits": [{"oldText": "line 2999 ", "newText": "last "}]}),
        )
        .await
        .unwrap();
        let text = std::fs::read_to_string(dir.path().join("wide.txt")).unwrap();
        assert!(text.ends_with(&format!("last {}", "x".repeat(40))));
    }

    #[tokio::test]
    async fn single_line_wider_than_the_cap_stays_editable() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = ToolContext::new(dir.path(), &[]).unwrap();
        let body = "y".repeat(ctx.output_budget().bytes() + 1000);
        std::fs::write(dir.path().join("min.js"), &body).unwrap();

        let out = run(&read::ReadTool, &ctx, json!({"path": "min.js"}))
            .await
            .unwrap();
        assert!(out.trailer.contains("wider than"), "{}", out.trailer);
        assert!(out.content.len() <= ctx.output_budget().bytes());
        assert!(next_offset(&out).is_none());
        assert!(out.full.is_some());

        run(
            &write::WriteTool,
            &ctx,
            json!({"path": "min.js", "content": "short"}),
        )
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn overlapping_edits_report_both_indices() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.txt"), "alpha beta\n").unwrap();
        let ctx = ToolContext::new(dir.path(), &[]).unwrap();
        let error = run(
            &edit::EditTool,
            &ctx,
            json!({
                "path": "a.txt",
                "edits": [
                    {"oldText": "alpha", "newText": "A"},
                    {"oldText": "alpha beta", "newText": "X"}
                ]
            }),
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(error.contains("edits[0] and edits[1] overlap"), "{error}");
        assert_eq!(
            std::fs::read_to_string(dir.path().join("a.txt")).unwrap(),
            "alpha beta\n"
        );
    }

    #[tokio::test]
    async fn identical_edits_are_ignored_and_all_noop_errors() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.txt"), "alpha\nbeta\n").unwrap();
        let ctx = ToolContext::new(dir.path(), &[]).unwrap();
        let error = run(
            &edit::EditTool,
            &ctx,
            json!({"path": "a.txt", "edits": [{"oldText": "alpha", "newText": "alpha"}]}),
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(error.contains("no changes to apply"), "{error}");
        assert!(error.contains("identical"), "{error}");

        let out = run(
            &edit::EditTool,
            &ctx,
            json!({"path": "a.txt", "edits": [
                {"oldText": "alpha", "newText": "alpha"},
                {"oldText": "beta", "newText": "gamma"}
            ]}),
        )
        .await
        .unwrap();
        assert!(
            out.content.contains("ignored 1 identical edit"),
            "{}",
            out.content
        );
        assert_eq!(
            std::fs::read_to_string(dir.path().join("a.txt")).unwrap(),
            "alpha\ngamma\n"
        );
    }

    #[tokio::test]
    async fn replace_all_and_ambiguous_hints_cover_repeated_matches() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.txt"), "alpha\nbeta\nalpha\n").unwrap();
        let ctx = ToolContext::new(dir.path(), &[]).unwrap();
        let error = run(
            &edit::EditTool,
            &ctx,
            json!({"path": "a.txt", "edits": [{"oldText": "alpha", "newText": "x"}]}),
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(error.contains("not unique"), "{error}");
        assert!(error.contains("Matches:"), "{error}");
        assert!(error.contains("alpha"), "{error}");

        run(
            &edit::EditTool,
            &ctx,
            json!({"path": "a.txt", "edits": [{"oldText": "alpha", "newText": "x", "replaceAll": true}]}),
        )
        .await
        .unwrap();
        assert_eq!(
            std::fs::read_to_string(dir.path().join("a.txt")).unwrap(),
            "x\nbeta\nx\n"
        );
    }

    #[tokio::test]
    async fn not_found_reports_when_new_text_is_already_applied() {
        let dir = tempfile::tempdir().unwrap();
        let replacement = "this is the final replacement line";
        std::fs::write(dir.path().join("a.txt"), format!("{replacement}\n")).unwrap();
        let ctx = ToolContext::new(dir.path(), &[]).unwrap();
        let error = run(
            &edit::EditTool,
            &ctx,
            json!({"path": "a.txt", "edits": [{
                "oldText": "old content that no longer exists",
                "newText": replacement
            }]}),
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(error.contains("oldText not found"), "{error}");
        assert!(error.contains("newText is already in the file"), "{error}");
    }

    #[tokio::test]
    async fn edit_reads_fresh_content_without_a_prior_read() {
        let dir = tempfile::tempdir().unwrap();
        let body = (0..5000)
            .map(|index| format!("line {index}"))
            .collect::<Vec<_>>()
            .join("\n");
        std::fs::write(dir.path().join("big.txt"), &body).unwrap();
        let ctx = ToolContext::new(dir.path(), &[]).unwrap();

        // No prior read is needed: edit reads the file fresh.
        run(
            &edit::EditTool,
            &ctx,
            json!({"path": "big.txt", "edits": [{"oldText": "line 4000", "newText": "x"}]}),
        )
        .await
        .unwrap();
        let text = std::fs::read_to_string(dir.path().join("big.txt")).unwrap();
        assert!(
            text.contains("\nline 3999\nx\nline 4001\n"),
            "edit did not apply"
        );

        // An external formatter rewriting unrelated lines does not block the
        // edit as long as the anchor still matches fresh content.
        std::fs::write(
            dir.path().join("big.txt"),
            format!("{}\nlate", text.replace("line 10\n", "line 10   \n")),
        )
        .unwrap();
        run(
            &edit::EditTool,
            &ctx,
            json!({"path": "big.txt", "edits": [{"oldText": "line 100\n", "newText": "y\n"}]}),
        )
        .await
        .unwrap();
        let text = std::fs::read_to_string(dir.path().join("big.txt")).unwrap();
        assert!(
            text.contains("\nline 99\ny\nline 101\n"),
            "edit did not apply"
        );

        // A stale anchor now fails with a re-read hint instead of a stale-file error.
        let error = run(
            &edit::EditTool,
            &ctx,
            json!({"path": "big.txt", "edits": [{"oldText": "line 4000\n", "newText": "z\n"}]}),
        )
        .await
        .unwrap_err();
        assert!(error.to_string().contains("oldText not found"), "{error}");
    }

    #[tokio::test]
    async fn edit_accepts_common_argument_shapes_and_unicode_punctuation() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.txt");
        std::fs::write(&path, "let label = \u{201c}hello\u{201d};\n").unwrap();
        let ctx = ToolContext::new(dir.path(), &[]).unwrap();

        let out = run(
            &edit::EditTool,
            &ctx,
            json!({
                "file_path": "a.txt",
                "oldText": "let label = \"hello\";",
                "newText": "let label = \"bye\";"
            }),
        )
        .await
        .unwrap();
        assert!(
            out.content.contains("normalized Unicode punctuation"),
            "{}",
            out.content
        );
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "let label = \"bye\";\n"
        );

        run(
            &edit::EditTool,
            &ctx,
            json!({
                "path": "a.txt",
                "edits": [{"old_text": "bye", "new_text": "done"}]
            }),
        )
        .await
        .unwrap();
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "let label = \"done\";\n"
        );
    }

    #[tokio::test]
    async fn edit_reports_match_line_numbers_and_closest_region() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("a.txt"),
            "alpha\nrepeat\nbeta\nrepeat\nlast = 1;\n",
        )
        .unwrap();
        let ctx = ToolContext::new(dir.path(), &[]).unwrap();
        run(&read::ReadTool, &ctx, json!({"path": "a.txt"}))
            .await
            .unwrap();

        let error = run(
            &edit::EditTool,
            &ctx,
            json!({"path": "a.txt", "edits": [{"oldText": "repeat", "newText": "x"}]}),
        )
        .await
        .unwrap_err();
        let message = error.to_string();
        assert!(message.contains("2 matches at lines 2, 4"), "{message}");

        let error = run(
            &edit::EditTool,
            &ctx,
            json!({"path": "a.txt", "edits": [{"oldText": "last = 2;", "newText": "last = 3;"}]}),
        )
        .await
        .unwrap_err();
        let message = error.to_string();
        assert!(message.contains("closest region"), "{message}");
        assert!(message.contains("5\tlast = 1;"), "{message}");
    }

    #[tokio::test]
    async fn edit_matches_lines_ignoring_trailing_whitespace() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.txt");
        std::fs::write(&path, "fn a()\n    let x = 1;   \n}\n").unwrap();
        let ctx = ToolContext::new(dir.path(), &[]).unwrap();
        run(&read::ReadTool, &ctx, json!({"path": "a.txt"}))
            .await
            .unwrap();

        let out = run(
            &edit::EditTool,
            &ctx,
            json!({"path": "a.txt", "edits": [{"oldText": "    let x = 1;\n", "newText": "    let x = 2;\n"}]}),
        )
        .await
        .unwrap();
        assert!(
            out.content.contains("ignored trailing whitespace"),
            "{}",
            out.content
        );
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "fn a()\n    let x = 2;\n}\n"
        );
    }

    #[tokio::test]
    async fn tools_refuse_invalid_utf8() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("latin1.txt");
        std::fs::write(&path, b"caf\xE9\n").unwrap();
        let ctx = ToolContext::new(dir.path(), &[]).unwrap();

        let error = run(&read::ReadTool, &ctx, json!({"path": "latin1.txt"}))
            .await
            .unwrap_err();
        assert!(error.to_string().contains("not valid UTF-8"), "{error}");
        assert_eq!(std::fs::read(&path).unwrap(), b"caf\xE9\n");
    }

    #[tokio::test]
    async fn edit_waits_for_the_file_lock() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.txt"), "one\ntwo\n").unwrap();
        let ctx = Arc::new(ToolContext::new(dir.path(), &[]).unwrap());
        run(&read::ReadTool, &ctx, json!({"path": "a.txt"}))
            .await
            .unwrap();
        let path = ctx.resolve("a.txt", true).unwrap();

        let held = helpers::lock_file(&path).await;
        let handle = tokio::spawn({
            let ctx = Arc::clone(&ctx);
            async move {
                edit::EditTool
                    .execute(
                        &ctx,
                        json!({"path": "a.txt", "edits": [{"oldText": "two", "newText": "2"}]}),
                        CancellationToken::new(),
                    )
                    .await
            }
        });
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        assert!(!handle.is_finished(), "edit ran while the lock was held");
        drop(held);
        handle.await.unwrap().unwrap();
        assert_eq!(
            std::fs::read_to_string(dir.path().join("a.txt")).unwrap(),
            "one\n2\n"
        );
    }

    #[tokio::test]
    async fn edit_preserves_crlf_and_bom() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.txt");
        std::fs::write(&path, b"\xEF\xBB\xBFa\r\nb\r\n").unwrap();
        let ctx = ToolContext::new(dir.path(), &[]).unwrap();
        run(&read::ReadTool, &ctx, json!({"path": "a.txt"}))
            .await
            .unwrap();
        run(
            &edit::EditTool,
            &ctx,
            json!({"path": "a.txt", "edits": [{"oldText": "b", "newText": "c"}]}),
        )
        .await
        .unwrap();
        let bytes = std::fs::read(&path).unwrap();
        assert_eq!(bytes, b"\xEF\xBB\xBFa\r\nc\r\n");
    }

    #[tokio::test]
    async fn read_reaches_outside_workspace_but_writes_and_credentials_stay_denied() {
        let dir = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let target = outside.path().join("notes.txt");
        std::fs::write(&target, "outside text").unwrap();
        let ctx = ToolContext::new(dir.path(), &[]).unwrap();

        let out = run(&read::ReadTool, &ctx, json!({"path": target}))
            .await
            .unwrap();
        assert!(out.content.contains("outside text"));

        let error = run(
            &write::WriteTool,
            &ctx,
            json!({"path": target, "content": "nope"}),
        )
        .await
        .unwrap_err();
        assert!(error.to_string().contains("outside"), "{error}");

        let key = outside.path().join(".ssh").join("id_rsa");
        std::fs::create_dir_all(key.parent().unwrap()).unwrap();
        std::fs::write(&key, "private").unwrap();
        let error = run(&read::ReadTool, &ctx, json!({"path": key}))
            .await
            .unwrap_err();
        assert!(error.to_string().contains("credential"), "{error}");
    }

    #[tokio::test]
    async fn searches_reach_outside_workspace_and_glob_patterns_stay_relative() {
        let dir = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        std::fs::write(outside.path().join("notes.txt"), "outside text\n").unwrap();
        let ctx = ToolContext::new(dir.path(), &[]).unwrap();

        let out = run(
            &grep::GrepTool,
            &ctx,
            json!({"pattern": "outside text", "path": outside.path()}),
        )
        .await
        .unwrap();
        assert!(out.content.contains("outside text"), "{}", out.content);

        let out = run(
            &glob::GlobTool,
            &ctx,
            json!({"pattern": "*.txt", "path": outside.path()}),
        )
        .await
        .unwrap();
        assert!(out.content.contains("notes.txt"), "{}", out.content);

        let error = run(&glob::GlobTool, &ctx, json!({"pattern": "../*.txt"}))
            .await
            .unwrap_err();
        assert!(error.to_string().contains(".."), "{error}");
        let error = run(&glob::GlobTool, &ctx, json!({"pattern": "/etc/*.conf"}))
            .await
            .unwrap_err();
        assert!(error.to_string().contains("absolute"), "{error}");

        let key = outside.path().join(".ssh");
        std::fs::create_dir_all(&key).unwrap();
        std::fs::write(key.join("id_rsa"), "private").unwrap();
        let error = run(
            &grep::GrepTool,
            &ctx,
            json!({"pattern": "private", "path": key}),
        )
        .await
        .unwrap_err();
        assert!(error.to_string().contains("credential"), "{error}");
    }

    #[tokio::test]
    async fn bash_captures_output_and_exit_status() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = ToolContext::new(dir.path(), &[]).unwrap();
        let out = run(
            &bash::BashTool::default(),
            &ctx,
            json!({"command": "printf hi; echo err >&2"}),
        )
        .await
        .unwrap();
        assert!(out.content.contains("exit_code: 0"));
        assert!(out.content.contains("hi"));
        assert!(out.content.contains("err"));

        let out = run(
            &bash::BashTool::default(),
            &ctx,
            json!({"command": "exit 7"}),
        )
        .await
        .unwrap();
        assert!(out.is_error);
        assert!(out.content.contains("exit_code: 7"));

        let started = std::time::Instant::now();
        let out = run(
            &bash::BashTool::default(),
            &ctx,
            json!({"command": "sleep 5", "timeout_ms": 100}),
        )
        .await
        .unwrap();
        assert!(out.is_error);
        assert!(out.summary.contains("timeout"));
        assert!(started.elapsed() < std::time::Duration::from_secs(2));
    }

    #[tokio::test]
    async fn read_tool_resolves_blob_handles() {
        let dir = tempfile::tempdir().unwrap();
        let blob_dir = dir.path().join("blobs");
        std::fs::create_dir(&blob_dir).unwrap();
        let body = "line one\nline two\n";
        let hash = blake3::hash(body.as_bytes()).to_hex().to_string();
        std::fs::write(blob_dir.join(&hash), body).unwrap();
        let ctx = ToolContext::new_with_blob_dir(dir.path(), &[], &blob_dir).unwrap();
        let out = run(
            &read::ReadTool,
            &ctx,
            json!({"path": format!("blob://{hash}")}),
        )
        .await
        .unwrap();
        assert_eq!(out.content, "line one\nline two");
    }

    #[tokio::test]
    async fn grep_and_glob_find_workspace_files() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("src")).unwrap();
        std::fs::write(dir.path().join("src/a.rs"), "fn main() {}\n").unwrap();
        std::fs::write(dir.path().join("src/b.txt"), "nothing\n").unwrap();
        let ctx = ToolContext::new(dir.path(), &[]).unwrap();

        let grep = run(&grep::GrepTool, &ctx, json!({"pattern": "fn main"}))
            .await
            .unwrap();
        assert!(grep.content.contains("src/a.rs"));
        let glob = run(&glob::GlobTool, &ctx, json!({"pattern": "**/*.rs"}))
            .await
            .unwrap();
        assert!(glob.content.contains("src/a.rs"));
        assert!(!glob.content.contains("b.txt"));
    }

    #[tokio::test]
    async fn grep_supports_context_limits_and_line_ranges() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("lib.rs"),
            "one\ntwo\nfn target() {}\nthree\nfour\nfn other() {}\nfive\n",
        )
        .unwrap();
        let ctx = ToolContext::new(dir.path(), &[]).unwrap();

        let context = run(
            &grep::GrepTool,
            &ctx,
            json!({"pattern": "target", "before": 1, "after": 1}),
        )
        .await
        .unwrap();
        assert!(
            context.content.contains("lib.rs-2-two"),
            "{}",
            context.content
        );
        assert!(
            context.content.contains("lib.rs:3:fn target() {}"),
            "{}",
            context.content
        );
        assert!(
            context.content.contains("lib.rs-4-three"),
            "{}",
            context.content
        );
        assert!(!context.content.contains("four"), "{}", context.content);
        assert_eq!(context.summary, "grep: 1 matches");

        let limited = run(
            &grep::GrepTool,
            &ctx,
            json!({"pattern": "fn ", "max_results": 1}),
        )
        .await
        .unwrap();
        assert_eq!(limited.content.lines().count(), 1, "{}", limited.content);
        assert_eq!(limited.trailer, "[1 match limit reached]");

        let ranged = run(
            &grep::GrepTool,
            &ctx,
            json!({"pattern": "fn ", "start_line": 5, "end_line": 6}),
        )
        .await
        .unwrap();
        assert!(
            ranged.content.contains("lib.rs:6:fn other() {}"),
            "{}",
            ranged.content
        );
        assert!(!ranged.content.contains("target"), "{}", ranged.content);
    }

    #[tokio::test]
    async fn todo_supports_incremental_ops_and_single_in_progress() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = ToolContext::new(dir.path(), &[]).unwrap();
        let out = run(
            &todo::TodoTool,
            &ctx,
            json!({"ops": [
                {"op": "add", "text": "first", "status": "in_progress"},
                {"op": "add", "text": "second"}
            ]}),
        )
        .await
        .unwrap();
        assert!(out.content.contains("[~] 1. first"), "{}", out.content);
        assert!(out.content.contains("[ ] 2. second"), "{}", out.content);
        let error = run(
            &todo::TodoTool,
            &ctx,
            json!({"ops": [
                {"op": "update", "id": 1, "status": "in_progress"},
                {"op": "update", "id": 2, "status": "in-progress"}
            ]}),
        )
        .await
        .unwrap_err();
        assert!(error.to_string().contains("at most one"));

        let out = run(
            &todo::TodoTool,
            &ctx,
            json!({"ops": [
                {"op": "update", "id": 1, "status": "completed", "evidence": "cargo test passed"},
                {"op": "update", "id": 2, "status": "in-progress"}
            ]}),
        )
        .await
        .unwrap();
        assert!(out.content.contains("[x] 1. first"), "{}", out.content);
        assert!(out.content.contains("[~] 2. second"), "{}", out.content);
        assert_eq!(out.summary, "todo: 1/2 complete");

        let out = run(
            &todo::TodoTool,
            &ctx,
            json!({"ops": [{"op": "update", "id": 2, "status": "canceled"}]}),
        )
        .await
        .unwrap();
        assert!(out.content.contains("[-] 2. second"), "{}", out.content);
        assert!(!ctx.with_state(|state| state
            .todos
            .iter()
            .any(|item| item.status == TodoStatus::InProgress)));

        let out = run(
            &todo::TodoTool,
            &ctx,
            json!({"ops": [{"op": "remove", "id": 1}, {"op": "add", "text": "third"}]}),
        )
        .await
        .unwrap();
        assert!(out.content.contains("[ ] 3. third"), "{}", out.content);
        assert!(!out.content.contains("first"), "{}", out.content);
    }

    const TINY_PNG: &[u8] = &[
        0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x48, 0x44,
        0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1f,
        0x15, 0xc4, 0x89, 0x00, 0x00, 0x00, 0x0a, 0x49, 0x44, 0x41, 0x54, 0x78, 0x9c, 0x63, 0x00,
        0x01, 0x00, 0x00, 0x05, 0x00, 0x01, 0x0d, 0x0a, 0x2d, 0xb4, 0x00, 0x00, 0x00, 0x00, 0x49,
        0x45, 0x4e, 0x44, 0xae, 0x42, 0x60, 0x82,
    ];

    #[tokio::test]
    async fn read_returns_images_as_normalized_attachments() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("shot.png"), TINY_PNG).unwrap();
        let ctx = ToolContext::new(dir.path(), &[]).unwrap();
        let out = run(&read::ReadTool, &ctx, json!({"path": "shot.png"}))
            .await
            .unwrap();
        assert!(
            out.content
                .contains("Read image file [image/png] at shot.png"),
            "{}",
            out.content
        );
        assert_eq!(out.attachments.len(), 1);
        let block = &out.attachments[0];
        assert_eq!(block.mime.as_ref(), "image/png");
        assert_eq!(block.width, Some(1));
        assert_eq!(block.height, Some(1));
        assert_eq!(block.bytes, TINY_PNG.len() as u64);
        assert_eq!(out.summary, "read shot.png (1×1)");

        let error = run(
            &read::ReadTool,
            &ctx,
            json!({"path": "shot.png", "offset": 1}),
        )
        .await
        .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("offset/limit only apply to text files"),
            "{error}"
        );

        std::fs::write(dir.path().join("blob.bin"), [0u8, 1, 2, 3]).unwrap();
        let error = run(&read::ReadTool, &ctx, json!({"path": "blob.bin"}))
            .await
            .unwrap_err();
        assert!(error.to_string().contains("binary file"), "{error}");

        std::fs::write(dir.path().join("broken.png"), b"\x89PNG\r\n\x1a\nbroken").unwrap();
        let error = run(&read::ReadTool, &ctx, json!({"path": "broken.png"}))
            .await
            .unwrap_err();
        assert!(error.to_string().contains("invalid image"), "{error}");
    }

    #[tokio::test]
    async fn read_returns_pdfs_as_document_attachments() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("spec.pdf"), b"%PDF-1.7\n").unwrap();
        let ctx = ToolContext::new(dir.path(), &[]).unwrap();
        let out = run(&read::ReadTool, &ctx, json!({"path": "spec.pdf"}))
            .await
            .unwrap();
        assert!(
            out.content
                .contains("Read document [application/pdf] at spec.pdf: spec.pdf 9 B"),
            "{}",
            out.content
        );
        assert_eq!(out.summary, "read spec.pdf (PDF)");
        assert_eq!(out.attachments.len(), 1);
        assert_eq!(
            out.attachments[0].modality(),
            tilde_core::Modality::Document
        );
        assert_eq!(out.attachments[0].name.as_deref(), Some("spec.pdf"));

        let error = run(
            &read::ReadTool,
            &ctx,
            json!({"path": "spec.pdf", "limit": 1}),
        )
        .await
        .unwrap_err();
        assert!(error.to_string().contains("not a text file"), "{error}");
    }

    #[test]
    fn registry_is_deterministic() {
        let registry = default_registry();
        let names: Vec<String> = registry.specs().into_iter().map(|spec| spec.name).collect();
        assert_eq!(
            names,
            [
                "bash",
                "edit",
                "glob",
                "goal",
                "grep",
                "index",
                "plan",
                "read",
                "skill",
                "todo",
                "web_search",
                "webfetch",
                "write"
            ]
        );
        assert!(Path::new(".").exists());
    }

    #[test]
    fn search_tool_is_optional() {
        let default = default_registry();
        let with_search = default_registry_with_sandbox_and_search(None, true);
        assert!(!default.specs().iter().any(|spec| spec.name == "search"));
        assert!(with_search.specs().iter().any(|spec| spec.name == "search"));
        assert_eq!(with_search.specs().len(), 14);
    }

    #[test]
    fn active_schema_stays_within_budget() {
        let registry = default_registry_with_sandbox_search_jobs(
            None,
            true,
            Some(Arc::new(jobs::JobManager::new(None))),
        );
        let lazy: std::collections::HashSet<String> =
            registry.lazy_tool_names().into_iter().collect();
        let mut chars = 0usize;
        let mut active: Vec<String> = Vec::new();
        for spec in registry.specs() {
            if lazy.contains(&spec.name) {
                continue;
            }
            chars += spec.name.len() + spec.description.len() + spec.parameters.to_string().len();
            active.push(spec.name);
        }
        assert!(
            chars < 12_000,
            "active tool schemas use {chars} chars across {} tools: {active:?}",
            active.len()
        );
        for deferred in [
            "skill",
            "index",
            "search",
            "web_search",
            "webfetch",
            "goal",
            "plan",
        ] {
            assert!(lazy.contains(deferred), "{deferred} should be deferred");
        }
    }

    #[test]
    fn read_only_registry_excludes_mutation_and_shell() {
        let registry = read_only_registry(true);
        let names: Vec<String> = registry.specs().into_iter().map(|spec| spec.name).collect();
        assert_eq!(
            names,
            [
                "glob",
                "grep",
                "index",
                "read",
                "search",
                "skill",
                "tool_search",
                "web_search",
                "webfetch"
            ]
        );
        assert!(!names.iter().any(|name| name == "bash"));
        assert!(!names.iter().any(|name| name == "write"));
        assert!(!names.iter().any(|name| name == "edit"));
        assert!(!names.iter().any(|name| name == "task"));
        assert!(!names.iter().any(|name| name == "goal"));
    }

    #[test]
    fn worker_registry_allows_edits_and_safe_shell_but_no_nested_agents() {
        let registry = worker_registry(true);
        let names: Vec<String> = registry.specs().into_iter().map(|spec| spec.name).collect();
        assert_eq!(
            names,
            [
                "bash",
                "edit",
                "glob",
                "grep",
                "index",
                "read",
                "search",
                "skill",
                "tool_search",
                "web_search",
                "webfetch",
                "write"
            ]
        );
        assert!(!names.iter().any(|name| name == "task"));
        assert!(!names.iter().any(|name| name == "worker"));
        assert!(!names.iter().any(|name| name == "todo"));
        assert!(!names.iter().any(|name| name == "goal"));
    }
}
