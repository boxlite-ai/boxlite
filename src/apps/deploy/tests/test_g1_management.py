"""Verify the exact Linux payload and standalone launch without contacting a provider."""
import json
import hashlib
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tarfile
import tempfile
import textwrap
from unittest import TestCase
from unittest.mock import patch

from ci import candidate, management, ops_bundle
from management import install as installer
from release import candidate as release
from test_native_image import executable

ROOT = Path(__file__).resolve().parents[4]
source = management.source


class Management(TestCase):
    def setUp(self):
        self.dir = Path(self.enterContext(tempfile.TemporaryDirectory())).resolve()
        self.output = self.dir / ops_bundle.OUTPUT
        self.binary = self.dir / "cp-scaler"
        self.binary.write_bytes(executable(b"cp-scaler"))
        self.sha = subprocess.check_output(["git", "rev-parse", "HEAD"], text=True).strip()
        self.enterContext(patch.dict(os.environ, CP_MSTAGE_JSON="private-setting"))
        self.enterContext(patch.object(management.platform, "system", return_value="Linux"))
        self.enterContext(patch.object(management.platform, "machine", return_value="x86_64"))
        self.enterContext(patch.object(ops_bundle.metadata, "version", return_value="1.2.3"))
        self.scan = self.enterContext(patch.object(management.privacy, "artifact"))
        self.source = self.enterContext(patch.object(management, "source", return_value={
            "infra_tree": "a" * 40, "infra_sha256": "b" * 64}))

    def build(self):
        return management.build(ROOT, self.output, self.binary, self.sha)

    def test_upgrade_checks_idle_host_and_rolls_back_both_links_on_failure(self):
        from release import managed_network
        import uuid
        generation = str(uuid.uuid4())
        proof = managed_network.receipt(generation, {"a": 1}, "123")
        directory = self.dir / "ultra"
        directory.mkdir()
        record = dict(environment="ultra", id=generation, project="example-ultra", region="us-east5",
                      network={"a": 1}, bucket="ultra-private", phase="ready", handoff=proof,
                      owner="management-" + hashlib.sha256(b"123").hexdigest())
        path = directory / "environment.json"
        path.write_text(json.dumps(record))
        launch, pack = self.dir / "cpctrl", self.dir / "cp-pack-job"
        with patch.multiple(installer, STATE=self.dir, LAUNCH=launch, PACK=pack):
            args = generation, "123", "example-ultra", "ultra-private"
            installer.attached(*args)
            for index in range(4):
                wrong = list(args)
                wrong[index] += "1"
                with self.assertRaises(ValueError):
                    installer.attached(*wrong)
            (directory / "active.json").touch()
            with self.assertRaises(ValueError):
                installer.attached(*args)
            old, new = self.dir / "old", self.dir / "new"
            installer.activate(old, True)
            pack.with_suffix(".next").touch()
            with self.assertRaises(FileExistsError):
                installer.activate(new, True)
            self.assertEqual(launch.readlink(), old / "cpctrl")
            self.assertEqual(pack.readlink(), old / "cpctrl")
            self.assertEqual(json.loads(path.read_bytes()), record)

    def install(self):
        pin = self.build()
        self.assertEqual(self.scan.call_count, 4)
        self.assertEqual({p.name for p in self.output.iterdir()},
                         {"cpctrl.tar.gz", "cp-scaler", "management.json", "management.sha256"})
        self.assertEqual(pin, (self.output / "management.sha256").read_text().strip())
        self.assertEqual(pin, release.digest(self.output / "management.json"))
        descriptor = json.loads((self.output / "management.json").read_bytes())
        self.assertEqual(descriptor["commit"], self.sha)
        self.assertEqual(descriptor["tag"], "ops-" + self.sha)
        self.assertEqual(descriptor["platform"], "linux-x86_64")
        self.assertEqual(descriptor["files"], {name: release.digest(self.output / name)
                                               for name in ("cp-scaler", "cpctrl.tar.gz")})
        os.environ["CP_OPS_SHA256"] = descriptor["files"][ops_bundle.ARCHIVE]
        with tarfile.open(self.output / ops_bundle.ARCHIVE) as archive:
            for name in ("ops.json", "cpctrl"):
                (self.output / name).write_bytes(archive.extractfile(name).read())
        (self.output / "cp-scaler").chmod(0o755)
        return pin

    def test_standalone_archive_uses_verified_sources_without_git(self):
        pin = self.install()
        with patch.object(subprocess, "check_output", side_effect=AssertionError("no git on VM")):
            files, manifest = ops_bundle.managed(self.output, pin)
        self.assertEqual(manifest["commit"], self.sha)
        self.assertEqual(os.environ["CP_INFRA_TREE"], "a" * 40)
        self.assertEqual(os.environ["CP_INFRA_SHA256"], "b" * 64)
        self.assertEqual(os.environ["CP_LOCAL_SCALER_HASH"], release.digest(self.binary))
        self.assertEqual(shutil.which("cp-scaler"), str(self.output / "cp-scaler"))
        self.assertIn("src/apps/deploy/cpctrl/__main__.py", files)
        self.assertNotIn(b"private-setting", b"".join(files.values()))

    def test_forged_archive_member_and_substituted_manifest_are_rejected(self):
        pin = self.install()
        with self.assertRaises(ValueError):
            ops_bundle.managed(self.output, "f" * 64)
        descriptor = self.output / "management.json"
        original = json.loads(descriptor.read_bytes())
        for field in ("commit", "python", "infra_tree", "infra_sha256", "platform"):
            with self.subTest(field=field), self.assertRaises(ValueError):
                descriptor.write_text(json.dumps(dict(original, **{field: "wrong"})))
                ops_bundle.managed(self.output, release.digest(descriptor))
        bad = ops_bundle.archive({"../escape": b"no"})
        (self.output / ops_bundle.ARCHIVE).write_bytes(bad)
        original["files"][ops_bundle.ARCHIVE] = os.environ["CP_OPS_SHA256"] = ops_bundle.sha256(bad)
        descriptor.write_text(json.dumps(original))
        with self.assertRaisesRegex(ValueError, "invalid management archive"):
            ops_bundle.managed(self.output, release.digest(descriptor))
        self.assertFalse((self.output.parent / "escape").exists())

    def test_rejects_replacements_and_dependency_drift(self):
        pin = self.install()
        for name in ("cpctrl", "ops.json", "cp-scaler", "cpctrl.tar.gz", "management.json"):
            path = self.output / name
            original = path.read_bytes()
            with self.subTest(name=name), self.assertRaises(ValueError):
                path.write_bytes(original + b"!")
                ops_bundle.managed(self.output, pin)
            path.write_bytes(original)
        with patch.object(ops_bundle.metadata, "version", return_value="9.9.9"), self.assertRaises(ValueError):
            ops_bundle.managed(self.output, pin)
        (self.output / "cp-scaler").chmod(0o644)
        with self.assertRaises(ValueError):
            ops_bundle.managed(self.output, pin)

    def test_smoke_real_entrypoint_without_checkout_or_compiler(self):
        pin = self.build()
        root = self.dir / "trusted"
        deps, pins = installer.stage(root, self.output, pin, self.sha)
        self.assertEqual(set(deps), {"pulumi", "pulumi-random", "pulumi-gcp", "pulumi-kubernetes"})
        self.assertEqual(pins["CP_MANAGEMENT_SHA256"], pin)
        # The test process emulates the builder's CPU and package inventory.
        # Run the real isolated Python entry point and cpctrl argparse path.
        env = dict(PATH="", **pins)
        code = """import platform, importlib.metadata, runpy, sys
platform.system = lambda: 'Linux'
platform.machine = lambda: 'x86_64'
importlib.metadata.version = lambda name: '1.2.3'
sys.argv = ['ops_bundle.py','run','--help']
runpy.run_path('src/apps/ci/ops_bundle.py', run_name='__main__')
"""
        result = subprocess.run([sys.executable, "-IB", "-c", code], cwd=root, env=env,
                                capture_output=True, text=True, timeout=20)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("usage:", result.stdout)

    def test_never_emits_a_partial_or_unchecked_payload(self):
        self.scan.side_effect = ValueError("private data")
        with self.assertRaisesRegex(ValueError, "private data"):
            self.build()
        self.assertFalse(self.output.exists())
        self.binary.write_bytes(b"not Linux")
        with self.assertRaisesRegex(ValueError, "ELF"):
            self.build()
        self.assertFalse(self.output.exists())

    def test_stale_or_untracked_checkout_rejected(self):
        with self.assertRaises(ValueError):
            management.build(ROOT, self.output, self.binary, "0" * 40)
        with patch.object(management.privacy, "git", side_effect=[self.sha.encode(), b"", b"tracked\0"]), \
                self.assertRaisesRegex(ValueError, "untracked"):
            source(self.sha, {"untracked": b"ignored"})


class BuildScope(TestCase):
    def test_ultra_write_targets_validated_before_cloud_operations(self):
        project = "example-ultra"
        spec = dict(registry=f"test-docker.pkg.dev/{project}/ultra-builds", bucket="ultra-release",
                    image_project=project, data_image=dict(path=f"projects/{project}/global/images/ultra-data"))
        with patch.dict(os.environ, CP_ULTRA_RELEASE_BUCKET=spec["bucket"]), \
                patch.object(release, "ULTRA_PROJECT", project), patch.object(candidate.native_image, "manifest"):
            candidate.ultra_native(spec)
            for invalid in (dict(bucket="ultra-other"), dict(image_project="example-other"),
                            dict(registry=spec["registry"].replace("ultra-builds", "ultra-mock-builds")),
                            dict(registry=spec["registry"].replace(project, "example-other")),
                            dict(data_image=dict(path=spec["data_image"]["path"].replace("ultra-data", "dev-data")))):
                with self.subTest(invalid=invalid), self.assertRaises(ValueError):
                    candidate.ultra_native({**spec, **invalid})

    def test_dispatch_rejects_mixed_build_channels_and_missing_identity(self):
        workflow = (ROOT / ".github/workflows/cp-build.yml").read_text()
        script = textwrap.dedent(workflow.split("run: |\n", 1)[1].split("      - uses:", 1)[0])
        identity = "ultra-build@example-ultra.iam.gserviceaccount.com"
        env = dict(CP_ULTRA_PROJECT="example-ultra", NATIVE_BASE="sample", NATIVE_RUNTIME="test", IDENTITY=identity,
                   NATIVE="true", MOCK="false", NATIVE_WIF="test", NATIVE_SPEC="spec", NATIVE_BUCKET="bucket")
        for options in ({}, {"MOCK": "true"}, {"NATIVE_WIF": ""}, {"IDENTITY": ""}, {"IDENTITY": "other"},
                        {"NATIVE_BASE": ""}, {"NATIVE_RUNTIME": ""}, {"CP_ULTRA_PROJECT": "UNSET"}):
            with self.subTest(options=options):
                result = subprocess.run(["bash", "-c", script], env={**env, **options}, capture_output=True)
                self.assertEqual(result.returncode == 0, not options)

    def test_management_job_is_read_only_and_does_not_receive_credentials(self):
        source = (ROOT / ".github/workflows/control-plane.yml").read_text()
        job = source.split("\n  management:\n")[1].split("\n  build-candidate:")[0]
        self.assertIn("needs: privacy", job)
        self.assertIn("actions: read", job)
        self.assertLess(job.index("make cp-manual-reuse-management"), job.index("make cp-management-bundle"))
        admission = source.split("\n  build-candidate:")[1]
        self.assertIn("needs: [check, management]", admission)
        self.assertIn("needs.check.result == 'success'", admission)
        self.assertIn("github.ref == 'refs/heads/milion-boxes' && needs.management.result == 'success'", admission)
        from ci import ultra_tag
        self.assertEqual(ultra_tag.CHECKS, {"check", "native-services", "native-runtime", "management"})
        self.assertIn("contents: read", job)
        self.assertIn("github.ref == 'refs/heads/milion-boxes'", job)
        self.assertLess(job.index("make cp-management-bundle"), job.index("upload-artifact"))
        for denied in ("secrets.", "vars.", "id-token:", "google-github-actions/auth", "self-hosted"):
            self.assertNotIn(denied, job)
