#!/usr/bin/env bash
set -euo pipefail
[[ "$(make -s test)" == "ok" ]]
