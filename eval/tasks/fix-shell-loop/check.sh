#!/usr/bin/env bash
set -euo pipefail
[[ "$(bash hello.sh)" == $'1\n2\n3' ]]
