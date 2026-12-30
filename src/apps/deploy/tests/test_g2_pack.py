"""Exercise the offline packing boundary without mounting disks or contacting GCE."""
import gzip
import hashlib
import io
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tarfile
import tempfile
from types import SimpleNamespace
from unittest import TestCase
from unittest.mock import patch
import uuid

from management import install, pack
from release import direct_pack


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
        self.sha = hashlib.sha256(self.inputs["base.raw"]).hexdigest()
        self.inputs["spec.json"] = json.dumps(dict(bucket="ultra-artifacts", registry="example.invalid/ultra",
                                                  base_raw_sha256=self.sha)).encode()
        self.raw = self.job.parent / ".base-cache" / (self.sha + ".raw")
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
        self.assertEqual(env["CP_BASE_RAW"], str(self.raw))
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
            path = self.raw if name == "base.raw" else self.job / "input" / name
            self.assertEqual(path.read_bytes(), data)

    def test_verified_cache_survives_cleanup_and_incremental_job(self):
        self.assertEqual(pack.cached_size(self.job.parent, self.sha), 0)
        pack.upload(self.job, stream(self.inputs.items()))
        self.assertEqual(self.raw.stat().st_mode & 0o777, 0o400)
        self.assertEqual(self.raw.stat().st_nlink, 1)
        self.assertFalse((self.job / "input/base.raw").exists())
        inode = self.raw.stat().st_ino
        shutil.rmtree(self.job)
        self.inputs.pop("base.raw")
        another = self.job.parent / str(uuid.uuid4())
        pack.upload(another, stream(self.inputs.items()))
        self.assertFalse((another / "input/base.raw").exists())
        with patch.object(pack.subprocess, "run") as invoke:
            pack.execute(another, self.root, self.pins, "example-ultra")
        self.assertEqual(invoke.call_args.kwargs["env"]["CP_BASE_RAW"], str(self.raw))
        self.assertEqual(self.raw.stat().st_ino, inode)
        self.assertEqual(self.raw.stat().st_nlink, 1)

    def test_cached_probe_checks_digest_after_privilege_drop(self):
        args = ["cp-pack-job", self.generation, "42", "cached", self.sha]
        attrs = {"instance/id": "42", "instance/attributes/cp-pack-generation": self.generation,
                 "instance/machine-type": "zones/test/machineTypes/e2-standard-2",
                 "instance/disks/1/device-name": "ultra-management-work"}
        actor = SimpleNamespace(pw_uid=99, pw_gid=99)
        stat = Path.stat

        def ownership(path, **kwargs):
            if path == self.job.parent and kwargs.get("follow_symlinks", True):
                return SimpleNamespace(st_mode=0o700, st_uid=actor.pw_uid)
            return stat(path, **kwargs)

        with (patch.object(pack, "MOUNT", self.root), patch.object(pack, "mount"), patch.object(sys, "argv", args),
              patch.object(pack.pwd, "getpwnam", return_value=actor),
              patch.object(pack.os, "unshare", create=True) as isolate, patch.object(pack.os, "setuid") as drop,
              patch.object(pack.os, "setgid"), patch.object(pack.os, "setgroups"),
              patch.object(Path, "stat", ownership),
              patch.object(pack.os, "CLONE_NEWNET", 42, create=True), patch.object(sys, "stdout", io.StringIO()) as out):
            pack.run(self.root, self.pins, {}, attrs.__getitem__)
            isolate.assert_called_once_with(42)
            drop.assert_called_once_with(actor.pw_uid)
            self.assertFalse(self.raw.parent.exists())
            pack.upload(self.job, stream(self.inputs.items()))
            pack.run(self.root, self.pins, {}, attrs.__getitem__)
            self.raw.chmod(0o600)
            self.raw.write_bytes(b"bad")
            self.raw.chmod(0o400)
            pack.run(self.root, self.pins, {}, attrs.__getitem__)
            args[-1] = "../" + self.sha
            with self.assertRaises(ValueError):
                pack.run(self.root, self.pins, {}, attrs.__getitem__)
            self.assertEqual([json.loads(line) for line in out.getvalue().splitlines()],
                             [{"cached": False}, {"cached": True}, {"cached": False}])

    def test_highly_compressible_disk_uses_bounded_gzip_stream(self):
        data = bytes(8 << 20)
        self.inputs["base.raw"] = data
        self.inputs["spec.json"] = json.dumps(dict(base_raw_sha256=hashlib.sha256(data).hexdigest())).encode()
        source = io.BufferedReader(io.BytesIO(gzip.compress(stream(self.inputs.items()).getvalue())))
        with patch.object(pack.tarfile, "open", wraps=tarfile.open) as opened:
            pack.upload(self.job, source)
        self.assertEqual(opened.call_args.kwargs["mode"], "r|")
        self.assertLessEqual(opened.call_args.kwargs["bufsize"], 32 << 10)
        self.assertEqual(pack.cached_size(self.job.parent, hashlib.sha256(data).hexdigest()), len(data))

    def test_pre_cache_upload_can_still_run(self):
        for name, data in self.inputs.items():
            target = self.job / "input" / name
            target.parent.mkdir(parents=True, exist_ok=True)
            target.write_bytes(data)
        (self.job / "uploaded").touch()
        with patch.object(pack.subprocess, "run") as invoke:
            pack.execute(self.job, self.root, self.pins, "example-ultra")
        self.assertEqual(invoke.call_args.kwargs["env"]["CP_BASE_RAW"], str(self.job / "input/base.raw"))

    def test_bad_upload_cannot_publish_or_replace_cache(self):
        valid = stream(self.inputs.items()).getvalue()
        partial = gzip.compress(valid)[:-3]
        with self.assertRaises(EOFError):
            pack.upload(self.job, io.BytesIO(partial))
        self.assertFalse(self.raw.exists())
        full = self.job.parent / str(uuid.uuid4())
        pack.upload(full, io.BytesIO(valid))
        bad = dict(self.inputs)
        bad["base.raw"] = b"wrong"
        for inputs in (bad, {**self.inputs, "spec.json": b"{}"}, {**self.inputs, "extra": b"secret"}):
            another = self.job.parent / str(uuid.uuid4())
            with self.assertRaises(ValueError):
                pack.upload(another, stream(inputs.items()))
            self.assertFalse((another / "uploaded").exists())
            self.assertEqual(self.raw.read_bytes(), self.inputs["base.raw"])
        with patch.object(Path, "replace", side_effect=OSError("interrupted")), self.assertRaises(OSError):
            pack.upload(self.job.parent / str(uuid.uuid4()), io.BytesIO(valid))
        self.assertEqual(self.raw.read_bytes(), self.inputs["base.raw"])

    def test_incremental_upload_requires_exact_healthy_checksum(self):
        delta = dict(self.inputs)
        delta.pop("base.raw")
        def reject(inputs):
            another = self.job.parent / str(uuid.uuid4())
            with self.assertRaises(ValueError):
                pack.upload(another, stream(inputs.items()))
            self.assertFalse((another / "uploaded").exists())

        reject(delta)
        pack.upload(self.job, stream(self.inputs.items()))
        for pin in ("../" + self.sha, self.sha.upper(), self.sha[:-1], "a"*64, None):
            reject({**delta, "spec.json": json.dumps(dict(base_raw_sha256=pin)).encode()})
        self.raw.chmod(0o600)
        reject(delta)
        self.raw.write_bytes(b"oops")
        self.raw.chmod(0o400)
        self.assertEqual(pack.cached_size(self.job.parent, self.sha), 0)
        reject(delta)
        pack.upload(self.job.parent / str(uuid.uuid4()), stream(self.inputs.items()))
        self.assertEqual(self.raw.read_bytes(), self.inputs["base.raw"])

    def test_links_cannot_be_served_or_overwritten(self):
        pack.upload(self.job, stream(self.inputs.items()))
        outside = self.root / "other"
        outside.hardlink_to(self.raw)
        def reject():
            with self.assertRaises(ValueError):
                pack.cached_size(self.job.parent, self.sha)
            with self.assertRaises(ValueError):
                pack.upload(self.job.parent / str(uuid.uuid4()), stream(self.inputs.items()))
            with patch.object(pack.subprocess, "run") as invoke, self.assertRaises(ValueError):
                pack.execute(self.job, self.root, self.pins, "example-ultra")
            invoke.assert_not_called()
            self.assertEqual(outside.read_bytes(), self.inputs["base.raw"])

        reject()
        self.raw.unlink()
        self.raw.symlink_to(outside)
        reject()
        self.raw.unlink()
        self.raw.parent.rmdir()
        self.raw.parent.symlink_to(self.root)
        reject()

    def test_compact_host_preserves_archive_and_scratch_space(self):
        gib = pack.GIB
        for size in (4, 10, 16):
            self.assertEqual(pack.upload_space(size * gib), (22 + 2 * size) * gib)
        for size in (1, 4 * gib - 1, 4 * gib + 1, 17 * gib):
            self.assertEqual(pack.upload_space(size), 54 * gib)
        self.inputs.pop("base.raw")
        with patch.object(pack, "cached_size", return_value=4 * gib):
            self.space.return_value.free = 26 * gib
            pack.upload(self.job, stream(self.inputs.items()))
            self.space.return_value.free -= 1
            with self.assertRaises(ValueError):
                pack.upload(self.job.parent / str(uuid.uuid4()), stream(self.inputs.items()))

    def test_available_space_credits_only_verified_cached_bytes(self):
        pack.upload(self.job, stream(self.inputs.items()))
        self.space.return_value.free = 54 * pack.GIB - self.raw.stat().st_size
        with self.assertRaises(ValueError):
            pack.upload(self.job.parent / str(uuid.uuid4()), stream(self.inputs.items()))
        self.inputs.pop("base.raw")
        pack.upload(self.job.parent / str(uuid.uuid4()), stream(self.inputs.items()))
        self.space.return_value.free -= 1
        with self.assertRaises(ValueError):
            pack.upload(self.job.parent / str(uuid.uuid4()), stream(self.inputs.items()))
        self.space.return_value.free = pack.GIB
        with patch.object(pack.subprocess, "run") as invoke, self.assertRaises(ValueError):
            pack.execute(self.job, self.root, self.pins, "example-ultra")
        invoke.assert_not_called()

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


class ManagementTransfer(TestCase):
    def setUp(self):
        self.root = Path(self.enterContext(tempfile.TemporaryDirectory())).resolve()
        self.job = self.root / "jobs" / str(uuid.uuid4())
        self.job.parent.mkdir(mode=0o700)
        self.job.mkdir(mode=0o700)
        self.output = self.job / "output"
        self.output.mkdir(mode=0o700)
        (self.job / "input").mkdir(mode=0o700)
        (self.job / "packed").touch(mode=0o600)
        self.bucket, self.project = "ultra-artifacts", "example-ultra"
        tag, sha = "manual-v1.2.3-rc.1", "f"*40
        self.data = b"gzip system disk"
        self.checksum = hashlib.sha256(self.data).hexdigest()
        self.archive = self.output / "system.tar.gz"
        self.archive.write_bytes(self.data)
        self.settings = self.job / "input/spec.json"
        spec = dict(bucket=self.bucket, data_image=dict(id="12"), image_project=self.project,
                    programs=dict(runner=dict(commit=sha, sha256="a"*64)))
        self.settings.write_text(json.dumps(spec))
        self.receipt = pack.encode(dict(format=2, tag=tag, commit=sha, storage_region="us-east5",
                                        spec_sha256=hashlib.sha256(pack.encode(spec)).hexdigest(),
                                        build_sha256="b"*64, native_sha256="c"*64, image_digest="sha256:" + "d"*64,
                                        files={"system.tar.gz": self.checksum}))
        (self.output / "pack.json").write_bytes(self.receipt)
        key = json.dumps([tag, sha, "a"*64, "b"*64], separators=(",", ":")).encode()
        self.name = f"releases/{tag}/ultra-runner-next-{hashlib.sha256(key).hexdigest()[:20]}.tar.gz"
        self.session = (f"https://storage.googleapis.com/upload/storage/v1/b/{self.bucket}/o?"
                        "uploadType=resumable&upload_id=single-object")
        self.args = dict(session=self.session, object=self.name, pack_sha256=hashlib.sha256(self.receipt).hexdigest())
        self.actor = SimpleNamespace(pw_uid=os.getuid() + 1, pw_gid=97)
        self.account = self.enterContext(patch.object(pack.pwd, "getpwnam", return_value=self.actor))
        self.drop = self.enterContext(patch.object(pack, "drop"))
        self.network = self.enterContext(patch.object(pack, "HTTPSConnection"))
        self.sent = []
        self.reply = dict(bucket=self.bucket, name=self.name, generation="17", size=str(len(self.data)))
        self.status, self.readback, self.generation = 200, self.data, "17"
        self.network.side_effect = self.connection

    def connection(self, host, *, timeout):
        self.drop.assert_called_with(self.actor)
        self.assertGreater(timeout, 0)

        def request(method, path, *, body=None, headers):
            payload = b"".join(body) if method == "PUT" else body
            self.sent.append((host, method, path, payload, headers))

        def response():
            method = self.sent[-1][1]
            if method == "PUT":
                reply = io.BytesIO(pack.encode(self.reply))
                reply.status = self.status
            elif method == "POST":
                reply = io.BytesIO(pack.encode(dict(accessToken="reader")))
                reply.status = 200
            else:
                reply = io.BytesIO(self.readback)
                reply.status = 200
                reply.getheader = {"Content-Length": str(len(self.data)), "x-goog-generation": self.generation}.get
            return reply

        return SimpleNamespace(request=request, getresponse=response, close=lambda: None)

    def send(self, **changes):
        args = pack.encode({**self.args, **changes})

        def metadata(path):
            self.assertEqual(path, "instance/service-accounts/default/token")
            self.drop.assert_called_with(self.actor)
            return json.dumps(dict(access_token="manager"))

        return pack.transfer(self.job, os.getuid(), self.bucket, self.project, metadata, io.BytesIO(args))

    def test_transfer_is_single_object_and_token_never_reaches_session(self):
        for suffix in ("", "&name=" + self.name.replace("/", "%2F") + "&ifGenerationMatch=0"):
            self.sent.clear()
            with patch.dict(os.environ, HTTPS_PROXY="http://untrusted.invalid"):
                result = self.send(session=self.session + suffix)
            self.account.assert_called_with("cpctrl")
            self.assertEqual(result, dict(status="VERIFIED", job=self.job.name, bucket=self.bucket, object=self.name,
                                          size=len(self.data), generation="17", sha256=self.checksum,
                                          pack_sha256=self.args["pack_sha256"], pack_json=self.receipt.decode()))
            put, iam, get = self.sent
            self.assertEqual(put, ("storage.googleapis.com", "PUT", (self.session + suffix).split(".com")[1], self.data,
                                   {"Content-Type": "application/octet-stream", "Content-Length": str(len(self.data))}))
            self.assertEqual(iam[:2], ("iamcredentials.googleapis.com", "POST"))
            self.assertEqual(iam[2], "/v1/projects/-/serviceAccounts/ultra-release@example-ultra.iam.gserviceaccount.com"
                                       ":generateAccessToken")
            self.assertEqual(iam[4]["Authorization"], "Bearer manager")
            self.assertEqual(json.loads(iam[3])["scope"], ["https://www.googleapis.com/auth/devstorage.read_only"])
            self.assertEqual(get[:2], ("storage.googleapis.com", "GET"))
            self.assertEqual(get[2], f"/storage/v1/b/{self.bucket}/o/" + self.name.replace("/", "%2F")
                             + "?alt=media&generation=17&ifGenerationMatch=17")
            self.assertEqual(get[4], {"Authorization": "Bearer reader"})

    def test_wrong_object_or_untrusted_session_never_reaches_network(self):
        for session in (self.session.replace("https:", "http:"), self.session.replace(".com/", ".com.invalid/"),
                        self.session.replace(self.bucket, "ultra-other"), self.session.replace("upload_id=", "other="),
                        self.session + "&ifGenerationMatch=1", self.session + "&upload_id=other",
                        self.session + "&name=wrong", self.session + "#fragment", self.session + "&access_token=no",
                        self.session + "\r\nOther: injection", self.session + "&name=" + self.name + "&name=wrong"):
            with self.subTest(session=session), self.assertRaises(ValueError):
                self.send(session=session)
        for change in (dict(object="releases/another"), dict(pack_sha256="b"*64), dict(access_token="forbidden")):
            with self.assertRaises(ValueError):
                self.send(**change)
        self.network.assert_not_called()

    def test_mac_handoff_consumes_verified_generation_and_keeps_session_off_argv(self):
        generation = str(uuid.uuid4())
        settings = self.root / ".boxlite-cpctrl" / "management" / (generation + ".json")
        settings.parent.mkdir(parents=True)
        settings.write_bytes(pack.encode(dict(generation=generation, project=hashlib.sha256(self.project.encode()).hexdigest(),
                                              machine_type="e2-standard-2", work_disk=True, zone="us-east5-a", vm="42")))
        settings.chmod(0o600)
        uri = f"gs://{self.bucket}/{self.name}"

        def ssh(command, **kwargs):
            self.assertNotIn(self.session, " ".join(command))
            self.assertIn("transfer " + self.job.name, command[command.index("--command") + 1])
            args = json.loads(kwargs["input"])
            self.assertEqual(args, self.args)
            return SimpleNamespace(returncode=0, stdout=pack.encode(self.send(**args)))

        with (patch.object(Path, "home", return_value=self.root),
              patch.object(direct_pack, "_session", return_value=self.session),
              patch.object(direct_pack.image_import, "_generation", return_value="17"),
              patch.object(subprocess, "run", side_effect=ssh) as channel):
            job = direct_pack.ManagementJob(generation, self.job.name, self.project, self.bucket, "manual-v1.2.3-rc.1")
            self.assertEqual(job.transfer(uri, self.receipt, self.checksum), "17")
            channel.assert_called_once()

    def test_tampered_or_linked_job_never_transfers(self):
        self.archive.write_bytes(b"changed")
        with self.assertRaises(ValueError):
            self.send()
        self.archive.write_bytes(self.data)
        self.settings.write_bytes(self.settings.read_bytes().replace(b"ultra-artifacts", b"ultra-modified"))
        with self.assertRaises(ValueError):
            self.send()
        outside = self.root / "other"
        outside.hardlink_to(self.archive)
        with self.assertRaises(ValueError):
            self.send()
        self.archive.unlink()
        self.archive.symlink_to(outside)
        with self.assertRaises(OSError):
            self.send()
        self.output.rename(self.root / "external")
        self.output.symlink_to(self.root / "external")
        with self.assertRaises(OSError):
            self.send()
        self.network.assert_not_called()

    def test_no_redirect_retry_or_success_on_unbound_response(self):
        for status in (301, 307, 308, 412, 503):
            self.status = status
            self.sent.clear()
            with self.assertRaises(ValueError):
                self.send()
            self.assertEqual([r[1] for r in self.sent], ["PUT"])
        self.status = 200
        for key, value in (("generation", "0"), ("size", "0"), ("bucket", "ultra-other"), ("name", "other")):
            self.sent.clear()
            with patch.dict(self.reply, {key: value}), self.assertRaises(ValueError):
                self.send()
            self.assertEqual([r[1] for r in self.sent], ["PUT"])
        self.network.side_effect = TimeoutError
        self.network.reset_mock()
        with self.assertRaises(TimeoutError):
            self.send()
        self.network.assert_called_once()

    def test_readback_must_match_generation_size_and_digest(self):
        for self.readback, self.generation in ((self.data, "18"), (self.data[:-1], "17"),
                                               (b"x" * len(self.data), "17")):
            self.sent.clear()
            with self.assertRaises(ValueError):
                self.send()
            self.assertEqual([r[1] for r in self.sent], ["PUT", "POST", "GET"])

    def test_receipt_returns_only_exact_pack_bytes_with_network_disabled(self):
        generation = str(uuid.uuid4())
        args = ["cp-pack-job", generation, "42", "receipt", self.job.name]
        attrs = {"instance/id": "42", "instance/attributes/cp-pack-generation": generation,
                 "instance/machine-type": "zones/test/machineTypes/e2-standard-2",
                 "instance/disks/1/device-name": "ultra-management-work"}
        output = io.BytesIO()
        files = pack.transfer_files
        with (patch.object(pack, "MOUNT", self.root), patch.object(pack, "mount"), patch.object(sys, "argv", args),
              patch.object(pack.os, "unshare", create=True) as isolate, patch.object(pack.os, "CLONE_NEWNET", 42,
                                                                                    create=True),
              patch.object(Path, "stat", return_value=SimpleNamespace(st_mode=0o700, st_uid=self.actor.pw_uid)),
              patch.object(pack, "transfer_files", side_effect=lambda path, uid: files(path, os.getuid())),
              patch.object(sys, "stdout", SimpleNamespace(buffer=output))):
            pack.run(self.root, {}, {}, attrs.__getitem__)
            isolate.assert_called_once_with(42)
            self.drop.assert_called_once_with(self.actor)
            self.account.assert_called_once_with("cppack")
            self.assertEqual(output.getvalue(), self.receipt)
            (self.job / "packed").unlink()
            with self.assertRaises(FileNotFoundError):
                pack.run(self.root, {}, {}, attrs.__getitem__)
            self.network.assert_not_called()
