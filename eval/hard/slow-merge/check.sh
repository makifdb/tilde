#!/usr/bin/env bash
set -euo pipefail
task="$(cd "$(dirname "$0")" && pwd)"
cp "$task/seed/test_merge.py" "$task/hidden/test_same_result.py" .
python3 -m unittest test_merge test_same_result
