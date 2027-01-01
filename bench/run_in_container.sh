#!/usr/bin/env bash
# Run bench/compare_agents.py inside a Docker container.
#
# The image builds tilde from this checkout and installs every agent under
# /opt/agent-bench, so a run touches nothing on the host: no HOME config, no
# daemons, no temp dirs outside the container. Numbers are Linux numbers; do
# not compare them with the macOS table (tilde's macOS keychain cost is absent
# on Linux).
#
# Usage:
#   bench/run_in_container.sh                         # build if needed, full run
#   bench/run_in_container.sh --runs 10 --only typ0,fx
#   OUT=bench/linux-comparison-2027-01-01.json bench/run_in_container.sh
#   NO_BUILD=1 bench/run_in_container.sh              # reuse the existing image
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
IMAGE="${BENCH_IMAGE:-tilde-bench}"
OUT="${OUT:-}"

if [[ "${NO_BUILD:-0}" != "1" ]]; then
  docker build -f "$ROOT/bench/Dockerfile" -t "$IMAGE" "$ROOT"
fi

args=("$@")
if [[ -n "$OUT" ]]; then
  mkdir -p "$(dirname "$OUT")"
  args+=("--out" "/out/$(basename "$OUT")")
  exec docker run --rm -v "$(cd "$(dirname "$OUT")" && pwd):/out" "$IMAGE" "${args[@]}"
fi
exec docker run --rm "$IMAGE" "${args[@]}"
