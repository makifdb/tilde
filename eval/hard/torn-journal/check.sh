#!/usr/bin/env bash
set -euo pipefail
task="$(cd "$(dirname "$0")" && pwd)"
cp "$task/seed/test_journal.py" "$task/hidden/test_crash.py" .
python3 -m unittest test_journal test_crash
