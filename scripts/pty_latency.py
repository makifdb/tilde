#!/usr/bin/env python3
"""Measure TUI time-to-first-frame and time-to-first-input in tmux.

tmux gives us a real TTY (including CPR responses), unlike script(1), which
does not answer ESC[6n. The probe is deliberately small and shell-free apart
from tmux itself.
"""

from __future__ import annotations

import os
import statistics
import subprocess
import sys
import time

BIN = os.path.abspath(sys.argv[1] if len(sys.argv) > 1 else "target/release/tilde")
RUNS = int(os.environ.get("RUNS", "5"))
SESSION = f"tilde-latency-{os.getpid()}"


def tmux(*args: str) -> str:
    return subprocess.run(
        ["tmux", *args], check=False, capture_output=True, text=True
    ).stdout


def capture() -> str:
    return tmux("capture-pane", "-p", "-S", "-200", "-t", SESSION)


def wait_for(needle: str, timeout: float = 2.0) -> float | None:
    started = time.perf_counter()
    while time.perf_counter() - started < timeout:
        if needle in capture():
            return (time.perf_counter() - started) * 1000
        time.sleep(0.005)
    return None


def run_once() -> tuple[float, float]:
    tmux("kill-session", "-t", SESSION)
    tmux("new-session", "-d", "-s", SESSION, "-x", "120", "-y", "40", f"{BIN} --tui")
    try:
        first_frame = wait_for("›")
        if first_frame is None:
            raise RuntimeError("first frame did not appear")
        tmux("send-keys", "-t", SESSION, "x")
        first_input = wait_for("› x")
        if first_input is None:
            raise RuntimeError("typed input did not echo")
        return first_frame, first_input
    finally:
        tmux("send-keys", "-t", SESSION, "C-d")
        tmux("kill-session", "-t", SESSION)


def main() -> int:
    if subprocess.run(["which", "tmux"], capture_output=True).returncode != 0:
        print("tmux not installed", file=sys.stderr)
        return 2
    frames = []
    inputs = []
    for index in range(RUNS):
        frame, typed = run_once()
        frames.append(frame)
        inputs.append(typed)
        print(f"run {index + 1}: first_frame={frame:.2f}ms first_input={typed:.2f}ms")
    print(
        f"median first_frame={statistics.median(frames):.2f}ms "
        f"median first_input={statistics.median(inputs):.2f}ms "
        f"(runs={RUNS})"
    )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
