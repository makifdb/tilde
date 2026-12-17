#!/usr/bin/env bash
set -euo pipefail
node -e 'const { fetchValue } = require("./app.js"); fetchValue().then((value) => { if (value !== 2) process.exit(1); });'
