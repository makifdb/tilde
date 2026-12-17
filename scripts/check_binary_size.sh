#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")/.."

BIN=${1:-target/release/tcode}
if [[ ! -f "$BIN" ]]; then
  cargo build --release -p tcode
fi
BYTES=$(stat -f%z "$BIN" 2>/dev/null || stat -c%s "$BIN")
BUDGET=${BINARY_SIZE_BUDGET_BYTES:-20971520}
HUMAN=$(python3 - "$BYTES" <<'PY'
import sys
print(f"{int(sys.argv[1]) / (1024 * 1024):.2f} MiB")
PY
)
BUDGET_HUMAN=$(python3 - "$BUDGET" <<'PY'
import sys
print(f"{int(sys.argv[1]) / (1024 * 1024):.2f} MiB")
PY
)
if (( BYTES > BUDGET )); then
  echo "binary size gate FAILED: $BIN is $HUMAN (budget $BUDGET_HUMAN)" >&2
  exit 1
fi
echo "binary size gate OK: $BIN is $HUMAN (budget $BUDGET_HUMAN)"
