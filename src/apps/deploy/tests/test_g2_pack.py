"""Exercise the offline packing boundary without mounting disks or contacting GCE."""
import io
import json
import os
from pathlib import Path
import subprocess
import sys
import tarfile
import tempfile
from types import SimpleNamespace
from unittest import TestCase
from unittest.mock import patch
import uuid

from management import install, pack


def stream(members):
    output = io.BytesIO()
    with tarfile.open(fileobj=output, mode="w") as tar:
        for name, value in members:
            item = tarfile.TarInfo(name)
            if value is None:
                item.type = tarfile.SYMTYPE
                item.linkname = "base.raw"
                tar.addfile(item)
            else:
                item.size = len(value)
                tar.addfile(item, io.BytesIO(value))
    output.seek(0)
    return output


class DiskPacking(TestCase):
    def setUp(self):
        self.root = Path(self.enterContext(tempfile.TemporaryDirectory())).resolve()
        self.generation = str(uuid.uuid4())
        self.job = self.root / "jobs" / str(uuid.uuid4())
        self.job.parent.mkdir(mode=0o700)
        self.space = self.enterContext(patch.object(pack.shutil, "disk_usage", return_value=SimpleNamespace(
            free=70 * pack.GIB)))
        self.pins = dict(CP_OPS_SHA256="a"*64, CP_MANAGEMENT_SHA256="b"*64, CP_RELEASE_BUCKET="ultra-artifacts")
        self.inputs = dict.fromkeys(pack.INPUTS, b"test")
        self.inputs["spec.json"] = b'{"bucket":"ultra-artifacts","registry":"example.invalid/ultra"}'
        self.inputs["version.txt"] = b"manual-v1.2.3\n"

    def test_packager_never_receives_management_or_cloud_credentials(self):
        pack.upload(self.job, stream(self.inputs.items()))
        with patch.dict(os.environ, CP_DATABASE_URL="fake", GOOGLE_APPLICATION_CREDENTIALS="fake"), \
                patch.object(pack.subprocess, "run") as invoke:
            pack.execute(self.job, self.root, self.pins, "example-ultra")
        command, = invoke.call_args.args
        self.assertEqual(command[:9], ["target/cp-ops/cpctrl", "--env", "ultra", "--output", "json",
                                      "release", "pack", "--version", "manual-v1.2.3"])
        kwargs = invoke.call_args.kwargs
        self.assertEqual(kwargs["cwd"], self.root)
        env = kwargs["env"]
        self.assertFalse(set(env) & {"CP_DATABASE_URL", "GOOGLE_APPLICATION_CREDENTIALS", "CP_RELEASE_BUCKET"})
        self.assertEqual(env["CP_OPS_SHA256"], self.pins["CP_OPS_SHA256"])
        self.assertEqual(env["CP_BASE_RAW"], str(self.job / "input/base.raw"))
        self.assertEqual(env["TMPDIR"], str(self.job / "tmp"))
        self.assertEqual(env["LIBGUESTFS_BACKEND_SETTINGS"], "force_tcg")
        self.assertIn(self.job / "input/services/cp-runner", command)
        self.assertTrue((self.job / "packed").is_file())

    def test_local_tar_transport_preserves_exact_files(self):
        folder = self.root / "mac"
        for name, data in self.inputs.items():
            path = folder / name
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_bytes(data)
        raw = subprocess.check_output(["tar", "-czf", "-", *sorted(self.inputs)], cwd=folder,
                                      env=dict(os.environ, COPYFILE_DISABLE="1"))
        pack.upload(self.job, io.BytesIO(raw))
        for name, data in self.inputs.items():
            self.assertEqual((self.job / "input" / name).read_bytes(), data)

    def test_wrong_bucket_and_failed_pack_cannot_be_downloaded(self):
        pack.upload(self.job, stream(self.inputs.items()))
        with patch.object(pack.subprocess, "run", side_effect=subprocess.CalledProcessError(1, "cpctrl")) as invoke:
            with self.assertRaises(ValueError):
                pack.execute(self.job, self.root, dict(self.pins, CP_RELEASE_BUCKET="ultra-other"), "example-ultra")
            invoke.assert_not_called()
            with self.assertRaises(subprocess.CalledProcessError):
                pack.execute(self.job, self.root, self.pins, "example-ultra")
            with self.assertRaises(ValueError):
                pack.download(self.job, io.BytesIO())

    def test_upload_rejects_extras_missing_duplicate_link_and_overwrite(self):
        for invalid in ([("../unexpected", b"data")], [("trust/rpc.key", b"data")], [],
                        [("base.raw", b"raw"), ("base.raw", b"raw")], [("base.raw", None)]):
            target = self.job.parent / str(uuid.uuid4())
            with self.subTest(invalid=invalid), self.assertRaises(ValueError):
                pack.upload(target, stream(invalid))
            self.assertFalse((target / "uploaded").exists())
        self.assertFalse((self.job.parent / "unexpected").exists())
        pack.upload(self.job, stream(self.inputs.items()))
        with self.assertRaises(FileExistsError):
            pack.upload(self.job, stream(self.inputs.items()))
        self.space.return_value.free = pack.GIB
        with self.assertRaises(ValueError):
            pack.upload(self.root / "second", stream(self.inputs.items()))

    def test_download_only_complete_regular_output(self):
        folder = self.job / "output"
        folder.mkdir(parents=True)
        (self.job / "packed").touch()
        (folder / "pack.json").write_text("{}")
        with self.assertRaises(ValueError):
            pack.download(self.job, io.BytesIO())
        (folder / "system.tar.gz").write_bytes(b"disk")
        output = io.BytesIO()
        pack.download(self.job, output)
        with tarfile.open(fileobj=io.BytesIO(output.getvalue())) as tar:
            self.assertEqual(set(tar.getnames()), {"pack.json", "system.tar.gz"})
        (folder / "data.tar.gz").symlink_to(folder / "pack.json")
        with self.assertRaises(ValueError):
            pack.download(self.job, io.BytesIO())

    def test_machine_identity_and_job_scope_precede_privileged_work(self):
        args = ["cp-pack-job", self.generation, "42", "upload", self.job.name]
        attrs = {"instance/id": "42", "instance/attributes/cp-pack-generation": self.generation,
                 "instance/machine-type": "zones/test/machineTypes/e2-standard-2",
                 "instance/disks/1/device-name": "ultra-management-work"}
        with patch.object(pack, "mount") as mount, patch.object(sys, "argv", args):
            for key in attrs:
                with patch.dict(attrs, {key: "foreign"}), self.assertRaises(ValueError):
                    pack.run(self.root, self.pins, {}, attrs.__getitem__)
            args[-1] = "../other"
            with self.assertRaises(ValueError):
                pack.run(self.root, self.pins, {}, attrs.__getitem__)
            mount.assert_not_called()

    def test_wrong_work_disk_is_never_formatted(self):
        dev = self.root / "device"
        dev.touch()
        disk = dict(type="disk", size=80*pack.GIB, ro=False, mountpoints=[None], **{"maj:min": "8:10"})
        target = self.root / "pack"
        target.mkdir()
        with (patch.object(pack, "MOUNT", target), patch.object(pack, "read") as read,
              patch.object(pack.subprocess, "run") as invoke):
            for prepare, replies in ((False, [""]), (True, ["gpt"]), (True, ["ext4", "another-disk"])):
                read.side_effect = replies
                with self.assertRaises(ValueError):
                    pack.mount_checked_device(dev, disk, self.generation, prepare)
            invoke.assert_not_called()
            read.side_effect = ["", self.generation, "8:10", self.generation]
            pack.mount_checked_device(dev, disk, self.generation, True)
            self.assertEqual([call.args[0][0] for call in invoke.call_args_list], ["mkfs.ext4", "mount"])
            read.side_effect = ["ext4", self.generation, "8:10", self.generation]
            pack.mount_checked_device(dev, disk, self.generation, False)
            self.assertEqual([call.args[0][0] for call in invoke.call_args_list], ["mkfs.ext4", "mount", "mount"])

    def test_isolate_and_drop_privileges_before_reading_uploaded_data(self):
        args = ["cp-pack-job", self.generation, "42", "upload", self.job.name]
        attrs = {"instance/id": "42", "instance/attributes/cp-pack-generation": self.generation,
                 "instance/machine-type": "zones/test/machineTypes/e2-standard-2",
                 "instance/disks/1/device-name": "ultra-management-work"}
        actor = SimpleNamespace(pw_uid=99, pw_gid=99)
        with (patch.object(pack, "MOUNT", self.root), patch.object(pack, "mount"), patch.object(sys, "argv", args),
              patch.object(pack.pwd, "getpwnam", return_value=actor), patch.object(pack, "upload") as transfer,
              patch.object(pack.os, "unshare", create=True) as isolate, patch.object(pack.os, "setuid") as drop,
              patch.object(pack.os, "setgid") as group, patch.object(pack.os, "setgroups") as clear,
              patch.object(Path, "stat", return_value=SimpleNamespace(st_mode=0o700, st_uid=actor.pw_uid)),
              patch.object(pack.os, "CLONE_NEWNET", 42, create=True), patch.object(sys, "stdin")):
            def verify(*args):
                isolate.assert_called_once_with(42)
                clear.assert_called_once_with([])
                group.assert_called_once_with(actor.pw_gid)
                drop.assert_called_once_with(actor.pw_uid)
            transfer.side_effect = verify
            pack.run(self.root, self.pins, {}, attrs.__getitem__)
            transfer.assert_called_once()

    def test_launchers_exclude_pack_from_management_commands(self):
        lock = self.root / "lock"
        lock.touch(mode=0o644)
        with patch.object(install, "LOCK", lock), patch.object(os, "fstat", return_value=SimpleNamespace(
                st_uid=0, st_mode=0o644)):
            fd = install.host_lock(False)
            try:
                self.assertTrue(os.get_inheritable(fd))
                with self.assertRaises(BlockingIOError):
                    install.host_lock(True)
            finally:
                os.close(fd)
