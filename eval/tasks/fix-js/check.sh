#!/usr/bin/env bash
set -euo pipefail
node -e 'const { double } = require("./app.js"); if (double(21) !== 42) process.exit(1);'
