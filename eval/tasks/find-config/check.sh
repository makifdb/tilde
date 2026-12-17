#!/usr/bin/env bash
set -euo pipefail
grep -qx 'port = 8080' config/app.toml
grep -qx 'host = "127.0.0.1"' config/app.toml
! grep -q '3000' config/app.toml
grep -q 'deployment notes' config/notes.txt
