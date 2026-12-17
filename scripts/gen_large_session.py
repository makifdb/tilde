#!/usr/bin/env python3
"""Generate a deterministic ~1M-token JSONL session for RSS measurement."""

import json
import sys

MESSAGES = 1000
CHARS = 4000
OUT = sys.argv[1] if len(sys.argv) > 1 else "large-session.jsonl"

with open(OUT, "w", encoding="utf-8") as handle:
    handle.write(json.dumps({"type": "meta", "version": 1, "created_at": 0}) + "\n")
    for index in range(MESSAGES):
        role = "user" if index % 2 == 0 else "assistant"
        body = f"{index:04d}:" + ("x" * (CHARS - 5))
        record = {
            "type": "message",
            "message": {
                "role": role,
                "blocks": [{"type": "text", "data": body}],
            },
        }
        handle.write(json.dumps(record, separators=(",", ":")) + "\n")

print(f"wrote {OUT}: {MESSAGES} messages, ~{MESSAGES * CHARS // 4} estimated tokens")
