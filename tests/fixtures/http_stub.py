#!/usr/bin/env python3
"""Minimal HTTP MCP downstream stub for seahawk's wire tests.

Seahawk's `[downstream]` client speaks the legacy HTTP shape:
`initialize` at era 2025-11-25, session id in the
`Mcp-Session-Id` response header, then `tools/list`. This stub
answers exactly that subset with an empty toolset, so
`seahawk_surface` (which refuses when the downstream is down)
can succeed and the stdio census riding its payload can be
asserted end to end. Prints `PORT <n>` once listening.
"""

import json
import sys
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer


class Handler(BaseHTTPRequestHandler):
    def log_message(self, *args):  # keep the test log clean
        pass

    def _send_json(self, payload, status=200, session=False):
        body = json.dumps(payload).encode()
        self.send_response(status)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(body)))
        if session:
            self.send_header("Mcp-Session-Id", "stub-session")
        self.end_headers()
        self.wfile.write(body)

    def do_POST(self):
        length = int(self.headers.get("Content-Length") or 0)
        raw = self.rfile.read(length) if length else b""
        try:
            frame = json.loads(raw or b"{}")
        except ValueError:
            frame = {}
        method = frame.get("method", "")
        fid = frame.get("id")
        if method == "initialize":
            self._send_json(
                {
                    "jsonrpc": "2.0",
                    "id": fid,
                    "result": {
                        "protocolVersion": "2025-11-25",
                        "capabilities": {},
                        "serverInfo": {"name": "stub", "version": "0"},
                    },
                },
                session=True,
            )
        elif method.startswith("notifications/"):
            self._send_json({}, status=202)
        elif method == "tools/list":
            self._send_json(
                {"jsonrpc": "2.0", "id": fid, "result": {"tools": []}}
            )
        elif fid is not None:
            self._send_json({"jsonrpc": "2.0", "id": fid, "result": {}})
        else:
            self._send_json({}, status=202)

    def do_GET(self):
        self._send_json({}, status=405)


def main():
    server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
    print(f"PORT {server.server_address[1]}", flush=True)
    server.serve_forever()


if __name__ == "__main__":
    sys.exit(main())
