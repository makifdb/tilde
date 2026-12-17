#!/usr/bin/env bash
set -euo pipefail
node -e 'const { ordered } = require("./app.js"); if (JSON.stringify(ordered([10, 2, 1])) !== "[1,2,10]") process.exit(1);'
