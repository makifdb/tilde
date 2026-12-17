#!/usr/bin/env bash
set -euo pipefail
node -e 'const { greet } = require("./app.js"); if (greet({ username: "Ada" }) !== "Hello Ada") process.exit(1);'
