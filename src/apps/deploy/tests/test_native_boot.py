"""Native Runner launch checks with private metadata fixtures and a real SQLite journal."""
from contextlib import closing
import hashlib
from http.server import BaseHTTPRequestHandler, HTTPServer
import importlib.util
import io
import json
import os
from pathlib import Path
import shlex
import sqlite3
import ssl
import subprocess
from tempfile import TemporaryDirectory
from threading import Thread
from unittest import TestCase
from unittest.mock import Mock, patch
from urllib.parse import parse_qs
import uuid

from certificates import material
from release import native_image
from release.discovery import Blocked
from release.rollout import ready
from test_rollout import Platform


ROOT = Path(__file__).resolve().parents[2]
SPEC = importlib.util.spec_from_file_location("native_boot", ROOT / "deploy/runner-image/native_boot.py")
boot = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(boot)


def profile():
    return dict(api_port=50052, listen_port=50051, audience="https://api.{environment}.internal/runner",
                capabilities=["isolation"], queue=1024, reserved_cpu_milli=500, reserved_mem_mib=512,
                results=dict(items=4096, bytes=67108864, age_seconds=120),
                events=dict(items=8192, bytes=67108864, age_seconds=120))


class NativeBoot(TestCase):
    def test_pinned_runner_env_survives_systemd_quoting_and_does_not_leak_into_registration(self):
        self.launch_mocks()
        item = dict(image="docker.io/library/node@sha256:" + "a" * 64, cpus=1, memory_mib=128,
                    max_cpus=16, boot_memory_limit_mib=32768, disk_size_gb=10, network_enabled=True,
                    nested_virtualization=False, warmup_cmd=["node", "-e", r"""console.log("a\\b ' $HOME")"""])
        settings = dict(enabled=True, profiles=[item])
        flags = dict(BOXLITE_EXPERIMENTAL="nested-virtualization", BOXLITE_VMM_USE_THP="1",
                     BOXLITE_SSH_USAGE_ENABLED="true", KRUN_USE_THP="1", TOKIO_WORKER_THREADS="32")
        self.verify.return_value = dict(profile(), capabilities=["kvm", "nested-virtualization"],
                                        runner_env=flags | {boot.SNAPSHOTS: json.dumps(settings)})
        boot.validate_profile(self.verify.return_value)
        boot.configure(self.attrs.__getitem__)
        config = json.loads((boot.RUN / "runner.json").read_bytes())
        self.assertNotIn("runner_env", config)
        self.assertNotIn("warmup_cmd", json.dumps(config))
        body = (boot.RUN / "runner.env").read_text()
        env = dict(entry.split("=", 1) for entry in shlex.split(body))
        self.assertEqual(len(body.splitlines()), len(env))
        self.assertEqual({k: env[k] for k in flags}, flags)
        self.assertEqual(json.loads(env[boot.SNAPSHOTS]), settings)
        self.assertEqual(env["BOXLITE_NATIVE_KERNEL_PATH"], boot.ARTIFACTS["kernel"])
        self.assertEqual(env["VMM_KERNEL"], boot.ARTIFACTS["kernel"])
        self.assertEqual(env["CP_OTLP_URL"], self.attrs["instance/attributes/boxlite-otlp"])
        self.assertEqual(env["RUNNER_REDIS_URL"], self.attrs["instance/attributes/boxlite-envoy"])
        self.assertNotIn("BOXLITE_RUNNER_ENV", env)
        self.journal(config["runner_id"], config["disk_identity"])
        self.verify.return_value = profile()
        boot.configure(self.attrs.__getitem__)
        self.assertEqual({entry.split("=", 1)[0] for entry in (boot.RUN / "runner.env").read_text().splitlines()},
                         {"BOXLITE_RUNTIME_DIR", "VMM_KERNEL", "CP_OTLP_URL", "RUNNER_REDIS_URL"})

    def test_runner_env_rejects_injection_and_unauthorized_capabilities(self):
        for values in (None, [], "{}", {"VMM_KERNEL": "foo"}, {"BOXLITE_NATIVE_KERNEL_PATH": "foo"},
                       {"TOKIO_WORKER_THREADS": "0"}, {"TOKIO_WORKER_THREADS": "129"},
                       {"TOKIO_WORKER_THREADS": 32}, {"TOKIO_WORKER_THREADS": "32\nX=bad"},
                       {"RUNNER_REDIS_URL": "foo"}, {"CP_OTLP_URL": "foo"}, {"LD_PRELOAD": "/tmp/test"},
                       {"KRUN_USE_THP": 1}, {"BOXLITE_VMM_USE_THP": "1\nOTHER=x"}, {"BOXLITE_RUNNER_ENV": "{}"},
                       {"BOXLITE_SSH_USAGE_ENABLED": "1"}, {"BOXLITE_EXPERIMENTAL": "nested-virtualization"},
                       {boot.SNAPSHOTS: "{"}, {boot.SNAPSHOTS: '{"enabled":true,"enabled":false}'}):
            with self.subTest(values=values), self.assertRaises(ValueError):
                boot.validate_profile(dict(profile(), runner_env=values))

    def test_snapshot_allowlist_rejects_unpinned_host_settings_and_invalid_resources(self):
        item = dict(image="node", cpus=1, memory_mib=128)
        for extra in (dict(kernel="/tmp/untrusted"), dict(dir="/var/log"), dict(security_enabled=False),
                      dict(enabled=1), dict(profiles=[]), dict(profiles=[None])):
            with self.subTest(extra=extra), self.assertRaises(ValueError):
                boot.validate_profile(dict(profile(), runner_env={
                    boot.SNAPSHOTS: json.dumps(dict(profiles=[item]) | extra)}))
        for extra in (dict(nested_virtualization=True), dict(cpus=True), dict(cpus=0.001), dict(cpus=1.2345),
                      dict(max_cpus=0), dict(max_cpus=65), dict(boot_memory_limit_mib=127), dict(memory_mib=0),
                      dict(disk_size_gb=0), dict(network_enabled=1), dict(warmup_cmd=["node", "\0"]),
                      dict(warmup_cmd=[]), dict(warmup_timeout_secs=0), dict(unknown=0)):
            with self.subTest(extra=extra), self.assertRaises(ValueError):
                boot.validate_profile(dict(profile(), runner_env={
                    boot.SNAPSHOTS: json.dumps(dict(profiles=[item | extra]))}))

    def test_optional_runner_tuning_is_validated_and_forwarded(self):
        self.enterContext(patch.object(boot, "reachable", return_value="10.0.0.9:50052"))
        base = profile()
        boot.validate_profile(base)
        config, _ = boot.machine(self.attrs.__getitem__, base)
        self.assertTrue(boot.RUNNER_TUNING.isdisjoint(config))
        overrides = dict(admission=9000, starts=3000, processing=1500,
                         wait_max_seconds=17, runtime_timeout_seconds=23, drain_wait_seconds=31)
        for values in (overrides, {"starts": 7}, {"drain_wait_seconds": 0},
                       {"wait_max_seconds": (1 << 32) - 1},
                       {"admission": boot.MAX_PERMITS},
                       {"starts": boot.MAX_PERMITS - 2048}):
            with self.subTest(values=values):
                candidate = base | values
                boot.validate_profile(candidate)
                config, _ = boot.machine(self.attrs.__getitem__, candidate)
                self.assertEqual({k: config[k] for k in boot.RUNNER_TUNING.intersection(config)}, values)
        for name in boot.RUNNER_TUNING:
            invalid = [-1, True, "2048", 1.5, None]
            invalid += [1 << 32] if name.endswith("_seconds") else [0, boot.MAX_PERMITS + 1]
            for value in invalid:
                with self.subTest(name=name, value=value), self.assertRaises(ValueError):
                    boot.validate_profile(base | {name: value})
        for values in ({"starts": boot.MAX_PERMITS}, {"processing": boot.MAX_PERMITS},
                       {"starts": boot.MAX_PERMITS - 1, "processing": 2}, {"waiters": 4096}):
            with self.subTest(values=values), self.assertRaises(ValueError):
                boot.validate_profile(base | values)

    def setUp(self):
        self.work = Path(self.enterContext(TemporaryDirectory()))
        self.data = self.work / "data"
        self.data.mkdir()
        (self.data / "lost+found").mkdir()
        self.enterContext(patch.multiple(boot, ROOT=self.work, ROOT_UID=os.geteuid(), DATA=self.data,
                                         TLS=self.work / "tls",
                                         RUN=self.work / "run", BOOT_BINDING=self.work / "binding"))
        self.attrs = {
            "instance/id": "123",
            "instance/name": "ultra-next-test-0001",
            "project/project-id": "example-ultra",
            "instance/zone": "projects/7/zones/us-east5-a",
            "instance/service-accounts/default/email": "ultra-runner@example-ultra.iam.gserviceaccount.com",
            "instance/network-interfaces/0/ip": "10.0.0.8",
            "instance/attributes/boxlite-api": "https://api.ultra.internal:8443",
            "instance/attributes/boxlite-envoy": "redis://envoy.ultra.internal:6379",
            "instance/attributes/boxlite-otlp": "http://otel.ultra.internal:4318",
            "instance/attributes/boxlite-environment": "ultra",
            "instance/attributes/boxlite-image-digest": "sha256:" + "4" * 64,
            "instance/attributes/boxlite-native-sha256": "1" * 64,
        }
        self.identity = ("instance/service-accounts/default/identity?"
                         "audience=https%3A%2F%2Fapi.ultra.internal%2Frunner&format=full")
        self.attrs[self.identity] = "test.first.proof"

    def issue(self, role="clientAuth,serverAuth", san=None):
        csr = boot.request_rpc_cert(self.attrs.__getitem__)
        self.assertIn("BEGIN CERTIFICATE REQUEST", csr)
        self.assertNotIn("PRIVATE KEY", csr)
        ca = boot.TLS / "rpc-ca.crt"
        signing = self.work / "issuer.key"
        if not ca.exists():
            subprocess.run(["openssl", "req", "-x509", "-newkey", "ec", "-pkeyopt",
                            "ec_paramgen_curve:prime256v1", "-nodes", "-keyout", signing, "-out", ca,
                            "-subj", "/CN=Local RPC test", "-addext", "basicConstraints=critical,CA:TRUE"],
                           check=True, capture_output=True)
        extensions = self.work / "extensions"
        name = "ca7a3981-7e62-822a-ad1c-2402a311ab26.runner.ultra.internal"
        extensions.write_text(f"subjectAltName=DNS:{san or name}\nextendedKeyUsage={role}\n")
        subprocess.run(["openssl", "x509", "-req", "-CA", ca, "-CAkey", signing, "-set_serial", "12",
                        "-extfile", extensions, "-out", boot.TLS / "rpc.crt"],
                       input=csr, text=True, capture_output=True, check=True)

    def launch_mocks(self, provision=True):
        self.startup = []
        verify = boot.verify_rpc_cert

        def verify_and_record(identity, env, cert=None, ca=None):
            verify(identity, env, cert, ca)
            self.startup.append(("installed" if cert is None else "staged", identity, env))

        self.enterContext(patch.object(boot, "verify_rpc_cert", verify_and_record))
        self.enterContext(patch.object(boot, "check_host"))
        self.enterContext(patch.object(boot, "mount_data", side_effect=lambda: self.startup.append("mount")))
        self.enterContext(patch.object(boot, "capacity",
                                       return_value=dict(cpu_milli=4000, mem_mib=8192, disk_bytes=8 << 30)))
        self.enterContext(patch.object(boot, "reachable", side_effect=lambda host, port: f"10.0.0.9:{port}"))
        if provision:
            self.issue()
        commands = self.enterContext(patch.object(boot, "subprocess", wraps=subprocess))
        commands.PIPE = subprocess.PIPE
        commands.CalledProcessError = subprocess.CalledProcessError
        self.resize = commands.run = Mock()
        self.verify = self.enterContext(patch.object(boot, "verify_runtime", return_value=profile()))

    def test_tls_precedes_disk_binding_and_reuses_the_host_key(self):
        self.launch_mocks(provision=False)
        with self.assertRaises(FileNotFoundError):
            boot.configure(self.attrs.__getitem__)
        self.issue(san="another.runner.ultra.internal")
        key = boot.TLS / "rpc.key"
        initial = key.read_bytes()
        self.assertEqual(key.stat().st_mode & 0o777, 0o600)
        with self.assertRaisesRegex(ValueError, "wrong Runner RPC identity"):
            boot.configure(self.attrs.__getitem__)
        self.issue(role="clientAuth")
        with self.assertRaises(subprocess.CalledProcessError):
            boot.configure(self.attrs.__getitem__)
        self.issue()
        self.assertEqual(initial, key.read_bytes())
        key.chmod(0o644)
        with self.assertRaisesRegex(ValueError, "private RPC key"):
            boot.configure(self.attrs.__getitem__)
        key.chmod(0o600)
        key.write_bytes((self.work / "issuer.key").read_bytes())
        with self.assertRaises(ssl.SSLError):
            boot.configure(self.attrs.__getitem__)
        self.resize.assert_not_called()
        boot.mount_data.assert_not_called()
        self.assertFalse(boot.BOOT_BINDING.exists())
        self.assertFalse(boot.RUN.exists())
        key.write_bytes(initial)
        boot.configure(self.attrs.__getitem__)
        self.assertTrue(boot.BOOT_BINDING.exists())

    def test_csr_refuses_foreign_instance_and_symlink_directory(self):
        self.attrs["instance/id"] = "0123"
        with self.assertRaisesRegex(ValueError, "GCE instance"):
            boot.request_rpc_cert(self.attrs.__getitem__)
        self.assertFalse(boot.TLS.exists())
        self.attrs["instance/id"] = "123"
        boot.TLS.symlink_to(self.data)
        with self.assertRaisesRegex(ValueError, "untrusted RPC directory"):
            boot.request_rpc_cert(self.attrs.__getitem__)
        self.assertFalse((self.data / "rpc.key").exists())

    def prepare_issuer(self):
        self.launch_mocks(provision=False)
        offline = self.work / "offline"
        offline.mkdir(mode=0o700)
        material.generate(self.work.resolve(), offline, os.urandom(24).hex().encode() + b"\n")
        key = self.work / "trust/trust.pub"
        self.verify.return_value = dict(profile(), trust_pub_sha256=material.sha(key.read_bytes()))
        self.enterContext(patch.object(boot.time, "sleep"))
        self.queries = []

    def issuer_metadata(self, key):
        if key.startswith("instance/service-accounts/default/identity?") and key != self.identity:
            self.queries.append(parse_qs(key.split("?", 1)[1]))
            return f"test.issuance.{len(self.queries)}"
        return self.attrs[key]

    def sign(self, request, san=None, serial=12):
        issuer = self.work / "ultra-runner-issuer"
        ext = self.work / "leaf.ext"
        name = san or "ca7a3981-7e62-822a-ad1c-2402a311ab26.runner.ultra.internal"
        ext.write_text(f"subjectAltName=DNS:{name}\nextendedKeyUsage=clientAuth,serverAuth\n"
                       "basicConstraints=critical,CA:FALSE\nkeyUsage=digitalSignature\n")
        leaf = material.openssl("x509", "-req", "-CA", issuer / "issuer.crt", "-CAkey", issuer / "issuer.key",
                                "-set_serial", str(serial), "-extfile", ext, data=request["csr"].encode())
        expiry = material.openssl("x509", "-noout", "-enddate", data=leaf).decode().strip().split("=", 1)[1]
        chain = (issuer / "issuer.crt").read_text()
        return dict(certificate=leaf.decode(), certificate_chain=chain, serial_number=format(serial, "x"),
                    issuer_id=material.sha(ssl.PEM_cert_to_DER_cert(chain)),
                    expires_at=ssl.cert_time_to_seconds(expiry))

    def serve_issuer(self, respond, *, wrong_host=False):
        calls = []

        class Issuer(BaseHTTPRequestHandler):
            def do_POST(self):
                request = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
                calls.append((self.path, request))
                reply = respond(request)
                if reply is not None:
                    code, payload = reply
                    self.send_response(code)
                    self.end_headers()
                    self.wfile.write(json.dumps(payload).encode())

            def log_message(self, *_):
                pass

        tls = self.work / ("ultra-api-tls" if wrong_host else "ultra-autoscaler-tls")
        context = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
        context.load_cert_chain(tls / "tls.crt", tls / "tls.key")
        server = self.enterContext(HTTPServer(("127.0.0.1", 0), Issuer))
        server.socket = context.wrap_socket(server.socket, server_side=True)
        worker = Thread(target=server.serve_forever, args=(0.02,), daemon=True)
        worker.start()
        self.addCleanup(worker.join)
        self.addCleanup(server.shutdown)
        self.enterContext(patch.object(boot, "issuer_address", return_value=server.server_address))
        return calls

    def test_issuer_recovers_lost_reply_and_restarts_without_issuing_again(self):
        self.prepare_issuer()
        signed = []

        def respond(request):
            if not signed:
                signed.append(self.sign(request))
                return None  # The issuer committed successfully. Lose the first response.
            return 200, signed[0]

        calls = self.serve_issuer(respond)
        boot.configure(self.issuer_metadata)
        self.assertEqual(len(calls), 2)
        self.assertEqual([path for path, _ in calls], [boot.ISSUE_PATH] * 2)
        first, second = (request for _, request in calls)
        self.assertEqual(first.pop("identity_token"), "test.issuance.1")
        self.assertEqual(second.pop("identity_token"), "test.issuance.2")
        self.assertEqual(first, second)
        self.assertEqual(set(first), {"csr", "request_id", "operation"})
        self.assertEqual(first["operation"], "issue")
        self.assertEqual(uuid.UUID(first["request_id"]).version, 4)
        der = material.openssl("req", "-outform", "DER", data=first["csr"].encode())
        audience = ("https://autoscaler.ultra.internal:8443/internal/runner/certificate/issue/"
                    + first["request_id"] + "/" + material.sha(der))
        self.assertEqual(self.queries, [dict(audience=[audience], format=["full"])] * 2)
        config = json.loads((boot.RUN / "runner.json").read_bytes())
        identity = config["runner_id"], config["environment"]
        self.assertEqual(self.startup, [("staged", *identity), ("installed", *identity), "mount"])
        self.assertEqual(bytes(config["identity_proof"]), b"test.first.proof")
        self.assertEqual((boot.TLS / "rpc-ca.crt").read_bytes(), (self.work / "trust/rpc-ca.crt").read_bytes())
        previous = {path: path.read_bytes() for path in boot.TLS.iterdir()}
        for path, raw in previous.items():
            self.assertEqual(path.stat().st_mode & 0o777, 0o600)
            self.assertNotIn(b"test.issuance", raw)
        self.journal(config["runner_id"], config["disk_identity"])
        self.startup.clear()
        boot.configure(self.issuer_metadata)
        self.assertEqual(self.startup, [("installed", *identity), "mount"])
        self.assertEqual(len(calls), 2)
        self.assertEqual(previous, {path: path.read_bytes() for path in boot.TLS.iterdir()})
        boot.mount_data.reset_mock()
        self.resize.reset_mock()
        for name in ("rpc-ca.crt", "rpc.key"):
            with self.subTest(missing=name):
                path = boot.TLS / name
                saved = path.rename(self.work / name)
                with self.assertRaises(FileNotFoundError) as error:
                    boot.configure(self.issuer_metadata)
                self.assertEqual(error.exception.filename, str(path))
                saved.rename(path)
        ca = boot.TLS / "rpc-ca.crt"
        ca.write_bytes((self.work / "trust/https-ca.crt").read_bytes())
        with self.assertRaisesRegex(ValueError, "unexpected RPC trust root"):
            boot.configure(self.issuer_metadata)
        ca.write_bytes(previous[ca])
        boot.mount_data.assert_not_called()
        self.resize.assert_not_called()
        self.assertEqual(len(calls), 2)
        self.assertEqual(len(self.queries), 2)
        self.assertEqual(previous, {path: path.read_bytes() for path in boot.TLS.iterdir()})
        (boot.TLS / "rpc.crt").unlink()
        with self.assertRaisesRegex(ValueError, "bound Runner"):
            boot.configure(self.issuer_metadata)
        self.assertEqual(len(calls), 2)
        self.assertEqual(len(self.queries), 2)
        boot.mount_data.assert_not_called()
        self.resize.assert_not_called()
        self.assertFalse((boot.TLS / "rpc.crt").exists())

    def test_second_machine_waits_for_its_own_key_and_certificate_before_mount(self):
        self.prepare_issuer()
        submit = self.enterContext(patch.object(boot, "submit_issue", side_effect=lambda _, req: self.sign(req)))
        boot.configure(self.issuer_metadata)
        first = json.loads((boot.RUN / "runner.json").read_bytes())
        first_key = boot.TLS / "rpc.key"
        self.assertEqual(self.startup, [("staged", first["runner_id"], "ultra"),
                                        ("installed", first["runner_id"], "ultra"), "mount"])
        self.startup.clear()
        boot.mount_data.reset_mock()
        self.resize.reset_mock()
        peer = self.work / "peer"
        (peer / "data").mkdir(parents=True)
        self.attrs.update({"instance/id": "124", "instance/name": "ultra-next-test-0002",
                           "instance/network-interfaces/0/ip": "10.0.0.10", self.identity: "test.peer.proof"})
        self.enterContext(patch.multiple(boot, DATA=peer / "data", RUN=peer / "run", BOOT_BINDING=peer / "binding"))
        # Even a matching key and certificate belong to the original VM's SAN.
        with self.assertRaisesRegex(ValueError, "wrong Runner RPC identity"):
            boot.configure(self.issuer_metadata)
        submit.assert_called_once()
        self.enterContext(patch.object(boot, "TLS", peer / "tls"))
        submit.reset_mock()
        submit.side_effect = TimeoutError
        with self.assertRaisesRegex(ConnectionError, "certificate issuer unavailable"):
            boot.configure(self.issuer_metadata)
        self.assertEqual(submit.call_count, 3)
        pending = submit.call_args.args[1]
        self.assertFalse((boot.TLS / "rpc.crt").exists())
        key = boot.TLS / "rpc.key"
        local = key.read_bytes()
        self.assertNotEqual(material.sha(local), material.sha(first_key.read_bytes()))
        key.write_bytes(first_key.read_bytes())
        with self.assertRaisesRegex(ValueError, "certificate request key mismatch"):
            boot.configure(self.issuer_metadata)
        self.assertEqual(submit.call_count, 3)
        boot.mount_data.assert_not_called()
        self.resize.assert_not_called()
        self.assertFalse(boot.BOOT_BINDING.exists())
        self.assertFalse((boot.DATA / ".native-binding").exists())
        self.assertFalse(boot.RUN.exists())

        key.write_bytes(local)
        owner = boot.runner_id("ultra", "example-ultra", "us-east5-a", "124")
        submit.side_effect = None
        submit.return_value = self.sign(pending, f"{owner}.runner.ultra.internal", serial=13)
        boot.configure(self.issuer_metadata)
        self.assertEqual(submit.call_count, 4)
        self.assertEqual(submit.call_args.args[1]["request_id"], pending["request_id"])
        self.assertEqual(submit.call_args.args[1]["csr"], pending["csr"])
        self.assertEqual(self.startup, [("staged", owner, "ultra"), ("installed", owner, "ultra"), "mount"])
        second = json.loads((boot.RUN / "runner.json").read_bytes())
        self.assertEqual(second["runner_id"], owner)
        self.assertNotEqual(first["runner_id"], second["runner_id"])
        self.assertNotEqual(first["disk_identity"], second["disk_identity"])
        self.assertEqual(bytes(second["identity_proof"]), b"test.peer.proof")

    def test_readiness_rejects_a_valid_process_from_another_machine_in_any_record(self):
        clients = Platform()
        clients.machines["11"]["epoch"] = 2
        records = clients.registry()
        clients.registry = lambda: records
        ids = ["11", "100"]
        verified = ready(clients, 2, 0, ids=ids, clock=clients)
        other = verified["100"]["runner_process_id"]
        self.assertNotEqual(verified["11"]["runner_process_id"], other)
        for name, record in zip(("registration", "snapshot", "ledger"), records["11"], strict=True):
            with self.subTest(record=name), patch.dict(record, runner_process_id=other):
                with self.assertRaisesRegex(Blocked, "Inconsistent Runner registration or ledger"):
                    ready(clients, 2, 0, ids=ids, clock=clients)

    def test_late_failures_leave_disk_unbound_and_reuse_installed_certificate(self):
        self.prepare_issuer()
        submit = self.enterContext(patch.object(boot, "submit_issue", side_effect=lambda _, req: self.sign(req)))
        for reason, capacity, attrs in (
                ("insufficient native capacity", dict(cpu_milli=profile()["reserved_cpu_milli"]), {}),
                ("invalid identity proof", {}, {self.identity: ""})):
            with (self.subTest(reason=reason), patch.dict(boot.capacity.return_value, capacity),
                  patch.dict(self.attrs, attrs)):
                with self.assertRaisesRegex(ValueError, reason):
                    boot.configure(self.issuer_metadata)
                self.assertTrue((boot.TLS / "rpc.crt").is_file())
                self.assertFalse(boot.BOOT_BINDING.exists())
                self.assertFalse((self.data / ".native-binding").exists())
                self.assertFalse((boot.RUN / "runner.json").exists())
                self.assertFalse((boot.RUN / "runner.env").exists())
        self.assertEqual(self.resize.call_count, 2)
        boot.configure(self.issuer_metadata)
        submit.assert_called_once()
        self.assertEqual(len(self.queries), 1)
        self.assertTrue(boot.BOOT_BINDING.exists())

    def test_issuer_wrong_https_host_blocks_disclosure(self):
        self.prepare_issuer()
        calls = self.serve_issuer(lambda _: (403, {}), wrong_host=True)
        with self.assertRaisesRegex(ValueError, "issuer TLS"):
            boot.configure(self.issuer_metadata)
        self.assertFalse(calls)
        boot.mount_data.assert_not_called()

    def test_issuer_response_identity_and_fingerprint_must_match_before_install(self):
        self.prepare_issuer()
        changes = iter([dict(serial_number="d"), dict(issuer_id="0" * 64), dict(expires_at=0)])

        def respond(request):
            return 200, self.sign(request) | next(changes)

        calls = self.serve_issuer(respond)
        for reason in ("wrong certificate serial", "wrong certificate issuer", "wrong certificate serial"):
            with self.assertRaisesRegex(ValueError, reason):
                boot.configure(self.issuer_metadata)
        self.assertEqual(len(calls), 3)
        self.assertFalse((boot.TLS / "rpc.crt").exists())
        boot.mount_data.assert_not_called()

    def test_issuer_rejects_wrong_identity_and_reuses_saved_request_after_failure(self):
        self.prepare_issuer()
        sequence = iter([403, 302, 429, 503, 200])

        def respond(request):
            code = next(sequence)
            return code, self.sign(request, "foreign.runner.ultra.internal") if code == 200 else {}

        calls = self.serve_issuer(respond)
        for reason in ("403", "302", "wrong Runner RPC identity"):
            with self.assertRaisesRegex(ValueError, reason):
                boot.configure(self.issuer_metadata)
        self.assertEqual(len(calls), 5)
        self.assertEqual(len({req["request_id"] for _, req in calls}), 1)
        self.assertEqual(len({req["csr"] for _, req in calls}), 1)
        self.assertFalse((boot.TLS / "rpc.crt").exists())
        self.assertFalse(boot.BOOT_BINDING.exists())
        boot.mount_data.assert_not_called()
        with patch.object(boot, "submit_issue") as submit:
            (self.work / "trust/trust.sig").write_bytes(b"invalid")
            with self.assertRaisesRegex(ValueError, "signature"):
                boot.configure(self.issuer_metadata)
            submit.assert_not_called()

    def journal(self, identity, disk):
        (self.data / "runner.disk").write_text(disk)
        with closing(sqlite3.connect(self.data / "runner.sqlite")) as conn:
            conn.executescript((ROOT / "runner/src/next/store/schema.sql").read_text())
            conn.execute("INSERT INTO host_meta(id, schema_version, runner_id, stream_epoch, created_at_ms)"
                         " VALUES(1,3,?,1,1)", [identity])
            conn.commit()

    def test_boot_and_restart_keep_identity_refresh_proof_and_preserve_journal(self):
        self.launch_mocks()
        boot.configure(self.attrs.__getitem__)
        self.verify.assert_called_once_with("1" * 64)
        self.resize.assert_called_once_with(["resize2fs", str(boot.DEVICE)], check=True)
        settings = boot.RUN / "runner.json"
        config = json.loads(settings.read_bytes())
        self.assertEqual(config["runner_id"], "ca7a3981-7e62-822a-ad1c-2402a311ab26")
        self.assertEqual(self.startup, [("installed", config["runner_id"], config["environment"]), "mount"])
        self.assertEqual(config["api"], "10.0.0.9:50052")
        self.assertEqual(config["listen"], "10.0.0.8:50051")
        self.assertEqual(config["cpu_milli"], 4000)
        self.assertEqual(config["data_dir"], str(self.data))
        self.assertEqual(bytes(config["identity_proof"]).decode(), self.attrs[self.identity])
        env = boot.RUN / "runner.env"
        self.assertIn(f"BOXLITE_RUNTIME_DIR={self.work}/runtime:/usr/sbin\n", env.read_text())
        self.assertIn("RUNNER_REDIS_URL=redis://envoy.ultra.internal:6379\n", env.read_text())
        self.assertNotIn("proof", env.read_text())
        self.assertNotIn("proof", boot.BOOT_BINDING.read_text())
        self.assertEqual(boot.RUN.stat().st_mode & 0o777, 0o700)
        for path in (settings, env, boot.BOOT_BINDING, self.data / ".native-binding"):
            self.assertEqual(path.stat().st_mode & 0o777, 0o600)
        self.journal(config["runner_id"], config["disk_identity"])
        before = (self.data / "runner.sqlite").read_bytes()
        self.attrs[self.identity] = "test.second.proof"
        boot.configure(self.attrs.__getitem__)
        config["identity_proof"] = list(b"test.second.proof")
        self.assertEqual(config, json.loads(settings.read_bytes()))
        self.assertEqual(before, (self.data / "runner.sqlite").read_bytes())

    def test_mismatched_identity_stale_or_missing_state_never_reinitializes(self):
        self.launch_mocks()
        disk = boot.bind_disk("existing")
        self.journal("existing", disk)
        with self.assertRaisesRegex(ValueError, "wrong Runner volume"):
            boot.configure(self.attrs.__getitem__)
        self.resize.assert_not_called()
        with closing(sqlite3.connect(self.data / "runner.sqlite")) as conn:
            conn.execute("UPDATE host_meta SET schema_version=2")
            conn.commit()
        with self.assertRaisesRegex(ValueError, "journal owner or schema"):
            boot.inspect_disk("existing")
        for path in (self.data / "runner.sqlite", boot.BOOT_BINDING):
            path.unlink()
            with self.assertRaises(ValueError):
                boot.inspect_disk("existing")
        self.assertEqual((self.data / "runner.disk").read_text(), disk)

    def test_replaced_volume_and_interrupted_first_boot_block_registration(self):
        boot.bind_disk("existing")
        with self.assertRaisesRegex(ValueError, "incomplete Runner"):
            boot.inspect_disk("existing")
        (self.data / ".native-binding").unlink()
        with self.assertRaises(ValueError):
            boot.inspect_disk("existing")
        with patch.object(Path, "is_block_device", return_value=True), \
             patch.object(Path, "is_mount", return_value=True), \
             patch.object(boot.subprocess, "check_output", return_value="/dev/wrong ext4"), \
             patch.object(os.path, "samefile", return_value=False):
            with self.assertRaisesRegex(ValueError, "wrong Runner volume"):
                boot.mount_data()

    def test_wrong_environment_identity_network_and_proof_fail_closed(self):
        self.launch_mocks()
        for key, value in [("instance/attributes/boxlite-environment", "stage"),
                           ("instance/attributes/boxlite-envoy", "redis://envoy.stage.internal:6379"),
                           ("instance/attributes/boxlite-otlp", "http://otel.ultra.internal:4318\nX=Y"),
                           ("instance/attributes/boxlite-api", "https://api.ultra.internal:50052"),
                           ("instance/service-accounts/default/email", "other"),
                           ("instance/network-interfaces/0/ip", "127.0.0.1"),
                           ("instance/id", "0123"), (self.identity, "no-proof")]:
            with self.subTest(key=key), self.assertRaises(ValueError):
                boot.configure({**self.attrs, key: value}.__getitem__)
            self.assertFalse(boot.BOOT_BINDING.exists())
            self.assertFalse(boot.RUN.exists())

    def test_runtime_uses_builder_manifest_and_validates_every_file(self):
        files = {name: hashlib.sha256(name.encode()).hexdigest() for name in native_image.INPUTS}
        raw = native_image.manifest(dict(native=dict(files, profile=profile()), runtime="v1", base_raw_sha256="d"*64))
        (self.work / "native.json").write_bytes(raw)
        targets = {}
        for name, dest in native_image.INPUTS.items():
            targets[dest] = name.encode()
        for dest, src in native_image.SCRIPTS.items():
            targets[dest] = src.read_bytes()
        for dest, payload in targets.items():
            path = self.work / dest[1:]
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_bytes(payload)
            path.chmod(0o755)
        with patch.object(boot, "Path", side_effect=lambda p: self.work / p[1:]):
            self.assertEqual(boot.verify_runtime(hashlib.sha256(raw).hexdigest()), profile())
            with self.assertRaisesRegex(ValueError, "wrong native image"):
                boot.verify_runtime("2" * 64)
            for dest, payload in targets.items():
                path = self.work / dest[1:]
                path.write_bytes(b"corrupt")
                with self.subTest(path=dest), self.assertRaisesRegex(ValueError, "checksum"):
                    boot.verify_runtime()
                path.write_bytes(payload)
        unit = native_image.SCRIPTS[boot.UNIT].read_text()
        self.assertIn("ExecStartPre=/usr/bin/python3 -I /opt/boxlite/bin/native_boot.py", unit)
        self.assertIn("ExecStart=/opt/boxlite/bin/runner-next /run/boxlite/runner.json", unit)
        self.assertIn("KillMode=process", unit)

    def test_host_disk_tools_must_be_executable_and_not_shadowed(self):
        with patch.object(boot, "HOST_TOOLS", self.work):
            for name in ("mke2fs", "debugfs"):
                path = self.work / name
                path.write_bytes(b"host tool")
                path.chmod(0o644)
                with self.assertRaisesRegex(ValueError, "untrusted native file"):
                    boot.check_disk_tools()
                path.chmod(0o755)
            boot.check_disk_tools()
            (self.work / "runtime").mkdir()
            (self.work / "runtime/debugfs").touch()
            with self.assertRaisesRegex(ValueError, "shadowed"):
                boot.check_disk_tools()

    def test_host_requires_kvm_and_controller_evidence(self):
        with patch.object(boot.platform, "machine", return_value="x86_64"), \
             patch.object(boot.platform, "system", return_value="Linux"), \
             patch("builtins.open", return_value=io.BytesIO()), \
             patch.object(boot, "CGROUP", self.work), patch.object(boot.fcntl, "ioctl", return_value=8):
            with self.assertRaisesRegex(ValueError, "KVM API"):
                boot.check_host()
            (self.work / "cgroup.controllers").write_text("memory pids")
            with patch("builtins.open", return_value=io.BytesIO()), patch.object(boot.fcntl, "ioctl", return_value=12):
                with self.assertRaisesRegex(ValueError, "cgroup v2"):
                    boot.check_host()

    def test_first_boot_delegates_only_missing_controllers_and_rechecks(self):
        group = self.work / "boxlite"
        group.mkdir()
        root = self.work / "cgroup.controllers"
        delegated = self.work / "cgroup.subtree_control"
        child = group / "cgroup.controllers"
        root.write_text("cpu memory io pids")
        delegated.write_text("memory io")
        child.write_text("cpu memory pids")
        with patch.object(boot, "CGROUP", group):
            boot.prepare_cgroup()
            self.assertEqual(delegated.read_text(), "+cpu +pids")
            delegated.write_text("memory cpu pids io")
            with patch.object(Path, "write_text", side_effect=AssertionError("redundant write")):
                boot.prepare_cgroup()
            for missing in ("cpu", "memory", "pids"):
                reduced = " ".join(k for k in ("cpu", "memory", "pids") if k != missing)
                root.write_text(reduced)
                with self.assertRaisesRegex(ValueError, "cgroup v2"):
                    boot.prepare_cgroup()
                root.write_text("cpu memory pids")
                delegated.write_text(reduced)
                child.write_text(reduced)
                with self.assertRaisesRegex(ValueError, "cgroup v2"):
                    boot.prepare_cgroup()
            with patch.object(Path, "write_text", side_effect=PermissionError()), \
                 self.assertRaisesRegex(ValueError, "cgroup v2"):
                boot.prepare_cgroup()

    def test_host_capacity_tracks_online_cores_memory_and_resized_filesystem(self):
        counters = {"/proc/stat": "cpu  1 2\ncpu0 1\ncpu2 2\nintr 3\n",
                    "/proc/meminfo": "MemTotal:       4194304 kB\nMemFree: 1 kB\n"}
        with patch.object(Path, "read_text", autospec=True, side_effect=lambda path: counters[str(path)]), \
             patch.object(os, "statvfs", return_value=Mock(f_frsize=4096, f_blocks=4096)) as usage:
            self.assertEqual(boot.capacity(), dict(cpu_milli=2000, mem_mib=4096, disk_bytes=1 << 24))
            usage.return_value.f_blocks *= 2
            self.assertEqual(boot.capacity()["disk_bytes"], 1 << 25)
            counters["/proc/meminfo"] = ""
            with self.assertRaisesRegex(ValueError, "capacity"):
                boot.capacity()

    def test_invalid_profiles_fail_without_saving_secrets(self):
        for option in (dict(api_port=0), dict(api_port=1023), dict(api_port=8080), dict(api_port=8443),
                       dict(listen_port=65536), dict(queue=True),
                       dict(events={}), dict(results=dict(items=0, bytes=1, age_seconds=1)),
                       dict(capabilities=["x", "x"]), dict(reserved_mem_mib=-1),
                       dict(audience="https://api.ultra.internal/runner"), dict(identity_proof=[])):
            with self.subTest(option=option), self.assertRaises(ValueError):
                boot.validate_profile({**profile(), **option})

    def test_metadata_and_dns_reject_redirection_and_mixed_address_sets(self):
        self.assertIsNone(boot.NoRedirect().redirect_request(None))
        for flavor, data in [("other", b"abc"), ("Google", b"x" * 16385)]:
            response = io.BytesIO(data)
            response.status = 200
            response.headers = {"Metadata-Flavor": flavor}
            opener = Mock()
            opener.open.return_value = response
            with patch.object(boot, "build_opener", return_value=opener), self.assertRaises(ValueError):
                boot.metadata("instance/id")
        for other in ("127.0.0.1", "192.0.2.20", "10.0.0.4"):
            records = [(None, None, None, None, (addr, 80)) for addr in ("10.0.0.5", other)]
            with patch.object(boot.socket, "getaddrinfo", return_value=records), self.assertRaises(ValueError):
                boot.issuer_address()
            with patch.object(boot.socket, "getaddrinfo", return_value=records), \
                 patch.object(boot.socket, "create_connection") as connect, self.assertRaises(ValueError):
                boot.reachable("api.ultra.internal", 80)
            connect.assert_not_called()
