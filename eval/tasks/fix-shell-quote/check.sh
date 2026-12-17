#!/usr/bin/env bash
set -euo pipefail
out="$(bash args.sh "a b" c)"
[[ "$out" == $'a b\nc' ]]
