#!/usr/bin/env bash
set -euo pipefail
jq -e '.server.port == 3000 and .name == "demo"' config.json >/dev/null
