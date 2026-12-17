#!/usr/bin/env bash
set -euo pipefail
python3 -c 'from app import Counter; c = Counter(); c.increment(); c.increment(); assert c.value == 2'
