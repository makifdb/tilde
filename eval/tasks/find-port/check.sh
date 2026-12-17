#!/usr/bin/env bash
set -euo pipefail
grep -qx 'port = 8080' config/app.toml
! grep -q '3000' config/app.toml
grep -qx 'name = "demo-service"' config/app.toml
grep -qx 'debug = true' config/app.toml
