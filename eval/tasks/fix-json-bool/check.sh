#!/usr/bin/env bash
set -euo pipefail
python3 - <<'PY'
import json
with open("config.json") as handle:
    config = json.load(handle)
assert config["enabled"] is True
assert config["retries"] == 3
PY
