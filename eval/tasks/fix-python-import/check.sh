#!/usr/bin/env bash
set -euo pipefail
python3 -c 'from app import result; assert result() == 42'
