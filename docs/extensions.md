# Extensions

## Skills (`SKILL.md`)

Skills are Markdown instruction files discovered from project and user
directories:

- `.tcode/skills/<name>/SKILL.md`
- `.claude/skills/<name>/SKILL.md`
- `.agents/skills/<name>/SKILL.md`
- `$XDG_CONFIG_HOME/tcode/skills/<name>/SKILL.md`
- `~/.claude/skills/<name>/SKILL.md`, `~/.agents/skills/<name>/SKILL.md`

Frontmatter is a `key: value` block between `---` lines; supported keys are
`name` and `description`. Project skills shadow same-named user skills.

```markdown
---
name: review
description: Review a diff for bugs
---
Inspect the changed files and report concrete defects with file:line references.
```

The system prompt lists available skills in an `<available_skills>` XML block.
The model loads one with the `skill` tool; the loaded prompt includes the
skill's directory so relative references resolve correctly. In the TUI,
`/skills` lists them and `/skill review src/lib.rs` submits the skill body with
arguments as a prompt.

## Custom slash commands

Markdown files in `.tcode/commands/`, `$XDG_CONFIG_HOME/tcode/commands/` or
`~/.claude/commands/` become `/name` commands. Frontmatter supports `name` and
`description`. Placeholders: `$ARGUMENTS`, `$@`, `$1`..`$9`.

```markdown
---
description: Fix one issue and summarize it
---
Fix issue $1. Read the relevant files first. Arguments: $ARGUMENTS
```

Use `/commands` to list them. Built-in commands take precedence; unknown
`/name args` invokes the matching custom command.

## Custom subagent profiles

Markdown files in `.tcode/agents/`, `$XDG_CONFIG_HOME/tcode/agents/` or
`~/.claude/agents/` define `agent_<name>` tools:

```markdown
---
name: tester
description: Runs tests and fixes failures
tools: read, glob, grep, edit, bash
model: deepseek-flash
variant: high
thinking: on
---
You run the test suite and fix failures inside your scope. Report changed files.
```

- `tools` is a comma/space-separated list: `read`, `glob`, `grep`, `index`,
  `search`, `write`, `edit`, `bash`, `skill`, `todo`, `plan`, or `*`.
- Profiles without write/edit/bash are read-only and run with the read-only
  approver; others use the worker boundary (protected paths denied, bash limited
  to safe commands).
- `model`, `variant` and `thinking` set defaults when the tool call does not
  override them.

The built-in `worker` also has `bash` for safe build/test/lint commands and is
sandboxed when `--sandbox` is active. Both `task` and `worker` remain available
unless `--no-subagent` is passed.

## Runtime plan mode (read-only mode)

`plan` is the read-only approval mode: read tools and the `plan` tool are
allowed; all other writes and exec are denied. `/plan <task>` switches to
`plan` mode, sends the planning instruction and lets the model write
`.tcode/plans/plan.md` through the `plan` tool.

- `/plan` — status and usage.
- `/plan approve` — reads the saved plan, restores the previous mode and starts
  implementation with the approved plan.
- `/plan discard` — removes the plan file and exits plan mode.
- `/plan off` — exits plan mode without touching the file.
- `/mode` or Shift+Tab cycles `manual → auto → yolo → plan → manual`.

Headless `--plan -p ...` starts in plan mode and allows only read tools plus the
`plan` tool.

## TUI review, search, cache and logs

- `/diff` opens a hunk review palette (`Enter`/`a` accept, `r` reverse-apply the
  hunk with `git apply --reverse`, `Esc` close). `/diff raw` prints the previous
  text summary.
- `/search <query>` and `Ctrl+F` search history, live and pending transcript
  cells. Recent tool outputs and commands are included.
- `/cache` shows cache hit rates, prefix fingerprints, drift detection and the
  latest request diagnostics inside the `/usage` modal; `/cache clear` resets
  the diagnostics.
- `/doctor` shows logging state; `--verbose` writes JSONL logs.
- `bash` output is minimized per command (cargo, git status, pytest, go test,
  JS test runners) and the raw output is spilled to a `blob://` handle when
  minimized.

## Edit and diagnostics

`edit` matches exact text first, then whole lines ignoring trailing whitespace,
then whole lines ignoring leading/trailing indentation; ambiguous matches list
line numbers and missing text shows the closest region. After `write`/`edit`,
configured `[lsp.<name>]` servers append diagnostics to the tool result.
