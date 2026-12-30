"""Real private ClickHouse TLS and permission checks in a disposable local container."""
import io
import json
import os
from pathlib import Path
import secrets
import socket
import ssl
import subprocess
import tempfile
import time
import unittest
from unittest.mock import patch
import uuid

from cpctrl import ck_cli, management
from infra.observability import reader
from local.run import local_daemon
from local.stack import IMAGES
from management.prepare_ck import provision
from release import ck


def docker(*args, **kwargs):
    return subprocess.run(["docker", *args], capture_output=True, text=True,
                          timeout=100, check=True, **kwargs).stdout.strip()


class Live(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        local_daemon()
        name = "cp-ck-test-" + secrets.token_hex(8)
        tmp = Path(cls.enterClassContext(tempfile.TemporaryDirectory()))
        source = docker("network", "inspect", "bridge", "-f", "{{(index .IPAM.Config 0).Gateway}}")
        secret = provision(tmp / "out", source, "12345", [501])
        cls.settings = json.loads((tmp / "out/manager.json").read_bytes())
        cls.settings["ip"] = source
        material = json.loads((tmp / "out/secret.json").read_bytes())["stringData"]
        mounts = []
        reader.attach([], mounts, [], secret, source + "/32")
        for mount in mounts:
            path = tmp / mount["mountPath"].lstrip("/")
            path.parent.mkdir(exist_ok=True, parents=True)
            path.write_text(material[mount["subPath"]])
            path.chmod(0o644)
        for directory in (tmp / "etc").rglob("*"):
            if directory.is_dir():
                directory.chmod(0o755)
        docker("create", "--name", name, "--publish", "127.0.0.1::8443",
               "--ulimit", "nofile=262144:262144", IMAGES["clickhouse"])
        cls.addClassCleanup(docker, "rm", "--force", "--volumes", name)
        docker("cp", str(tmp / "etc") + "/.", name + ":/etc/")
        docker("start", name)
        ip, port = docker("port", name, "8443/tcp").rsplit(":", 1)
        if ip != "127.0.0.1":
            raise RuntimeError("local loopback required")
        connect = socket.create_connection

        def local(address, **kwargs):
            if address != (source, 8443):
                raise ValueError("non-local test destination")
            return connect((ip, int(port)), **kwargs)

        cls.enterClassContext(patch.object(socket, "create_connection", side_effect=local))
        for _ in range(60):
            try:
                docker("exec", name, "clickhouse-client", "--query", "SELECT 1")
                break
            except subprocess.CalledProcessError:
                if docker("inspect", name, "-f", "{{.State.Running}}") != "true":
                    logs = subprocess.run(["docker", "logs", name], stdout=subprocess.PIPE,
                                          stderr=subprocess.STDOUT, text=True, timeout=10).stdout
                    raise RuntimeError("ClickHouse failed: " + logs[:1200]) from None
                time.sleep(.5)
        else:
            raise RuntimeError("local ClickHouse was not ready")
        docker("exec", name, "clickhouse-client", "--multiquery", "--query",
               "CREATE DATABASE otel; CREATE TABLE otel.otel_traces (v UInt64) ENGINE=Memory;"
               "INSERT INTO otel.otel_traces VALUES (7),(11);"
               "CREATE TABLE otel.internal (v UInt64) ENGINE=Memory;")

    def run_sql(self, sql):
        return ck.query(self.settings, sql, str(uuid.uuid4()))

    def test_arbitrary_query(self):
        self.assertEqual(self.run_sql("WITH a AS (SELECT v FROM otel.otel_traces) "
                                      "SELECT a.v,sum(b.v) OVER () FROM a JOIN a b USING (v) ORDER BY a.v"),
                         dict(status="VERIFIED", columns=["a.v", "sum(b.v) OVER ()"],
                              rows=[[7, 18], [11, 18]]))

    def test_rejections(self):
        for sql in ("INSERT INTO otel.otel_traces VALUES (55)", "DROP TABLE otel.otel_traces",
                    "SELECT * FROM otel.internal", "SELECT query FROM system.query_log",
                    "SELECT * FROM system.users", "SELECT * FROM file('blocked.csv', CSV, 'a UInt32')",
                    "SELECT 1 SETTINGS readonly=0", "SELECT 1; SELECT 2",
                    "SELECT * FROM numbers(5500)", "SELECT 1 SETTINGS max_execution_time=600"):
            with self.subTest(sql=sql):
                result = self.run_sql(sql)
                self.assertEqual(result["status"], "BLOCKED", str(result)[:90])
        self.assertEqual(self.run_sql("SELECT count() FROM otel.otel_traces")["rows"], [[2]])

    def test_cli_wire_to_server_over_tls(self):
        manifest = "e"*64

        def ssh(command, *, input, **kwargs):
            self.assertEqual(command, ["ssh", ck_cli.REMOTE])
            reply = ck.serve(io.BytesIO(input))
            return subprocess.CompletedProcess(command, 0 if reply["status"] == "VERIFIED" else 3,
                                               stdout=json.dumps(reply).encode())

        with patch.dict(os.environ, CP_MANAGEMENT_SHA256=manifest), \
                patch.object(management, "verify_host", return_value="12345"), \
                patch.object(management, "login_uid", return_value=501), \
                patch.object(ck, "config", return_value=self.settings), \
                patch.object(ck, "audit") as audit, patch.object(subprocess, "run", side_effect=ssh):
            result = ck_cli.submit(["ssh"], manifest, "SELECT sum(v) AS total FROM otel.otel_traces")
            self.assertEqual(result["rows"], [[18]])
            self.assertEqual(audit.call_args.kwargs["query_id"], result["query_id"])
            refused = ck_cli.submit(["ssh"], manifest, "SELECT * FROM otel.internal")
            self.assertEqual(refused["code"], 497)

    def test_wrong_credential_and_untrusted_ca(self):
        cfg = dict(self.settings, password=secrets.token_hex(32))
        self.assertEqual(ck.query(cfg, "SELECT 1", str(uuid.uuid4()))["status"], "BLOCKED")
        with self.assertRaises(ssl.SSLError):
            ck.query(dict(cfg, ca="invalid"), "SELECT 1", str(uuid.uuid4()))


if __name__ == "__main__":
    unittest.main(verbosity=2)
