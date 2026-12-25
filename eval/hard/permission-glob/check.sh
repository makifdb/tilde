#!/usr/bin/env bash
set -euo pipefail
task="$(cd "$(dirname "$0")" && pwd)"
cp "$task/seed/test/glob.test.js" "$task/hidden/spec.test.js" test/
diff "$task/seed/SPEC.md" SPEC.md
node --test --test-timeout=60000 test/glob.test.js test/spec.test.js
