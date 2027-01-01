#!/usr/bin/env bash
# Install the coding agents used by bench/compare_agents.py into one cache
# directory, and remove them again with --clean.
#
# Everything lands under $AGENT_BENCH_DIR (default ~/.cache/agent-bench) and
# nothing is added to PATH, shell profiles or /usr/local. The harness points at
# the binaries by absolute path, so the host stays clean between runs.
#
# Usage:
#   bench/setup_agents.sh            # install everything for this OS/arch
#   bench/setup_agents.sh --clean    # remove the cache dir (agents, configs)
#   bench/setup_agents.sh --only pi,codex
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
DIR="${AGENT_BENCH_DIR:-$HOME/.cache/agent-bench}"
ONLY=""
CLEAN=0

while (($#)); do
  case "$1" in
    --clean) CLEAN=1; shift ;;
    --only) ONLY="$2"; shift 2 ;;
    -h|--help) sed -n '2,12p' "$0"; exit 0 ;;
    *) echo "unknown argument: $1" >&2; exit 2 ;;
  esac
done

if ((CLEAN)); then
  rm -rf "$DIR"
  echo "removed $DIR"
  exit 0
fi

case "$(uname -s)-$(uname -m)" in
  Darwin-arm64) OS=darwin; ARCH=aarch64 ;;
  Darwin-x86_64) OS=darwin; ARCH=x86_64 ;;
  Linux-x86_64) OS=linux; ARCH=x86_64 ;;
  Linux-aarch64|Linux-arm64) OS=linux; ARCH=aarch64 ;;
  *) echo "unsupported platform: $(uname -s)-$(uname -m)" >&2; exit 2 ;;
esac

wanted() {
  [[ -z "$ONLY" ]] && return 0
  [[ ",$ONLY," == *",$1,"* ]]
}

mkdir -p "$DIR/npm" "$DIR/bin"
cd "$DIR/npm"

# --- npm agents (pi, codex, claude, grok, opencode) -------------------------
npm_wanted=()
for name in pi codex claude grok opencode; do
  wanted "$name" && npm_wanted+=("$name")
done
if ((${#npm_wanted[@]})); then
  deps=()
  for name in "${npm_wanted[@]}"; do
    case "$name" in
      pi) deps+=('"@mariozechner/pi-coding-agent": "0.73.1"') ;;
      codex) deps+=('"@openai/codex": "0.180.0"') ;;
      claude) deps+=('"@anthropic-ai/claude-code": "2.1.358"') ;;
      grok) deps+=('"@xai-official/grok": "1.0.122"') ;;
      opencode) deps+=('"opencode-ai": "1.19.6"') ;;
    esac
  done
  joined="$(IFS=,; echo "${deps[*]}")"
  printf '{\n  "name": "agent-bench-tools",\n  "private": true,\n  "dependencies": {%s}\n}\n' "$joined" > package.json
  npm install --no-audit --no-fund --silent
fi

# --- omp (needs bun >= 1.4.4; its cli.js is bun-only syntax) ----------------
if wanted omp; then
  if ! command -v bun >/dev/null 2>&1; then
    echo "omp needs bun (>= 1.4.4) on PATH" >&2
    exit 2
  fi
  mkdir -p "$DIR/omp"
  (cd "$DIR/omp" && bun add @oh-my-pi/pi-coding-agent@19.9.1 >/dev/null)
fi

# --- GitHub release binaries (typ0, smelt, fx) ------------------------------
download() { # url dest
  curl -fsSL --retry 3 "$1" -o "$2"
}

if wanted typ0; then
  case "$OS-$ARCH" in
    darwin-aarch64) asset=typ0-macos-arm64 ;;
    darwin-x86_64) asset=typ0-macos-x86_64 ;;
    linux-aarch64) asset=typ0-linux-arm64 ;;
    linux-x86_64) asset=typ0-linux-x86_64 ;;
  esac
  download "https://github.com/galfrevn/typ0/releases/download/v0.2.11/$asset" "$DIR/bin/typ0"
  chmod +x "$DIR/bin/typ0"
fi

if wanted smelt; then
  case "$OS-$ARCH" in
    darwin-aarch64) asset=smelt-aarch64-apple-darwin.tar.gz ;;
    darwin-x86_64) asset=smelt-x86_64-apple-darwin.tar.gz ;;
    linux-aarch64) asset=smelt-aarch64-unknown-linux-musl.tar.gz ;;
    linux-x86_64) asset=smelt-x86_64-unknown-linux-musl.tar.gz ;;
  esac
  tmp="$(mktemp -d)"
  download "https://github.com/leonardcser/smelt/releases/download/v0.12.1/$asset" "$tmp/smelt.tar.gz"
  tar xzf "$tmp/smelt.tar.gz" -C "$tmp"
  install -m 755 "$tmp/smelt" "$DIR/bin/smelt"
  rm -rf "$tmp"
fi

if wanted fx; then
  case "$OS-$ARCH" in
    darwin-aarch64) asset=fx-macos-aarch64.tar.gz ;;
    darwin-x86_64) asset=fx-macos-x86_64.tar.gz ;;
    linux-aarch64) asset=fx-linux-aarch64.tar.gz ;;
    linux-x86_64) asset=fx-linux-x86_64.tar.gz ;;
  esac
  tmp="$(mktemp -d)"
  download "https://github.com/vercel-labs/fx/releases/download/v0.0.21/$asset" "$tmp/fx.tar.gz"
  tar xzf "$tmp/fx.tar.gz" -C "$tmp"
  fxbin="$(find "$tmp" -type f -name fx -perm -u+x | head -1)"
  install -m 755 "$fxbin" "$DIR/bin/fx"
  rm -rf "$tmp"
fi

echo
echo "agents installed under $DIR:"
for bin in "$DIR"/npm/node_modules/.bin/pi \
           "$DIR"/npm/node_modules/.bin/codex \
           "$DIR"/npm/node_modules/.bin/claude \
           "$DIR"/npm/node_modules/.bin/grok \
           "$DIR"/npm/node_modules/.bin/opencode \
           "$DIR"/omp/node_modules/.bin/omp \
           "$DIR"/bin/typ0 "$DIR"/bin/smelt "$DIR"/bin/fx; do
  [[ -x "$bin" ]] && printf '  %s\n' "$bin"
done
echo
echo "run: python3 $ROOT/bench/compare_agents.py --runs 5"
