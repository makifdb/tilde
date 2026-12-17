#!/usr/bin/env bash
set -euo pipefail
for file in alpha.txt beta.txt gamma.txt; do
  grep -qx 'status = done' "$file"
  [[ "$(wc -l < "$file" | tr -d ' ')" == "1" ]]
done
