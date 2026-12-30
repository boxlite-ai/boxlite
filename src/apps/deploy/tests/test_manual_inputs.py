"""Public Actions binaries cross a pinned boundary before private publication."""
import json
import os
from pathlib import Path
import shutil
import secrets
import subprocess
from types import SimpleNamespace
from unittest import TestCase
from unittest.mock import patch
import zipfile

from ci import manual_inputs as manual
from cpctrl import publisher, workstation
from infra import isolation
from release import build_profile, candidate, engine, state
from test_native_preflight import NativeInputs


class ManualInputs(NativeInputs, TestCase):
    def setUp(self):
        super().setUp()
        self.root = self.root.resolve()
        self.enterContext(patch.dict(os.environ, HOME=str(self.root)))
        for setting in ("CP_MANUAL_PROFILE", "CP_MANUAL_PROFILE_SHA256", "CP_MANAGEMENT_SHA256"):
            os.environ.pop(setting, None)
        self.output = self.root / "verified"
        self.sha = self.args.sha
        shutil.copyfile(self.api, self.release / "cp-api")
        self.jobs, self.artifacts, self.packages = [], [], {}
        state.publish(self.root / "runtime.json", dict(commit=self.sha,
                      files={key: self.spec["native"][key] for key in manual.FILES["runtime"]}))
        self.scan = self.enterContext(patch.object(manual.privacy, "artifact"))
        for i, kind in enumerate(manual.FILES, 1):
            target = self.root / kind / "public"
            target.parent.mkdir(exist_ok=True)
            manual.export(kind, self.sha, self.release if kind == "services" else self.root, target)
            package = self.root / (kind + ".zip")
            self.packages[i] = package
            with zipfile.ZipFile(package, "w") as archive:
                for path in target.iterdir():
                    archive.write(path, path.name)
            self.jobs.append(dict(name="manual-" + kind, head_sha=self.sha, run_id=12,
                                  status="completed", conclusion="success"))
            self.artifacts.append(dict(id=i, name=f"cp-manual-{kind}-{self.sha}-1", expired=False,
                                       workflow_run=dict(id=12, head_sha=self.sha), size_in_bytes=package.stat().st_size,
                                       digest="sha256:" + candidate.digest(package)))
        self.enterContext(patch.object(manual, "head", return_value=self.sha))
        self.enterContext(patch.object(manual.ultra_tag, "check_ci", return_value=12))
        self.enterContext(patch.object(manual.ultra_tag, "api", side_effect=self.api_response))
        self.enterContext(patch.object(manual, "retrieve", side_effect=lambda item, p:
                                      shutil.copyfile(self.packages[item["id"]], p)))

    def api_response(self, path):
        return {
            "actions/runs/12": dict(id=12, head_sha=self.sha, status="completed", conclusion="success", run_attempt=1),
            "actions/runs/12/attempts/1/jobs?per_page=100": dict(total_count=len(self.jobs), jobs=self.jobs),
            "actions/runs/12/artifacts?per_page=100": dict(total_count=len(self.artifacts), artifacts=self.artifacts)
        }[path]

    def test_only_approved_elf_bytes_reach_manual_publisher(self):
        self.assertEqual(self.scan.call_count, 10)
        services = state.read(self.root / "services/public/services.json")
        self.assertEqual(services["files"]["api"], {"sha256": candidate.digest(self.api)})
        manual.fetch(self.sha, self.output)
        pins = state.read(self.output / "pins.json")
        self.spec["programs"] = pins["programs"]
        self.spec["native"].update(pins["native"])
        self.args.spec.write_text(json.dumps(self.spec))
        args = SimpleNamespace(spec=self.args.spec, **{
            key: self.output / "services" / name for key, name in manual.FILES["services"].items()})
        with patch.dict(os.environ, CP_NATIVE_RUNTIME_DIR=str(self.output / "runtime"), CP_OPS_SHA256="d"*64):
            _, programs, evidence = publisher.prepare(args, self.sha, self.spec["registry"], self.root)
        self.assertEqual(set(programs), {"api", "autoscaler", "runner"})
        self.assertEqual(evidence["commit"], self.sha)
        self.assertFalse((self.output / "runtime/private-build-disk").exists())
        with self.assertRaises(ValueError):
            manual.fetch(self.sha, self.output)

    def test_reject_mixed_runs_failed_jobs_and_modified_second_archive(self):
        for obj, change in [(self.artifacts[1], dict(expired=True)),
                            (self.artifacts[1]["workflow_run"], dict(id=15)),
                            (self.jobs[0], dict(conclusion="skipped")),
                            (self.artifacts[1], dict(digest="sha256:" + "0"*64)),
                            (self.artifacts[1], dict(name="cp-manual-runtime-" + self.sha + "-2"))]:
            with self.subTest(change=change), patch.dict(obj, change), self.assertRaises(ValueError):
                manual.fetch(self.sha, self.output)
            self.assertFalse(self.output.exists())

    def test_unexpected_file_and_wrong_inventory_fail_closed(self):
        path = self.packages[2]
        with self.assertRaises(ValueError):
            manual.unpack(path, self.artifacts[1]["digest"], self.root / "other", "runtime", "c"*40)
        with zipfile.ZipFile(path, "a") as archive:
            archive.writestr("../extra", b"untrusted")
        self.artifacts[1]["digest"] = "sha256:" + candidate.digest(path)
        with self.assertRaises(ValueError):
            manual.fetch(self.sha, self.output)
        self.assertFalse((self.root / "extra").exists())
        self.assertFalse(self.output.exists())

    def private_profile(self):
        self.enterContext(patch.dict(os.environ, CP_ULTRA_REGISTRY=self.spec["registry"]))
        os.environ.pop("GITHUB_ACTIONS", None)
        password = self.root / "password"
        password.write_text(secrets.token_hex(24))
        password.chmod(0o600)
        deploy = self.root / "deploy"
        cert = engine.certificates("ultra", "init", deploy, offline=self.root / "offline",
                                   passphrase_file=password)
        trust = deploy / "trust"
        os.environ["CP_RUNNER_TRUST_DIR"] = str(trust)
        self.spec["native"]["profile"]["trust_pub_sha256"] = cert["trust_pub_sha256"]
        self.spec["data_image"] = dict(path="projects/example-ultra/global/images/ultra-data", id="12")
        self.spec["operator"] = "must-not-leak"
        self.args.spec.write_text(json.dumps(self.spec))
        profile = self.root / "handoff.json"
        result = build_profile.export(self.args.spec, profile, self.spec["registry"])
        self.assertEqual(profile.stat().st_mode & 0o077, 0)
        self.assertNotIn("must-not-leak", profile.read_text())
        self.assertNotIn("programs", profile.read_text())
        with self.assertRaises(FileExistsError):
            build_profile.export(self.args.spec, profile, self.spec["registry"])
        os.environ.pop("CP_RUNNER_TRUST_DIR")
        os.environ.pop("CP_BASE_RAW")
        return profile, result

    def test_private_handoff_rebinds_only_to_verified_ci_files(self):
        profile, result = self.private_profile()
        os.environ.update(CP_MANUAL_PROFILE=str(profile), CP_MANUAL_PROFILE_SHA256="0"*64)
        with self.assertRaises(ValueError):
            manual.fetch(self.sha, self.output)
        self.assertFalse(self.output.exists())
        os.environ["CP_MANUAL_PROFILE_SHA256"] = result["sha256"]
        manual.fetch(self.sha, self.output)
        spec = state.read(self.output / "spec.json")
        pins = state.read(self.output / "pins.json")
        self.assertEqual(spec["programs"], pins["programs"])
        self.assertEqual(spec["native"], dict(pins["native"], profile=self.spec["native"]["profile"]))
        self.assertEqual({p.name for p in (self.output / "trust").iterdir()}, set(build_profile.TRUST))
        self.assertFalse((self.output / "base.raw").exists())

    def test_workstation_fetches_exact_object_under_personal_identity(self):
        profile, result = self.private_profile()
        pin = result["sha256"]
        os.environ.update(CP_OPS_ISOLATED="1", CP_OPS_SHA256="d"*64, CP_OPS_COMMIT=self.sha)
        self.enterContext(patch.object(isolation, "PROJECT", "example-ultra"))
        args = SimpleNamespace(verb="fetch-inputs", env="ultra", managed_ultra=False,
                               local_ultra=False, region=None, output_dir=self.output)
        original = subprocess.check_output
        calls = []
        size = profile.stat().st_size
        info = dict(bucket="ultra-builds", generation="42", size=str(size))

        def read(cmd, **kwargs):
            if cmd[0] != "gcloud":
                return original(cmd, **kwargs)
            calls.append(cmd)
            if cmd[2:4] == ["objects", "describe"]:
                return json.dumps(dict(name=cmd[4].split("/", 3)[3], **info)).encode()
            if cmd[4] != f"--range=0-{size - 1}":
                raise subprocess.CalledProcessError(1, "gcloud", stderr=b"Download not completed")
            return profile.read_bytes()

        self.enterContext(patch.object(subprocess, "check_output", side_effect=read))
        identity = self.enterContext(patch.object(workstation, "account", return_value="test@example.invalid"))
        with self.assertRaises(ValueError):
            publisher.run(args)
        identity.assert_not_called()
        local = self.root / ".boxlite-cpctrl/ultra-profile.sha256"
        local.parent.mkdir(mode=0o700)
        local.write_text(pin + "\n")
        local.chmod(0o644)
        with self.assertRaises(ValueError):
            publisher.run(args)
        identity.assert_not_called()
        local.chmod(0o600)
        with patch.dict(os.environ, CP_MANUAL_PROFILE_SHA256="0"*64), self.assertRaises(ValueError):
            publisher.run(args)
        self.assertFalse(self.output.exists())
        with patch.object(workstation, "account", side_effect=ValueError), self.assertRaises(ValueError):
            publisher.run(args)
        self.assertFalse(self.output.exists())
        with patch.object(subprocess, "check_output", side_effect=subprocess.CalledProcessError(1, "gcloud")):
            with self.assertRaisesRegex(ValueError, "object access"):
                publisher.run(args)
        self.assertFalse(self.output.exists())
        for invalid in ({"size": "0"}, {"size": "131073"}, {"generation": ""}, {"bucket": "other"}):
            with patch.dict(info, invalid), self.assertRaises(ValueError):
                publisher.run(args)
            self.assertEqual(calls[-1][2:4], ["objects", "describe"])
            self.assertFalse(self.output.exists())
        with patch.object(subprocess, "check_output", side_effect=[
            json.dumps(dict(name=f"build-profiles/{pin}.json", **info)).encode(), profile.read_bytes()[:-1]
        ]), self.assertRaisesRegex(ValueError, "incomplete profile"):
            publisher.run(args)
        self.assertFalse(self.output.exists())
        self.assertTrue(publisher.run(args)["profile_verified"])
        self.assertEqual(calls[-1], ["gcloud", "storage", "cat", f"gs://ultra-builds/build-profiles/{pin}.json#42",
                                    f"--range=0-{size - 1}", "--project", "example-ultra",
                                    "--account", "test@example.invalid", "--quiet"])
        self.assertEqual(state.read(self.output / "spec.json")["programs"],
                         state.read(self.output / "pins.json")["programs"])
        self.assertFalse((self.output / "base.raw").exists())

    def test_public_job_has_no_cloud_or_private_inputs(self):
        source = (Path(__file__).resolve().parents[4] / manual.WORKFLOW).read_text()
        job = source.split("\n  manual-inputs:\n")[1].split("\n  native-services:")[0]
        self.assertEqual(" ".join(job.split("if: >-")[1].split("name:")[0].split()),
                         "github.repository == 'boxlite-ai/boxlite' && "
                         "github.ref == 'refs/heads/milion-boxes' && github.event_name == 'push'")
        for token in ("contents: read", "kind: [services, runtime]", "ubuntu-24.04",
                      "make cp-native-linux-test", "make cp-native-runtime", "retention-days: 3"):
            self.assertIn(token, job)
        for token in ("secrets.", "vars.", "self-hosted", "id-token:", "gcloud", "CP_BASE_RAW", "--push"):
            self.assertNotIn(token, job)
        self.assertLess(job.index("make cp-manual-"), job.index("actions/upload-artifact"))
        with patch.dict(os.environ, GITHUB_REPOSITORY="example/fork", GITHUB_SHA=self.sha):
            with self.assertRaises(ValueError):
                manual.pack("runtime")
