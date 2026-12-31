# Subagents and background jobs

Parallel child agents, their coordination rules and background shell jobs.

## Tools

Subagent tools are enabled by default; `--no-subagent` disables them for a
session. They share one task registry and concurrency limit (20 concurrent child
runs, matching Claude Code's documented default of at least 20; extra calls
queue and cancellation releases queued waiters):
- `task`: read-only explorer with `read`/`glob`/`grep`/`index`/`search`/
  `web_search`/`webfetch`.
- `worker`: write-capable worker with the read tools plus
  `write`/`edit` and `bash` for safe build/test/lint commands. It has no `todo`
  or nested subagent tools and is a
  `Write`-tier tool: plan mode denies it, manual mode asks once per
  worker, and protected project/build/CI files stay coordinator-only.
- `task_result`: inspect or wait for a subagent by id, returning its findings,
  trailer and (once) background child usage.

## Background delivery

Both `task` and `worker` run in the background by default: the call returns a
task id immediately so the coordinator can keep working on other tasks, and the
child report is delivered automatically as an automated event when it finishes
(OpenCode-style `<background-result>` / Claude-style completion notification).
If the coordinator is idle the event wakes it for a new turn; if it is busy the
event queues behind the current turn. Pending reports already delivered at a
turn boundary are batched into one synthetic turn (OpenCode inbox batching, no
artificial debounce timer), so N finished background tasks do not cause N
separate wake turns. Delivery text starts with `[background-task-result]` and
includes the report, summary, trailer and resume hint; the TUI shows it as a
notice rather than a user message. Automatic delivery counts the child's usage
into the session total exactly once (matching Claude's total-cost accounting);
a later `task_result` does not double count it. Pass `background: false` to
wait inline; foreground calls execute concurrently and results return in
source order, and `task_result` with `wait: true` waits inline (suppressing a
duplicate wake-up for that result). They accept optional `model` and `variant`
overrides (otherwise they inherit the session and follow live `/models` and
`/variant` changes). Each child uses its own model's context window and the
normal auto-compaction settings; there is no separate fixed subagent context
cap.

## Turn limits, resume and persistence

There is no default hard turn cap. `max_turns` is optional; when set, the final
allowed turn disables tools and asks the child for a text-only summary (like
OpenCode's final step), then marks the result `partial` instead of failing.
Children also have a soft turn budget (`turn_budget`, default 200 requests): at
the budget the child gets a wrap-up instruction, and at 1.5× the budget it is
forced into a final text-only summary turn and returns a partial result. Set
`turn_budget: 0` to disable the soft budget, or override it per call/profile.
Profiles (`agents/*.md`) accept optional `max_turns` and `turn_budget`
frontmatter fields; per-call `max_turns` and `turn_budget` win.
Partial and completed runs keep their full child transcript and can be resumed
by calling `task`/`worker` again with `resume: <task_id>` plus the follow-up
`prompt`; the resumed run continues under the same task id with all previous
messages and tool results, and a new prompt resets the turn allowance. Child records and transcripts persist under
`<session>.blobs/subagents/agent-<id>.json`. Resuming a session restores the
`/tasks` history, including tasks that were still queued/running when the
previous process exited: those are loaded as `interrupted` and are **never
restarted automatically**; an interrupted/partial child only runs again when
you explicitly resume it (`/tasks send <id> <message>` or `task`/`worker`
`resume: <task_id>`). This intentionally avoids OpenCode's restart recovery
behavior where unknown background agents keep mutating the repository.
Switching sessions (`/resume`, `/new`, `/fork`, `/undo`, `/retry`, `/leaf`)
cancels in-flight children from the old session, rebases blobs/undo snapshots
to the new session and rebuilds `/tasks` for that session. `/resume` and
`/leaf` reload the session's persisted task list without starting any of them;
`/new`, `/fork`, `/undo` and `/retry` start with a clean task view.

## Shared workspace

Shared-workspace coordination is optimistic:
- individual writes are serialized per path by the file lock; peer changes
  arrive as `[workspace notice]` messages.
- `worker` accepts `scope` glob patterns (for example `["src/parser/**",
  "tests/parser.rs"]`); writes/edits outside the scope are denied before
  touching disk while reads stay unrestricted.
- A bounded shared activity log tracks reads/writes with line ranges. When
  another agent edits lines you read, a `[workspace notice]` with an overlap
  marker is injected before your next model turn (and shown as a TUI notice);
  non-overlapping changes are noted without claiming overlap.
- Worker writes join the coordinator's undo snapshot, so `/undo` restores every
  file changed in the turn; worker results end with a `files changed:` trailer.

## Task view

The TUI status bar shows `tasks: N` while background children are active.
`task_result` keeps its inline wait/snapshot semantics, but background reports
are delivered automatically, so the prompt guides the coordinator not to poll
or wait immediately after launching. The TUI shows a live task strip above the
status bar (`tasks: N · Ctrl+B`) with each active child's icon, label, elapsed
time, turn, tokens and current tool; `Ctrl+B` or `/tasks` opens a large
interactive task modal. The list supports ↑/↓ selection, `Enter` for the full
subagent transcript, `a` to include finished tasks, `x`/`s` to stop, `m` to
prefill `/tasks send <id>`, and `Esc` to close; `/tasks all` and `/tasks <id>`
open the corresponding modal directly. The detail modal shows the child prompt,
model, progress, result/trailer/error state and a live, scrollable timeline of
user/assistant messages, tool calls with arguments and outputs, and errors
(↑/↓/PgUp/PgDn, Home/End). `/tasks send <id> <message>` still steers a running
child or resumes a partial/completed/interrupted child in the background with
its saved history, and `/tasks stop <id>` cancels only that task. Interrupted
tasks remain visible in the task list and are marked "not restarted". Headless
print mode keeps the host alive until background children finish and their
wake-up turns complete.

## Worktree isolation

`worker` also supports `isolation: "worktree"`: it runs in a detached temporary
git worktree branched from `HEAD` (under `tcode-worktrees`), leaving the main
checkout untouched. Dirty worktrees stay on disk and the result trailer reports
`worktree:`, `base:` and the changed files for manual integration via git/bash;
clean worktrees are removed automatically. Uncommitted main-checkout changes
are not copied into the worktree.

## Background jobs

Agent background jobs: `bash(background: true)` starts a job (sandboxed only
when `--sandbox` is active); `job` lists/inspects jobs, pages output with
`tail` + `offset`, waits on one or more ids (`wait_mode: any|all|first_failure`),
cancels with `action: cancel`, and cleans old finished jobs with `cleanup`.
Finished jobs wake the agent with a `[background-job-result]` synthetic event
unless an inline `job wait` consumes them. The TUI
`/bg` and `/jobs` share the same manager, so user-started and model-started jobs
are visible to both. At most 8 jobs run at once and only running jobs count
against that cap; finished jobs stay readable for `job output` and are pruned to
the 8 newest. The status bar only shows the running count. Jobs are killed when
the app exits.
