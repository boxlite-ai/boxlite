"""Provider-free controls for the Linux release checks."""
import json
from pathlib import Path
from tempfile import TemporaryDirectory
from types import SimpleNamespace
from unittest import TestCase
from unittest.mock import patch

from ci import native_release
from release import candidate, images, native_image
from test_native_image import executable


class NativeReleaseChecks(TestCase):
    def setUp(self):
        self.root = Path(self.enterContext(TemporaryDirectory()))

    def test_refuse_wrong_disk_geometry_label_and_state_before_upload(self):
        disk = self.root / "disk.raw"
        with disk.open("xb") as stream:
            stream.truncate(images.DATA_SIZE)
        info = """Filesystem volume name:   boxlite-data
Filesystem state:         clean
Filesystem features:      has_journal extent
Block count:              2621440
Block size:               4096
"""
        with patch.object(images, "execute") as command:
            for before, after in [("boxlite-data", "other"), ("clean", "not clean"),
                                  ("extent", "other"), ("2621440", "1024")]:
                command.return_value = SimpleNamespace(stdout=info.replace(before, after))
                with self.subTest(field=before), self.assertRaises(ValueError):
                    images.verify_data_disk(disk)
            command.return_value = SimpleNamespace(stdout=info)
            images.verify_data_disk(disk)
            self.assertEqual(command.call_args.args, ("e2fsck", "-fn", disk))
            with self.assertRaises(FileExistsError):
                images.prepare_data_disk(disk)

    def test_runtime_inventory_includes_exact_files_and_fails_closed(self):
        guest = self.root / "x86_64-unknown-linux-musl/release"
        kernel = self.root / "vmm/boot/x86_64/vmlinux"
        for source in (self.root / "release/boxlite-shim", guest / "boxlite-guest",
                       guest / "mke2fs", guest / "resize2fs", kernel):
            source.parent.mkdir(parents=True, exist_ok=True)
            source.write_bytes(executable(source.name.encode()))
        stage = self.root / "staging"
        stage.mkdir()
        out = self.root / "cp-native-runtime"
        kernel.write_bytes(b"compressed")
        with self.assertRaisesRegex(ValueError, "ELF"):
            native_release.runtime(stage, self.root)
        self.assertFalse(out.exists())
        kernel.write_bytes(executable(b"kernel"))
        native_release.runtime(stage, self.root)
        manifest = json.loads((out / "runtime.json").read_text())
        self.assertRegex(manifest["commit"], r"^[0-9a-f]{40}$")
        self.assertEqual(manifest["files"], {k: candidate.digest(out / Path(v).name)
                                             for k, v in native_image.INPUTS.items()})
        self.assertEqual(len(manifest["files"]), 5)

    def test_api_image_checks_the_release_binary_without_network_or_credentials(self):
        binary = self.root / "cp-api"
        binary.write_bytes(executable(b"native-api"))
        with patch.object(native_release.subprocess, "run") as run:
            run.return_value = SimpleNamespace(returncode=1, stderr=b"CP_ENV required")
            native_release.service_image(self.root, binary, "api")
        self.assertEqual((self.root / "api" / "program").read_bytes(), binary.read_bytes())
        build, start, uid, remove = [call.args[0] for call in run.call_args_list]
        self.assertIn("COMPONENT=api", build)
        self.assertNotIn("--push", build)
        for command in (start, uid):
            self.assertIn("--network=none", command)
            self.assertIn("--read-only", command)
        self.assertEqual(remove[-1], start[-1])

    def test_hosted_checks_cannot_publish_or_request_cloud_credentials(self):
        workflow = (candidate.APPS.parents[1] / ".github/workflows/control-plane.yml").read_text()
        build = workflow.split("\n  manual-inputs:\n")[1].split("\n\n")[0]
        for job, target in (("native-services", "cp-native-linux-test"), ("native-runtime", "cp-native-runtime")):
            text = workflow.split(f"\n  {job}:\n")[1].split("\n\n")[0]
            self.assertIn("contents: read", text)
            self.assertIn("refs/heads/milion-boxes", text)
            self.assertIn("needs: manual-inputs", text)
            self.assertIn("actions: read", text)
            self.assertIn("make cp-manual-verify-" + job.removeprefix("native-"), text)
            self.assertIn("make " + target, build)
            self.assertEqual(workflow.count("make " + target), 1)
            for forbidden in ("secrets.", "id-token:", "upload-artifact", "self-hosted", "--push"):
                self.assertNotIn(forbidden, text)
