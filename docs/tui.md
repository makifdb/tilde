# TUI reference

Screen behaviour, keys, model picker and slash commands of the fullscreen TUI.

## Startup and sessions

Bare `tilde` in an interactive terminal (or `tilde --tui`) opens the TUI. The
provider comes from config when set and falls back to `mock` until one is
configured; the launcher written by `scripts/install_tilde.sh` passes
`--provider deepseek` unless config names a provider. It restores the saved TUI
mode (auto by default, with the
auto reviewer). It reads provider credentials from the configured auth store (OS
keyring or `auth.json`) and needs no shell environment variable.
`TILDE_PROVIDER`, `TILDE_MODEL`, `TILDE_VARIANT` and `TILDE_THINKING` override
`~/.config/tilde/config.toml` when set. Set `TILDE_MODE=manual` to start in
manual approval mode, or `TILDE_AUTO_REVIEW=0` for deterministic auto without
reviewer calls. TUI sessions
auto-save under `$TILDE_SESSION_DIR/<project>-<hash>/session-<timestamp>.jsonl`
(default: `$XDG_DATA_HOME/tilde/sessions`, then
`~/.local/share/tilde/sessions`); the project bucket is derived from the
canonical working directory. `.tilde/` in a repository is only for project
permission rules. After the first completed turn a small
provider request generates a short session title. `/resume` lists previous
sessions by title and relative age, not by file path. Pass `--no-session` to keep
a session in memory. Type `/` in the TUI to
open the command palette; `Tab` (or `→` at the end of the line) completes the highlighted
command without running it, and `Enter` runs it. The completion suffix appears in gray after
the cursor. `/models` opens the model picker (catalog and prices); choosing a
model with thinking support then opens its variant picker (`off`, `low`, `high`,
`max`). `Alt+T` cycles the current model's variant without opening a menu, and
`/variant [off|low|high|max|default]` selects one directly. `/models`,
`/variant` and `/thinking on|off` also work while a run is active: a
same-provider change is shown in the picker/status bar and applied on the next
provider request of the active run. Switching providers requires an idle agent
(abort with `Esc` or wait for the run to finish). The statusline shows
the effective level (for example `deepseek-flash:high`). Thinking content is
streamed and stored with the turn; `Ctrl+T` shows or hides the dim `∴` blocks,
`/thinking on|off` enables or disables model thinking, writing `thinking` to
the user config while keeping the last variant level, and
`/thinking show|hide` sets visibility directly. Visibility is saved as
`show_reasoning` and restored on the next TUI start. The variant and thinking
toggle are recorded in the session and restored on `/resume`; `--variant` / `--thinking`
(or `TILDE_VARIANT` / `TILDE_THINKING` for `tilde`) set the startup choice. The current model is marked `●`; use ↑/↓ +
Enter to select, Esc to close. You can also set `TILDE_MODEL` when
launching if you want a different default.

## Screen, composer and attachments

`tilde` opens a Claude-style **fullscreen** TUI (alternate screen, PageUp/PageDown
or mouse-wheel scroll; drag selects text and copies it on release). Scrolling up
stays put while the model streams: the viewport and the rows under the cursor keep
their position (even when the streaming message completes and moves into the
committed transcript), and the statusline shows a clickable `↓ back to bottom · Esc`
chip (`↓ new activity · Esc` once tokens arrived while you were reading), degrading to
shorter labels on narrow terminals; clicking the chip, `Esc`, or `Ctrl+End`
jumps back to the latest output (`Ctrl+Enter` does too while scrolled), as does
sending a new prompt. Long sessions
open with the latest window and page older history from the session file as you
scroll near the top, keeping the reading position anchored; loaded history pages
are kept in a bounded LRU window and reloaded on demand; tool calls default to
**quiet** cards: a one-line `●` header and a `⎿` result line with a blank line
between cards. Write and edit cards show a line-numbered diff preview with `+`/`-`
gutter signs and subtle add/remove tints: the header carries `+A -R` counts, and
the collapsed preview keeps changed rows plus nearby context (up to 8 lines,
ending with `… +N more lines · Ctrl+O`); other calls keep their body hidden.
`/settings` lets you pick the edit diff style (`gutter_inline`, `inline`,
`side_by_side`, `gutter`, `dual`, `classic`) with a live preview above the picker;
it is saved as `edit_diff_style` and defaults to `gutter_inline`. `/theme` picks a
TUI palette (`auto`, `dark`, `light`, `contrast`); `auto` follows the terminal
background from `COLORFGBG` (dark fallback). The choice is saved as `theme` and
applies immediately, including syntax colors and cached transcript rows. While
a tool is running, its card shows the last lines of streamed output (for
example `bash` progress) before the final result replaces the live card.
`/toolcalls full` widens previews (Bash tail, Grep/Glob/Search/Index head,
Write/Edit diff up to 12 lines); failed calls always show their error tail. Long
headers and tool-output preview lines are clipped with `…` instead of hard-wrapped,
so one output line never becomes a wall of broken paths; diff rows wrap under a
hanging gutter instead. Consecutive
read-only calls in one step, including shell commands the permission layer
classifies as safe, collapse into one `● Explored · 2 reads, 2 commands` card:
reads merge into a single `⎿ Read a, b`, other actions stay one per line, and
raw output is left to `Ctrl+O`. `Ctrl+O` expands **every** tool card in place
(full output and diffs) and pressing it again collapses them all; the transcript
itself is unchanged. Slow calls append elapsed time (for example
`⎿ exit 0 · 1.2s`); fast calls omit it. While a tool runs, the statusline names it
(`⠧ Bash(cargo test) · 2s`) instead of leaving a half-written card. The composer
and finalized user messages
use a darker block background (`48;5;236`) so your input is visually distinct;
the composer itself is framed without a background fill and grows with your text.
Long input soft-wraps at the composer edge (word-aware, a word wider than the box is
split), the cursor follows the wrap onto the next visual line, and the box stops
growing at six rows: the `↑`/`↓` counters show how many rows are scrolled out of view.
Assistant Markdown renders styled: headings, bold/italic, inline and fenced code,
lists, quotes, tables and links show without raw `**`, backticks, pipe rows or
fence markers. Fenced code blocks show a dim language label and are syntax
highlighted by Syntect's bundled TextMate grammars (200+ languages, including
Rust, Python, JavaScript/JSX, TypeScript/TSX, Go, Bash, JSON, TOML, YAML, HTML,
CSS, SQL, C/C++, Java, Ruby, PHP and C#).
Thinking/reasoning blocks render as muted italic Markdown, so their headings,
lists, inline code and fenced code blocks render normally (code blocks keep
their background, language label and highlighting instead of being italicized
as plain text).
`Enter` sends; `Shift+Enter` (or `Ctrl+J` where the terminal cannot report the
Shift modifier) inserts a newline. Arrow keys, `Home`/`End`, `Backspace` and
`Delete` edit the composer at the cursor. `Ctrl+Z` undoes; `Ctrl+W` and
`Alt+Backspace` delete a word; `Ctrl+Left/Right` or
`Alt+Left/Right` move by word; `Ctrl+K` / `Ctrl+U` kill to line end/start and
`Ctrl+Y` yanks. `Ctrl+A` / `Ctrl+E` move to line start/end, and `Alt+B` / `Alt+F` /
`Alt+D` work like `Alt+Left` / `Alt+Right` / `Alt+Delete`. `Ctrl+C` aborts the active run; when idle it clears the composer
draft (recoverable with `Ctrl+Z`), and pressing it twice on an empty composer
quits; `Esc` does the same when idle. The second press counts only while the hint
is visible. Multi-line paste is preserved, and ↑/↓ recall
previously sent prompts when the cursor is on the first/last composer row
(including rows created by wrapping).
While a run is active, `Enter` steers the current run: the message is delivered at
the next safe point (after the current tool call or model response, before the
next model request); queued steering also skips the remaining tool calls in the
current batch with `not executed: steered` results. `Alt+Enter` (or `Ctrl+Q`)
queues a follow-up for after the run. Setting `interrupt_on_steer = true` (or the
`Interrupt stream on steer` toggle in `/settings`) cuts an in-flight model
stream as soon as a steer arrives and re-requests immediately with the partial
answer preserved. Queued messages stay in a pending band above the composer
until the agent actually admits them, then enter the transcript at that point;
`Alt+Up` (`Shift+Up` or `Ctrl+Up`) or clicking a band row recalls a queued message
into the editor, `/queue` lists the queue (`/queue clear` drops it), and an empty
`Enter` (or `Esc`) aborts the active run so queued steering is sent next.
`/keys` lists the global bindings. The `/` and `@` palettes work during a run;
commands that need an idle agent are dimmed and do not run until it ends.
Type `@` to open the workspace file palette; Tab or Enter inserts the selected
path. Selecting an image or PDF attaches it instead of inserting the path.
`Ctrl+V` pastes an image from the clipboard as an attachment (or falls back to
clipboard text), and pasting a single existing image/PDF path — including a file
dragged into the terminal — attaches it too. The strip above the composer shows
what will be sent; Backspace in an empty composer removes the last draft
attachment. Images are normalized to PNG/JPEG/WebP/GIF (at most 2000 px per edge,
4.5 MiB base64 each); PDFs are stored inline up to 10 MiB base64; 8 attachments
and 20 MiB base64 per prompt. They are sent as `image_url` / `file` content parts
to models that accept them; known DeepSeek catalog models reject PDFs up front
and non-vision models omit images with a placeholder. Requests keep the newest
images (16 per request / 20 MiB base64, older ones replaced with placeholders),
duplicate re-reads are not resent, and a tool card warns when the current model
cannot consume an attachment. Text and code files stay on `@path` and the `read`
tool; the model can also open workspace images and PDFs itself with `read` — the
result comes back as a tool-result attachment, lowered to a follow-up user
message on Chat Completions wires. Set `TILDE_ASSISTANT_AFTER_TOOL_RESULT=1`
to insert an assistant bridge between tool results and the following user message
for strict Mistral-style hosts. `Ctrl+R` searches sent prompts backwards; Enter
accepts the match and Esc restores the draft.
Manual-mode write/exec approvals and explicit `ask` rules
use a cyan-bordered Permission modal matching the model and auth overlays. It
shows the full command (no `...` truncation), write content, or edit previews,
plus risk/tier metadata and a selectable action list (`Allow once` is preselected;
↑/↓ + Enter, or `y`/`a`/`A`/`n`). A request taller than the modal scrolls with
`PageUp`/`PageDown`, `Home`/`End` or the mouse wheel, a counter shows how many
lines are hidden, and the risk line stays visible. When the modal, or the plan
review after a run, opens while you are typing or a draft is in the composer,
typed keys keep going to the draft and `Enter` does nothing until you pause for
0.7 seconds. Any such modal ignores decision keys for its first 0.4 seconds, and
typing a letter that is not one of its shortcuts continues the draft too; `Esc` and `Ctrl+C` work immediately. While the agent is
working, the statusline shows an animated spinner and elapsed seconds
(`⠧ running · 2s`), plus a `⠧ working…` line when no text is streaming. Token
and token/cache/cost totals are on demand via `/usage`, not in the statusline. The
TUI has no turn cap by default; print mode defaults to 100. `--max-turns N` sets a cap
(0 = unlimited).
Remove stored credentials with:

## Model picker and credentials

Inside the TUI, type `/` to open the command palette and choose `/models`.
The picker opens with the cursor on `All models`, followed by `Authenticated`
and `Not configured` provider sections from the active catalog. Up to five
recently selected models appear under a `Recent` section at the top of the
picker and of model lists, newest first, persisted as `recent_models` in the
user config. `All models`
contains only models from authenticated providers; the combined list prefixes
each model with its provider (`provider/model`), so the same model id can appear
under multiple providers. Each provider list shows its models with context,
off-peak pricing, status and updated date. Type to filter the current list
(space-separated terms match provider, id, name and details); Backspace edits,
Ctrl+U clears, and Esc clears the filter before going back. Use ↑/↓ and Enter to
select and Esc to return to the provider list. Selecting a provider from
`Not configured` opens the API key prompt inline (the modal shows the provider's
key page, `Ctrl+O` opens it in a browser); saving returns to that provider's
model list and refreshes the catalog when needed, while `Esc` returns to the
scope picker. Selecting a model from another authenticated provider switches
the session provider in place.
`/models refresh` fetches the online catalog on demand. The catalog combines
models.dev v2 provider shards (`deepseek`, `openai`, `anthropic`, `gemini`),
OpenRouter, OpenGateway and OpenCode model lists and FlyRouter `GET /api/pricing` when
that provider is active or has a configured credential, a disk cache, local overrides and a bundled fallback.
`/auth` opens the provider credential list (already authenticated providers are
grouped at the top); select a provider to paste an API key without leaving the
session, and the next turn uses it immediately.

## Commands and status bar

In the TUI, typing `/` opens the command palette. `/models` selects a model and
then its thinking variant; `/variant` changes only the variant. `/thinking`
toggles the dim reasoning blocks and persists the choice (Ctrl+T does the same),
while `/thinking on|off` toggles model thinking and persists it to the user
config. `/mode` lists/selects approval modes (`manual`, `auto`, `yolo`, `plan`);
Shift+Tab cycles them and both persist the choice to the user config. `--tui`
restores the saved mode (default `auto`); `--plan` starts in plan mode,
`--yes` in yolo mode and `--manual` in manual mode; explicit flags win. The
mode and effective variant are always visible in the status bar (for example
`deepseek-flash:high  ● ready · auto`), followed by the current folder and,
inside a git work tree, the branch as `folder:branch` (`*` marks uncommitted
changes; detached HEAD shows `@<short-sha>`).
`/permissions` lists rules, session grants and recent auto-review blocks;
`/permissions clear` revokes session grants and blocks but keeps persistent
rules. `/usage` shows session input/output/cache totals, cache hit rate, the
per-request recorded cost at each call's peak/off-peak tier, the configured
cost cap and an estimated per-tool
output breakdown for the current transcript (calls, estimated tokens, truncated
and spilled counts); the same modal includes prompt-cache read/write, hit rate,
uncached input and cached-vs-uncached input rates (`/cache` opens it too,
`/cache clear` resets cache diagnostics); `/doctor` shows version, provider,
model, mode, base URL, effective auth source (masked, never the raw key),
config/auth paths, context window and tool output budget; `/context` shows the
context window, last request size, compaction threshold, wall-time cap and
message count, while `/context files` lists the loaded AGENTS.md/CLAUDE.md
files, imports and warnings.
`/mcp` lists configured MCP servers with trust/OAuth status and tools; `/mcp
<name>` shows one server, `/mcp reconnect [name]` reconnects connected servers,
and `/mcp trust <path>` pins an MCP config file. `/theme` chooses the TUI
palette (`auto|dark|light|contrast`) and persists it to the user config.
`/toolcalls quiet|full` sets the tool-card density; `/keys` lists global bindings
and `/help` lists local commands grouped by category. `--max-cost-usd` warns at 80% and stops with a budget
error when the estimated session cost reaches the cap; `--max-wall-seconds` does
the same for one run. Cost caps need embedded model pricing (DeepSeek today);
unknown models get a notice and the cost cap is ignored.

## Session commands

Session commands in the TUI:
- `/resume` lists sessions newest-first with title, message count and age
  details. Type to filter by title or first message, navigate with
  arrows/PgUp/PgDn/Home/End, press `Enter` to open, or press `Delete` twice to
  remove the selected session.
- `/new` clears the screen and resets the conversation; the next message
  starts a new session. With an active session it creates a sibling
  `*-new-<timestamp>.jsonl` only when that message is sent.
- `/undo` removes the latest user turn and everything after it, and restores
  the workspace to the checkpoint captured at the start of that turn: files
  modified or deleted by `write`, `edit` or `bash` are restored, newly created
  files and empty directories are removed, and symlinks are restored.
  Gitignored files fall back to `write`/`edit` pre-images. Only the latest 20
  turn checkpoints are kept. With an active session the active leaf is rewound
  in the existing session log (no sibling copy is created); the undone branch
  stays reachable through `/leaf` and `/tree`.
- `/retry` removes the latest turn, restores its workspace checkpoint, rewinds
  the active leaf in place, and reruns its user prompt; the old answer is not
  duplicated in the transcript.
- `/fork` copies the current conversation into a sibling `*-fork-<timestamp>.jsonl`
  session and switches to it; the title gets a `(fork)` suffix.
- `/btw [question]` opens a large side-fork modal that shows the inherited
  conversation above the side turns. The modal loads the recent inherited
  history and pages older messages on demand; the fork gets the current
  conversation as model context and runs with the same model, tools,
  permissions and sandbox, so it can read files/search/run commands without
  adding anything to the main transcript. The fork session records only its
  own turns until promotion or save. `/btw` without a question opens the modal
  composer; `/btw <question>` starts immediately. Follow-up questions continue
  the same fork, `Esc` cancels a running side fork (the main run keeps going),
  `Ctrl+P` promotes the fork into the main conversation (deferred until an
  active main run finishes, materializing the inherited history into the
  promoted session then), and `Ctrl+S` saves the current side fork as a
  standalone sibling `*-btw-*` session — materializing inherited history,
  side turns, blobs and undo turns without switching the main conversation; it
  then appears in `/resume` (also deferred while the main run is active).
  Closing the modal without saving or promoting discards the fork and its
  session files. Nested `task`/`worker` tools are excluded so subagent state
  cannot leak into the main `/tasks` view. Workspace writes or shell side
  effects already made by the fork remain if it is discarded.
- `/tree` prints the active session's id/parent/role/leaf tree.
- `/leaf <entry-id>` switches to that entry and starts a new branch from it.
- `/diff` opens a hunk review palette (`a`/Enter stage the hunk with
  `git apply --cached`, `r` reverse-apply the hunk with `git apply --reverse`,
  Esc close); `/diff raw` prints the previous status/stat/diff text summary.
- `/review [<branch> | commit <ref>]` starts a background reviewer subagent on
  the uncommitted changes, on everything since the merge base with `<branch>`
  (uncommitted changes included), or on one commit. Untracked files are part of
  the first two. The reviewer has its own context and no write or edit tool; it
  reads the change with git and reports bugs with severity and `path:line`. You
  can keep working meanwhile: progress is in `/tasks`, and the report wakes the
  main agent, which presents it without fixing anything until you ask. Typing the
  command is the approval, so manual mode does not ask again; plan mode refuses
  it. With `--no-subagent` the main agent does the review in the conversation. A
  custom `review` command takes precedence.
- `/search <query>` (or `Ctrl+F`) searches history, live and pending transcript
  cells, including commands and recent tool output. `Ctrl+F` sets the current
  draft aside and brings it back once the search is run or erased.
- `/goal <objective>` starts an autonomous session goal persisted in the
  session log; the objective is free-form (including multiple lines). Running
  `/goal <objective>` again replaces the goal with a fresh one; session-level
  usage is preserved while goal-local tokens/time/budget reset. `/goal` shows
  the current summary; `/goal pause`, `/goal resume`, `/goal drop` and
  `/goal budget <N|off>` control the lifecycle. While active, tilde keeps
  starting goal turns until the model marks the goal complete or blocked via
  the `goal` tool, the token budget is exhausted, the goal is paused/aborted,
  or the no-progress guard stops the loop. `--goal <objective>` (plus optional
  `--goal-budget <tokens>`) starts a goal from the CLI; goals are paused on
  cold resume and incompatible with plan mode.
- `/plan <task>` enters plan mode, the read-only mode (the `plan` tool writes
  `.tilde/plans/plan.md`); `/plan review` opens the plan review modal (Enter
  approve and seed todos, `a` annotate, `r` refine, `d` discard); `/plan
  approve` restores the previous mode and implements the saved plan, `/plan
  discard` removes it, `/plan off` exits.
- `/skills` lists discovered `SKILL.md` files and `/skill <name> [args]` loads
  one; `/commands` lists custom `.tilde/commands/*.md` commands and `/name
  args` expands them. Hooks, skills, commands and custom `agent_<name>` profiles
  are documented in [docs/extensions.md](extensions.md).
- `/copy` copies the last assistant response to the clipboard; confirmation is a
  two-second toast above the composer, not a transcript line.
- `/resume` opens a model-style picker with the other `.jsonl` sessions in the
  current session's project bucket (or the current directory's bucket when no
  session is active). Each row
  shows the AI-generated session title (or the first user message as fallback)
  and a relative age; file paths are not shown.
- `/rename <title>` stores a title in the session JSONL; it appears in the
  resume picker and `/usage`.
- `/compact` manually compacts the conversation (the manual command is a no-op
  with a "nothing to compact" notice when there are too few messages).
- `/init` asks the model to inspect the repository and create or update the
  effective instruction file in the current directory (`AGENTS.override.md`
  when present, otherwise `AGENTS.md`). It needs write access (`manual`, `auto`
  or `yolo`; not `--plan`).
- `/export [path]` writes a Markdown transcript; the default is
  `tilde-export-<timestamp>.md`.
- `/bg <command>` starts a background shell command (max 8 running jobs; the
  opt-in sandbox wraps it when `--sandbox` is active). `/jobs` lists the running
  jobs, `/jobs all` adds finished ones, `/jobs <id>` shows capped stdout/stderr,
  and `/jobs kill <id>` kills the process group. The status bar shows `jobs: N`
  only while N jobs are still running; finished jobs keep their output readable
  but are pruned to the 8 newest. Jobs are kept across `/new` and `/resume`
  because they are real processes, and are killed when the TUI exits.
- `!<command>` opens an interactive shell modal in the workspace without
  waking the agent and without an approval prompt; the opt-in sandbox wraps it
  like `/bg`. Commands run on a PTY sized to the modal body so prompts that
  need a terminal (`brew update`/`brew upgrade` confirmation, `sudo`/`ssh`
  passwords, `read`) accept keyboard input. Output streams live (ANSI/OSC
  stripped, CRLF normalized) into a scrollback with the command, its output
  and non-zero exit codes; while a command runs, keys go to the child and
  `Esc` cancels the process group, `Ctrl+C` is sent to the child. When idle,
  the modal returns to the command prompt: use `↑/↓` history, `cd` (persists
  across commands in the modal), `clear`/Ctrl+L to clear the scrollback, and
  `exit` to close. `Ctrl+S` shares the last completed command's bounded,
  sanitized result with the model for its next prompt (default is local-only).
  Full-screen terminal applications (`vim`, `htop`) are not supported yet.
  The status bar shows `!<command> · Ns` while it runs, and the initial
  command is recorded in input history for Up-arrow recall.
- `/tasks` lists active subagents with live turn/tool/token progress; `/tasks
  all` adds recent finished tasks (kept up to 16), `/tasks <id>` shows details
  and result, `/tasks send <id> <message>` injects a steering
  message at the child's next turn, and `/tasks stop <id>` cancels
  only that subagent. The status bar shows `tasks: N` while N tasks are active.
  In the task list, `Enter` opens the transcript, `←/→` there moves to the
  previous or next listed task, and `m` starts a message to the task; an
  unsent composer draft returns once that message is sent or erased.
- `/usage` opens the session report: usage from assistant and
  tool-result messages including child subagents, cache hit rate and cost,
  estimated tool-output tokens per tool with truncated/spilled counts, plus
  prompt-cache read/write totals, uncached input, cached-vs-uncached input
  rates, cached-input savings versus uncached pricing, the current
  system/tools prefix fingerprint, drift since the previous request, and
  per-turn miss/low-hit diagnostics that label compaction requests and name
  prefix changes such as compaction rewrites or shortened histories (`/cache`
  opens the same modal, `/cache clear` resets diagnostics).
- `/doctor` shows provider/model/mode, sandbox, auto-review, subagent
  availability, base URL, auth source without revealing the key, config/auth
  paths, catalog source/age/cache/errors, logging level/path, context window,
  tool output budget and session.
- `/update` downloads, verifies and installs the latest release, then restarts
  the TUI into the new binary and resumes the current session. It refuses to
  run while a turn, background job, subagent, `!` shell command, `/btw` side
  question or active goal is in flight, and refuses to restart an unsaved
  `--no-session` conversation. A restart is also postponed if work starts while
  the download runs; the new binary stays installed for the next launch. The
  Homebrew-managed install reports `brew upgrade tilde` instead of replacing
  the binary. `TILDE_UPDATED_FROM` carries the old version into the relaunched
  process, which prints one `updated tilde <from> -> <to>` line.
- `--verbose` (or `--log-level info|debug --log-file FILE`) writes JSONL
  diagnostics; `TILDE_LOG_LEVEL`/`TILDE_LOG_FILE` configure it.
- `/context` shows context window usage, compaction threshold and message count;
  `/context files` lists loaded instruction files, imports and warnings.
Session-changing commands require an idle agent; press `Esc` to cancel an active run first. `/models`, `/variant` and `/thinking on|off` are allowed during a run and apply to the next provider request (same-provider models only).
