#!/usr/bin/env bash
set -euo pipefail
node -e 'const { evens } = require("./app.js"); if (JSON.stringify(evens([1,2,3,4])) !== "[2,4]") process.exit(1);'
