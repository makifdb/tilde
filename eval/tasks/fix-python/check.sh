#!/usr/bin/env bash
set -euo pipefail
python3 -c 'from app import add; assert add(2, 3) == 5'
