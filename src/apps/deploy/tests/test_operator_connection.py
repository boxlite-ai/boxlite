"""Walk the first-login, cross-version and warm-connection paths without a cloud identity."""
import base64
from dataclasses import replace
import hashlib
import json
import os
from pathlib import Path
import socket
import subprocess
import tempfile
import unittest
from unittest.mock import patch

from cpctrl import cli, operator_cli, ck_cli
from release import candidate, connection_card as cards, operator_flow, operator_profile as profiles


def b64(data):
    return base64.b64encode(data).decode()


class Connection(unittest.TestCase):
    def setUp(self):
        self.home = Path(self.enterContext(tempfile.TemporaryDirectory())).resolve()
        self.enterContext(patch.dict(os.environ, HOME=str(self.home), CP_OPERATOR_CWD=str(self.home),
                                     CP_OPS_ISOLATED="1", CP_TOOL_MANIFEST="b" * 64, CP_OPS_SHA256="a" * 64,
                                     CP_MANAGEMENT_SHA256="", GITHUB_ACTIONS=""))
        self.key = self.home / ".ssh/google_compute_engine"
        self.key.parent.mkdir()
        self.key.touch(mode=0o600)
        # No actual key pair is needed to exercise host key parsing.
        blob = b"\x00\x00\x00\x0bssh-ed25519\x00\x00\x00\x20" + b"z"*32
        pub = b64(blob)
        pin = "SHA256:" + b64(hashlib.sha256(blob).digest()).rstrip("=")
        pem = self.home / "ca.crt"
        pem.write_text("-----BEGIN CERTIFICATE-----\n" + b64(b"der") + "\n-----END CERTIFICATE-----\n")
        self.cfg = profiles.Profile(candidate.ULTRA_PROJECT, "us-east5-a", "ultra-management", pin,
                                    "api.ultra.internal", pem, hashlib.sha256(b"der").hexdigest(), 18443,
                                    "b"*64, "ultra-test", f"us-east5-docker.pkg.dev/{candidate.ULTRA_PROJECT}/ultra-test",
                                    "c"*64, "us", host_public_key=pub)
        self.card = self.home / "connection.json"
        self.who = self.enterContext(patch("cpctrl.workstation.account", return_value="operator"))
        self.output = self.enterContext(patch.object(profiles, "output", side_effect=self.remote))

    @staticmethod
    def remote(*args):
        if args[0] == "ssh":
            return "501"
        if "instances" in args:
            return "12345"
        if "os-login" in args:
            return json.dumps(dict(posixAccounts=[dict(primary=True, username="operator")]))
        raise AssertionError(args[0])

    def login(self, *args):
        return operator_cli.invoke(cli.parser().parse_args(["login", "ultra", *args]))

    def export(self, *args):
        with patch.object(profiles, "load", return_value=self.cfg):
            result = self.login("--export-card", "connection.json", *args)
        self.assertNotIn(str(self.home), self.card.read_text())
        self.assertEqual(self.card.stat().st_mode & 0o777, 0o600)
        return result["sha256"]

    def test_first_login_without_environment_or_known_hosts(self):
        pin = self.export()
        self.cfg.ca_path.unlink()
        for _ in range(2):
            self.assertEqual(self.login("--card", "connection.json", "--sha256", pin)["operator_uid"], 501)
        self.assertEqual(self.login()["status"], "VERIFIED")
        cfg = profiles.load()
        self.assertEqual(cfg.environment(), self.cfg.environment())
        self.assertEqual(cfg.host_key, self.cfg.host_key)
        self.assertFalse((profiles.home() / "ultra.env").exists())
        self.assertFalse((self.key.parent / "google_compute_known_hosts").exists())
        self.assertIn("ControlMaster=no", self.output.call_args.args)

    def test_no_overwrite_on_corrupt_digest_wrong_uid_or_incompatible_card(self):
        pin = self.export()
        with self.assertRaises(ValueError):
            self.login("--card", "connection.json", "--sha256", "0"*64)
        dst = profiles.home() / "operator-profile.json"
        self.assertFalse(dst.exists())
        self.login("--card", "connection.json", "--sha256", pin)
        before = dst.read_bytes()
        for field, bad in [("host_key", "SHA256:"+"B"*43), ("protocol", 2), ("host_public_key", "not-a-key"),
                           ("ca_path", "other"), ("client_sha256", "0"*64), ("management_ops_sha256", "d"*64)]:
            doc = json.loads(self.card.read_text())
            doc["profile"][field] = bad
            path = self.home / field
            path.touch(mode=0o600)
            path.write_text(json.dumps(doc))
            with self.assertRaises(ValueError):
                self.login("--card", str(path), "--sha256", hashlib.sha256(path.read_bytes()).hexdigest(), "--replace")
        with patch.object(cards, "_verify", side_effect=ValueError("refused")), self.assertRaises(ValueError):
            self.login("--card", "connection.json", "--sha256", pin, "--replace")
        self.assertEqual(dst.read_bytes(), before)

    def test_version_pair_requires_pins_and_restricts_admin(self):
        pin = self.export("--for-client", "e"*64)
        with self.assertRaises(ValueError):
            self.login("--card", str(self.card), "--sha256", pin)
        os.environ.update(CP_TOOL_MANIFEST="e"*64, CP_OPS_SHA256="d"*64)
        self.login("--card", str(self.card), "--sha256", pin)
        cfg = profiles.load()
        view = dict(management="b"*64, tool="a"*64, generation="eae82002-fe02-4413-a866-28745c10d3b3", uid=501)
        self.assertEqual(operator_flow.check_identity(view, cfg)["tool"], "a"*64)
        for change in [dict(tool="d"*64), dict(management="e"*64)]:
            with self.assertRaises(ValueError):
                operator_flow.check_identity(view | change, cfg)
        with self.assertRaisesRegex(ValueError, "exact management"):
            operator_cli.invoke(cli.parser().parse_args(["access", "list"]))
        os.environ["CP_TOOL_MANIFEST"] = "9"*64
        with self.assertRaises(ValueError):
            profiles.load()

    def test_reuse_only_live_per_account_socket(self):
        # Use a short path even on Darwin where TMPDIR is often already 80 bytes.
        short = Path(self.enterContext(tempfile.TemporaryDirectory(dir="/tmp"))).resolve()
        with patch.object(profiles, "home", return_value=short), patch.object(
                profiles, "_identity", return_value=("12345", "operator")) as resolve:
            cmd = profiles.ssh(self.cfg)
            self.assertIn("ControlPersist=40s", cmd)
            path = cmd[cmd.index("-S")+1]
            with self.enterContext(socket.socket(socket.AF_UNIX)) as sock:
                sock.bind(path)
                with patch.object(subprocess, "run", return_value=subprocess.CompletedProcess([], 0)) as check:
                    self.assertEqual(cmd, profiles.ssh(self.cfg))
                    self.assertIn("check", check.call_args.args[0])
                    resolve.assert_called_once()
                    self.assertNotEqual(cmd, profiles.ssh(replace(self.cfg, management_sha256="2"*64)))
                    self.who.return_value = "other"
                    self.assertNotEqual(cmd, profiles.ssh(self.cfg))
                    self.who.return_value = "operator"
                    self.assertIn("ControlMaster=no", profiles.ssh(self.cfg, share=False))
                    with patch("time.time", return_value=0):
                        self.assertIn("ControlMaster=no", profiles.ssh(self.cfg))
        self.key.chmod(0o644)
        with self.assertRaisesRegex(ValueError, "private file"):
            profiles.ssh(self.cfg)

    def test_query_failure_is_actionable_and_never_retried(self):
        for error in (subprocess.TimeoutExpired("private", 5), None):
            with patch.object(subprocess, "run", side_effect=error,
                              return_value=subprocess.CompletedProcess([], 255, stderr=b"private")) as call:
                with self.assertRaisesRegex(ValueError, "SSH") as exc:
                    ck_cli.submit(["ssh"], "f"*64, "SELECT 'private'")
                self.assertNotIn("private", str(exc.exception))
                call.assert_called_once()
