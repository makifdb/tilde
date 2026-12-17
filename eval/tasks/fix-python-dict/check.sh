#!/usr/bin/env bash
set -euo pipefail
python3 - <<'PY'
from app import score
assert score("a") == 1
assert score("b") == 2
PY
