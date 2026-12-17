#!/usr/bin/env bash
set -euo pipefail
node -e 'const { doubled } = require("./app.js"); if (JSON.stringify(doubled([1, 2, 3])) !== "[2,4,6]") process.exit(1);'
