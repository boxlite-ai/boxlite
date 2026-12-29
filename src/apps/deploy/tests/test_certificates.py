"""Real temporary PKI and a non-networked installation of immutable Secrets."""
from contextlib import redirect_stdout
import io
import json
import os
from pathlib import Path
import secrets
import socket
import ssl
import subprocess
import tempfile
import threading
from http.server import BaseHTTPRequestHandler, HTTPServer
from types import SimpleNamespace
from unittest import TestCase
from unittest.mock import patch

from certificates import command, material
from cpctrl import cli
from release import engine


class Cluster:
    def __init__(self):
        self.objects = {}
        self.writes = 0

    def get(self, kind, name):
        assert kind == "secret"
        return self.objects.get(name)

    def kube(self, *args, data):
        assert args == ("create", "-f", "-")
        obj = json.loads(data)
        assert obj["metadata"]["namespace"] == "ultra"
        name = obj["metadata"]["name"]
        assert name not in self.objects
        self.objects[name] = obj
        self.writes += 1


class Certificates(TestCase):
    def setUp(self):
        self.store = Path(self.enterContext(tempfile.TemporaryDirectory())).resolve()
        self.folder = self.store / "deploy"
        self.offline = self.store / "offline"
        self.password = self.store / "pass"
        self.password.write_text(secrets.token_hex(24))
        self.password.chmod(0o600)
        self.enterContext(patch.dict(os.environ, CP_CERT_PASSPHRASE_FILE=str(self.password)))
        os.environ.pop("GITHUB_ACTIONS", None)
        self.result = self.init()
        self.pin = self.result["trust_pub_sha256"]

    def init(self):
        return engine.certificates("ultra", "init", self.folder,
                                   offline=self.offline, passphrase_file=self.password)

    def invoke(self, verb, *extra, code=0):
        with redirect_stdout(io.StringIO()) as buf:
            rc = cli.main(["--env", "ultra", "--output", "json", "cert", verb,
                           "--directory", str(self.folder), *extra])
        self.assertEqual(rc, code, buf.getvalue())
        self.assertNotIn("BEGIN", buf.getvalue())
        return json.loads(buf.getvalue())

    def test_offline_cli_and_engine_are_idempotent_and_pinned(self):
        self.assertEqual(self.invoke("init", "--offline", str(self.offline))["certificates"],
                         self.result["certificates"])
        self.assertFalse(self.invoke("verify", "--trust-pub-sha256", self.pin)["live_https"])
        self.assertEqual(self.invoke("status", "--trust-pub-sha256", self.pin)["trust_pub_sha256"], self.pin)
        self.invoke("verify", "--trust-pub-sha256", "a" * 64, code=3)
        self.invoke("install", "--trust-pub-sha256", self.pin, code=3)
        self.password.chmod(0o644)
        self.invoke("init", "--offline", str(self.offline), code=3)

    def test_negative_name_constraints_and_both_purposes(self):
        # Mint intentionally invalid identities only under disposable local test roots.
        issuer = self.folder / "ultra-runner-issuer/issuer"
        for name in ("runner-1.runner.ultra.internal", "api.ultra.internal", "runner-1.runner.other.internal"):
            material.issue(self.store, "probe", name, issuer, 1, (
                "basicConstraints=critical,CA:FALSE", "extendedKeyUsage=clientAuth,serverAuth",
                "subjectAltName=DNS:" + name), b"")
            for purpose in ("sslclient", "sslserver"):
                args = ("verify", "-trusted", self.folder / "trust/rpc-ca.crt", "-untrusted",
                        issuer.with_suffix(".crt"), "-purpose", purpose, self.store / "probe.crt")
                if name.endswith(".runner.ultra.internal"):
                    material.openssl(*args)
                else:
                    with self.assertRaises(subprocess.CalledProcessError):
                        material.openssl(*args)

    def test_tampering_or_missing_signing_material_never_reinitializes(self):
        pub = self.folder / "trust/trust.pub"
        pin = material.sha(pub.read_bytes())
        (self.folder / "trust/trust.json").write_bytes(b"{}")
        with self.assertRaisesRegex(ValueError, "bundle mismatch"):
            self.init()
        self.assertEqual(material.sha(pub.read_bytes()), pin)
        (self.offline / "trust.key").unlink()
        self.invoke("init", "--offline", str(self.offline), code=3)

    def test_create_only_deployment_resumes_and_rejects_conflicts_before_writes(self):
        cluster = Cluster()

        def interrupted():
            if cluster.writes == 2:
                raise TimeoutError("cut")

        with self.assertRaises(TimeoutError):
            command.install(cluster, self.folder, self.pin, interrupted)
        command.install(cluster, self.folder, self.pin, lambda: None)
        command.install(cluster, self.folder, self.pin, lambda: None)
        self.assertEqual(cluster.writes, 4)
        issuer = cluster.objects["ultra-runner-issuer"]
        self.assertEqual(set(issuer["data"]), {"rpc-ca.crt", "issuer.key", "issuer.crt"})
        self.assertTrue(all(v["immutable"] for v in cluster.objects.values()))
        del cluster.objects["ultra-api-tls"]
        issuer["data"]["issuer.key"] = "changed"
        with self.assertRaisesRegex(ValueError, "material differs"):
            command.install(cluster, self.folder, self.pin, lambda: None)
        self.assertEqual(cluster.writes, 4)

    def test_managed_engine_accepts_only_matching_pinned_https_and_readiness(self):
        class ApiHandshake(BaseHTTPRequestHandler):
            # The API only receives a TLS handshake. Its health route uses another port.
            def handle(self):
                self.connection.do_handshake()

        class Handler(BaseHTTPRequestHandler):
            ready = True

            def do_GET(self):
                self.send_response(200 if self.ready and self.path == "/ready" else 503)
                self.end_headers()

            def log_message(self, *args):
                pass

        ports = {}
        for host, key in ((material.API, "ultra-api-tls"), (material.ISSUER, "ultra-autoscaler-tls")):
            tls = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
            tls.load_cert_chain(self.folder / key / "tls.crt", self.folder / key / "tls.key")
            handler = Handler if host == material.ISSUER else ApiHandshake
            server = self.enterContext(HTTPServer(("127.0.0.1", 0), handler))
            server.socket = tls.wrap_socket(server.socket, server_side=True)
            worker = threading.Thread(target=server.serve_forever, args=(0.01,), daemon=True)
            worker.start()
            self.addCleanup(worker.join, 2)
            self.addCleanup(server.shutdown)
            ports[host] = server.server_address
        connect = socket.create_connection

        addresses = {material.API: "10.0.0.1", material.ISSUER: "10.0.0.2"}
        lookup = socket.getaddrinfo

        def local(address, **kwargs):
            ip, port = address
            self.assertEqual(port, 8443)
            host = next(key for key, value in addresses.items() if value == ip)
            return connect(ports[host], **kwargs)

        ctx = SimpleNamespace(directory=self.store, region="example")
        (self.store / "generation").mkdir()
        record = dict(id="generation", phase="ready", outputs={"cidr": "10.0.0.0/24"})
        gke = dict(region=ctx.region, runner_issuer=material.ENDPOINT)
        cluster = Cluster()
        self.enterContext(patch.object(socket, "create_connection", side_effect=local))
        self.enterContext(patch.object(socket, "getaddrinfo",
                                       side_effect=lambda host, *args: lookup(addresses.get(host, host), *args)))
        self.enterContext(patch.object(command.isolation, "managed", return_value=True))
        self.enterContext(patch.object(command.lifecycle, "authorize"))
        self.enterContext(patch.object(command.lifecycle, "current", return_value=record))
        self.enterContext(patch.object(command.run, "read", return_value=gke))
        self.enterContext(patch.object(command.components, "scope", return_value=gke))
        self.enterContext(patch.object(command.components, "Cluster", return_value=cluster))

        def run(action):
            return engine.certificates("ultra", action, self.folder, pin=self.pin, ctx=ctx)

        self.assertFalse(run("install")["live_https"])
        self.assertEqual(cluster.writes, 4)
        self.assertTrue(run("verify")["live_https"])
        Handler.ready = False
        with self.assertRaisesRegex(ValueError, "issuer unavailable"):
            run("verify")
        ports[material.ISSUER] = ports[material.API]
        with self.assertRaises(ssl.SSLCertVerificationError):
            run("verify")
        addresses[material.ISSUER] = "192.0.2.2"
        with self.assertRaisesRegex(ValueError, "private service address"):
            run("verify")
        gke["runner_issuer"] = "https://unexpected.invalid"
        with self.assertRaisesRegex(ValueError, "private issuer"):
            run("install")
        self.assertEqual(cluster.writes, 4)
