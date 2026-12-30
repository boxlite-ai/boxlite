"""No-network checks for Ubuntu image boot evidence and GCE import receipts."""
from pathlib import Path
from tempfile import TemporaryDirectory
from types import SimpleNamespace
from unittest import TestCase
from unittest.mock import Mock, patch

from release import candidate, host_disk, image_import, runner_clients


class Driver(TestCase):
    def setUp(self):
        self.work = Path(self.enterContext(TemporaryDirectory()))
        self.config = "CONFIG_GVE=m\nCONFIG_BLK_DEV_NVME=y\nCONFIG_KVM=y\nCONFIG_KVM_INTEL=m"
        self.alias = "alias pci:v00001AE0d00000042sv*sd*bc*sc*i* gve"
        self.dep = host_disk.DRIVER + ".zst:"
        self.info = "name: gve\nvermagic: 6.8.1 SMP\nsigner: image CA\nsig_id: PKCS#7\nsignature: 42:AB"

    def run_check(self):
        def execute(command, path, **kwargs):
            self.assertEqual(command, "modinfo")
            self.assertEqual(path.read_bytes(), b"driver")
            return SimpleNamespace(stdout=self.info)

        def read(commands):
            if commands.startswith("is-file "):
                return "true\n" * len(commands.splitlines())
            for line in commands.splitlines():
                _, path, name = line.split()
                self.assertIn("6.8.1", path)
                (self.work / name).write_text({"host.config": self.config, "host.alias": self.alias,
                                               "host.dep": self.dep, "gve.ko.zst": "driver"}[name])
            return ""
        host_disk.check_driver(self.work, "6.8.1", execute, read)

    def test_reject_missing_abi_alias_driver_or_signature(self):
        self.run_check()
        for field, value in (("dep", ""), ("alias", "alias usb:v00001AE0d00000042 gve"),
                             ("config", "CONFIG_GVE=y"), ("info", self.info.replace("6.8.1", "6.8.10")),
                             ("info", self.info.replace("signer:", "unknown:"))):
            with self.subTest(field=field), patch.object(self, field, value), self.assertRaises(ValueError):
                self.run_check()

    def test_reject_fifo_or_unexpected_file_mode(self):
        for mode in (0o10644, 0o120644, 0o100664):
            with self.subTest(mode=mode), self.assertRaisesRegex(ValueError, "type"):
                host_disk.check_files(f"st_mode: {mode}\nst_uid: 0\nst_gid: 0", [0o644])

    def test_special_module_files_block_download_and_modinfo(self):
        execute = Mock()
        for bad in ("modules.dep", "modules.alias", "/boot/config-6.8.1", "gve.ko.zst"):
            def read(commands):
                result = []
                for line in commands.splitlines():
                    op, path, *dest = line.split()
                    if op == "is-file":
                        result.append(str(not path.endswith(bad)).lower())
                    else:
                        self.assertEqual(op, "download")
                        self.assertFalse(path.endswith(bad))
                        (self.work / dest[0]).write_text({"host.config": self.config, "host.alias": self.alias,
                                                         "host.dep": self.dep}[dest[0]])
                return "\n".join(result)
            with self.subTest(bad=bad), self.assertRaisesRegex(ValueError, "regular"):
                host_disk.check_driver(self.work, "6.8.1", execute, read)
        execute.assert_not_called()

    def test_missing_efi_or_ambiguous_kernel_blocks_import(self):
        for invalid in ("no esp", "bad gpt", "missing efi", "multiple kernels"):
            def read(commands):
                command = commands.split()[0]
                layout = "/dev/sda1: /\n" + ("" if invalid == "no esp" else "/dev/sda15: /boot/efi")
                boot = ("msdos" if invalid == "bad gpt" else "gpt") + "\n" + host_disk.ESP + "\n"
                boot += "ASCII" if invalid == "missing efi" else "EFI application x86-64"
                return {"mountpoints": layout, "part-get-parttype": boot, "is-file": "true",
                        "glob-expand": "/boot/vmlinuz-1\n/boot/vmlinuz-2"}[command]
            with self.subTest(invalid=invalid), self.assertRaises(ValueError):
                host_disk.verify(self.work, None, read)


class Import(TestCase):
    def setUp(self):
        self.work = Path(self.enterContext(TemporaryDirectory()))
        self.archive = self.work / "source"
        self.archive.write_bytes(b"pinned raw disk archive")
        self.name = "ultra-runner-next-" + "a"*20
        self.uri = f"gs://ultra-test/releases/v1/{self.name}.tar.gz"
        self.link = "https://www.googleapis.com/compute/v1/projects/example-ultra/global/images/" + self.name
        self.image = dict(name=self.name, selfLink=self.link, id="22", storageLocations=["us-east5"],
                          guestOsFeatures=[dict(type="GVNIC"), dict(type="UEFI_COMPATIBLE")], status="READY")
        self.ops = []
        self.writes = []
        self.enterContext(patch.object(candidate, "ULTRA_PROJECT", "example-ultra"))
        self.enterContext(patch.object(runner_clients, "access_token", return_value="fixture"))
        self.enterContext(patch.object(runner_clients, "request", side_effect=self.send))
        self.generation = "1"
        self.count = 0

    def execute(self, *args, **kwargs):
        if args[2] == "cp":
            self.assertEqual(args[3], self.uri + "#1")
            args[4].write_bytes(self.archive.read_bytes())
            return
        self.count += 1
        return SimpleNamespace(stdout=self.generation if self.count > 2 else "1")

    def upload(self, archive, uri):
        self.writes.append("upload")
        raise TimeoutError("connection lost after upload")

    def send(self, url, token, method="GET", **params):
        if method == "POST":
            self.writes.append("create")
            self.ops.append(dict(operationType="insert", status="DONE", targetId="22", name="import-1",
                                 clientOperationId=params["requestId"], targetLink=self.link))
            raise TimeoutError("connection lost after insert")
        if url.endswith("/operations"):
            return dict(items=self.ops)
        self.assertTrue(url.endswith("/images/" + self.name))
        return self.image

    def publish(self):
        return image_import.publish(self.archive, "example-ultra", self.name, self.uri,
                                    "us-east5", self.work, self.execute, self.upload)

    def test_lost_replies_and_empty_source_require_unique_request_and_exact_target(self):
        self.assertEqual(self.publish()["id"], "22")
        with self.assertRaises(FileExistsError):
            self.publish()
        self.assertEqual(self.writes, ["upload", "create"])
        self.assertEqual(len(list(self.work.glob("*.verified.json"))), 1)

    def test_lost_poll_retries_only_reads_and_checks_request_scope(self):
        attempts = []

        def submit(url, token, **kwargs):
            if kwargs.get("method") == "POST":
                try:
                    self.send(url, token, **kwargs)
                except TimeoutError:
                    return dict(self.ops[0], status="PENDING")
            if url.endswith("/operations/import-1"):
                attempts.append(url)
                if len(attempts) == 1:
                    raise ConnectionResetError()
                return {**self.ops[0], "clientOperationId": "another"}
            return self.send(url, token, **kwargs)

        with patch.object(runner_clients, "request", side_effect=submit), \
             patch.object(image_import.time, "sleep"), self.assertRaisesRegex(ValueError, "operation"):
            self.publish()
        self.assertEqual(len(attempts), 2)
        self.assertEqual(self.writes, ["upload", "create"])

    def test_ambiguous_receipt_never_resubmits(self):
        self.ops.append({"name": "another"})
        with self.assertRaisesRegex(RuntimeError, "unresolved"):
            self.publish()
        with self.assertRaises(FileExistsError):
            self.publish()
        self.assertEqual(self.writes, ["upload", "create"])

    def test_replaced_source_or_missing_feature_cannot_verify(self):
        for key, value in (("id", "33"), ("status", "PENDING"), ("storageLocations", ["us-west1"]),
                           ("rawDisk", {"source": "foreign"}), ("guestOsFeatures", [dict(type="GVNIC")])):
            with self.subTest(field=key), patch.dict(self.image, {key: value}), self.assertRaises(ValueError):
                image_import.check_image(self.image, "example-ultra", self.name, "22", "us-east5", True)
                self.publish()
        self.assertFalse(list(self.work.glob("*.verified.json")))

    def test_replaced_generation_cannot_verify(self):
        self.generation = "2"
        with self.assertRaisesRegex(ValueError, "source"):
            self.publish()
        self.assertFalse(list(self.work.glob("*.verified.json")))
