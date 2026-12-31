#!/usr/bin/env bash
# Shared tmux helpers for the PTY smoke scripts.

# Waits until the fullscreen TUI has drawn its status bar.
wait_for_tui() {
  local session="$1" tries="${2:-80}"
  for _ in $(seq 1 "$tries"); do
    tmux capture-pane -p -S -200 -t "$session" 2>/dev/null | grep -q 'ctx ' && return 0
    sleep 0.1
  done
  return 1
}

# Waits until the captured pane matches the given grep pattern.
wait_for_text() {
  local session="$1" pattern="$2" tries="${3:-80}"
  for _ in $(seq 1 "$tries"); do
    tmux capture-pane -p -S -200 -t "$session" 2>/dev/null | grep -q -- "$pattern" && return 0
    sleep 0.1
  done
  return 1
}
