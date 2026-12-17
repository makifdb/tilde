#!/usr/bin/env bash
set -euo pipefail
out="$(bash finish.sh)"
[[ "$out" == "done" ]]
