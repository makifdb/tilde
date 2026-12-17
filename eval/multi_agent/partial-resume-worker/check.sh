#!/usr/bin/env bash
set -euo pipefail
[[ "$(tr -d '[:space:]' < answer.txt)" == "100" ]]
