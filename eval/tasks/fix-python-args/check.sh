#!/usr/bin/env bash
set -euo pipefail
python3 - <<'PY'
from app import total
assert total(1, 2, 3) == 6
assert total() == 0
PY
