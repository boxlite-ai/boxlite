"""Exercise the installed command against a private, cross-platform CI fixture."""
import json
import os
from pathlib import Path
import shutil
import subprocess
import tempfile
from unittest import TestCase
from unittest.mock import patch
import zipfile

from ci import install_local, install_operator as installer, manual_inputs, ops_bundle as bundle, ultra_tag

ROOT = Path(__file__).resolve().parents[4]


class MacLauncherPath(TestCase):
    def test_lookup_prefers_builtin_tools_then_absolute_caller_directories(self):
        home = Path(self.enterContext(tempfile.TemporaryDirectory())).resolve()
        sdk = home / "custom SDK"
        sdk.mkdir()
        for name, body in (("cpctrl-test-sdk", "echo found"), ("true", "exit 1")):
            command = sdk / name
            command.write_text(f"#!/bin/sh\n{body}\n")
            command.chmod(0o700)
        binding = home / ".boxlite-cpctrl/operator.json"
        binding.parent.mkdir()
        binding.write_text('{"project":"example-ultra"}')
        loader = b"""
import os, subprocess
def portable(*args):
    return {}, {}, ''
def run(*args):
    print(os.environ['PATH'], flush=True)
    subprocess.run(['true'], check=True)
    subprocess.run(['cpctrl-test-sdk'], check=True)
if __name__ == '__main__':
    run()
"""
        portable = installer._launcher(home, loader, "a"*40, "b"*64)
        local = install_local.launcher(bundle.sha256(binding.read_bytes()), "b"*64, loader, ("", ""), ("", ""))
        for name, script in (("portable", portable), ("local", local.encode())):
            with self.subTest(launcher=name):
                launcher = home / name
                launcher.write_bytes(script)
                launcher.chmod(0o700)
                result = subprocess.run([launcher], capture_output=True, text=True,
                                        env=dict(HOME=str(home), PATH=f":.:relative:{sdk}:/extra:"))
                self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
                path, output = result.stdout.splitlines()
                self.assertEqual(output, "found")
                self.assertEqual(path.split(os.pathsep)[-2:], [str(sdk), "/extra"])
                self.assertTrue(all(os.path.isabs(p) for p in path.split(os.pathsep)))


class OperatorInstall(TestCase):
    def setUp(self):
        self.home = Path(self.enterContext(tempfile.TemporaryDirectory())).resolve()
        self.command = self.home / ".local/bin/cpctrl"
        self.enterContext(patch.dict(os.environ, HOME=str(self.home)))
        self.files, manifest = bundle.snapshot(ROOT)
        self.commit = manifest["commit"]
        manifest.update(python="3.12.3", dependencies={k: "linux-test" for k in manifest["dependencies"]})
        self.files["ops.json"] = json.dumps(manifest).encode()
        self.make_ci()
        self.enterContext(patch.object(installer, "_checkout", self.checkout))
        self.enterContext(patch.object(ultra_tag, "evidence", return_value=(3, 1, [dict(
            name="management", head_sha=self.commit, run_id=3, status="completed", conclusion="success")])))
        self.enterContext(patch.object(manual_inputs, "artifacts_for", side_effect=lambda run: [self.item]))
        self.enterContext(patch.object(manual_inputs, "retrieve",
                                       side_effect=lambda _, path: shutil.copyfile(self.archive, path)))
        self.recheck = self.enterContext(patch.object(manual_inputs, "recheck"))

    def make_ci(self):
        files = {bundle.ARCHIVE: bundle.archive(self.files), "cp-scaler": b"Linux-only test fixture"}
        descriptor = dict(format=1, platform="linux-x86_64", commit=self.commit, tag="ops-" + self.commit,
                          python="3.12.3", files={k: bundle.sha256(v) for k, v in files.items()})
        files["management.json"] = json.dumps(descriptor).encode()
        self.pin = bundle.sha256(files["management.json"])
        files["management.sha256"] = (self.pin + "\n").encode()
        self.archive = self.home / "ci.zip"
        with zipfile.ZipFile(self.archive, "w") as package:
            for name, data in files.items():
                package.writestr(name, data)
        self.item = dict(name=f"cp-management-{self.commit}-1", expired=False,
                         workflow_run=dict(id=3, head_sha=self.commit),
                         size_in_bytes=self.archive.stat().st_size, digest="sha256:" + bundle.sha256(self.archive.read_bytes()))

    def checkout(self, root, commit):
        self.assertEqual(commit, self.commit)
        # The fixture must include the caller's uncommitted sources for local tests.
        subprocess.run(["git", "init", "-q", root], check=True)
        (root / ".git/HEAD").write_text(commit + "\n")
        for name in self.files:
            if name.startswith("src/"):
                (root / name).parent.mkdir(exist_ok=True, parents=True)
                shutil.copyfile(ROOT / name, root / name)

    def launch(self, *args):
        return subprocess.run([str(self.command), *(args or ["--help"])], capture_output=True, text=True,
                              env=dict(HOME=str(self.home), PYTHONPATH=str(self.home)))

    def test_portable_launch_cross_platform_reuse_and_tamper_rejection(self):
        installer.install(self.home, self.commit, self.pin)
        installer.install(self.home, self.commit, self.pin)
        self.recheck.assert_called_once_with(self.commit, 3, 1)
        self.assertEqual(self.command.stat().st_mode & 0o777, 0o700)
        self.assertIn("usage:", self.launch().stdout)
        root = self.home / ".boxlite-cpctrl/tools" / self.pin
        self.assertFalse((root / bundle.OUTPUT / "cp-scaler").exists())
        (root / "src/apps/ci/ops_bundle.py").write_text("print('unexpected loader')")
        result = self.launch()
        self.assertNotEqual(result.returncode, 0)
        self.assertNotIn("unexpected loader", result.stdout + result.stderr)

    def test_new_mac_creates_personal_material_without_authenticating_or_disclosing_it(self):
        installer.install(self.home, self.commit, self.pin)
        result = self.launch("--output", "json", "sdk", "key", "create")
        self.assertEqual(result.returncode, 0, result.stderr)
        value = json.loads(result.stdout)
        self.assertTrue(value["local_only"])
        self.assertEqual(value["status"], "VERIFIED")
        personal = self.home / ".boxlite-cpctrl/sdk-keys/default.key"
        raw = personal.read_bytes().strip()
        self.assertEqual(value["sha256"], bundle.sha256(raw))
        self.assertNotIn(raw.decode(), result.stdout + result.stderr)

    def test_modified_archive_or_wrong_pin_fails_before_publication(self):
        with self.assertRaises(ValueError):
            installer.install(self.home, self.commit, "a"*64)
        self.archive.write_bytes(b"tampered")
        with self.assertRaises(ValueError):
            installer.install(self.home, self.commit, self.pin)
        self.assertFalse(self.command.exists())

    def test_failed_update_preserves_working_launcher(self):
        installer.install(self.home, self.commit, self.pin)
        previous = self.command.read_bytes()
        self.files["src/apps/deploy/cpctrl/cli.py"] = b"unexpected contents"
        self.make_ci()
        with self.assertRaisesRegex(ValueError, "approved source"):
            installer.install(self.home, self.commit, self.pin)
        self.assertEqual(self.command.read_bytes(), previous)
        self.assertEqual(self.launch().returncode, 0)

    def test_command_collision_and_stale_workflow_preserve_local_state(self):
        self.command.parent.mkdir(parents=True)
        self.command.write_bytes(b"existing")
        with self.assertRaisesRegex(ValueError, "another"):
            installer.install(self.home, self.commit, self.pin)
        self.assertEqual(self.command.read_bytes(), b"existing")
        self.command.unlink()
        self.recheck.side_effect = ValueError("changed attempt")
        with self.assertRaisesRegex(ValueError, "changed attempt"):
            installer.install(self.home, self.commit, self.pin)
        self.assertFalse(self.command.exists())

    def test_migration_is_opt_in_and_never_overwrites_another_launcher(self):
        old = f"#!/usr/bin/python3\n{installer.LEGACY_MARKER}\n".encode()
        self.command.parent.mkdir(parents=True)
        self.command.write_bytes(old)
        self.command.chmod(0o700)
        backup = self.command.with_name("cpctrl-legacy")
        self.enterContext(patch.dict(os.environ, CP_KEEP_LEGACY="0"))
        with self.assertRaisesRegex(ValueError, "CP_KEEP_LEGACY"):
            installer.install(self.home, self.commit, self.pin)
        self.assertFalse(backup.exists())
        os.environ["CP_KEEP_LEGACY"] = "1"
        backup.write_bytes(b"owned by another tool")
        with self.assertRaisesRegex(ValueError, "existing cpctrl-legacy"):
            installer.install(self.home, self.commit, self.pin)
        self.assertEqual(backup.read_bytes(), b"owned by another tool")
        backup.unlink()
        installer.install(self.home, self.commit, self.pin)
        self.assertEqual(backup.read_bytes(), old)
        self.assertFalse(backup.samefile(self.command))
        self.assertEqual(self.launch().returncode, 0)
