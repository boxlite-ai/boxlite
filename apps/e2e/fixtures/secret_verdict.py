"""Test upstream for Box-owned and organization secret injection."""

import hashlib
import sys
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer


class Handler(BaseHTTPRequestHandler):
    def do_GET(self):
        expected = {
            "/shared": ("X-Test-Shared", sys.argv[1]),
            "/private": ("X-Test-Private", sys.argv[2]),
        }
        rule = expected.get(self.path)
        status = 404
        if rule:
            header, digest = rule
            actual = hashlib.sha256(self.headers.get(header, "").encode()).hexdigest()
            status = 204 if actual == digest else 403
        self.send_response(status)
        self.send_header("Content-Length", "0")
        self.end_headers()

    def log_message(self, *args):
        pass


ThreadingHTTPServer(("0.0.0.0", 18080), Handler).serve_forever()
