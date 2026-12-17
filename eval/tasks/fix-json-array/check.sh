#!/usr/bin/env bash
set -euo pipefail
python3 - <<'PY'
import json
with open("config.json") as handle:
    config = json.load(handle)
assert config["servers"][0]["port"] == 8080
assert config["servers"][0]["name"] == "api"
assert config["debug"] is True
PY
