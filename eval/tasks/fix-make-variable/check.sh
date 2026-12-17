#!/usr/bin/env bash
set -euo pipefail
[[ "$(make -s run)" == "hello" ]]
