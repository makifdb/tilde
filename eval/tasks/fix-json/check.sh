#!/usr/bin/env bash
set -euo pipefail
jq -e '.name == "demo" and .port == 8080' config.json >/dev/null
