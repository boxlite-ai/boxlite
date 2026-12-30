"""Probe an ephemeral local API with the same HTTPS CA and SNI as the SDK helper."""
import argparse
from contextlib import contextmanager
import hashlib
from http.server import BaseHTTPRequestHandler, HTTPServer
import json
import os
from pathlib import Path
import secrets
import ssl
import tempfile
import threading
from types import SimpleNamespace
from unittest import TestCase
from unittest.mock import Mock, patch

from certificates import material
from release import engine, operator_profile, sdk


class SDK(TestCase):
    def setUp(self):
        self.home = Path(self.enterContext(tempfile.TemporaryDirectory())).resolve()
        self.enterContext(patch.dict(os.environ, HOME=str(self.home)))
        self.parser = argparse.ArgumentParser()
        sdk.add_parser(self.parser.add_subparsers(dest="command", required=True))
        self.path = self.home / ".boxlite-cpctrl/sdk-keys/default.key"
        self.profile = None
        self.requests = []
        self.closed = False

    def invoke(self, *args):
        return sdk.run(self.parser.parse_args(["sdk", *args]), self.profile)

    def test_key_digest_excludes_newline_and_forget_requires_exact_identity(self):
        created = self.invoke("key", "create")
        self.assertEqual(self.path.stat().st_mode & 0o777, 0o600)
        raw = self.path.read_bytes()
        self.assertRegex(raw, rb"^[0-9a-f]{64}\n$")
        self.assertNotIn(raw.strip().decode(), json.dumps(created))
        self.assertEqual(created["sha256"], hashlib.sha256(raw.strip()).hexdigest())
        self.assertEqual(self.invoke("key", "digest")["sha256"], created["sha256"])
        with self.assertRaisesRegex(ValueError, "exists"):
            self.invoke("key", "create")
        with self.assertRaisesRegex(ValueError, "mismatch"):
            self.invoke("key", "forget", "--sha256", "a" * 64)
        self.assertEqual(self.path.read_bytes(), raw)
        result = self.invoke("key", "forget", "--sha256", created["sha256"])
        self.assertFalse(result["server_registration_changed"])
        self.assertFalse(self.path.exists())

    def test_unsafe_name_permissions_and_links_fail_closed(self):
        for bad in ("../other", "/absolute", "with space", "a"*33):
            with self.assertRaises(ValueError):
                self.invoke("key", "create", "--name", bad)
        self.invoke("key", "create")
        self.path.chmod(0o644)
        with self.assertRaises(ValueError):
            self.invoke("key", "digest")
        self.path.chmod(0o600)
        old = self.home / "old"
        os.link(self.path, old)
        with self.assertRaises(ValueError):
            self.invoke("key", "digest")
        self.path.unlink()
        self.path.symlink_to(old)
        with self.assertRaises(OSError):
            self.invoke("key", "digest")

    def serve(self):
        folder = self.home / "deploy"
        pw = self.home / "pass"
        pw.write_text(secrets.token_hex(24))
        pw.chmod(0o600)
        os.environ.pop("GITHUB_ACTIONS", None)
        engine.certificates("ultra", "init", folder, offline=self.home / "offline", passphrase_file=pw)
        tls = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
        tls.load_cert_chain(folder / "ultra-api-tls/tls.crt", folder / "ultra-api-tls/tls.key")
        requests = self.requests

        class Handler(BaseHTTPRequestHandler):
            def do_GET(self):
                requests.append((self.path, self.headers.get("Authorization"), self.headers.get("Host")))
                if self.path == "/v1/config":
                    self.send_response(200)
                    self.end_headers()
                    self.wfile.write(b'{"capabilities":{}}')
                elif self.path == "/v1/boxes/BOX012345678":
                    self.send_response(200)
                    self.end_headers()
                    self.wfile.write(b'{"box_id":"BOX012345678"}')
                else:
                    self.send_response(302)
                    self.send_header("Location", "/v1/config")
                    self.end_headers()

            def log_message(self, *args):
                pass

        api = self.enterContext(HTTPServer(("127.0.0.1", 0), Handler))
        api.socket = tls.wrap_socket(api.socket, server_side=True)
        worker = threading.Thread(target=api.serve_forever, args=(.01,), daemon=True)
        worker.start()
        self.addCleanup(worker.join, 2)
        self.addCleanup(api.shutdown)
        ca = folder / "trust/https-ca.crt"
        self.profile = SimpleNamespace(port=api.server_port, api_host=material.API, ca_path=ca,
                                       ca_sha256=hashlib.sha256(ssl.PEM_cert_to_DER_cert(ca.read_text())).hexdigest())

        self.child = Mock()

        @contextmanager
        def tunnel(profile):
            self.assertIs(profile, self.profile)
            self.closed = False
            try:
                yield self.child
            finally:
                self.closed = True

        self.enterContext(patch.object(operator_profile, "tunnel", tunnel))

    def test_pinned_tls_public_probe_and_authorized_get_without_redirect(self):
        self.serve()
        self.assertFalse(self.invoke("check")["authenticated"])
        self.assertTrue(self.closed)
        self.invoke("key", "create")
        result = self.invoke("check", "--box", "BOX012345678", "--name", "default")
        self.assertTrue(result["authenticated"])
        self.assertTrue(self.closed)
        self.assertEqual(self.requests, [
            ("/v1/config", None, material.API + ":8443"),
            ("/v1/config", None, material.API + ":8443"),
            ("/v1/boxes/BOX012345678", "Bearer " + self.path.read_text().strip(), material.API + ":8443")])
        with self.assertRaisesRegex(ValueError, "302"):
            self.invoke("check", "--box", "BOX987654321", "--name", "default")
        self.assertEqual(len(self.requests), 5)
        self.assertTrue(self.closed)

    def test_wrong_sni_and_changed_ca_send_no_http_and_close_tunnel(self):
        self.serve()
        self.profile.api_host = material.ISSUER
        with self.assertRaisesRegex(ValueError, "TLS"):
            self.invoke("check")
        self.assertTrue(self.closed)
        self.profile.ca_sha256 = "f" * 64
        with self.assertRaisesRegex(ValueError, "fingerprint"):
            self.invoke("check")
        self.assertFalse(self.requests)

    def test_tunnel_always_closes_on_interrupt(self):
        self.serve()
        self.child.wait.side_effect = KeyboardInterrupt
        self.assertTrue(self.invoke("tunnel")["tunnel_closed"])
        self.assertTrue(self.closed)
        self.child.wait.side_effect = None
        with self.assertRaisesRegex(ValueError, "disconnected"):
            self.invoke("tunnel")
        self.assertTrue(self.closed)
