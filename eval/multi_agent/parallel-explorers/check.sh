#!/usr/bin/env bash
set -euo pipefail
expected='api=4202 relaxed
auth=4101 strict
web=4303 canary'
[[ "$(cat answer.txt)" == "$expected" ]]
grep -q 'port = 4202' services/api/config.toml
grep -q 'port = 4101' services/auth/config.toml
grep -q 'port = 4303' services/web/config.toml
