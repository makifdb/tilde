#!/usr/bin/env bash
set -euo pipefail
task="$(cd "$(dirname "$0")" && pwd)"
cp "$task/hidden/rename.test.js" test/
node --test test/rename.test.js
grep -q finished README.md
