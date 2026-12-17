#!/usr/bin/env bash
set -euo pipefail
python3 - <<'PY'
from app import first_three
assert first_three([1, 2, 3, 4]) == [1, 2, 3]
assert first_three([1, 2]) == [1, 2]
PY
