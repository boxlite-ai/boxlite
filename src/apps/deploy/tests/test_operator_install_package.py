"""Exercise actual standalone installation, updates and the independent CI gate."""
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest
from unittest.mock import patch
import zipfile

from ci import install_operator, operator_package, ops_bundle, ultra_tag

ROOT = Path(__file__).resolve().parents[4]


class OperatorGate(unittest.TestCase):
    def test_tool_only_admission_keeps_business_checks_mandatory(self):
        sha = "a" * 40
        job_names = ("privacy", "management", "operator")
        run = dict(id=2, run_attempt=1, repository=dict(full_name=ultra_tag.REPO),
                   head_repository=dict(full_name=ultra_tag.REPO), path=ultra_tag.WORKFLOW,
                   head_sha=sha, head_branch=ultra_tag.BRANCH, event="push", status="in_progress")
        jobs = [dict(name=name, run_id=2, head_sha=sha, status="completed", conclusion="success")
                for name in job_names]

        def query(path):
            if path.startswith("actions/runs?"):
                return dict(total_count=1, workflow_runs=[run])
            return dict(total_count=len(jobs), jobs=jobs)

        with patch.object(ultra_tag, "api", query):
            self.assertEqual(ultra_tag.evidence(sha, operator_only=True)[:2], (2, 1))
            with self.assertRaises(ValueError):
                ultra_tag.evidence(sha)
            for job in jobs:
                job["conclusion"] = "failure"
                with self.assertRaises(ValueError):
                    ultra_tag.evidence(sha, operator_only=True)
                job["conclusion"] = "success"
            jobs.pop()
            with self.assertRaises(ValueError):
                ultra_tag.evidence(sha, operator_only=True)

    def test_diagnostics_do_not_print_command_arguments(self):
        exc = subprocess.CalledProcessError(1, ["gh", "private-argument"], stderr="private-identity")
        reason = install_operator.failure(exc)
        self.assertIn("gh auth status", reason)
        self.assertIn("rate_limit", reason)
        self.assertNotIn("private", reason)


class OfflineInstall(unittest.TestCase):
    def setUp(self):
        self.home = Path(self.enterContext(tempfile.TemporaryDirectory())).resolve()
        self.source = self.home / "assets"
        self.source.mkdir()
        self.env = dict(PATH="/nonexistent", HOME=str(self.home))
        self.command = self.home / ".local/bin/cpctrl"
        self.package = self.home / "cpctrl.pyz"
        files, manifest = ops_bundle.snapshot(ROOT)
        self.rev = manifest["commit"]
        data = ops_bundle.archive(files)
        release = dict(format=1, platform="linux-x86_64", commit=self.rev, python=manifest["python"],
                       tag="ops-" + self.rev, files={ops_bundle.ARCHIVE: ops_bundle.sha256(data)})
        raw = json.dumps(release).encode()
        self.pin = ops_bundle.sha256(raw)
        (self.source / "management.json").write_bytes(raw)
        (self.source / "management.sha256").write_text(self.pin + "\n")
        (self.source / ops_bundle.ARCHIVE).write_bytes(data)

    def build(self):
        return operator_package.build(ROOT, self.source, self.rev, self.pin, self.package)

    def execute(self, *args):
        return subprocess.run(args, cwd=self.home, env=self.env, text=True, capture_output=True, timeout=30)

    def test_no_git_or_gh_needed_until_publication(self):
        digest = self.build()
        self.assertEqual(digest, self.build())
        with zipfile.ZipFile(self.package) as f:
            self.assertEqual(set(f.namelist()), {"__main__.py", "ops_bundle.py", "mac_launcher.py", "cpctrl.tar.gz",
                                                 "management.json", "management.sha256"})
        proc = self.execute(sys.executable, "-IB", self.package)
        self.assertEqual(proc.returncode, 0, proc.stderr)
        root = self.home / ".boxlite-cpctrl/tools" / ("bundle-" + self.pin)
        original = self.command.read_bytes()
        self.assertEqual(self.execute(self.command, "ck", "--help").returncode, 0)
        self.assertEqual(self.execute(self.command, "login", "--help").returncode, 0)
        self.assertEqual(self.execute(self.command, "access", "--help").returncode, 0)
        self.assertFalse((root / "source").exists())
        self.assertFalse((root / ".git").exists())
        update = [self.command, "update", "--package", self.package, "--sha256"]
        self.assertNotEqual(self.execute(*update, "a" * 64).returncode, 0)
        self.assertEqual(self.command.read_bytes(), original)
        proc = self.execute(*update, digest)
        self.assertEqual(proc.returncode, 0, proc.stderr)
        (root / ops_bundle.OUTPUT / ops_bundle.ARCHIVE).write_bytes(b"corrupted")
        self.assertNotEqual(self.execute(self.command, "ck", "--help").returncode, 0)

    def test_publication_alone_needs_git_and_revalidates_the_checkout(self):
        files = ops_bundle.unpack((self.source / ops_bundle.ARCHIVE).read_bytes())
        def checkout(dest, commit):
            subprocess.run(["git", "init", "-q", dest], check=True)
            (dest / ".git/HEAD").write_text(commit + "\n")
            for name, data in files.items():
                if name.startswith("src/"):
                    path = dest / name
                    path.parent.mkdir(parents=True, exist_ok=True)
                    path.write_bytes(data)

        def resolve(*argv):
            return ops_bundle.publication_source(self.home, self.rev, files, list(argv))

        with patch.object(ops_bundle, "checkout_tool", side_effect=checkout) as clone:
            for args in (["ck", "query", "deploy"], ["release", "watch"],
                         ["--output", "json", "release", "status"], ["deploy", "--help"]):
                self.assertEqual(resolve(*args), self.home)
            clone.assert_not_called()
            dest = resolve("--output=json", "deploy", "api")
            self.assertEqual(dest, self.home / "source")
            self.assertEqual(resolve("release", "resume"), dest)
            clone.assert_called_once()
            (dest / "src/apps/ci/ops_bundle.py").write_bytes(b"changed")
            with self.assertRaisesRegex(ValueError, "approved source"):
                resolve("deploy", "runner")

    def test_source_mismatch_rejected_without_an_installer(self):
        (self.source / ops_bundle.ARCHIVE).write_bytes(b"corrupted")
        with self.assertRaises(ValueError):
            self.build()
        self.assertFalse(self.package.exists())

    def test_handbook_fresh_operator_to_reader_and_access_preview(self):
        """Use the installed program. Only the cloud client and remote host are doubles."""
        import base64
        import hashlib
        import venv
        digest = self.build()
        self.assertEqual(digest, ops_bundle.sha256(self.package.read_bytes()))
        runtime = self.home / "runtime"
        venv.EnvBuilder(with_pip=False, symlinks=True).create(runtime)
        python = runtime / "bin/python"
        for name, source in {
            "gcloud": """
if 'config' in sys.argv:
    reply = dict(core=dict(project='example-ultra', account='reader@example.invalid'))
elif 'instances' in sys.argv:
    reply = 12345
else:
    assert 'os-login' in sys.argv
    reply = dict(posixAccounts=[dict(primary=True,username='reader')])
print(json.dumps(reply))
""",
            "ssh": """
cmd = sys.argv[-1]
assert 'StrictHostKeyChecking=yes' in sys.argv
assert sys.argv[-2] == 'reader@ultra-management'
if 'loginuid' in cmd:
    print('501')
else:
    data = json.load(sys.stdin)
    if cmd.endswith('ck serve'):
        assert data['sql']=='SELECT 1 AS ok'
        print(json.dumps(dict(status='VERIFIED', query_id='31856af8-f2a8-400a-a9d2-019ac44ab2f2',
                              columns=['ok'], rows=[[1]], elapsed_us=87)))
    else:
        assert cmd.endswith('access-admin') and data['action']=='grant' and not data['apply']
        print(json.dumps(dict(status='VERIFIED', apply=False, action='grant', change=True)))
""",
        }.items():
            path = runtime / "bin" / name
            path.write_text(f"#!{python} -I\nimport json,sys\n" + source)
            path.chmod(0o700)
        result = self.execute(python, "-IB", self.package)
        self.assertEqual(result.returncode, 0, result.stderr)
        key = self.home / ".ssh/google_compute_engine"
        key.parent.mkdir()
        key.touch(mode=0o600)
        blob = b"\x00\x00\x00\x0bssh-ed25519\x00\x00\x00\x20" + b"x"*32
        card = self.home / "ultra.json"
        settings = dict(project="example-ultra", zone="us-east5-a", instance="ultra-management",
                        host_key="SHA256:" + base64.b64encode(hashlib.sha256(blob).digest()).decode().rstrip("="),
                        host_public_key=base64.b64encode(blob).decode(), api_host="api.ultra.internal",
                        ca_sha256=ops_bundle.sha256(b"der"), port=18443, management_sha256=self.pin,
                        bucket="ultra-unit", registry="us-east5-docker.pkg.dev/example-ultra/ultra-unit",
                        build_sha256="b"*64, data_location="us", protocol=1, client_sha256=self.pin,
                        management_ops_sha256=ops_bundle.sha256((self.source/ops_bundle.ARCHIVE).read_bytes()))
        card.write_text(json.dumps(dict(format=1, profile=settings,
                                      certificate="-----BEGIN CERTIFICATE-----\nZGVy\n-----END CERTIFICATE-----\n")))
        card.chmod(0o600)

        def run(*args):
            p = self.execute(self.command, "--output", "json", *args)
            self.assertEqual(p.returncode, 0, (p.stdout, p.stderr))
            return json.loads(p.stdout)
        self.assertEqual(run("version")["client"], self.pin)
        self.assertEqual(run("login", "ultra", "--card", "ultra.json", "--sha256",
                             ops_bundle.sha256(card.read_bytes()))["operator_uid"], 501)
        self.assertEqual(run("login", "ultra")["status"], "VERIFIED")
        self.assertEqual(run("version")["binding"], "APPROVED")
        self.assertEqual(run("ck", "query", "SELECT 1 AS ok")["rows"], [[1]])
        self.assertFalse(run("access", "grant", "reader", "--uid", "502", "--role", "telemetry-reader")["apply"])
        self.assertEqual(run("release", "status")["recent"], [])
