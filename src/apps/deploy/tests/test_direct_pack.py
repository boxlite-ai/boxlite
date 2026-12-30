"""Cloud upload sessions are confined to the approved job, object and generation."""
import hashlib
import json
import os
from pathlib import Path
from tempfile import TemporaryDirectory
from types import SimpleNamespace
from unittest import TestCase
from unittest.mock import patch
from urllib.parse import parse_qs, urlsplit
import uuid

from release import direct_pack


class Transfer(TestCase):
    def setUp(self):
        root = Path(self.enterContext(TemporaryDirectory())).resolve()
        self.enterContext(patch.object(Path, 'home', return_value=root))
        base = root / ".boxlite-cpctrl/management"
        base.mkdir(parents=True)
        generation = str(uuid.uuid4())
        self.job = str(uuid.uuid4())
        self.args = generation, self.job, "example-ultra", "ultra-builds", "manual-v1.0.0"
        path = base / (generation + ".json")
        path.write_text(json.dumps(dict(generation=generation, vm="91", zone="us-east5-a", work_disk="72",
                                        project=hashlib.sha256(b"example-ultra").hexdigest(), machine_type="e2-standard-2")))
        path.chmod(0o600)
        self.link = direct_pack.ManagementJob(*self.args)
        self.obj = "releases/manual-v1.0.0/ultra-runner-next-" + "a"*20 + ".tar.gz"
        self.uri = "gs://ultra-builds/" + self.obj
        self.session = "https://storage.googleapis.com/upload/storage/v1/b/ultra-builds/o?uploadType=resumable&upload_id=fixture"
        self.snapshot = b"pack"
        self.expected = dict(status="VERIFIED", bucket="ultra-builds", object=self.obj, job=self.job, size=100,
                             sha256="a"*64, generation="72", pack_sha256=hashlib.sha256(self.snapshot).hexdigest(),
                             pack_json=self.snapshot.decode())

    def test_session_bound_to_bucket_and_create_only(self):
        with patch.object(direct_pack.runner_clients, "access_token", return_value="test"), patch.object(
                direct_pack, "build_opener") as opener:
            response = opener.return_value.open.return_value.__enter__.return_value
            response.status = 200
            response.getheader.return_value = self.session
            self.assertEqual(direct_pack._session("ultra-builds", self.obj), self.session)
            req, = opener.return_value.open.call_args.args
            self.assertEqual(parse_qs(urlsplit(req.full_url).query),
                             {"uploadType": ["resumable"], "name": [self.obj], "ifGenerationMatch": ["0"]})
            for bad in [self.session.replace("ultra-builds", "other"), self.session.replace("https", "http"),
                        self.session + "&name=other", self.session + "&ifGenerationMatch=1",
                        self.session + "&upload_id=another", self.session.replace("googleapis.com", "example.invalid")]:
                response.getheader.return_value = bad
                with self.assertRaises(ValueError):
                    direct_pack._session("ultra-builds", self.obj)

    def test_stdin_only_and_checks_receipt(self):
        with patch.object(direct_pack, "_session", return_value=self.session), patch.object(
                direct_pack.subprocess, "run") as run, patch.object(direct_pack.image_import, "_generation", return_value="72") as head:
            def respond(reply):
                run.return_value = SimpleNamespace(returncode=0, stdout=json.dumps(reply).encode())

            respond(self.expected)
            self.assertEqual(self.link.transfer(self.uri, self.snapshot, "a"*64), "72")
            command, = run.call_args.args
            self.assertNotIn(self.session, str(command))
            self.assertIn("--strict-host-key-checking=yes", command)
            self.assertEqual(json.loads(run.call_args.kwargs["input"])["session"], self.session)
            for key in self.expected:
                respond(dict(self.expected, **{key: "different"}))
                with self.assertRaises(RuntimeError):
                    self.link.transfer(self.uri, self.snapshot, "a"*64)
            respond(self.expected)
            head.return_value = "73"
            with self.assertRaises(RuntimeError):
                self.link.transfer(self.uri, self.snapshot, "a"*64)
            run.reset_mock()
            run.return_value = SimpleNamespace(returncode=255, stdout=b"")
            with self.assertRaises(RuntimeError):
                self.link.transfer(self.uri, self.snapshot, "a"*64)
            run.assert_called_once()

    def test_foreign_owner_and_release_blocked(self):
        generation, job, _, bucket, tag = self.args
        with self.assertRaises(ValueError):
            direct_pack.ManagementJob(generation, job, "example-other", bucket, tag)
        with self.assertRaises(ValueError):
            self.link.transfer(self.uri.replace(tag, "manual-v2.0.0"), b"", "a"*64)

    def test_shared_transfer_checks_remote_generation_and_tool_without_local_receipt(self):
        generation, job, project, bucket, tag = self.args
        (Path.home() / ".boxlite-cpctrl/management" / (generation + ".json")).unlink()
        zone = "us-east5-a"
        with patch.dict(os.environ, CP_OPS_COMMIT="c"*40, CP_OPS_SHA256="d"*64), patch.object(
                direct_pack, "publisher_host", return_value=("91", ["2", "3"])), patch.object(
                direct_pack.subprocess, "run") as run:
            expected = dict(status="VERIFIED", generation=generation, instance="91", zone=zone,
                            commit="c"*40, sha256="d"*64, bucket_sha256=direct_pack.plan.digest(bucket), disks=["2", "3"])
            run.return_value = SimpleNamespace(returncode=0, stdout=json.dumps(expected).encode())
            link = direct_pack.ManagementJob(*self.args, zone=zone)
            self.assertEqual(link.vm, "91")
            self.assertIn("env publisher ultra", str(run.call_args.args))
            for field in expected:
                run.return_value.stdout = json.dumps(dict(expected, **{field: "wrong"})).encode()
                with self.assertRaises(ValueError):
                    direct_pack.ManagementJob(*self.args, zone=zone)
