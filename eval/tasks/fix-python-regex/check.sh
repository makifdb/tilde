#!/usr/bin/env bash
set -euo pipefail
python3 -c 'from app import numbers; assert numbers("a12 b34") == ["12", "34"]'
