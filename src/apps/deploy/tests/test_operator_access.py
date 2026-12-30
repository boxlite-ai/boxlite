"""Exercise the access handler in a temporary filesystem, never the host's sudo policy."""
import argparse
import io
import json
import os
from pathlib import Path
import re
import subprocess
import tempfile
from types import SimpleNamespace
import unittest
from unittest.mock import patch

from cpctrl import management, roles
from release import ck, ck_discovery as discovery, management_roles as policy


class Admin(unittest.TestCase):
    def setUp(self):
        root = Path(self.enterContext(tempfile.TemporaryDirectory()))
        self.rules = root / "rules"
        self.rules.mkdir()
        self.path = root / "settings"
        self.pin = "c" * 64
        self.current = 20001
        self.target = 20002
        self.settings = dict(instance="345", ip="10.0.0.2", password="a"*64, ca="test", uids=[self.current])
        self.path.write_text(json.dumps(self.settings))
        self.path.chmod(0o640)
        self.audit = root / "audit"
        self.enterContext(patch.multiple(policy, RULES=self.rules, CONFIG=self.path, AUDIT=self.audit))
        self.enterContext(patch.object(policy, "owner", return_value=os.getegid()))
        self.enterContext(patch.object(policy, "owned", return_value=True))
        self.enterContext(patch.object(os, "fchown"))
        self.enterContext(patch.object(policy.pwd, "getpwnam", return_value=SimpleNamespace(pw_uid=self.target)))
        self.enterContext(patch.object(policy.pwd, "getpwuid", return_value=SimpleNamespace(pw_name="tester")))
        self.reader = dict(user="tester", uid=self.target, role="telemetry-reader")

    def call(self, action, apply=False, discover=None, **data):
        req = dict(action=action, manifest=self.pin, apply=apply) | data
        return policy.handle(req, self.pin, "345", self.current, discover)

    def test_list_and_reader_lifecycle(self):
        original = self.path.read_bytes()
        self.assertEqual(self.call("list")["grants"][0]["state"], "EXTERNAL")
        self.assertTrue(self.call("grant", **self.reader)["change"])
        self.assertEqual(self.path.read_bytes(), original)
        self.assertEqual(list(self.rules.iterdir()), [])
        with patch.object(policy, "visudo") as check:
            result = self.call("grant", True, **self.reader)
            self.assertEqual(result["status"], "VERIFIED")
            self.assertFalse(self.call("grant", True, **self.reader)["change"])
            check.assert_called_once()
        grants = self.call("list")["grants"]
        self.assertEqual(grants[0], dict(self.reader, state="MANAGED"))
        contents = next(self.rules.iterdir()).read_text()
        self.assertIn(f"#{self.target} ALL=(cpctrl) NOPASSWD: /usr/local/bin/cpctrl --output json ck serve", contents)
        self.assertNotIn("apply", contents)
        self.assertEqual(json.loads(self.path.read_bytes())["uids"], [self.current, self.target])
        self.assertEqual(self.call("revoke", True, **self.reader)["status"], "VERIFIED")
        self.assertEqual(json.loads(self.path.read_bytes()), self.settings)
        self.assertEqual(list(self.rules.iterdir()), [])
        logs = self.audit.read_text()
        self.assertNotIn(self.settings["password"], logs)
        self.assertIn('"operator_uid": 20001', logs)
        self.assertEqual(logs.count('"STARTED"'), 2)

    def test_publisher_is_not_reader_or_infra(self):
        req = dict(self.reader, role="publisher")
        with patch.object(policy, "visudo"):
            self.assertEqual(self.call("grant", True, **req)["status"], "VERIFIED")
        sudoers = next(self.rules.iterdir()).read_text()
        self.assertIn("operator-view", sudoers)
        self.assertIn("(apply|resume)", sudoers)
        for forbidden in ("access-admin", "ck serve", "(root)", "*", "env create", "env destroy"):
            self.assertNotIn(forbidden, sudoers)
        patterns = [line.split("/usr/local/bin/cpctrl ")[1] for line in sudoers.splitlines()[1:]]
        def allowed(arguments):
            return any(re.fullmatch(p, "--output json " + arguments) for p in patterns)
        suffix = " --request-id 123 --release-id 456 --tag manual-v1.2.3 --sha256 abc --options {}"
        for args in ("operator-view", "operator-view --component api --doctor",
                     "plan api deploy" + suffix, "plan runner rollback" + suffix,
                     "apply a-0 --digest abc --reason checked", "resume a-0 --digest abc --reason checked"):
            self.assertTrue(allowed(args))
        for args in ("env create", "plan gke apply --request-id 123", "plan api destroy --request-id 1",
                     "operator-view; id", "operator-view\n/bin/sh", "ck serve", "access-admin",
                     "plan api deploy" + suffix + "; /bin/sh", "apply a --digest b --reason foo && id",
                     "x operator-view", "apply --help", "resume 123 --reason foo"):
            self.assertFalse(allowed(args))
        self.assertEqual(json.loads(self.path.read_bytes()), self.settings)
        self.assertEqual(self.call("revoke", True, **req)["status"], "VERIFIED")

    def test_visudo_validates_only_temporary_rules(self):
        if not Path("/usr/sbin/visudo").exists():
            self.skipTest("sudoers parser is not installed")
        version = subprocess.check_output(["/usr/sbin/visudo", "-V"], text=True).splitlines()[0]
        parts = version.split()[-1].split("p")[0].split(".")
        if tuple(map(int, parts)) < (1, 9, 10):
            self.skipTest("requires the management host sudoers regex grammar")
        for role in policy.ROLES:
            path = self.rules / role
            path.write_bytes(policy.rule("tester", self.target, role))
            policy.visudo(path)

    def test_untrusted_scope_and_uid_fail_closed(self):
        for bad in (dict(uid=self.current), dict(uid=0), dict(uid=True), dict(uid=self.target+1),
                    dict(user="root"), dict(user="tester\nALL"), dict(role="admin")):
            self.assertEqual(self.call("grant", **dict(self.reader, **bad))["status"], "BLOCKED")
        with self.assertRaises(ValueError):
            self.call("grant", **dict(self.reader, manifest="f"*64))
        self.assertEqual(self.call("revoke", **self.reader)["status"], "BLOCKED")
        self.settings["uids"].append(self.target)
        self.path.write_text(json.dumps(self.settings))
        for action in ("revoke", "grant"):
            self.assertIn("unmanaged", self.call(action, **self.reader)["reason"])
        self.assertEqual(list(self.rules.iterdir()), [])
        self.assertEqual(json.loads(self.path.read_bytes()), self.settings)

    def test_interrupted_grant_and_revoke_converge_without_erasing_unmanaged_entries(self):
        save = policy.save

        def interrupt(path, *args):
            if path == self.path:
                raise OSError()
            save(path, *args)

        with patch.object(policy, "visudo"), patch.object(policy, "save", side_effect=interrupt):
            self.assertEqual(self.call("grant", True, **self.reader)["status"], "UNKNOWN")
        self.assertEqual(self.call("list")["grants"][0]["state"], "INCOMPLETE")
        self.assertEqual(json.loads(self.path.read_bytes()), self.settings)
        self.assertEqual(self.call("grant", True, **self.reader)["status"], "VERIFIED")
        with patch.object(Path, "unlink", side_effect=OSError()):
            self.assertEqual(self.call("revoke", True, **self.reader)["status"], "UNKNOWN")
        self.assertEqual(json.loads(self.path.read_bytes()), self.settings)
        self.assertEqual(self.call("revoke", True, **self.reader)["status"], "VERIFIED")

    def test_foreign_policy_and_bad_permissions_are_not_replaced(self):
        path = self.rules / f"{policy.PREFIX}{self.target}-telemetry-reader"
        path.write_text("foreign")
        path.chmod(0o440)
        self.assertEqual(self.call("grant", **self.reader)["status"], "BLOCKED")
        self.assertEqual(path.read_text(), "foreign")
        path.unlink()
        path.symlink_to(self.rules / "absent")
        self.assertEqual(self.call("grant", True, **self.reader)["status"], "BLOCKED")
        self.assertTrue(path.is_symlink())
        path.unlink()
        self.path.chmod(0o666)
        self.assertEqual(self.call("grant", **self.reader)["status"], "BLOCKED")

    def test_refresh_requires_tls_and_matching_readiness(self):
        args = dict(ip="10.0.0.4", auto=True)
        with patch.object(policy.ssl, "SSLContext") as tls, patch.object(policy.socket, "create_connection"):
            self.assertEqual(self.call("refresh-ck", False, lambda: "10.0.0.3", **args)["status"], "BLOCKED")
            tls.assert_not_called()
            discover = lambda: args["ip"]
            tls.return_value.wrap_socket.side_effect = OSError()
            self.assertEqual(self.call("refresh-ck", True, discover, **args)["status"], "BLOCKED")
            self.assertEqual(json.loads(self.path.read_bytes()), self.settings)
            tls.return_value.wrap_socket.side_effect = None
            self.assertEqual(self.call("refresh-ck", True, discover, **args)["status"], "VERIFIED")
            self.assertEqual(tls.return_value.wrap_socket.call_args.kwargs["server_hostname"], ck.HOST)
            self.assertEqual(json.loads(self.path.read_bytes()), dict(self.settings, **args))

    def test_admin_command_uses_exact_sudo_invocation(self):
        parser = argparse.ArgumentParser()
        roles.add(parser.add_subparsers(dest="command"))
        args = parser.parse_args(["access", "grant", "tester", "--uid", "20002", "--role", "publisher"])
        with patch.object(roles.operator_profile, "ssh", return_value=["ssh", "host"]), \
                patch.object(subprocess, "run") as run:
            run.return_value = SimpleNamespace(returncode=0, stdout=b'{"action":"grant","apply":false,"status":"VERIFIED"}')
            profile = SimpleNamespace(management_sha256=self.pin)
            self.assertFalse(roles.run(args, profile)["apply"])
            self.assertEqual(run.call_args.args[0], ["ssh", "host", "sudo -n /usr/local/bin/cpctrl access-admin"])
            args.apply = True
            run.side_effect = subprocess.TimeoutExpired("ssh", 1)
            self.assertEqual(roles.run(args, profile)["status"], "UNKNOWN")
            self.assertEqual(run.call_count, 2)


class Discovery(unittest.TestCase):
    def test_strict_clickhouse_pod_selection(self):
        owner = dict(controller=True, kind="StatefulSet", name="clickhouse")
        meta = dict(namespace="ultra", name="clickhouse-0", labels={"app": "clickhouse"}, ownerReferences=[owner])
        info = dict(phase="Running", conditions=[dict(type="Ready", status="True")],
                    podIP="10.0.0.2", podIPs=[{"ip": "10.0.0.2"}])
        pod = dict(kind="Pod", metadata=meta, status=info)
        self.assertEqual(discovery.address(pod), info["podIP"])
        for bad in (dict(namespace="other"), dict(deletionTimestamp="now"), dict(name="other"),
                    dict(ownerReferences=[owner, owner]), dict(labels={"app": "other"})):
            with self.assertRaises(ValueError):
                discovery.address(dict(pod, metadata=dict(meta, **bad)))
        for bad in (dict(phase="Pending"), dict(conditions=[]), dict(podIPs=info["podIPs"]*2),
                    dict(podIP="127.0.0.1", podIPs=[{"ip": "127.0.0.1"}])):
            with self.assertRaises(ValueError):
                discovery.address(dict(pod, status=dict(info, **bad)))

    def test_auto_discovers_before_submit_and_never_reissues(self):
        pin = "a"*64
        wire = json.dumps({"manifest": pin, "sql": "SELECT 1"}).encode()
        with patch.dict(os.environ, CP_MANAGEMENT_SHA256=pin, CP_ULTRA_PROJECT="example-ultra"), \
                patch.object(management, "verify_host", return_value="12"), \
                patch.object(management, "login_uid", return_value=1000), \
                patch.object(ck, "audit"), patch.object(ck, "config", return_value=dict(auto=True, ip="10.0.0.2")), \
                patch.object(discovery, "managed") as find, patch.object(ck, "query") as submit:
            find.side_effect = ValueError()
            self.assertEqual(ck.serve(io.BytesIO(wire))["reason"], "READER_DISCOVERY_FAILED")
            submit.assert_not_called()
            find.side_effect = None
            find.return_value = "10.0.0.3"
            submit.side_effect = TimeoutError()
            self.assertEqual(ck.serve(io.BytesIO(wire))["reason"], "READER_CONNECTION_FAILED")
            submit.assert_called_once()
            self.assertEqual(submit.call_args.args[0]["ip"], "10.0.0.3")
