#!/usr/bin/env python3
"""Minimal local mock LLM server for cross-agent benchmarking.

Speaks three SSE dialects on one port so every coding agent can be pointed at
the same deterministic endpoint:

  POST /v1/chat/completions   OpenAI chat completions (tilde, omp, pi, ...)
  POST /v1/messages           Anthropic messages (claude)
  POST /v1/responses          OpenAI responses (codex)

The reply is a fixed text after a configurable delay. The delay isolates
agent overhead: every agent pays the same simulated model latency.

With BENCH_TOOL_CALL=1 the first response is a tool call instead of text, and
the second (once the tool result comes back) is the text reply. The tool is
picked from the request's own `tools` list and its arguments are built from the
declared schema, so no per-agent tool names are hardcoded. Every agent's tool
call path (schema serialization, approval, result replay) is therefore
measured on the same task.

Arguments: port [delay_ms] [reply]
Env: BENCH_REPLY (default bench-ok), BENCH_TOOL_CALL (0/1), BENCH_TOOL_FILE
(default hello.txt, must exist in the benchmark workdir).
"""

from __future__ import annotations

import json
import os
import sys
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

DELAY_MS = int(sys.argv[2]) if len(sys.argv) > 2 else 0
# Distinctive default so a TUI capture can tell the reply from chrome text.
REPLY = sys.argv[3] if len(sys.argv) > 3 else os.environ.get("BENCH_REPLY", "bench-ok")
TOOL_CALL = os.environ.get("BENCH_TOOL_CALL", "0") == "1"
TOOL_FILE = os.environ.get("BENCH_TOOL_FILE", "hello.txt")

LOG: list[tuple[float, str, str | None]] = []

# Each response carries a counter suffix so a TUI probe can tell a new reply
# from an old one still visible in the transcript: REPLY-1, REPLY-2, ...
_reply_counter = 0
_reply_lock = threading.Lock()


def next_reply() -> str:
    global _reply_counter
    with _reply_lock:
        _reply_counter += 1
        return f"{REPLY}-{_reply_counter}"


def sse(event: str | None, payload: dict) -> bytes:
    prefix = f"event: {event}\n" if event else ""
    return f"{prefix}data: {json.dumps(payload)}\n\n".encode()


# Tool names that read a file, in preference order, per protocol family.
READ_TOOL_PREFERENCE = (
    "read_file", "read", "Read", "view_file", "open_file", "cat",
)
SHELL_TOOL_PREFERENCE = ("bash", "Bash", "shell", "exec_command", "run_command")


def tool_name(tool: dict) -> str:
    if "function" in tool:
        return tool["function"].get("name") or ""
    return tool.get("name") or ""


def tool_schema(tool: dict) -> dict:
    if "function" in tool:
        return tool["function"].get("parameters") or {}
    return tool.get("input_schema") or tool.get("parameters") or {}


def pick_tool(tools: list[dict], preferred: tuple[str, ...]) -> tuple[dict, str, dict] | None:
    """Find the first preferred tool that exists and has a schema."""
    by_name = {tool_name(t): t for t in tools if isinstance(t, dict)}
    for name in preferred:
        if name in by_name:
            schema = tool_schema(by_name[name])
            if isinstance(schema, dict) and schema.get("properties"):
                return by_name[name], name, schema
    return None


def build_arguments(schema: dict, tool: str) -> dict:
    """Fill the required fields of a tool schema for a simple read/echo task."""
    props = schema.get("properties") or {}
    args: dict = {}
    for field in schema.get("required") or []:
        lower = field.lower()
        if lower in ("path", "file_path", "target_file", "file", "filename"):
            args[field] = TOOL_FILE
        elif lower in ("command", "cmd"):
            args[field] = f"cat {TOOL_FILE}"
        elif lower == "action":
            # fx's shell tool takes an action discriminator.
            args[field] = "run" if "command" in props else "start"
            if "command" in props:
                args["command"] = f"cat {TOOL_FILE}"
        elif lower in ("pattern", "query", "url", "old_string", "new_string"):
            args[field] = TOOL_FILE
        elif lower == "content":
            args[field] = "bench\n"
        else:
            args[field] = TOOL_FILE
    if tool == "shell" and "command" not in args and "command" in props:
        args["command"] = f"cat {TOOL_FILE}"
    return args


def wants_tool_call(body: dict) -> bool:
    """First response of a session: call a tool if the agent offered one."""
    if not TOOL_CALL:
        return False
    messages = body.get("messages") or body.get("input") or []
    if isinstance(messages, dict):
        messages = [messages]
    # After the first tool result the model answers with text.
    for message in messages:
        if not isinstance(message, dict):
            continue
        if message.get("role") in ("tool", "function"):
            return False
        # Responses API replays the tool result as its own item type.
        if message.get("type") in ("function_call_output", "custom_tool_call_output"):
            return False
        content = message.get("content")
        if isinstance(content, list):
            for block in content:
                if isinstance(block, dict) and block.get("type") == "tool_result":
                    return False
    return bool(body.get("tools"))


def choose_call(body: dict) -> tuple[str, dict] | None:
    tools = [t for t in (body.get("tools") or []) if isinstance(t, dict)]
    chosen = pick_tool(tools, READ_TOOL_PREFERENCE)
    if chosen is None:
        chosen = pick_tool(tools, SHELL_TOOL_PREFERENCE)
    if chosen is None:
        return None
    _, name, schema = chosen
    return name, build_arguments(schema, name)


class Handler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, *args):  # silence
        pass

    def _body(self) -> dict:
        length = int(self.headers.get("Content-Length", "0"))
        raw = self.rfile.read(length) if length else b"{}"
        try:
            return json.loads(raw or b"{}")
        except Exception:
            return {}

    def _start_sse(self) -> None:
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.send_header("Cache-Control", "no-cache")
        self.send_header("Connection", "close")
        self.end_headers()

    def do_POST(self) -> None:
        body = self._body()
        path = self.path.split("?")[0]
        LOG.append((time.time(), path, body.get("model")))
        call = choose_call(body) if wants_tool_call(body) else None
        reply = next_reply()
        if path.endswith("/chat/completions"):
            self._chat(call, reply)
        elif path.endswith("/messages"):
            self._anthropic(call, reply)
        elif path.endswith("/responses"):
            self._responses(call, reply)
        else:
            self.send_response(404)
            self.send_header("Content-Length", "0")
            self.end_headers()

    def do_GET(self) -> None:
        # omp/pi may probe model lists.
        payload = json.dumps({"object": "list", "data": []}).encode()
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(payload)))
        self.end_headers()
        self.wfile.write(payload)

    def _chat(self, call: tuple[str, dict] | None, reply: str) -> None:
        if DELAY_MS:
            time.sleep(DELAY_MS / 1000)
        self._start_sse()
        if call is not None:
            name, arguments = call
            chunks = [
                {"id": "chatcmpl-bench", "object": "chat.completion.chunk",
                 "created": 0, "model": "bench",
                 "choices": [{"index": 0, "delta": {"role": "assistant", "tool_calls": [
                     {"index": 0, "id": "call_bench_1", "type": "function",
                      "function": {"name": name, "arguments": json.dumps(arguments)}}]},
                     "finish_reason": None}]},
                {"id": "chatcmpl-bench", "object": "chat.completion.chunk",
                 "created": 0, "model": "bench",
                 "choices": [{"index": 0, "delta": {}, "finish_reason": "tool_calls"}],
                 "usage": {"prompt_tokens": 10, "completion_tokens": 5, "total_tokens": 15}},
            ]
        else:
            chunks = [
                {"id": "chatcmpl-bench", "object": "chat.completion.chunk", "created": 0,
                 "model": "bench", "choices": [{"index": 0, "delta": {"role": "assistant", "content": reply},
                                                "finish_reason": None}]},
                {"id": "chatcmpl-bench", "object": "chat.completion.chunk", "created": 0,
                 "model": "bench", "choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}],
                 "usage": {"prompt_tokens": 10, "completion_tokens": 1, "total_tokens": 11}},
            ]
        for c in chunks:
            self.wfile.write(sse(None, c))
            self.wfile.flush()
        self.wfile.write(b"data: [DONE]\n\n")
        self.wfile.flush()

    def _anthropic(self, call: tuple[str, dict] | None, reply: str) -> None:
        if DELAY_MS:
            time.sleep(DELAY_MS / 1000)
        self._start_sse()
        if call is not None:
            name, arguments = call
            events = [
                ("message_start", {"type": "message_start", "message": {
                    "id": "msg_bench", "type": "message", "role": "assistant", "model": "bench",
                    "content": [], "stop_reason": None,
                    "usage": {"input_tokens": 10, "output_tokens": 0}}}),
                ("content_block_start", {"type": "content_block_start", "index": 0,
                                         "content_block": {"type": "tool_use", "id": "toolu_bench_1",
                                                           "name": name, "input": {}}}),
                ("content_block_delta", {"type": "content_block_delta", "index": 0,
                                         "delta": {"type": "input_json_delta",
                                                   "partial_json": json.dumps(arguments)}}),
                ("content_block_stop", {"type": "content_block_stop", "index": 0}),
                ("message_delta", {"type": "message_delta", "delta": {"stop_reason": "tool_use"},
                                   "usage": {"output_tokens": 5}}),
                ("message_stop", {"type": "message_stop"}),
            ]
        else:
            events = [
                ("message_start", {"type": "message_start", "message": {
                    "id": "msg_bench", "type": "message", "role": "assistant", "model": "bench",
                    "content": [], "stop_reason": None,
                    "usage": {"input_tokens": 10, "output_tokens": 0}}}),
                ("content_block_start", {"type": "content_block_start", "index": 0,
                                         "content_block": {"type": "text", "text": ""}}),
                ("content_block_delta", {"type": "content_block_delta", "index": 0,
                                         "delta": {"type": "text_delta", "text": reply}}),
                ("content_block_stop", {"type": "content_block_stop", "index": 0}),
                ("message_delta", {"type": "message_delta", "delta": {"stop_reason": "end_turn"},
                                   "usage": {"output_tokens": 1}}),
                ("message_stop", {"type": "message_stop"}),
            ]
        for name, payload in events:
            self.wfile.write(sse(name, payload))
            self.wfile.flush()

    def _responses(self, call: tuple[str, dict] | None, reply: str) -> None:
        if DELAY_MS:
            time.sleep(DELAY_MS / 1000)
        self._start_sse()
        if call is not None:
            name, arguments = call
            events = [
                ("response.created", {"type": "response.created", "response": {
                    "id": "resp_bench", "object": "response", "status": "in_progress",
                    "output": []}}),
                ("response.output_item.added", {"type": "response.output_item.added",
                                                "output_index": 0,
                                                "item": {"id": "fc_bench_1", "type": "function_call",
                                                         "status": "in_progress", "call_id": "call_bench_1",
                                                         "name": name, "arguments": ""}}),
                ("response.function_call_arguments.delta", {
                    "type": "response.function_call_arguments.delta", "item_id": "fc_bench_1",
                    "output_index": 0, "delta": json.dumps(arguments)}),
                ("response.function_call_arguments.done", {
                    "type": "response.function_call_arguments.done", "item_id": "fc_bench_1",
                    "output_index": 0, "arguments": json.dumps(arguments)}),
                ("response.output_item.done", {"type": "response.output_item.done",
                                               "output_index": 0,
                                               "item": {"id": "fc_bench_1", "type": "function_call",
                                                        "status": "completed", "call_id": "call_bench_1",
                                                        "name": name,
                                                        "arguments": json.dumps(arguments)}}),
                ("response.completed", {"type": "response.completed", "response": {
                    "id": "resp_bench", "object": "response", "status": "completed",
                    "output": [{"id": "fc_bench_1", "type": "function_call",
                                "status": "completed", "call_id": "call_bench_1",
                                "name": name, "arguments": json.dumps(arguments)}],
                    "usage": {"input_tokens": 10, "output_tokens": 5, "total_tokens": 15}}}),
            ]
        else:
            item = {"id": "msg_bench", "type": "message", "status": "in_progress",
                    "role": "assistant", "content": []}
            events = [
                ("response.created", {"type": "response.created", "response": {
                    "id": "resp_bench", "object": "response", "status": "in_progress",
                    "output": []}}),
                ("response.output_item.added", {"type": "response.output_item.added",
                                                "output_index": 0, "item": item}),
                ("response.content_part.added", {"type": "response.content_part.added",
                                                 "item_id": "msg_bench", "output_index": 0,
                                                 "content_index": 0,
                                                 "part": {"type": "output_text", "text": ""}}),
                ("response.output_text.delta", {"type": "response.output_text.delta",
                                                "item_id": "msg_bench", "output_index": 0,
                                                "content_index": 0, "delta": reply}),
                ("response.output_text.done", {"type": "response.output_text.done",
                                               "item_id": "msg_bench", "output_index": 0,
                                               "content_index": 0, "text": reply}),
                ("response.content_part.done", {"type": "response.content_part.done",
                                                "item_id": "msg_bench", "output_index": 0,
                                                "content_index": 0,
                                                "part": {"type": "output_text", "text": reply}}),
                ("response.output_item.done", {"type": "response.output_item.done",
                                               "output_index": 0,
                                               "item": {"id": "msg_bench", "type": "message",
                                                        "status": "completed", "role": "assistant",
                                                        "content": [{"type": "output_text",
                                                                     "text": reply}]}}),
                ("response.completed", {"type": "response.completed", "response": {
                    "id": "resp_bench", "object": "response", "status": "completed",
                    "output": [{"id": "msg_bench", "type": "message", "status": "completed",
                                "role": "assistant",
                                "content": [{"type": "output_text", "text": reply}]}],
                    "usage": {"input_tokens": 10, "output_tokens": 1, "total_tokens": 11}}}),
            ]
        for name, payload in events:
            self.wfile.write(sse(name, payload))
            self.wfile.flush()


def main() -> None:
    port = int(sys.argv[1]) if len(sys.argv) > 1 else 8787
    server = ThreadingHTTPServer(("127.0.0.1", port), Handler)
    print(
        f"mock llm on 127.0.0.1:{port} delay={DELAY_MS}ms tool_call={TOOL_CALL}",
        flush=True,
    )
    server.serve_forever()


if __name__ == "__main__":
    main()
