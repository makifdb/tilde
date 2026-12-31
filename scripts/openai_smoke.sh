#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")/.."

BIN=${1:-target/debug/tilde}
if [[ ! -x "$BIN" ]]; then
  cargo build -p tilde
fi
BIN="$(cd "$(dirname "$BIN")" && pwd)/$(basename "$BIN")"

if ! command -v python3 >/dev/null 2>&1; then
  echo "OpenAI provider smoke SKIP: python3 not installed" >&2
  exit 0
fi

TMP=$(mktemp -d)
SERVER_PID=""
cleanup() {
  if [[ -n "$SERVER_PID" ]]; then
    kill "$SERVER_PID" 2>/dev/null || true
    wait "$SERVER_PID" 2>/dev/null || true
  fi
  rm -rf "$TMP"
}
trap cleanup EXIT

cat >"$TMP/server.py" <<'PY'
import json
import sys
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer


class Handler(BaseHTTPRequestHandler):
    def do_POST(self):
        if self.path != "/v1/chat/completions":
            self.send_error(404)
            return
        if self.headers.get("Authorization") != "Bearer smoke-key":
            self.send_error(401)
            return
        length = int(self.headers.get("Content-Length", "0"))
        try:
            payload = json.loads(self.rfile.read(length))
        except json.JSONDecodeError:
            self.send_error(400)
            return
        if payload.get("model") != "smoke-model":
            self.send_error(400)
            return
        events = [
            {"choices": [{"delta": {"content": "openai smoke ok"}}]},
            {
                "choices": [{"delta": {}, "finish_reason": "stop"}],
                "usage": {"prompt_tokens": 4, "completion_tokens": 3},
            },
        ]
        body = "".join(f"data: {json.dumps(event)}\n\n" for event in events)
        body += "data: [DONE]\n\n"
        encoded = body.encode()
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.send_header("Content-Length", str(len(encoded)))
        self.end_headers()
        self.wfile.write(encoded)
        self.wfile.flush()

    def log_message(self, _format, *_args):
        pass


server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
with open(sys.argv[1], "w", encoding="utf-8") as handle:
    handle.write(str(server.server_port))
    handle.flush()
server.serve_forever()
PY

python3 "$TMP/server.py" "$TMP/port" >"$TMP/server.log" 2>&1 &
SERVER_PID=$!

for _ in $(seq 1 100); do
  [[ -s "$TMP/port" ]] && break
  sleep 0.05
done
if [[ ! -s "$TMP/port" ]]; then
  echo "OpenAI provider smoke FAILED: server did not start" >&2
  cat "$TMP/server.log" >&2 || true
  exit 1
fi
PORT="$(cat "$TMP/port")"

if ! OUT=$(cd "$TMP" && TILDE_SMOKE_KEY=smoke-key "$BIN" \
  --provider openai \
  --base-url "http://127.0.0.1:$PORT/v1" \
  --api-key-env TILDE_SMOKE_KEY \
  --model smoke-model \
  -p "say ok" 2>"$TMP/agent.err"); then
  echo "OpenAI provider smoke FAILED: agent exited nonzero" >&2
  cat "$TMP/agent.err" >&2 || true
  cat "$TMP/server.log" >&2 || true
  exit 1
fi

if [[ "$OUT" != *"openai smoke ok"* ]]; then
  echo "OpenAI provider smoke FAILED: unexpected output" >&2
  printf '%s\n' "$OUT" >&2
  cat "$TMP/agent.err" >&2 || true
  exit 1
fi

echo "OpenAI provider smoke OK"
