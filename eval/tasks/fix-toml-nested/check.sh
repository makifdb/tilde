#!/usr/bin/env bash
set -euo pipefail
python3 -c 'import tomllib; data = tomllib.load(open("config.toml", "rb")); assert data["server"]["port"] == 3000 and data["server"]["host"] == "localhost"'
