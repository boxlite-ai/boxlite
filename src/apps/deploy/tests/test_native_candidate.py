"""Release channel checks run before selecting hosts or issuing mutations."""
from hashlib import sha256
import json
import subprocess
from pathlib import Path
from tempfile import TemporaryDirectory
from unittest import TestCase
from unittest.mock import patch

from release import candidate


class NativeCandidate(TestCase):
    def setUp(self):
        self.folder = Path(self.enterContext(TemporaryDirectory()))
        self.tag = "v1.0.0"
        self.bucket = "ultra-artifacts"
        raw = (candidate.APPS / "autoscaler/tests/fixtures/release-candidate.json").read_bytes()
        self.data = json.loads(raw)
        self.runner = self.data["runner_next"]
        self.runner.update(native_sha256="a" * 64, build_sha256="b" * 64,
                           image_digest="sha256:" + "c" * 64,
                           package_uri=f"gs://{self.bucket}/releases/{self.tag}/runner-next.tar.gz")
        for key in ("system_image", "data_image"):
            self.runner[key]["path"] = f"projects/example-ultra/global/images/ultra-{key.split('_')[0]}"
        self.download = self.enterContext(patch.object(candidate.subprocess, "run", side_effect=self.fetch))

    def fetch(self, command, *, check, timeout, stdout, stderr):
        self.assertEqual(command[:4], ["gcloud", "storage", "cp",
                                       f"gs://{self.bucket}/releases/{self.tag}/release-candidate.json"])
        self.assertTrue(check)
        self.assertEqual((stdout, stderr), (subprocess.DEVNULL, subprocess.DEVNULL))
        Path(command[-1]).write_bytes(json.dumps(self.data).encode())

    def test_private_download_and_checksum(self):
        checksum = sha256(json.dumps(self.data).encode()).hexdigest()
        args = dict(environment="ultra", bucket=self.bucket)
        path, result = candidate.download(self.tag, checksum, self.folder, **args)
        self.assertEqual(result, self.data)
        path.write_bytes(path.read_bytes() + b" ")
        with self.assertRaisesRegex(ValueError, "replaced"):
            candidate.download(self.tag, checksum, self.folder, **args)
        self.download.assert_called_once()

    def test_private_error_redacts_resource_paths(self):
        self.download.side_effect = subprocess.CalledProcessError(1, ["gcloud", self.bucket])
        with self.assertRaisesRegex(RuntimeError, "^private candidate download failed$"):
            candidate.download(self.tag, "0" * 64, self.folder, environment="ultra", bucket=self.bucket)

    def test_incomplete_invalid_or_crossed_pins(self):
        for key in ("native_sha256", "build_sha256", "image_digest"):
            for replacement in (None, "invalid", "1" * 63):
                with self.subTest(key=key), self.assertRaises(ValueError):
                    candidate.check_native(dict(self.runner, **{key: replacement}), False)
            with self.assertRaises(ValueError):
                candidate.check_native({k: v for k, v in self.runner.items() if k != key}, False)
        with self.assertRaises(ValueError):
            candidate.check_native(self.runner, True)
        for scope in ("", "example-other", "ultra-mock-test"):
            with self.assertRaises(ValueError):
                candidate.download(self.tag, "0" * 64, self.folder, environment="ultra", bucket=scope)
        self.download.assert_not_called()
