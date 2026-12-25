"""Offline management-host packaging and workflow dispatch contracts."""
import os
from pathlib import Path
import subprocess
import tarfile
import tempfile
import textwrap
from unittest import TestCase
from unittest.mock import patch
import uuid

from ci import ops_bundle as bundle
from ci.candidate import affected

ROOT = Path(__file__).resolve().parents[4]


class Bundle(TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.output = Path(tmp.name)
        self.files, self.manifest = bundle.snapshot(ROOT)
        self.pin = bundle.build(self.output, self.files).split()[0]

    def test_reproducible_bundle_includes_versioned_inputs_without_secrets(self):
        with patch.dict(os.environ, CP_MSTAGE_JSON="sensitive-config", CP_SCALER_TOKEN="private-value"):
            files, _ = bundle.snapshot(ROOT)
        self.assertEqual(bundle.sha256(bundle.archive(dict(reversed(list(files.items()))))), self.pin)
        bundle.verify(self.output, files, self.pin)
        with tarfile.open(self.output / bundle.ARCHIVE) as tar:
            self.assertEqual(set(tar.getnames()), set(files))
            for item in tar:
                self.assertEqual(item.mtime, 0)
                self.assertEqual(tar.extractfile(item).read(), files[item.name])
        self.assertIn("pulumi-gcp", self.manifest["dependencies"])
        self.assertRegex(self.manifest["commit"], "^[0-9a-f]{40}$")
        for part in ("deploy/cpctrl/__main__.py", "deploy/release/engine.py", "deploy/kubernetes/manifests.py",
                     "deploy/envoy/config.json", "migrations/0001_control_plane.sql", "infra/gke/Pulumi.ultra.yaml"):
            self.assertIn("src/apps/" + part, self.manifest["files"])
        self.assertFalse(any(".mstage" in name or "/tests/" in name for name in files))
        self.assertEqual(affected(["src/apps/ci/ops_bundle.py", "src/apps/deploy/cpctrl/cli.py"]), set())

    def test_rejects_unpinned_digest_modified_sources_and_substituted_archive(self):
        for pin in ("", "a" * 64):
            with self.assertRaises(ValueError):
                bundle.verify(self.output, self.files, pin)
        for name in ("ops.json", "src/apps/deploy/envoy/config.json", "src/apps/deploy/release/engine.py"):
            with self.assertRaises(ValueError):
                bundle.verify(self.output, {**self.files, name: b"changed"}, self.pin)
        (self.output / bundle.ARCHIVE).write_bytes(b"replacement")
        with self.assertRaises(ValueError):
            bundle.verify(self.output, self.files, self.pin)

    def test_installed_command_checks_pin_before_loading_code(self):
        # Run the actual launcher from an isolated checkout. A forged import
        # path must not win over the verified Python entry point.
        for name, data in self.files.items():
            path = self.output / name
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_bytes(data)
        git = self.output / "git"
        git.write_text(f"#!/bin/sh\necho {self.manifest['commit']}\n")
        git.chmod(0o755)
        env = dict(PATH=f"{self.output}:{os.environ['PATH']}", PYTHONPATH=str(self.output))
        (self.output / "cpctrl.py").write_text("raise RuntimeError('untrusted')\n")
        command = self.output / bundle.OUTPUT / "cpctrl"
        bundle.build(command.parent, self.files)
        for pin, expected in (("", 1), (self.pin, 0)):
            result = subprocess.run([command, "--help"], cwd=self.output, text=True,
                                    env=dict(env, CP_OPS_SHA256=pin), capture_output=True)
            self.assertEqual(result.returncode, expected, result.stderr)
            self.assertIn("usage:" if expected == 0 else "untrusted ops bundle", result.stdout + result.stderr)


class Workflow(TestCase):
    def invoke(self, workflow, component, action, *, reference="", reason="", failed=False):
        source = (ROOT / f".github/workflows/cp-{workflow}.yml").read_text()
        self.assertLess(source.index("make cp-ops-bundle cp-ops-verify"), source.index("google-github-actions/auth"))
        script = textwrap.dedent(source.rsplit("run: |\n", 1)[1])
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            (root / "apps/infra").mkdir(parents=True)
            capture = root / "target/cp-ops/cpctrl"
            capture.parent.mkdir(parents=True)
            capture.write_text('#!/bin/bash\nset -e\n'
                               'if [[ "$CP_OPS_ROLE" == ops ]]; then test "$CP_SCALER_TOKEN" = ops-only; fi\n'
                               'printf "%s\\n" "$CP_OPS_ROLE" "$@"\n')
            capture.chmod(0o755)
            git = root / "git"
            git.write_text("#!/bin/sh\necho 12345\n")
            git.chmod(0o755)
            env = dict(PATH=f"{tmp}:{os.environ['PATH']}", CP_ENVIRONMENT="ultra", CP_REGION="us-east5",
                       CP_MSTAGE_JSON="{}", REQUEST_ID=str(uuid.uuid4()), RELEASE_ID=str(uuid.uuid4()),
                       COMPONENT=component, ACTION=action, PLAN_REF=reference, REASON=reason,
                       CP_SCALER_OPS_TOKEN="ops-only", TAG="", HASH="", OPTIONS='{"text":"$(touch unexpected)"}')
            result = subprocess.run(["bash", "-c", script], cwd=root, env=env, text=True, capture_output=True)
            self.assertFalse((root / "unexpected").exists())
            self.assertFalse((root / "apps/infra/.mstage.config.json").exists())
            self.assertEqual(result.returncode != 0, failed, result.stderr)
            if failed:
                self.assertEqual(result.stdout, "")
                return
            role, *args = result.stdout.splitlines()
            self.assertEqual(args[:6], ["--env", "ultra", "--region", "us-east5", "--output", "json"])
            for arg in ("request_id", "release_id", "options"):
                self.assertEqual(args[args.index("--" + arg.replace("_", "-")) + 1], env[arg.upper()])
            return role, args[6:]

    def test_ultra_dispatch_plans_first_and_checks_approved_identity(self):
        plan_id, digest = str(uuid.uuid4()), "a" * 64
        reference, reason = plan_id + ":" + digest, "failure recovery"
        for workflow, component, action, role in (
            ("infra", "gke", "resize", "infra"), ("deploy", "runner", "reserve", "ops"),
            ("deploy", "api", "scale", "release"), ("deploy", "runner", "recover", "recovery"),
            ("infra", "valkey", "simulate-maintenance", "recovery"),
        ):
            actual, args = self.invoke(workflow, component, action)
            self.assertEqual((actual, args[:3]), (role, ["plan", component, action]))
            for phase, ref in (("apply", reference), ("resume", "resume:" + reference)):
                actual, args = self.invoke(workflow, component, action, reference=ref, reason=reason)
                self.assertEqual(actual, role)
                self.assertEqual(args[:10], [phase, plan_id, "--digest", digest, "--reason", reason,
                                             "--component", component, "--action", action])

    def test_preview_cannot_apply_or_use_a_damaged_reference(self):
        reference = str(uuid.uuid4()) + ":" + "b" * 64
        for workflow, component, action in (("infra", "gke", "apply"), ("deploy", "api", "deploy")):
            _, args = self.invoke(workflow, component, "preview")
            self.assertEqual(args[:3], ["plan", component, action])
            for verb, ref, reason in (("preview", reference, "bad"), (action, reference[:-1], "bad"),
                                      (action, reference, ""), (action, "", "bad")):
                self.invoke(workflow, component, verb, reference=ref, reason=reason, failed=True)
