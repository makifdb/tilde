#!/usr/bin/env bash
set -euo pipefail
python3 -c 'from app import unique; assert unique([3, 1, 3, 2, 1]) == [3, 1, 2]'
