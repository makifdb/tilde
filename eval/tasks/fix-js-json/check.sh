#!/usr/bin/env bash
set -euo pipefail
node -e 'const { port } = require("./app.js"); if (port("{\"port\":8080}") !== 8080) process.exit(1);'
