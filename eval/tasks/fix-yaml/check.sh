#!/usr/bin/env bash
set -euo pipefail
grep -qx 'port: 8080' config.yaml
grep -qx 'service: demo' config.yaml
grep -qx 'debug: true' config.yaml
! grep -q '3000' config.yaml
