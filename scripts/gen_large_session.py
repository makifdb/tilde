#!/usr/bin/env python3
"""Generate a deterministic ~1M-token JSONL session for RSS measurement.

The log matches `SessionRecord::Message` in `tcode-core`: every message record
carries an `id` and a `parent` link, and the active leaf is recorded after each
message. A generator that wrote bare `{"type":"message","message":...}` lines
was treated as a torn tail by the loader and truncated on open.
"""

import json
import sys

MESSAGES = 1000
CHARS = 4000
OUT = sys.argv[1] if len(sys.argv) > 1 else "large-session.jsonl"


def message_record(index: int, body: str) -> dict:
    role = "user" if index % 2 == 0 else "assistant"
    message = {
        "role": role,
        "blocks": [{"type": "text", "data": body}],
    }
    if role == "assistant":
        message["usage"] = {"input": 0, "output": 0, "cache_read": 0, "cache_write": 0}
        message["stop"] = "stop"
    return {
        "type": "message",
        "id": index + 1,
        "parent": index if index > 0 else None,
        "message": message,
    }


def main() -> None:
    with open(OUT, "w", encoding="utf-8") as handle:
        handle.write(json.dumps({"type": "meta", "version": 1, "created_at": 0}) + "\n")
        for index in range(MESSAGES):
            body = f"{index:04d}:" + ("x" * (CHARS - 5))
            handle.write(
                json.dumps(message_record(index, body), separators=(",", ":")) + "\n"
            )
            handle.write(
                json.dumps({"type": "leaf", "id": index + 1}, separators=(",", ":")) + "\n"
            )

    print(f"wrote {OUT}: {MESSAGES} messages, ~{MESSAGES * CHARS // 4} estimated tokens")


if __name__ == "__main__":
    main()
