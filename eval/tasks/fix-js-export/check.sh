#!/usr/bin/env bash
set -euo pipefail
node -e 'const { triple } = require("./app.js"); if (triple(4) !== 12) process.exit(1);'
