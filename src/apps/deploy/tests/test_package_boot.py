"""Exercise a package-only host without contacting the metadata service or GCS."""
import io
import json
import os
from pathlib import Path
import tarfile
from tempfile import TemporaryDirectory
from unittest import TestCase
from unittest.mock import patch

from release import images, native_image
import test_native_boot
from test_native_boot import boot, profile
from test_native_image import executable, sha
import test_native_rollout


URI = "gs://ultra-builds/releases/manual-v1.2.3/runner-next.tar.gz"
PREFIX = "instance/attributes/boxlite-native-"
TOKEN = "instance/service-accounts/default/token"
PACKAGE = dict(program_source="package-v1", release_bucket="ultra-builds")


class PackageBoot(TestCase):
    def setUp(self):
        self.root = Path(self.enterContext(TemporaryDirectory()))
        self.bin = self.root / "bin"
        self.bin.mkdir()
        self.exe = self.bin / "runner-next"
        self.receipt = self.bin / "runner-next.identity"
        self.enterContext(patch.multiple(boot, ROOT=self.root, ROOT_UID=os.geteuid(),
                                         BOOT_BINDING=self.root / "binding"))
        self.initial = executable(b"initial")
        self.updated = executable(b"updated")
        self.info = dict(environment="ultra", runner_id="test", image_digest="sha256:" + "e"*64)
        self.attrs = {PREFIX + "package-uri": URI, TOKEN: '{"access_token":"boot-secret","token_type":"Bearer"}'}
        self.https = self.enterContext(patch.object(boot.http.client, "HTTPSConnection"))
        self.archive(self.initial)

    def archive(self, program):
        binary = self.root / "program"
        binary.write_bytes(program)
        archive = self.root / "program.tar.gz"
        archive.unlink(missing_ok=True)
        images.package(binary, archive)
        self.attrs[PREFIX + "binary-digest"] = "sha256:" + sha(program)
        self.payload(archive.read_bytes())

    def payload(self, raw):
        self.raw = raw
        self.attrs[PREFIX + "package-sha256"] = sha(raw)
        self.response = io.BytesIO(raw)
        self.response.status = 200
        self.https.return_value.getresponse.return_value = self.response

    def start(self):
        boot.ensure_program(PACKAGE, self.info, self.attrs.__getitem__)

    def test_descriptor_requires_both_authenticated_fields_or_neither(self):
        files = {name: sha(name.encode()) for name in native_image.INPUTS}
        spec = dict(native=dict(files, profile=profile()), runtime="v1", base_raw_sha256="d"*64)
        raw = native_image.manifest(spec)
        for extra in (dict(program_source="package-v1"), dict(release_bucket="ultra-builds"),
                      dict(PACKAGE, program_source="other"), dict(PACKAGE, release_bucket="ultra-mock-release"),
                      dict(PACKAGE, release_bucket="bad/host")):
            with self.subTest(extra=extra), self.assertRaises(ValueError):
                (self.root / "native.json").write_text(json.dumps(dict(json.loads(raw), **extra)))
                boot.verify_runtime()
        raw = native_image.manifest(dict(spec, program_source="package-v1", bucket="ultra-builds"))
        (self.root / "native.json").write_bytes(raw)
        targets = {dest: name.encode() for name, dest in native_image.INPUTS.items()}
        targets.update({dest: src.read_bytes() for dest, src in native_image.SCRIPTS.items()})
        for dest, body in targets.items():
            path = self.root / dest[1:]
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_bytes(body)
            path.chmod(0o755)
        with patch.object(boot, "Path", side_effect=lambda p: self.root / p[1:]):
            self.assertEqual(boot.verify_runtime(sha(raw)), profile() | PACKAGE)

    def test_configure_fetches_once_before_first_binding_and_keeps_image_pin(self):
        host = test_native_boot.NativeBoot()
        self.addCleanup(host.doCleanups)
        host.setUp()
        host.launch_mocks()
        host.verify.return_value = profile() | PACKAGE
        (host.work / "bin").mkdir()
        host.attrs.update(self.attrs)
        install = boot.ensure_program

        def program(*args):
            install(*args)
            host.startup.append("verified")

        with (patch.object(boot, "ensure_program", side_effect=program) as verify,
              patch.object(boot, "ensure_rpc_cert", wraps=boot.ensure_rpc_cert) as cert):
            with patch.dict(host.attrs, {PREFIX + "binary-digest": "bad"}), self.assertRaises(ValueError):
                boot.configure(host.attrs.__getitem__)
            verify.assert_called_once()
            cert.assert_not_called()
            boot.mount_data.assert_not_called()
            self.assertFalse(boot.BOOT_BINDING.exists())
            self.assertFalse(boot.RUN.exists())
            verify.reset_mock()
            boot.configure(host.attrs.__getitem__)
            verify.assert_called_once()
            cert.assert_called_once()
            boot.mount_data.assert_called_once()
        self.assertEqual([step[0] if isinstance(step, tuple) else step for step in host.startup],
                         ["verified", "installed", "mount"])
        self.assertEqual((host.work / "bin/runner-next").read_bytes(), self.initial)
        config = json.loads((boot.RUN / "runner.json").read_bytes())
        self.assertEqual(config["image_digest"], host.attrs["instance/attributes/boxlite-image-digest"])
        self.assertNotIn("binary_digest", config)
        self.assertNotIn("boot-secret", (boot.RUN / "runner.json").read_text())
        self.https.assert_called_once_with("storage.googleapis.com", timeout=30)
        self.https.return_value.request.assert_called_once_with(
            "GET", "/ultra-builds/releases/manual-v1.2.3/runner-next.tar.gz",
            headers={"Authorization": "Bearer boot-secret"})

    def test_scope_and_pins_rejected_before_token_request(self):
        del self.attrs[TOKEN]
        for bad in ("https://attacker/", URI + "?query", URI + "#fragment", URI.replace("manual-", "mock-"),
                    URI.replace("builds", "other"), URI.replace("manual-v", "../v"),
                    URI.replace("manual-v", "x%2fy"), URI.replace("manual-v", "a..b")):
            with self.subTest(bad=bad), self.assertRaises(ValueError):
                self.attrs[PREFIX + "package-uri"] = bad
                self.start()
        self.attrs[PREFIX + "package-uri"] = URI
        for field in ("package-sha256", "binary-digest"):
            with patch.dict(self.attrs, {PREFIX + field: "bad"}), self.assertRaises(ValueError):
                self.start()
        self.info["environment"] = "prod"
        with self.assertRaises(ValueError):
            self.start()
        self.https.assert_not_called()
        self.assertEqual(list(self.bin.iterdir()), [])

    def test_storage_failure_never_exposes_token_and_retry_is_safe(self):
        for token in ("boot-secret", '{"access_token":"boot-secret\\n","token_type":"Bearer"}'):
            with patch.dict(self.attrs, {TOKEN: token}), self.assertRaises(ConnectionError) as exc:
                self.start()
            self.assertNotIn("boot-secret", str(exc.exception))
        self.https.assert_not_called()
        self.response.status = 302
        with self.assertRaises(ConnectionError):
            self.start()
        self.https.assert_called_once()
        self.payload(self.raw)
        with patch.object(boot, "MAX_PACKAGE", len(self.raw)-1), self.assertRaises(ConnectionError):
            self.start()
        self.assertEqual(list(self.bin.iterdir()), [])
        self.payload(self.raw)
        self.start()
        self.assertEqual(self.exe.read_bytes(), self.initial)

    def test_both_pins_and_executable_format_checked_before_publish(self):
        for name, value in (("package-sha256", "f"*64), ("binary-digest", "sha256:" + "f"*64)):
            self.payload(self.raw)
            with patch.dict(self.attrs, {PREFIX + name: value}), self.assertRaisesRegex(ValueError, "mismatch"):
                self.start()
        self.payload(self.raw)
        with patch.object(boot, "MAX_PROGRAM", len(self.initial)-1), self.assertRaises(ValueError):
            self.start()
        self.archive(b"not an ELF")
        with self.assertRaisesRegex(ValueError, "ELF"):
            self.start()
        self.assertEqual(list(self.bin.iterdir()), [])

    def test_unsafe_or_extra_archive_members_cannot_publish(self):
        for name, kind, count in (("../runner-next", tarfile.REGTYPE, 1), ("runner-next", tarfile.SYMTYPE, 1),
                                  ("runner-next", tarfile.LNKTYPE, 1), ("runner-next", tarfile.REGTYPE, 2)):
            buf = io.BytesIO()
            with tarfile.open(fileobj=buf, mode="w:gz") as archive:
                member = tarfile.TarInfo(name)
                member.type = kind
                member.mode = 0o755
                member.size = len(self.initial)
                for _ in range(count):
                    archive.addfile(member, io.BytesIO(self.initial))
            self.payload(buf.getvalue())
            with self.subTest(name=name, kind=kind, count=count), self.assertRaises(ValueError):
                self.start()
        self.assertEqual(list(self.bin.iterdir()), [])
        self.assertFalse((self.root / "runner-next").exists())

    def test_restart_after_interrupted_publication_never_overwrites_existing_file(self):
        with patch.object(os, "link", side_effect=OSError), self.assertRaises(OSError):
            self.start()
        self.assertFalse(self.exe.exists())
        self.payload(self.raw)
        self.start()
        self.start()
        self.assertEqual(self.https.call_count, 2)
        self.assertEqual(self.exe.stat().st_mode & 0o777, 0o755)
        self.assertEqual(self.receipt.stat().st_mode & 0o777, 0o600)
        self.assertNotIn("boot-secret", self.receipt.read_text())
        self.receipt.write_text(json.dumps(dict(json.loads(self.receipt.read_bytes()), pending="invalid")))
        with self.assertRaisesRegex(ValueError, "invalid installed"):
            self.start()
        self.receipt.unlink()
        with self.assertRaises(FileNotFoundError):
            self.start()
        self.assertEqual(self.https.call_count, 2)

    def test_restart_after_interrupted_upgrade_only_accepts_the_two_verified_files(self):
        self.start()
        boot.BOOT_BINDING.touch()
        staged = self.bin / "staged"
        staged.write_bytes(self.updated)
        staged.chmod(0o755)
        old, new = ("sha256:" + sha(program) for program in (self.initial, self.updated))
        rename = os.replace

        def interrupt(src, dst):
            if dst == self.exe:
                if after:
                    rename(src, dst)
                raise OSError("power loss")
            rename(src, dst)

        for after in (False, True):
            with patch.object(os, "replace", side_effect=interrupt), self.assertRaises(OSError):
                boot.replace_program(old, new, staged)
            self.start()
            self.assertEqual(self.exe.read_bytes(), self.updated if after else self.initial)
            self.assertIsNone(json.loads(self.receipt.read_bytes())["pending"])
        self.start()
        with patch.dict(self.info, runner_id="another"), self.assertRaisesRegex(ValueError, "identity"):
            self.start()
        for wrong in (self.initial, b"foreign"):
            self.exe.write_bytes(wrong)
            with self.assertRaisesRegex(ValueError, "unknown"):
                self.start()
        self.exe.unlink()
        with self.assertRaisesRegex(ValueError, "bound"):
            self.start()
        self.https.assert_called_once()

    def test_osconfig_upgrade_and_confirmed_failure_restore_matching_receipts(self):
        # Reuse the live WAL and fake systemd in the legacy installer suite.
        host = test_native_rollout.NativeInstaller()
        self.addCleanup(host.doCleanups)
        host.setUp()
        self.start()
        for path in (self.exe, self.receipt):
            os.replace(path, host.bin / path.name)
        (host.work / "exe").write_bytes(self.initial)
        descriptor = host.work / "native.json"
        descriptor.write_text(json.dumps(PACKAGE))
        (host.bin / "native_boot.py").write_text(f"""
import json, os, sys
from pathlib import Path
sys.dont_write_bytecode = True
sys.path.insert(0, {str(Path(boot.__file__).parent)!r})
import native_boot as boot
boot.ROOT, boot.ROOT_UID = Path.cwd(), os.geteuid()
boot.verify_runtime = lambda: json.loads(Path("native.json").read_bytes())
boot.download_package = lambda package, read, output: output.write(Path("payload.tar.gz").read_bytes())
boot.main()
""")
        archive = host.work / "payload.tar.gz"
        archive.unlink()
        program = host.work / "updated"
        program.write_bytes(self.updated)
        images.package(program, archive)
        target = dict(package_uri=URI.replace("1.2.3", "1.2.4"), package_sha256=images.digest(archive),
                      binary_digest="sha256:" + sha(self.updated), native_sha256=images.digest(descriptor))
        source = dict(runner_id="runner", runner_process_id="incarnation", boot_seq="8", control_rev="42",
                      binary_digest="sha256:" + sha(self.initial))
        groups = [dict(labels=test_native_rollout.Platform().nodes[0]["labels"])]
        policy = test_native_rollout.policy(target, groups, 300, stopped={"100": source})
        script = host.local(test_native_rollout.scripts(policy)["enforce"]["script"])
        boot.BOOT_BINDING.touch()
        (host.work / "interrupt").touch()
        (host.work / "failed").touch()
        with patch.object(boot, "ROOT", host.work):
            host.check(script, 1)
            self.start()
            self.assertEqual((host.work / "exe").read_bytes(), self.initial)
            (host.work / "failed").unlink()
            host.check(script, 100)
            self.start()
            self.assertEqual((host.work / "exe").read_bytes(), self.updated)
            self.assertEqual((host.bin / self.exe.name).read_bytes(), self.updated)
        self.https.assert_called_once()
