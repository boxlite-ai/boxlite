"""Run the exact rendered startup code against local package and metadata fixtures."""
import io
import json
from pathlib import Path
from tempfile import TemporaryDirectory
from unittest import TestCase
from unittest.mock import Mock

from infra import rehearsal
from release import images
from test_ultra import BUCKET, PROJECT


class FirstBoot(TestCase):
    def setUp(self):
        self.work = Path(self.enterContext(TemporaryDirectory()))
        (self.work / "etc/systemd/system").mkdir(parents=True)
        script = rehearsal.first_boot(PROJECT, BUCKET)
        self.ns = {"__name__": "test_guest"}
        exec(compile(script, "ultra-first-boot", "exec"), self.ns)
        self.ns["Path"] = lambda path: self.work / path.lstrip("/")
        self.ns["subprocess"] = Mock()
        self.ns["os"] = Mock(wraps=__import__("os"))
        self.ns["os"].umask = Mock()
        self.binary = self.work / "mock"
        self.binary.write_bytes(b"mock-v1")
        archive = self.work / "runner-next.tar.gz"
        images.package(self.binary, archive)
        self.payload = archive.read_bytes()
        self.values = {
            "project/project-id": PROJECT,
            "instance/name": "ultra-next-test-0001",
            "instance/service-accounts/default/email": "ultra-runner@" + PROJECT + ".iam.gserviceaccount.com",
            "instance/service-accounts/default/token": json.dumps({"access_token": "ephemeral"}),
            "instance/attributes/boxlite-mock-tag": "mock-v1",
            "instance/attributes/boxlite-mock-archive": images.digest(archive),
            "instance/attributes/boxlite-mock-binary": images.verify(archive, self.binary),
        }
        self.ns["http"] = Mock(open=self.read)

    def read(self, request, **kwargs):
        if request.full_url.startswith("http://metadata.google.internal/computeMetadata/v1/"):
            key = request.full_url.split("/v1/")[1]
            reply = io.BytesIO(self.values[key].encode())
            reply.headers = {"Metadata-Flavor": "Google"}
            return reply
        self.assertEqual(request.full_url,
                         f"https://storage.googleapis.com/{BUCKET}/releases/mock-v1/runner-next.tar.gz")
        self.assertEqual(request.get_header("Authorization"), "Bearer ephemeral")
        return io.BytesIO(self.payload)

    def test_first_start_verifies_package_and_reboot_never_overwrites_upgrade(self):
        self.ns["start"]()
        binary = self.work / "opt/boxlite/bin/runner-next"
        self.assertEqual(binary.read_bytes(), self.binary.read_bytes())
        self.assertEqual(binary.stat().st_mode & 0o777, 0o755)
        self.ns["subprocess"].run.assert_called_with(["systemctl", "enable", "--now", "runner-next.service"],
                                                      check=True)
        binary.write_bytes(b"mock-v2")
        self.ns["start"]()
        self.assertEqual(binary.read_bytes(), b"mock-v2")

    def test_wrong_project_digest_or_archive_is_rejected_before_install(self):
        for key in ("project/project-id", "instance/attributes/boxlite-mock-archive",
                    "instance/attributes/boxlite-mock-binary"):
            original = self.values[key]
            self.values[key] = original[:-1] + ("0" if original[-1] != "0" else "1")
            with self.assertRaises(ValueError):
                self.ns["start"]()
            self.values[key] = original
        self.assertFalse((self.work / "opt").exists())
        self.ns["subprocess"].run.assert_not_called()
