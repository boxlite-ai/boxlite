"""Public Actions binaries cross a pinned boundary before private publication."""
import json
import os
from pathlib import Path
import shutil
from types import SimpleNamespace
from unittest import TestCase
from unittest.mock import patch
import zipfile

from ci import manual_inputs as manual
from cpctrl import publisher
from release import candidate, state
from test_native_preflight import NativeInputs


class ManualInputs(NativeInputs, TestCase):
    def setUp(self):
        super().setUp()
        self.root = self.root.resolve()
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

    def test_public_job_has_no_cloud_or_private_inputs(self):
        source = (Path(__file__).resolve().parents[4] / manual.WORKFLOW).read_text()
        job = source.split("\n  manual-inputs:\n")[1].split("\n  native-services:")[0]
        for token in ("contents: read", "milion-boxes", "[cp-manual]", "ubuntu-24.04",
                      "make cp-native-linux-test", "make cp-native-runtime", "retention-days: 3"):
            self.assertIn(token, job)
        for token in ("secrets.", "vars.", "self-hosted", "id-token:", "gcloud", "CP_BASE_RAW", "--push"):
            self.assertNotIn(token, job)
        self.assertLess(job.index("make cp-manual-"), job.index("actions/upload-artifact"))
        with patch.dict(os.environ, GITHUB_REPOSITORY="example/fork", GITHUB_SHA=self.sha):
            with self.assertRaises(ValueError):
                manual.pack("runtime")
