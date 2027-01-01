#!/usr/bin/env python3
"""Compare tilde against other coding-agent TUIs on local, model-independent metrics.

Everything measured here is local overhead: process start, TUI first frame,
first keystroke echo, idle RSS and the round trip of one prompt against a local
mock LLM. Real model latency is deliberately excluded; the mock endpoint adds a
fixed delay so the remaining time is the agent's own work.

Agents: tilde, omp, pi, codex, claude, grok, opencode, smelt, fx, typ0.

Usage:
    bench/setup_agents.sh          # install agents into ~/.cache/agent-bench
    python3 bench/compare_agents.py [--runs N] [--out report.json] [--only tilde,omp]

Every agent runs with an isolated HOME/config under a temp dir, so personal
sessions, onboarding, update checks and API keys never leak into the numbers.
A HOME guard snapshots the real user dirs and fails the run if anything
changed; `BENCH_SANDBOX=1` additionally wraps the agent in a seatbelt profile
that denies writes outside the temp dir (off by default: sandbox-exec adds
~5 ms to process start). Agent binaries are never installed on PATH;
override their paths with TILDE_BIN, OMP_BIN, PI_BIN, CODEX_BIN, CLAUDE_BIN,
GROK_BIN, OPENCODE_BIN, SMELT_BIN, FX_BIN, TYP0_BIN or AGENT_BENCH_DIR.
"""

from __future__ import annotations

import argparse
import json
import os
import shutil
import statistics
import subprocess
import sys
import tempfile
import time
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
MOCK = Path(__file__).resolve().parent / "mock_llm.py"
BENCH_DIR = Path(os.environ.get("AGENT_BENCH_DIR", os.path.expanduser("~/.cache/agent-bench")))
PORT = int(os.environ.get("BENCH_PORT", "8787"))
MOCK_DELAY_MS = int(os.environ.get("BENCH_DELAY_MS", "50"))
# Distinctive reply so a TUI capture can find the answer in the transcript.
MOCK_REPLY = os.environ.get("BENCH_REPLY", "bench-ok")
# Tool-call mode: the first mock response calls a tool (picked from the agent's
# own schema) and the second answers with text, so the tool path is measured.
TOOL_CALL = os.environ.get("BENCH_TOOL_CALL", "0") == "1"
# Distinctive prompt typed into the TUI so the capture can find it unambiguously.
TUI_PROMPT = "benchprompt"
# Seconds to let an idle TUI settle before sampling RSS.
RSS_SETTLE_SECONDS = float(os.environ.get("BENCH_RSS_SETTLE", "5"))
# Seatbelt sandbox on macOS. Off by default: wrapping every process in
# sandbox-exec adds ~5 ms to process start, which skews the fast agents.
# Enable with BENCH_SANDBOX=1 when running untrusted agents; the HOME guard
# below catches leaks without any timing cost.
SANDBOX = os.environ.get("BENCH_SANDBOX", "0") == "1"


# Paths under the real HOME that the agents touch. The guard snapshots these
# around every measurement and fails if anything changed.
GUARDED_HOME_PATHS = (
    "~/.claude", "~/.claude.json", "~/.codex", "~/.pi", "~/.grok", "~/.typ0",
    "~/.fx", "~/.omp", "~/.config/opencode", "~/.config/tilde",
    "~/.local/share/opencode", "~/.local/state/opencode", "~/.cache/opencode",
    "~/.local/share/smelt", "~/.local/state/smelt",
)


def home_snapshot() -> dict[str, tuple[int, int]]:
    """Snapshot mtime/size of the agent config paths under the real HOME.

    Walks two levels below each guarded root so daemon state (omp's agent.db,
    codex's sqlite files) is covered, not just the top-level directory mtime.
    """
    snap: dict[str, tuple[int, int]] = {}

    def record(path: Path, depth: int) -> None:
        try:
            stat = path.stat()
        except OSError:
            return
        snap[str(path)] = (stat.st_mtime_ns, stat.st_size)
        if depth > 0 and path.is_dir():
            try:
                entries = list(path.iterdir())
            except OSError:
                return
            for entry in entries:
                record(entry, depth - 1)

    for raw in GUARDED_HOME_PATHS:
        record(Path(os.path.expanduser(raw)), 2)
    for parent in ("~/.config", "~/.local/share", "~/.local/state", "~/.cache"):
        base = Path(os.path.expanduser(parent))
        if base.is_dir():
            for entry in base.iterdir():
                record(entry, 1)
    return snap


def home_guard(before: dict[str, tuple[int, int]]) -> list[str]:
    """Return paths the benchmark leaked into the real HOME.

    New paths are always flagged. Mtime/size changes on pre-existing files are
    flagged too, except under tilde's own data dirs: the user may be running a
    real tilde session alongside the benchmark (its history.jsonl changes as
    they type), and that is not a leak.
    """
    live = tuple(
        str(Path(os.path.expanduser(raw)).resolve())
        for raw in ("~/.local/share/tilde", "~/.local/state/tilde", "~/.config/tilde")
    )
    after = home_snapshot()
    leaked = []
    for path, stamp in after.items():
        if path not in before:
            leaked.append(path)
        elif before[path] != stamp and not path.startswith(live):
            leaked.append(path)
    return sorted(leaked)


def sandbox_profile(allow: list[Path]) -> Path:
    """Write a seatbelt profile that denies writes outside `allow`.

    Seatbelt matches real paths, so every entry is resolved first: on macOS
    /var and /tmp are symlinks into /private, and an unresolved rule silently
    fails to allow the temp dir.
    """
    resolved = {path.resolve() for path in allow}
    rules = " ".join(f'(subpath "{path}")' for path in sorted(resolved))
    profile = (
        "(version 1)\n"
        "(allow default)\n"
        f'(deny file-write* (subpath "{Path.home().resolve()}"))\n'
        f"(allow file-write* {rules})\n"
    )
    path = Path(tempfile.mkdtemp(prefix="tilde-agent-sb-")) / "profile.sb"
    path.write_text(profile)
    return path


def wrap_sandbox(command: list[str], profile: Path | None) -> list[str]:
    if profile is None:
        return command
    return ["sandbox-exec", "-f", str(profile), *command]


def tmux(*args: str) -> str:
    return subprocess.run(["tmux", *args], capture_output=True, text=True).stdout


def stats(samples: list[float]) -> dict[str, float]:
    """Summary statistics for a sample list.

    Median is the headline; p95/min/max expose outliers the median hides
    (the first run is often cold-cache slow).
    """
    if not samples:
        return {}
    ordered = sorted(samples)
    p95_index = min(len(ordered) - 1, int(round(0.95 * (len(ordered) - 1))))
    return {
        "median": statistics.median(ordered),
        "p95": ordered[p95_index],
        "min": ordered[0],
        "max": ordered[-1],
    }


def package_closure(root: Path) -> list[Path]:
    """Package dir plus every node_modules dependency it pulls in."""
    seen: set[Path] = set()
    node_modules = None
    for parent in root.parents:
        if parent.name == "node_modules":
            node_modules = parent
            break
    if node_modules is None:
        return [root]

    def walk(pkg: Path) -> None:
        manifest = pkg / "package.json"
        if not manifest.exists():
            return
        try:
            data = json.loads(manifest.read_text())
        except (OSError, ValueError):
            return
        names = list((data.get("dependencies") or {}).keys())
        names += list((data.get("optionalDependencies") or {}).keys())
        for name in names:
            for base in (pkg / "node_modules", node_modules):
                candidate = base / name
                if candidate.exists() and candidate not in seen:
                    seen.add(candidate)
                    walk(candidate)
                    break

    seen.add(root)
    walk(root)
    return sorted(seen)


def install_size_mib(binary: str) -> float:
    """Disk footprint an agent needs to run: binary plus its npm closure.

    For native single binaries (tilde, fx, typ0, smelt) that is just the file;
    for npm agents it is the package and its dependency tree, so the Node
    runtime cost is visible next to the single-binary ones.
    """
    path = Path(binary)
    try:
        real = path.resolve()
    except OSError:
        return 0.0
    total = 0
    root = None
    for parent in [real.parent, *real.parents]:
        if (parent / "package.json").exists():
            root = parent
            break
    if root is not None and "node_modules" in root.parts:
        for pkg in package_closure(root):
            try:
                total += sum(f.stat().st_size for f in pkg.rglob("*") if f.is_file())
            except OSError:
                continue
    else:
        try:
            total = real.stat().st_size
        except OSError:
            total = 0
    return total / (1024 * 1024)


def host_info() -> dict[str, object]:
    """Platform facts needed to read a report months later."""
    import platform

    tmux_version = subprocess.run(
        ["tmux", "-V"], capture_output=True, text=True
    ).stdout.strip()
    return {
        "os": platform.system(),
        "kernel": platform.release(),
        "arch": platform.machine(),
        "python": platform.python_version(),
        "tmux": tmux_version,
    }


def measure_tmux_floor() -> float:
    """Measure the harness floor: spawn + first capture of an empty session.

    Any first-frame number below this is noise, not a real measurement.
    """
    session = f"bench-floor-{os.getpid()}"
    home = tempfile.mkdtemp(prefix="tilde-agent-floor-")
    env_args = [
        "-eHOME=" + home,
        "-eXDG_CONFIG_HOME=" + str(Path(home) / ".config"),
        "-eXDG_DATA_HOME=" + str(Path(home) / ".local/share"),
        "-eXDG_STATE_HOME=" + str(Path(home) / ".local/state"),
        "-eXDG_CACHE_HOME=" + str(Path(home) / ".cache"),
    ]
    samples: list[float] = []
    try:
        for _ in range(5):
            tmux("kill-session", "-t", session)
            started = time.perf_counter()
            # Explicit argv, not a single string: tmux runs a string command
            # through the user's default shell, whose init hooks (fnm, uv)
            # write into the real HOME.
            tmux(
                "new-session", "-d", "-s", session, "-x", "120", "-y", "40",
                *env_args, "sleep", "2",
            )
            tmux("capture-pane", "-p", "-t", session)
            samples.append((time.perf_counter() - started) * 1000)
            tmux("kill-session", "-t", session)
    finally:
        shutil.rmtree(home, ignore_errors=True)
    return statistics.median(samples)


def isolated_env(home: str) -> dict[str, str]:
    """Environment for a throwaway HOME.

    The shell version managers (fnm, uv) keep state under the real HOME in
    variables inherited from the caller; a shell the agent spawns would write
    there. Point them at the throwaway HOME too.
    """
    base = Path(home)
    env = {
        **os.environ,
        "HOME": home,
        "XDG_CONFIG_HOME": str(base / ".config"),
        "XDG_DATA_HOME": str(base / ".local/share"),
        "XDG_STATE_HOME": str(base / ".local/state"),
        "XDG_CACHE_HOME": str(base / ".cache"),
        "UV_CACHE_DIR": str(base / ".cache/uv"),
    }
    state = base / ".local/state/fnm_multishells/bench"
    state.parent.mkdir(parents=True, exist_ok=True)
    env["FNM_MULTISHELL_PATH"] = str(state)
    return env


def agent_version(binary: str) -> str:
    """Best-effort version string, run in a throwaway HOME."""
    home = tempfile.mkdtemp(prefix="tilde-agent-ver-")
    try:
        result = subprocess.run(
            [binary, "--version"], capture_output=True, text=True,
            env=isolated_env(home), timeout=20,
        )
        text = (result.stdout or result.stderr or "").strip().splitlines()
        return text[0].strip() if text else ""
    except Exception:
        return ""
    finally:
        shutil.rmtree(home, ignore_errors=True)


def measure_version(binary: str, runs: int) -> float:
    """Time `--version` in a throwaway HOME so probes never touch the real one."""
    samples = []
    for _ in range(runs):
        home = tempfile.mkdtemp(prefix="tilde-agent-ver-")
        try:
            started = time.perf_counter()
            subprocess.run([binary, "--version"], capture_output=True, env=isolated_env(home))
            samples.append((time.perf_counter() - started) * 1000)
        finally:
            shutil.rmtree(home, ignore_errors=True)
    return statistics.median(samples)


def wait_for(session: str, needle: str, timeout: float = 8.0) -> float | None:
    started = time.perf_counter()
    while time.perf_counter() - started < timeout:
        if needle in tmux("capture-pane", "-p", "-S", "-200", "-t", session):
            return (time.perf_counter() - started) * 1000
        time.sleep(0.005)
    return None


def measure_tui(
    command: list[str],
    workdir: str,
    ready: str,
    typed: str,
    echo: str,
    env_fn,
    runs: int,
    profile: Path | None = None,
) -> dict[str, list[float]]:
    frames: list[float] = []
    echoes: list[float] = []
    session = f"bench-tui-{os.getpid()}"
    wrapped = wrap_sandbox(command, profile)
    for _ in range(runs):
        env = env_fn()
        env_args = [f"-e{K}={V}" for K, V in env.items()]
        tmux("kill-session", "-t", session)
        tmux(
            "new-session", "-d", "-s", session, "-x", "120", "-y", "40",
            "-c", workdir, *env_args, *wrapped,
        )
        frame = wait_for(session, ready)
        if frame is None:
            tmux("kill-session", "-t", session)
            raise SystemExit(f"{command[0]}: first frame did not appear")
        frames.append(frame)
        tmux("send-keys", "-t", session, typed)
        latency = wait_for(session, echo, timeout=2.0)
        if latency is None:
            tmux("kill-session", "-t", session)
            raise SystemExit(f"{command[0]}: typed input did not echo")
        echoes.append(latency)
        tmux("kill-session", "-t", session)
        kill_strays(env)
    return {"first_frame_ms": frames, "first_input_ms": echoes}


def kill_strays(env: dict[str, str]) -> None:
    """Kill agent children that outlived their tmux session.

    Some agents spawn a background daemon (codex app-server) that survives
    `tmux kill-session`. Every process started by this run carries a temp-dir
    path in its command line or environment, so match on that.
    """
    roots = [value for value in env.values() if value.startswith("/")]
    if not roots:
        return
    out = subprocess.run(["ps", "-axo", "pid,command"], capture_output=True, text=True).stdout
    for line in out.splitlines()[1:]:
        parts = line.strip().split(None, 1)
        if len(parts) < 2:
            continue
        pid, cmd = parts
        if any(root in cmd for root in roots):
            try:
                os.kill(int(pid), 15)
            except (ProcessLookupError, PermissionError, ValueError):
                pass


def process_tree_rss(pane_pid: int) -> float:
    """Sum RSS (MiB) of the pane process and every descendant."""
    out = subprocess.run(["ps", "-axo", "pid,ppid,rss"], capture_output=True, text=True).stdout
    rows = []
    for line in out.splitlines()[1:]:
        parts = line.split()
        if len(parts) >= 3:
            rows.append((int(parts[0]), int(parts[1]), int(parts[2])))
    children: dict[int, list[tuple[int, int]]] = {}
    for pid, ppid, rss in rows:
        children.setdefault(ppid, []).append((pid, rss))

    own = {pid: rss for pid, _, rss in rows}

    def walk(pid: int) -> int:
        return own.get(pid, 0) + sum(walk(child) for child, _ in children.get(pid, []))

    return walk(pane_pid) / 1024


def measure_rss(
    command: list[str],
    workdir: str,
    ready: str,
    env_fn,
    runs: int,
    profile: Path | None = None,
) -> list[float]:
    samples: list[float] = []
    session = f"bench-rss-{os.getpid()}"
    wrapped = wrap_sandbox(command, profile)
    for _ in range(runs):
        env = env_fn()
        env_args = [f"-e{K}={V}" for K, V in env.items()]
        tmux("kill-session", "-t", session)
        tmux(
            "new-session", "-d", "-s", session, "-x", "120", "-y", "40",
            "-c", workdir, *env_args, *wrapped,
        )
        if wait_for(session, ready) is None:
            tmux("kill-session", "-t", session)
            raise SystemExit(f"{command[0]}: RSS probe did not reach ready state")
        # Agents that boot a runtime keep allocating after their first frame
        # (opencode climbs past 1 GiB within a few seconds). A fixed settle
        # window keeps the idle figure comparable instead of a snapshot of
        # startup churn; 5s is long enough for every agent here to level off.
        time.sleep(RSS_SETTLE_SECONDS)
        pane = tmux("list-panes", "-t", session, "-F", "#{pane_pid}").strip().splitlines()
        if pane:
            samples.append(process_tree_rss(int(pane[0])))
        tmux("kill-session", "-t", session)
        kill_strays(env)
    return samples


def process_tree_cpu_seconds(pane_pid: int) -> float:
    """Cumulative CPU seconds of the pane process and every descendant."""
    out = subprocess.run(
        ["ps", "-axo", "pid,ppid,time"], capture_output=True, text=True
    ).stdout
    rows = []
    for line in out.splitlines()[1:]:
        parts = line.split()
        if len(parts) < 3:
            continue
        rows.append((int(parts[0]), int(parts[1]), parts[2]))
    children: dict[int, list[int]] = {}
    for pid, ppid, _ in rows:
        children.setdefault(ppid, []).append(pid)
    own = {pid: parse_cpu_time(time_str) for pid, _, time_str in rows}

    def walk(pid: int) -> float:
        return own.get(pid, 0.0) + sum(walk(child) for child in children.get(pid, []))

    return walk(pane_pid)


def parse_cpu_time(value: str) -> float:
    """Parse ps TIME ([[dd-]hh:]mm:ss.ss) into seconds."""
    days = 0.0
    if "-" in value:
        day_part, value = value.split("-", 1)
        try:
            days = float(day_part)
        except ValueError:
            days = 0.0
    parts = value.split(":")
    try:
        seconds = float(parts[-1])
    except (ValueError, IndexError):
        return 0.0
    minutes = int(parts[-2]) if len(parts) >= 2 else 0
    hours = int(parts[-3]) if len(parts) >= 3 else 0
    return days * 86400 + hours * 3600 + minutes * 60 + seconds


def measure_idle_cpu(
    command: list[str],
    workdir: str,
    ready: str,
    env_fn,
    runs: int,
    window: float,
    profile: Path | None = None,
) -> list[float]:
    """Percent of one CPU core burned while the TUI sits idle for `window`s."""
    samples: list[float] = []
    session = f"bench-cpu-{os.getpid()}"
    wrapped = wrap_sandbox(command, profile)
    for _ in range(runs):
        env = env_fn()
        env_args = [f"-e{K}={V}" for K, V in env.items()]
        tmux("kill-session", "-t", session)
        tmux(
            "new-session", "-d", "-s", session, "-x", "120", "-y", "40",
            "-c", workdir, *env_args, *wrapped,
        )
        if wait_for(session, ready) is None:
            tmux("kill-session", "-t", session)
            raise SystemExit(f"{command[0]}: CPU probe did not reach ready state")
        pane = tmux("list-panes", "-t", session, "-F", "#{pane_pid}").strip().splitlines()
        if not pane:
            tmux("kill-session", "-t", session)
            continue
        pid = int(pane[0])
        time.sleep(RSS_SETTLE_SECONDS)
        before = process_tree_cpu_seconds(pid)
        started = time.perf_counter()
        time.sleep(window)
        elapsed = time.perf_counter() - started
        after = process_tree_cpu_seconds(pid)
        samples.append(max(0.0, (after - before) / elapsed * 100.0))
        tmux("kill-session", "-t", session)
        kill_strays(env)
    return samples


def max_reply_number(session: str, reply: str) -> int:
    """Highest N among `reply-N` tokens visible in the pane (0 if none).

    The mock numbers every reply (bench-ok-1, bench-ok-2, ...), so a turn is
    done when the number goes up. Counting occurrences is unreliable: the
    transcript scrolls and an old reply can drop off the screen.
    """
    import re

    pane = tmux("capture-pane", "-p", "-S", "-200", "-t", session)
    found = re.findall(re.escape(reply) + r"-(\d+)", pane)
    return max((int(n) for n in found), default=0)


def send_tui_turn(
    session: str,
    reply: str,
    timeout: float = 15.0,
    clear: bool = False,
) -> bool:
    """Submit one prompt in a ready TUI and wait until a new reply appears.

    The mock numbers every reply, so a turn is done when the number goes up.
    `clear` sends Escape+C-u first for TUIs that keep the previous reply in
    their composer (grok); opencode must not get those keys, they leave it in
    a busy state.
    """
    if clear:
        tmux("send-keys", "-t", session, "Escape")
        time.sleep(0.15)
        tmux("send-keys", "-t", session, "C-u")
        time.sleep(0.15)
    before = max_reply_number(session, reply)
    # Wait until the prompt shows up *again* (an extra occurrence in the
    # composer), not just anywhere in the transcript from a previous turn.
    prompt_before = tmux("capture-pane", "-p", "-S", "-200", "-t", session).count(TUI_PROMPT)
    tmux("send-keys", "-t", session, TUI_PROMPT)
    typed = False
    deadline = time.perf_counter() + 3.0
    while time.perf_counter() < deadline:
        pane = tmux("capture-pane", "-p", "-S", "-200", "-t", session)
        if pane.count(TUI_PROMPT) > prompt_before:
            typed = True
            break
        time.sleep(0.01)
    if not typed:
        return False
    time.sleep(0.2)
    tmux("send-keys", "-t", session, "Enter")
    started = time.perf_counter()
    while time.perf_counter() - started < timeout:
        if max_reply_number(session, reply) > before:
            return True
        time.sleep(0.01)
    # One retry: some TUIs drop the first Enter while finishing startup.
    tmux("send-keys", "-t", session, "Enter")
    started = time.perf_counter()
    while time.perf_counter() - started < timeout:
        if max_reply_number(session, reply) > before:
            return True
        time.sleep(0.01)
    return False


def measure_multi_turn_rss(
    command: list[str],
    workdir: str,
    ready: str,
    reply: str,
    env_fn,
    turns: int,
    profile: Path | None = None,
    clear: bool = False,
) -> dict[str, object]:
    """RSS after a long interactive session: baseline, then `turns` prompts.

    Catches per-turn leaks and transcript growth that a single idle snapshot
    misses (opencode already starts >1 GiB; omp's transcript is in memory).
    """
    session = f"bench-multi-{os.getpid()}"
    wrapped = wrap_sandbox(command, profile)
    env = env_fn()
    env_args = [f"-e{K}={V}" for K, V in env.items()]
    tmux("kill-session", "-t", session)
    tmux(
        "new-session", "-d", "-s", session, "-x", "120", "-y", "40",
        "-c", workdir, *env_args, *wrapped,
    )
    if wait_for(session, ready) is None:
        tmux("kill-session", "-t", session)
        raise SystemExit(f"{command[0]}: multi-turn probe did not reach ready state")
    pane = tmux("list-panes", "-t", session, "-F", "#{pane_pid}").strip().splitlines()
    if not pane:
        tmux("kill-session", "-t", session)
        raise SystemExit(f"{command[0]}: multi-turn probe has no pane pid")
    pid = int(pane[0])
    time.sleep(RSS_SETTLE_SECONDS)
    baseline = process_tree_rss(pid)
    completed = 0
    for _ in range(turns):
        if not send_tui_turn(session, reply, clear=clear):
            break
        completed += 1
    after = process_tree_rss(pid)
    tmux("kill-session", "-t", session)
    kill_strays(env)
    return {
        "turns": completed,
        "baseline_mib": baseline,
        "after_mib": after,
        "delta_mib": after - baseline,
    }


def measure_tui_turn(
    command: list[str],
    workdir: str,
    ready: str,
    reply: str,
    env_fn,
    runs: int,
    profile: Path | None = None,
    timeout: float = 15.0,
) -> list[float]:
    """Time from sending a prompt in the live TUI to the reply appearing.

    This is the path a user actually takes: input handling, spinner, streaming
    render and transcript layout, not the headless print mode.
    """
    samples: list[float] = []
    session = f"bench-turn-{os.getpid()}"
    wrapped = wrap_sandbox(command, profile)
    for _ in range(runs):
        env = env_fn()
        env_args = [f"-e{K}={V}" for K, V in env.items()]
        tmux("kill-session", "-t", session)
        tmux(
            "new-session", "-d", "-s", session, "-x", "120", "-y", "40",
            "-c", workdir, *env_args, *wrapped,
        )
        if wait_for(session, ready) is None:
            tmux("kill-session", "-t", session)
            raise SystemExit(f"{command[0]}: TUI turn probe did not reach ready state")
        # Let the input handler come up before typing (fx paints its status
        # line before it accepts keys, codex needs a beat to focus its composer).
        time.sleep(0.5)
        tmux("send-keys", "-t", session, TUI_PROMPT)
        # Wait until the text is actually in the composer, then submit. Codex
        # swallows Enter if it arrives with the same burst as the text.
        if wait_for(session, TUI_PROMPT, timeout=3.0) is None:
            tmux("kill-session", "-t", session)
            raise SystemExit(f"{command[0]}: typed prompt never appeared in the TUI")
        time.sleep(0.2)
        tmux("send-keys", "-t", session, "Enter")
        started = time.perf_counter()
        seen = False
        while time.perf_counter() - started < timeout:
            if max_reply_number(session, reply) > 0:
                seen = True
                break
            time.sleep(0.005)
        if not seen:
            # One retry: some TUIs drop the first Enter while they are still
            # finishing startup work.
            tmux("send-keys", "-t", session, "Enter")
            started = time.perf_counter()
            while time.perf_counter() - started < timeout:
                if max_reply_number(session, reply) > 0:
                    seen = True
                    break
                time.sleep(0.005)
        tmux("kill-session", "-t", session)
        kill_strays(env)
        if not seen:
            raise SystemExit(
                f"{command[0]}: TUI turn never showed {reply!r} within {timeout}s"
            )
        samples.append((time.perf_counter() - started) * 1000)
    return samples


def measure_turn(
    command: list[str],
    workdir: str,
    env_fn,
    runs: int,
    timeout: float = 30.0,
    profile: Path | None = None,
) -> dict[str, list[float]]:
    """Time one prompt -> reply round trip in print/exec mode against the mock."""
    totals: list[float] = []
    wrapped = wrap_sandbox(command, profile)
    for _ in range(runs):
        env = env_fn()
        started = time.perf_counter()
        result = subprocess.run(
            wrapped, cwd=workdir, env={**os.environ, **env},
            capture_output=True, timeout=timeout, text=True,
        )
        totals.append((time.perf_counter() - started) * 1000)
        # A fast failure (missing key, bad config) must not look like a fast turn.
        if MOCK_REPLY not in (result.stdout or ""):
            raise SystemExit(
                f"{command[0]}: turn produced no mock reply "
                f"(rc={result.returncode}): {(result.stdout + result.stderr)[:300]!r}"
            )
        kill_strays(env)
    return {"turn_ms": totals}


def start_mock() -> subprocess.Popen[str]:
    env = {**os.environ}
    if TOOL_CALL:
        env["BENCH_TOOL_CALL"] = "1"
    proc = subprocess.Popen(
        [sys.executable, str(MOCK), str(PORT), str(MOCK_DELAY_MS), MOCK_REPLY],
        stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True, env=env,
    )
    time.sleep(0.5)
    # A stale mock on the same port would answer with different settings and
    # silently corrupt every number. Fail loudly instead.
    if proc.poll() is not None:
        output = (proc.stdout.read() if proc.stdout else "").strip()
        raise SystemExit(
            f"mock LLM failed to start on port {PORT}: {output}\n"
            f"kill the process holding the port (lsof -i :{PORT}) or set BENCH_PORT"
        )
    return proc


def seed_configs(base: Path) -> None:
    (base / "work").mkdir(parents=True)
    # The tool-call mode reads this file from the workdir.
    (base / "work" / "hello.txt").write_text("hello world\n")
    # tilde: isolated HOME, mock provider driven from the CLI flags
    (base / "tilde-home").mkdir()
    # omp: PI_CODING_AGENT_DIR isolates the agent dir, but logs and stats go
    # under $HOME/.omp, so omp gets its own HOME too.
    omp_home = base / "omp-home"
    omp = omp_home / ".omp" / "agent"
    omp.mkdir(parents=True)
    (omp / "config.yml").write_text(
        "setupVersion: 3\nmodelRoles:\n  default: bench/bench\n"
    )
    (omp / "models.yml").write_text(
        "providers:\n"
        "  bench:\n"
        f"    baseUrl: http://127.0.0.1:{PORT}/v1\n"
        "    apiKey: dummy\n"
        "    api: openai-completions\n"
        "    models:\n"
        "      - id: bench\n"
        "        name: Bench\n"
        "        contextWindow: 128000\n"
        "        maxTokens: 4096\n"
    )
    # pi: same as omp, agent dir plus a private HOME.
    pi_home = base / "pi-home"
    pi = pi_home / ".pi" / "agent"
    pi.mkdir(parents=True)
    (pi / "settings.json").write_text("{}")
    (pi / "models.json").write_text(json.dumps({
        "providers": {
            "bench": {
                "baseUrl": f"http://127.0.0.1:{PORT}/v1",
                "api": "openai-completions",
                "apiKey": "dummy",
                "models": [{
                    "id": "bench", "name": "Bench",
                    "contextWindow": 128000, "maxTokens": 4096, "reasoning": False,
                }],
            }
        }
    }))
    # codex
    work = (base / "work").resolve()
    codex = base / "codex"
    codex.mkdir()
    (codex / "config.toml").write_text(
        'model = "bench"\n'
        'model_provider = "bench"\n'
        "[model_providers.bench]\n"
        'name = "bench"\n'
        f'base_url = "http://127.0.0.1:{PORT}/v1"\n'
        'env_key = "OPENAI_API_KEY"\n'
        'wire_api = "responses"\n'
        f'[projects."{work}"]\n'
        'trust_level = "trusted"\n'
    )
    # claude: fake HOME with onboarding/trust already accepted
    claude = base / "claude-home"
    (claude / ".claude").mkdir(parents=True)
    (claude / ".claude.json").write_text(json.dumps({
        "hasCompletedOnboarding": True,
        "theme": "dark",
        "customApiKeyResponses": {"approved": ["dummy"]},
        "projects": {str(work): {
            "hasTrustDialogAccepted": True, "allowedTools": [],
        }},
    }))
    # Keep macOS keychain probes realistic: an isolated HOME without
    # ~/Library/Keychains makes `security default-keychain` fail instantly and
    # hides per-provider keyring lookups.
    keychains = Path.home() / "Library" / "Keychains"
    if keychains.exists():
        for home in (base / "tilde-home", claude):
            (home / "Library").mkdir(exist_ok=True)
            link = home / "Library" / "Keychains"
            if not link.exists():
                link.symlink_to(keychains)
    # grok: custom model in ~/.grok/config.toml
    grok = base / "grok-home" / ".grok"
    grok.mkdir(parents=True)
    (grok / "config.toml").write_text(
        "[model.bench]\n"
        'model = "bench"\n'
        f'base_url = "http://127.0.0.1:{PORT}/v1"\n'
        'name = "Bench"\n'
        'api_key = "dummy"\n'
        "context_window = 128000\n"
        "max_completion_tokens = 4096\n"
        "\n[models]\n"
        'default = "bench"\n'
    )
    # opencode: custom provider in ~/.config/opencode/opencode.json
    opencode = base / "opencode-home" / ".config" / "opencode"
    opencode.mkdir(parents=True)
    (opencode / "opencode.json").write_text(json.dumps({
        "$schema": "https://opencode.ai/config.json",
        "provider": {
            "bench": {
                "npm": "@ai-sdk/openai-compatible",
                "name": "Bench",
                "options": {
                    "baseURL": f"http://127.0.0.1:{PORT}/v1",
                    "apiKey": "dummy",
                },
                "models": {"bench": {"name": "Bench"}},
            }
        },
        "model": "bench/bench",
    }))
    # smelt: state dir so sqlite can open
    (base / "smelt-home" / ".local" / "state" / "smelt").mkdir(parents=True)
    # fx: custom model connection in ~/.fx/settings.json
    fx = base / "fx-home" / ".fx"
    fx.mkdir(parents=True)
    (fx / "settings.json").write_text(json.dumps({
        "provider": "local",
        "providers": {
            "local": {
                "protocol": "openai-chat-completions",
                "base_url": f"http://127.0.0.1:{PORT}/v1",
                "auth": {"type": "none"},
                "model_metadata": {
                    "bench": {
                        "context_window": 128000,
                        "max_output_tokens": 4096,
                        "supports_tool_use": True,
                    }
                },
            }
        },
        "models": {"local": "bench"},
    }))
    # typ0: custom OpenAI-compatible server in ~/.typ0/config.json
    typ0 = base / "typ0-home" / ".typ0"
    typ0.mkdir(parents=True)
    (typ0 / "config.json").write_text(json.dumps({
        "providers": {
            "bench": {
                "base_url": f"http://127.0.0.1:{PORT}/v1",
                "api_key": "dummy",
            }
        },
        "model": "bench/bench",
    }))


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("--runs", type=int, default=10)
    parser.add_argument("--rss-runs", type=int, default=2)
    parser.add_argument("--cpu-window", type=float, default=10.0)
    parser.add_argument("--multi-turn", type=int, default=0,
                        help="prompts per session for the memory-growth probe (0 = skip)")
    parser.add_argument("--baseline", default="",
                        help="previous report JSON to diff against")
    parser.add_argument("--max-regression", type=float, default=0.0,
                        help="fail if any metric regresses more than this percent (0 = report only)")
    parser.add_argument("--out", default="")
    parser.add_argument("--only", default="")
    args = parser.parse_args()

    binary_specs = {
        "tilde": ("TILDE_BIN", str(ROOT / "target/release/tilde")),
        "omp": ("OMP_BIN", str(BENCH_DIR / "omp/node_modules/.bin/omp")),
        "pi": ("PI_BIN", str(BENCH_DIR / "npm/node_modules/.bin/pi")),
        "codex": ("CODEX_BIN", str(BENCH_DIR / "npm/node_modules/.bin/codex")),
        "claude": ("CLAUDE_BIN", str(BENCH_DIR / "npm/node_modules/.bin/claude")),
        "grok": ("GROK_BIN", str(BENCH_DIR / "npm/node_modules/.bin/grok")),
        "opencode": ("OPENCODE_BIN", str(BENCH_DIR / "npm/node_modules/.bin/opencode")),
        "smelt": ("SMELT_BIN", str(BENCH_DIR / "bin/smelt")),
        "fx": ("FX_BIN", str(BENCH_DIR / "bin/fx")),
        "typ0": ("TYP0_BIN", str(BENCH_DIR / "bin/typ0")),
    }
    resolved: dict[str, str] = {}

    class Binaries:
        """Resolve agent paths on demand; missing agents fail only when selected."""

        def __getitem__(self, name: str) -> str:
            if name not in resolved:
                env_var, fallback = binary_specs[name]
                value = os.environ.get(env_var)
                if value:
                    resolved[name] = value
                elif Path(fallback).exists():
                    # Prefer the bench cache / repo build over whatever is on PATH.
                    resolved[name] = fallback
                else:
                    resolved[name] = shutil.which(name) or fallback
            return resolved[name]

    binaries = Binaries()
    selected = [
        n for n in [
            "tilde", "tilde-file", "omp", "pi", "codex", "claude",
            "grok", "opencode", "smelt", "fx", "typ0",
        ]
        if not args.only or n in args.only.split(",")
    ]
    for name in selected:
        base = name.split("-")[0]
        binary = binaries[base]
        if not Path(binary).exists():
            env_var, _ = binary_specs[base]
            raise SystemExit(
                f"missing agent binary for {name}: {binary}\n"
                f"run bench/setup_agents.sh (or set {env_var})"
            )

    tmp = Path(tempfile.mkdtemp(prefix="tilde-agent-bench-"))
    seed_configs(tmp)
    work = str(tmp / "work")
    # A run killed mid-way (SIGKILL, Ctrl-C) leaves its per-run dirs behind.
    # Sweep any stale ones from previous runs so the host stays clean.
    temp_root = Path(tempfile.gettempdir())
    for stale in temp_root.glob("tilde-agent-run-*"):
        shutil.rmtree(stale, ignore_errors=True)
    for stale in temp_root.glob("tilde-agent-sb-*"):
        shutil.rmtree(stale, ignore_errors=True)
    mock = start_mock()
    try:
        specs = {
            "tilde": {
                "tui": [
                    binaries["tilde"], "--tui", "--provider", "mock",
                    "--no-session", "--offline",
                ],
                "tui_env": {
                    "HOME": str(tmp / "tilde-home"),
                    "XDG_CONFIG_HOME": str(tmp / "tilde-home/.config"),
                    "XDG_DATA_HOME": str(tmp / "tilde-home/.local/share"),
                },
                "ready": "›",
                "typed": "x",
                "echo": "› x",
                "turn": [
                    binaries["tilde"], "--provider", "openai", "--model", "bench",
                    "--base-url", f"http://127.0.0.1:{PORT}/v1",
                    "--api-key-env", "OPENAI_API_KEY", "--offline",
                    "--no-session", "-p", "hello",
                ],
                "turn_env": {
                    "HOME": str(tmp / "tilde-home"),
                    "XDG_CONFIG_HOME": str(tmp / "tilde-home/.config"),
                    "XDG_DATA_HOME": str(tmp / "tilde-home/.local/share"),
                    "OPENAI_API_KEY": "dummy",
                },
            },
            "tilde-file": {
                "tui": [
                    binaries["tilde"], "--tui", "--provider", "mock",
                    "--no-session", "--offline", "--auth-store", "file",
                ],
                "tui_env": {
                    "HOME": str(tmp / "tilde-home"),
                    "XDG_CONFIG_HOME": str(tmp / "tilde-home/.config"),
                    "XDG_DATA_HOME": str(tmp / "tilde-home/.local/share"),
                },
                "ready": "›",
                "typed": "x",
                "echo": "› x",
                "turn": [
                    binaries["tilde"], "--provider", "openai", "--model", "bench",
                    "--base-url", f"http://127.0.0.1:{PORT}/v1",
                    "--api-key-env", "OPENAI_API_KEY", "--offline",
                    "--no-session", "--auth-store", "file", "-p", "hello",
                ],
                "turn_env": {
                    "HOME": str(tmp / "tilde-home"),
                    "XDG_CONFIG_HOME": str(tmp / "tilde-home/.config"),
                    "XDG_DATA_HOME": str(tmp / "tilde-home/.local/share"),
                    "OPENAI_API_KEY": "dummy",
                },
            },
            "omp": {
                "tui": [binaries["omp"], "--no-session", "--offline"],
                "tui_env": {
                    "HOME": str(tmp / "omp-home"),
                    "PI_CODING_AGENT_DIR": str(tmp / "omp-home/.omp/agent"),
                },
                "ready": "╰─",
                "typed": "x",
                "echo": "╰─ x",
                "turn": [
                    binaries["omp"], "--no-session", "--offline",
                    "--model", "bench/bench", "-p", "hello",
                ],
                "turn_env": {
                    "HOME": str(tmp / "omp-home"),
                    "PI_CODING_AGENT_DIR": str(tmp / "omp-home/.omp/agent"),
                },
            },
            "pi": {
                "tui": [
                    binaries["pi"], "--offline", "--no-session",
                    "--provider", "bench", "--model", "bench",
                ],
                "tui_env": {
                    "HOME": str(tmp / "pi-home"),
                    "PI_CODING_AGENT_DIR": str(tmp / "pi-home/.pi/agent"),
                },
                "ready": "0.0%/128k",
                "typed": "x",
                "echo": "\nx\n",
                "turn": [
                    binaries["pi"], "--offline", "--no-session",
                    "--provider", "bench", "--model", "bench", "-p", "hello",
                ],
                "turn_env": {
                    "HOME": str(tmp / "pi-home"),
                    "PI_CODING_AGENT_DIR": str(tmp / "pi-home/.pi/agent"),
                },
            },
            "codex": {
                "tui": [binaries["codex"], "--no-daemon"],
                "tui_env": {
                    "CODEX_HOME": str(tmp / "codex"),
                    "OPENAI_API_KEY": "dummy",
                },
                "ready": "Ask Codex to do anything",
                "typed": "x",
                "echo": "› x",
                "turn": [
                    binaries["codex"], "--no-daemon", "exec",
                    "--skip-git-repo-check", "hello",
                ],
                "turn_env": {
                    "CODEX_HOME": str(tmp / "codex"),
                    "OPENAI_API_KEY": "dummy",
                },
            },
            "claude": {
                "tui": [binaries["claude"]],
                "tui_env": {
                    "HOME": str(tmp / "claude-home"),
                    "ANTHROPIC_API_KEY": "dummy",
                    "ANTHROPIC_BASE_URL": f"http://127.0.0.1:{PORT}",
                    "DISABLE_AUTOUPDATER": "1",
                    "DISABLE_TELEMETRY": "1",
                    "CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC": "1",
                },
                "ready": "for agents",
                "typed": "x",
                "echo": "❯\u00a0x",
                "turn": [
                    binaries["claude"], "-p", "hello", "--model", "sonnet",
                ],
                "turn_env": {
                    "HOME": str(tmp / "claude-home"),
                    "ANTHROPIC_API_KEY": "dummy",
                    "ANTHROPIC_BASE_URL": f"http://127.0.0.1:{PORT}",
                    "DISABLE_AUTOUPDATER": "1",
                    "DISABLE_TELEMETRY": "1",
                    "CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC": "1",
                },
            },
            "grok": {
                "tui": [binaries["grok"]],
                "tui_env": {"HOME": str(tmp / "grok-home")},
                "ready": "auto-review",
                "typed": "x",
                "echo": "❯ x",
                "tui_clear": True,
                "turn": [binaries["grok"], "-p", "hello", "-m", "bench"],
                "turn_env": {"HOME": str(tmp / "grok-home")},
            },
            "opencode": {
                "tui": [binaries["opencode"]],
                "tui_env": {"HOME": str(tmp / "opencode-home")},
                "ready": "Build · Bench",
                "typed": "x",
                "echo": "┃  x",
                "turn": [
                    binaries["opencode"], "run", "-m", "bench/bench", "hello",
                ],
                "turn_env": {"HOME": str(tmp / "opencode-home")},
            },
            "smelt": {
                "tui": [
                    binaries["smelt"], "--clean", "--ephemeral",
                    "--api-base", f"http://127.0.0.1:{PORT}/v1",
                    "--api-key-env", "OPENAI_API_KEY",
                    "--type", "openai-compatible", "-m", "bench",
                ],
                "tui_env": {
                    "HOME": str(tmp / "smelt-home"),
                    "OPENAI_API_KEY": "dummy",
                },
                "ready": "@direct/bench",
                "typed": "x",
                "echo": "1:2 100%",
                "turn": [
                    binaries["smelt"], "--clean", "--headless", "--ephemeral",
                    "--format", "json",
                    "--api-base", f"http://127.0.0.1:{PORT}/v1",
                    "--api-key-env", "OPENAI_API_KEY",
                    "--type", "openai-compatible", "-m", "bench", "hello",
                ],
                "turn_env": {
                    "HOME": str(tmp / "smelt-home"),
                    "OPENAI_API_KEY": "dummy",
                },
            },
            "fx": {
                "tui": [binaries["fx"], "--model", "bench"],
                "tui_env": {"HOME": str(tmp / "fx-home")},
                "ready": "auto · bench",
                "typed": "x",
                "echo": "┃ x",
                "turn": [binaries["fx"], "ask", "--model", "bench", "hello"],
                "turn_env": {"HOME": str(tmp / "fx-home")},
            },
            "typ0": {
                "tui": [binaries["typ0"], "-m", "bench/bench"],
                "tui_env": {"HOME": str(tmp / "typ0-home")},
                "ready": "auto · bench",
                "typed": "x",
                "echo": "┃ x",
                "turn": [
                    binaries["typ0"], "-m", "bench/bench", "ask", "hello",
                ],
                "turn_env": {"HOME": str(tmp / "typ0-home")},
            },
        }

        for spec in specs.values():
            # The interactive turn reuses the TUI command unless the TUI does not
            # talk to the mock LLM (tilde's TUI runs the built-in mock provider).
            spec.setdefault("tui_turn", spec["tui"])
            spec.setdefault("tui_turn_env", spec["tui_env"])

        # tilde's TUI must hit the mock endpoint for the turn measurement.
        for name in ("tilde", "tilde-file"):
            spec = specs[name]
            spec["tui_turn"] = [
                binaries["tilde"], "--tui", "--provider", "openai",
                "--model", "bench",
                "--base-url", f"http://127.0.0.1:{PORT}/v1",
                "--api-key-env", "OPENAI_API_KEY", "--offline",
                "--no-session",
            ] + (["--auth-store", "file"] if name == "tilde-file" else [])
            spec["tui_turn_env"] = {**spec["tui_env"], "OPENAI_API_KEY": "dummy"}

        report: dict[str, object] = {
            "host": {
                "platform": sys.platform,
                "cpus": os.cpu_count(),
                "mock_delay_ms": MOCK_DELAY_MS,
                "mock_reply": MOCK_REPLY,
                "runs": args.runs,
                "sandboxed": SANDBOX,
                "cpu_window_s": args.cpu_window,
                "tmux_floor_ms": measure_tmux_floor(),
                **host_info(),
            },
            "agents": {},
        }

        created_dirs: list[Path] = []
        profile = sandbox_profile([tmp, Path(tempfile.gettempdir())]) if SANDBOX else None
        if profile is not None:
            created_dirs.append(profile.parent)

        def fresh_env(source: dict[str, str]) -> dict[str, str]:
            """Seed a pristine copy of the agent's isolated config for one run."""
            env = dict(source)
            fresh = Path(tempfile.mkdtemp(prefix="tilde-agent-run-"))
            created_dirs.append(fresh)
            # tmux panes inherit the server's environment, including the shell
            # version manager and cache paths. Init hooks (fnm, uv) would
            # otherwise write under the real HOME; keep that state isolated and
            # leave FNM_DIR (installed node versions) readable.
            env.setdefault("XDG_CACHE_HOME", str(fresh / ".cache"))
            env["UV_CACHE_DIR"] = str(fresh / ".cache/uv")
            target = fresh / ".local/state/fnm_multishells/bench"
            target.parent.mkdir(parents=True, exist_ok=True)
            env["FNM_MULTISHELL_PATH"] = str(target)
            for key, value in list(env.items()):
                if not value.startswith("/"):
                    continue
                old = Path(value)
                try:
                    rel = old.relative_to(tmp)
                except ValueError:
                    continue
                target = fresh / rel
                if old.exists():
                    shutil.copytree(
                        old, target, symlinks=True, dirs_exist_ok=True,
                    )
                else:
                    target.mkdir(parents=True, exist_ok=True)
                env[key] = str(target)
            return env

        for name in selected:
            spec = specs[name]
            binary = binaries[name.split("-")[0]]
            print(f"== {name} ==", flush=True)
            before_home = home_snapshot()
            version = agent_version(binary)
            version_ms = measure_version(binary, args.runs)
            print(f"  version: {version} ({version_ms:.1f}ms)", flush=True)
            tui = measure_tui(
                spec["tui"], work, spec["ready"], spec["typed"], spec["echo"],
                lambda s=spec: fresh_env(s["tui_env"]), args.runs, profile,
            )
            frame_stats = stats(tui["first_frame_ms"])
            input_stats = stats(tui["first_input_ms"])
            print(
                f"  first frame: {frame_stats['median']:.1f}ms "
                f"(p95 {frame_stats['p95']:.1f}), first input: "
                f"{input_stats['median']:.1f}ms (p95 {input_stats['p95']:.1f})",
                flush=True,
            )
            rss = measure_rss(
                spec["tui"], work, spec["ready"],
                lambda s=spec: fresh_env(s["tui_env"]), args.rss_runs, profile,
            )
            rss_med = statistics.median(rss)
            print(f"  idle RSS: {rss_med:.1f} MiB", flush=True)
            cpu = measure_idle_cpu(
                spec["tui"], work, spec["ready"],
                lambda s=spec: fresh_env(s["tui_env"]), args.rss_runs,
                args.cpu_window, profile,
            )
            cpu_med = statistics.median(cpu) if cpu else 0.0
            print(f"  idle CPU: {cpu_med:.2f}% of a core", flush=True)
            turn = measure_turn(
                spec["turn"], work,
                lambda s=spec: fresh_env(s["turn_env"]), args.runs, profile=profile,
            )
            turn_stats = stats(turn["turn_ms"])
            print(f"  print turn: {turn_stats['median']:.1f}ms", flush=True)
            tui_turn = measure_tui_turn(
                spec["tui_turn"], work, spec["ready"], MOCK_REPLY,
                lambda s=spec: fresh_env(s["tui_turn_env"]), args.runs, profile,
            )
            tui_turn_stats = stats(tui_turn)
            print(f"  TUI turn: {tui_turn_stats['median']:.1f}ms", flush=True)
            install_mib = install_size_mib(binary)
            print(f"  install size: {install_mib:.1f} MiB", flush=True)
            multi = None
            if args.multi_turn > 0:
                multi = measure_multi_turn_rss(
                    spec["tui_turn"], work, spec["ready"], MOCK_REPLY,
                    lambda s=spec: fresh_env(s["tui_turn_env"]),
                    args.multi_turn, profile,
                    clear=spec.get("tui_clear", False),
                )
                print(
                    f"  multi-turn: {multi['turns']} turns, RSS "
                    f"{multi['baseline_mib']:.1f} -> {multi['after_mib']:.1f} MiB "
                    f"(+{multi['delta_mib']:.1f})",
                    flush=True,
                )
            leaked = home_guard(before_home)
            if leaked:
                raise SystemExit(
                    f"{name} wrote outside its isolated HOME: {leaked}\n"
                    "rerun with BENCH_SANDBOX=1 to block it"
                )
            report["agents"][name] = {  # type: ignore[index]
                "version": version,
                "version_ms": version_ms,
                "install_mib": install_mib,
                "first_frame_ms": tui["first_frame_ms"],
                "first_input_ms": tui["first_input_ms"],
                "idle_rss_mib": rss,
                "idle_cpu_pct": cpu,
                "turn_ms": turn["turn_ms"],
                "tui_turn_ms": tui_turn,
                "multi_turn": multi,
                "stats": {
                    "version_ms": version_ms,
                    "install_mib": install_mib,
                    "first_frame_ms": frame_stats,
                    "first_input_ms": input_stats,
                    "idle_rss_mib": stats(rss),
                    "idle_cpu_pct": stats(cpu),
                    "turn_ms": turn_stats,
                    "tui_turn_ms": tui_turn_stats,
                },
            }
        print_table(report)
        if args.baseline:
            diff_against_baseline(report, args.baseline, args.max_regression)
        if args.out:
            Path(args.out).write_text(json.dumps(report, indent=2))
            print(f"wrote {args.out}")
    finally:
        mock.terminate()
        shutil.rmtree(tmp, ignore_errors=True)
        for path in created_dirs:
            shutil.rmtree(path, ignore_errors=True)
    return 0


def diff_against_baseline(report: dict, baseline_path: str, max_regression: float) -> None:
    """Compare medians with a previous report and flag regressions.

    Only metrics present in both reports are compared. A metric is a
    regression when it got slower/larger by more than `max_regression`
    percent; with the default 0 the diff is informational.
    """
    try:
        baseline = json.loads(Path(baseline_path).read_text())
    except (OSError, ValueError) as error:
        raise SystemExit(f"cannot read baseline {baseline_path}: {error}")
    old_agents = baseline.get("agents", {})
    metrics = (
        "first_frame_ms", "first_input_ms", "idle_rss_mib",
        "idle_cpu_pct", "turn_ms", "tui_turn_ms",
    )
    # Below this absolute delta a metric is in the noise; a 100% change of
    # 0.2% CPU is not a regression. Units match the metric.
    noise_floor = {
        "first_frame_ms": 5.0,
        "first_input_ms": 3.0,
        "idle_rss_mib": 8.0,
        "idle_cpu_pct": 1.0,
        "turn_ms": 10.0,
        "tui_turn_ms": 10.0,
    }
    print("\n== diff vs baseline ==", flush=True)
    regressions: list[str] = []
    for name, agent in report.get("agents", {}).items():
        if name not in old_agents:
            continue
        old_stats = old_agents[name].get("stats") or old_agents[name].get("medians") or {}
        new_stats = agent.get("stats", {})
        parts = []
        for metric in metrics:
            old = old_stats.get(metric)
            new = new_stats.get(metric)
            if isinstance(old, dict):
                old = old.get("median")
            if isinstance(new, dict):
                new = new.get("median")
            if old is None or new is None:
                continue
            change = ((new - old) / old * 100.0) if old else 0.0
            delta = new - old
            significant = abs(delta) >= noise_floor.get(metric, 0.0)
            marker = ""
            if max_regression > 0 and change > max_regression and significant:
                marker = " !"
                regressions.append(f"{name}.{metric} +{change:.1f}%")
            parts.append(f"{metric}={change:+.1f}%{marker}")
        if parts:
            print(f"  {name:12s} " + " ".join(parts))
    if regressions:
        print("REGRESSIONS over threshold:", ", ".join(regressions), flush=True)
        raise SystemExit(1)


def print_table(report: dict) -> None:
    """Print a compact table sorted by first-frame time."""
    agents = report.get("agents", {})
    if not agents:
        return
    ordered = sorted(
        agents, key=lambda name: agents[name]["stats"]["first_frame_ms"]["median"]
    )
    floor = report.get("host", {}).get("tmux_floor_ms", 0.0)
    has_multi = any(agents[name].get("multi_turn") for name in ordered)
    print("\n== summary (median, ms) ==", flush=True)
    header = (
        f"{'agent':12s} {'version':>7s} {'first_frame':>12s} {'p95':>7s} "
        f"{'first_input':>12s} {'RSS MiB':>9s} {'CPU %':>7s} "
        f"{'print turn':>11s} {'TUI turn':>9s} {'install':>8s}"
    )
    if has_multi:
        header += f" {'turns':>6s} {'+RSS MiB':>9s}"
    print(header)
    for name in ordered:
        s = agents[name]["stats"]
        line = (
            f"{name:12s} {s['version_ms']:7.1f} "
            f"{s['first_frame_ms']['median']:12.1f} {s['first_frame_ms']['p95']:7.1f} "
            f"{s['first_input_ms']['median']:12.1f} "
            f"{s['idle_rss_mib']['median']:9.1f} "
            f"{s['idle_cpu_pct']['median']:7.2f} "
            f"{s['turn_ms']['median']:11.1f} {s['tui_turn_ms']['median']:9.1f} "
            f"{s.get('install_mib', 0.0):7.1f}M"
        )
        multi = agents[name].get("multi_turn")
        if has_multi:
            if multi:
                line += f" {multi['turns']:6d} {multi['delta_mib']:9.1f}"
            else:
                line += f" {'-':>6s} {'-':>9s}"
        print(line)
    if floor:
        print(f"(tmux harness floor: {floor:.1f} ms; differences below it are noise)")


if __name__ == "__main__":
    raise SystemExit(main())
