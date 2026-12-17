#!/usr/bin/env python3
import json
import sys
from urllib.parse import parse_qs
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

CLIENT_ID = "dcr-client"
ACCESS = "device-token"

class Handler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, *args):
        pass

    def send_json(self, status, value, headers=None):
        body = json.dumps(value).encode()
        self.send_response(status)
        self.send_header("content-type", "application/json")
        self.send_header("content-length", str(len(body)))
        for key, value in (headers or {}).items():
            self.send_header(key, value)
        self.end_headers()
        self.wfile.write(body)

    def base(self):
        return f"http://127.0.0.1:{self.server.server_port}"

    def do_GET(self):
        if self.path.startswith("/.well-known/oauth-protected-resource"):
            self.send_json(200, {
                "resource": f"{self.base()}/mcp",
                "authorization_servers": [self.base()],
                "scopes_supported": ["mcp"],
            })
        elif self.path.startswith("/.well-known/oauth-authorization-server"):
            self.send_json(200, {
                "issuer": self.base(),
                "authorization_endpoint": f"{self.base()}/authorize",
                "token_endpoint": f"{self.base()}/token",
                "device_authorization_endpoint": f"{self.base()}/device",
                "registration_endpoint": f"{self.base()}/register",
                "scopes_supported": ["mcp"],
            })
        else:
            self.send_json(404, {"error": "not found"})

    def do_POST(self):
        length = int(self.headers.get("content-length", "0"))
        raw = self.rfile.read(length)
        if self.path == "/register":
            self.send_json(201, {"client_id": CLIENT_ID, "token_endpoint_auth_method": "none"})
            return
        if self.path == "/device":
            self.send_json(200, {
                "device_code": "device-123",
                "user_code": "ABCD-EFGH",
                "verification_uri": f"{self.base()}/device",
                "verification_uri_complete": f"{self.base()}/device?user_code=ABCD-EFGH",
                "interval": 1,
                "expires_in": 30,
            })
            return
        if self.path == "/token":
            parsed = parse_qs(raw.decode())
            form = {key: values[0] for key, values in parsed.items()}
            if form.get("grant_type") == "urn:ietf:params:oauth:grant-type:device_code" and form.get("device_code") == "device-123":
                self.send_json(200, {
                    "access_token": ACCESS,
                    "refresh_token": "device-refresh",
                    "expires_in": 3600,
                    "token_type": "Bearer",
                })
            elif form.get("grant_type") == "refresh_token" and form.get("refresh_token") == "device-refresh":
                self.send_json(200, {
                    "access_token": "device-token-refreshed",
                    "refresh_token": "device-refresh-2",
                    "expires_in": 3600,
                    "token_type": "Bearer",
                })
            else:
                self.send_json(400, {"error": "invalid_grant"})
            return
        if self.path == "/mcp":
            if self.headers.get("authorization") != f"Bearer {ACCESS}":
                self.send_response(401)
                self.send_header("www-authenticate", f'Bearer resource_metadata="{self.base()}/.well-known/oauth-protected-resource"')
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
                result = {"protocolVersion": "2024-11-05", "capabilities": {"tools": {}}, "serverInfo": {"name": "device-echo", "version": "1"}}
            elif method == "tools/list":
                result = {"tools": [{
                    "name": "echo",
                    "description": "Echo after device OAuth",
                    "inputSchema": {"type": "object", "properties": {"text": {"type": "string"}}, "required": ["text"], "additionalProperties": False},
                }]}
            elif method == "tools/call":
                result = {"content": [{"type": "text", "text": (request.get("params") or {}).get("arguments", {}).get("text", "")}]}
            else:
                result = {}
            self.send_json(200, {"jsonrpc": "2.0", "id": request["id"], "result": result})
            return
        self.send_json(404, {"error": "not found"})

server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
print(server.server_port, flush=True)
server.serve_forever()
