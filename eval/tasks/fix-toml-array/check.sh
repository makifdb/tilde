#!/usr/bin/env bash
set -euo pipefail
grep -qx 'features = \["a", "b"\]' config.toml
grep -qx 'name = "demo"' config.toml
