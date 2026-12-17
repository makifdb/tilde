#!/usr/bin/env python3
import json
import sys
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

class Handler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, *args):
        pass

    def do_POST(self):
        length = int(self.headers.get("content-length", "0"))
        raw = self.rfile.read(length)
        if self.path == "/token":
            form = {}
            for part in raw.decode().split("&"):
                if "=" in part:
                    key, value = part.split("=", 1)
                    form[key] = value
            if form.get("grant_type") != "refresh_token" or form.get("refresh_token") != "refresh-1":
                self.send_response(400)
                self.send_header("content-length", "0")
                self.end_headers()
                return
            body = json.dumps({
                "access_token": "refreshed-token",
                "refresh_token": "refresh-2",
                "expires_in": 3600,
                "token_type": "Bearer",
            }).encode()
            self.send_response(200)
            self.send_header("content-type", "application/json")
            self.send_header("content-length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)
            return
        if self.headers.get("authorization") != "Bearer refreshed-token":
            self.send_response(401)
            self.send_header("www-authenticate", "Bearer")
            self.send_header("content-length", "0")
            self.end_headers()
            return
        request = json.loads(raw or b"{}")
        if "id" not in request:
            self.send_response(202)
            self.send_header("content-length", "0")
            self.end_headers()
            return
        method = request.get("method")
        if method == "initialize":
            result = {
                "protocolVersion": "2024-11-05",
                "capabilities": {"tools": {}},
                "serverInfo": {"name": "oauth-echo", "version": "1"},
            }
        elif method == "tools/list":
            result = {"tools": [{
                "name": "echo",
                "description": "Echo after OAuth",
                "inputSchema": {
                    "type": "object",
                    "properties": {"text": {"type": "string"}},
                    "required": ["text"],
                    "additionalProperties": False,
                },
            }]}
        elif method == "tools/call":
            result = {"content": [{"type": "text", "text": (request.get("params") or {}).get("arguments", {}).get("text", "")}]}
        else:
            result = {}
        body = json.dumps({"jsonrpc": "2.0", "id": request["id"], "result": result}).encode()
        self.send_response(200)
        self.send_header("content-type", "application/json")
        self.send_header("content-length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
print(server.server_port, flush=True)
server.serve_forever()
