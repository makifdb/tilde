#!/usr/bin/env bash
set -euo pipefail
[[ "$(bash args.sh one two)" == $'one\ntwo' ]]
