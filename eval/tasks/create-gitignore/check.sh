#!/usr/bin/env bash
set -euo pipefail
[[ "$(cat .gitignore)" == $'__pycache__/\n*.log' ]]
[[ "$(cat src/main.py)" == 'print("hello")' ]]
