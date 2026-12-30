"""No credentials, generated queries or release locks cross the CLI boundary."""
import contextlib
import io
import json
import os
from pathlib import Path
import subprocess
import tempfile
from types import SimpleNamespace
import unittest
from unittest.mock import patch
import uuid

from cpctrl import ck_cli, cli, management
from infra.observability import reader
from release import candidate, ck, operator_profile


class Reader(unittest.TestCase):
    def setUp(self):
        self.tmp = Path(self.enterContext(tempfile.TemporaryDirectory()))
        self.pin = "f" * 64
        self.uid = 501
        self.query = "SELECT 'two words', '$SHELL', 42 AS answer"
        self.doc = dict(instance="234", uids=[self.uid], ip="10.0.0.2", ca="unit", password="a"*64)
        self.enterContext(patch.dict(os.environ, CP_MANAGEMENT_SHA256=self.pin))
        self.enterContext(patch.object(ck, "AUDIT", self.tmp/"audit"))
        self.enterContext(patch.object(management, "verify_host", return_value="234"))
        self.enterContext(patch.object(management, "login_uid", return_value=self.uid))

    def request(self, sql=None, **overrides):
        wire = {"manifest": self.pin, "sql": self.query if sql is None else sql, **overrides}
        return ck.serve(io.BytesIO(json.dumps(wire).encode()))

    def test_no_ambient_or_operator_config(self):
        with patch.object(ck, "CONFIG", self.tmp/"settings"), patch.object(ck, "query") as execute:
            self.assertEqual(self.request()["reason"], "READER_NOT_CONFIGURED")
            ck.CONFIG.write_text(json.dumps(self.doc))
            ck.CONFIG.chmod(0o666)
            self.assertEqual(self.request()["status"], "BLOCKED")
            ck.CONFIG.chmod(0o640)
            original = os.fstat

            def as_root(fd):
                st = original(fd)
                return SimpleNamespace(st_uid=0, st_gid=os.getegid(), st_mode=st.st_mode, st_size=st.st_size)

            with patch.object(os, "fstat", side_effect=as_root):
                self.assertEqual(ck.config(501, "234"), self.doc)
                for uid, instance in [(501, "999"), (502, "234")]:
                    with self.assertRaises(PermissionError):
                        ck.config(uid, instance)
            execute.assert_not_called()

    def test_management_verifies_uid_and_pins_before_submission(self):
        with patch.object(ck, "config", return_value=self.doc) as grant, patch.object(ck, "query") as query:
            for override in (dict(manifest="a"*64), dict(endpoint="other"), dict(sql="\0"),
                             dict(sql=" "), dict(sql="a"*(ck.MAX_SQL+1)), dict(uid=502)):
                self.assertEqual(self.request(**override)["status"], "BLOCKED")
            grant.assert_called_with(self.uid, "234")
            query.assert_not_called()
            query.return_value = dict(status="VERIFIED", columns=["v"], rows=[[42]])
            result = self.request()
            self.assertEqual(query.call_args.args, (self.doc, self.query, result["query_id"]))
        raw = ck.AUDIT.read_text()
        self.assertNotIn(self.query, raw)
        self.assertNotIn(self.pin, raw)
        start, finish = map(json.loads, raw.splitlines()[-2:])
        self.assertEqual((start["operator_uid"], start["outcome"]), (501, "STARTED"))
        self.assertEqual((start["sql_sha256"], start["query_id"]), (finish["sql_sha256"], finish["query_id"]))
        self.assertEqual(finish["rows"], 1)

    def test_query_cannot_run_if_audit_cannot_be_written(self):
        with patch.object(ck, "config", return_value=self.doc), patch.object(ck, "query") as query:
            ck.AUDIT.symlink_to(self.tmp/"elsewhere")
            with self.assertRaises(OSError):
                self.request()
            query.assert_not_called()

    def test_transport_redacts_errors_and_refuses_unconfirmed_data(self):
        with patch.object(ck, "Connection") as connect:
            conn = connect.return_value
            response = conn.getresponse.return_value
            response.status = 403
            response.getheader.side_effect = {"X-ClickHouse-Exception-Code": "497"}.get
            response.read.return_value = self.query.encode()
            result = ck.query(self.doc, self.query, "id")
            self.assertEqual(result, dict(status="BLOCKED", reason="ACCESS_DENIED", code=497))
            response.read.assert_not_called()
            self.assertNotIn(self.query, conn.request.call_args.args[1])
            conn.close.assert_called_once()
            response.status = 200
            response.getheader.side_effect = {"X-ClickHouse-Query-Id": "other"}.get
            with self.assertRaises(ValueError):
                ck.query(self.doc, self.query, "id")
            response.getheader.side_effect = {"X-ClickHouse-Query-Id": "id"}.get
            for payload in (b"broken", b"x"*(ck.MAX_RESULT + 1),
                            b'{"meta":[],"data":[],"rows":0,"exception":"later"}',
                            b'{"meta":[],"data":[[1]],"rows":1}'):
                response.read.return_value = payload
                self.assertEqual(ck.query(self.doc, self.query, "id")["status"], "BLOCKED")

    def test_inline_stdin_and_relative_file_pass_only_via_stdin(self):
        sql = self.tmp / "example.sql"
        sql.write_text(self.query)
        result = dict(status="VERIFIED", query_id=str(uuid.uuid4()), columns=["answer"], rows=[[42]], elapsed_us=10)
        user = SimpleNamespace(project=candidate.ULTRA_PROJECT, management_sha256=self.pin, environment=lambda: {})
        with patch.dict(os.environ, CP_OPERATOR_CWD=str(self.tmp), CP_MANAGEMENT_SHA256="", CP_TOOL_MANIFEST=self.pin,
                        CP_OPS_ISOLATED="1", CP_MANUAL_PROFILE="", GITHUB_ACTIONS=""), \
                patch.object(operator_profile, "load", return_value=user), \
                patch.object(operator_profile, "ssh", return_value=["ssh", "host"]), \
                patch.object(subprocess, "run", return_value=subprocess.CompletedProcess(
                    [], 0, stdout=json.dumps(result).encode())) as remote:
            for args in ([self.query], ["--file", "example.sql"], ["--file", "-"]):
                with contextlib.redirect_stdout(io.StringIO()) as output, \
                        patch("sys.stdin", SimpleNamespace(buffer=io.BytesIO(self.query.encode()))):
                    self.assertEqual(cli.main(["--output", "json", "ck", "query", *args]), 0)
                    self.assertEqual(json.loads(output.getvalue())["rows"], [[42]])
                self.assertEqual(remote.call_args.args[0], ["ssh", "host", ck_cli.REMOTE])
                self.assertEqual(json.loads(remote.call_args.kwargs["input"]), dict(manifest=self.pin, sql=self.query))
            self.assertEqual(remote.call_count, 3)

    def test_shell_multiline_cancellation_and_error_recovery(self):
        failed = dict(status="BLOCKED", reason="ACCESS_DENIED")
        success = dict(status="VERIFIED", columns=["v"], rows=[["\x1b[31m"]], elapsed_us=10, query_id="id")
        with patch("sys.stdin.isatty", return_value=True), \
                patch("builtins.input", side_effect=["discard", r"\r", "SELECT", "42;", "SELECT 3", r"\g", r"\q"]), \
                patch.object(ck_cli, "submit", side_effect=[failed, success]) as command, \
                contextlib.redirect_stdout(io.StringIO()) as out, contextlib.redirect_stderr(io.StringIO()) as err:
            self.assertTrue(ck_cli.shell(["ssh"], self.pin)["shell_closed"])
        self.assertEqual([c.args[2] for c in command.call_args_list], ["SELECT\n42;", "SELECT 3"])
        self.assertIn("ACCESS_DENIED", err.getvalue())
        self.assertNotIn("\x1b", out.getvalue())

    def test_private_only_policy_with_explicit_grants(self):
        for value in ("127.0.0.1", "169.254.169.254", "example.invalid", "::1"):
            with self.assertRaises(ValueError):
                ck.private_ip(value)
        with self.assertRaises(ValueError):
            reader.management_cidr("10.0.0.2", "10.1.0.0/16")
        scope = reader.management_cidr("10.0.0.2", "10.0.0.0/24")
        ingress, mounts, volumes = [], [], []
        reader.attach(ingress, mounts, volumes, "ultra-ck-reader-" + "b"*16, scope)
        self.assertEqual(ingress, [{"from": [{"ipBlock": {"cidr": "10.0.0.2/32"}}],
                                    "ports": [{"protocol": "TCP", "port": 8443}]}])
        self.assertTrue(all(item["readOnly"] for item in mounts))
        data = reader.users(self.doc["password"], self.doc["ip"])
        self.assertNotIn(self.doc["password"], data)
        self.assertEqual(data.count("GRANT SELECT ON otel."), 7)
        self.assertNotIn("otel.*", data)
