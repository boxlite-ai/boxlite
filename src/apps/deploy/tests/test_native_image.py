"""Run system image assembly with a file-backed guestfish double, without cloud credentials."""
from contextlib import nullcontext
import hashlib
import json
import os
from pathlib import Path
import runpy
import struct
from tempfile import TemporaryDirectory
from types import SimpleNamespace
from unittest import TestCase
from unittest.mock import patch

from ci import candidate as builder
from certificates import material
from release import candidate, images, native_image
from release.host_disk import DRIVER, ESP


def base_files():
    return {path: b"installed" for path in ("/usr/bin/openssl", "/usr/sbin/mke2fs",
                                             "/usr/sbin/debugfs", "/usr/sbin/resize2fs")}


def executable(label):
    header = struct.pack("<16sHHIQQQIHHHHHH", b"\x7fELF\x02\x01\x01", 2, 62, 1,
                         0x400000, 64, 0, 0, 64, 56, 1, 0, 0, 0)
    segment = struct.pack("<IIQQQQQQ", 1, 5, 120, 0x400000, 0, len(label), len(label), 1)
    return header + segment + label


def sha(data):
    return hashlib.sha256(data).hexdigest()


class NativeImage(TestCase):
    def setUp(self):
        self.root = Path(self.enterContext(TemporaryDirectory()))
        base = self.root / "base"
        base.write_bytes(b"clean Linux disk")
        self.binary = self.root / "cp-runner"
        self.binary.write_bytes(executable(b"runner"))
        self.enterContext(patch.dict(os.environ, CP_BASE_RAW=str(base),
                                     CP_NATIVE_RUNTIME_DIR=str(self.root), CP_BUILD_CHANNEL="release"))
        budget = dict(items=100, bytes=65536, age_seconds=60)
        profile = dict(api_port=50052, listen_port=50051, audience="https://api.{environment}.internal/runner",
                       capabilities=["isolation"], queue=1024, reserved_cpu_milli=500, reserved_mem_mib=512,
                       results=budget, events=budget)
        native = dict(profile=profile)
        for name, dest in native_image.INPUTS.items():
            path = self.root / Path(dest).name
            path.write_bytes(executable(name.encode()))
            native[name] = candidate.digest(path)
        private = candidate.ULTRA_PROJECT
        self.spec = dict(base_raw_sha256=candidate.digest(base), template_version="next-v1",
                         image_project=private, bucket="ultra-builds", native=native, runtime="v1",
                         registry=f"us-east5-docker.pkg.dev/{private}/ultra-images",
                         data_image=dict(path=f"projects/{private}/global/images/ultra-data", id="12"))
        self.disk = base_files()
        self.modes = {}
        self.corrupt = None
        self.execute = self.enterContext(patch.object(images, "execute", side_effect=self.guestfish))
        self.upload = self.enterContext(patch.object(images, "upload"))
        self.publish = self.enterContext(patch.object(images, "publish_disk", side_effect=self.publish_disk))

    def publish_disk(self, raw, project, name, prefix, **options):
        self.system_hash = candidate.digest(raw)
        return dict(path=f"projects/{project}/global/images/{name}", id="11")

    def guestfish(self, *args, cwd, input=None, **kwargs):
        if kwargs.get("session"):
            def run(commands):
                return NativeImage.guestfish(self, *args, "-a", "disk.raw", "-i", cwd=cwd, input=commands).stdout
            return nullcontext(run)
        self.assertEqual(args[:5], ("guestfish", args[1], "-a", "disk.raw", "-i"))
        if input is None:
            self.assertEqual(args[5], "download")
            (Path(cwd) / args[7]).write_bytes(self.disk[args[6]])
            return
        output = []
        for instruction in input.splitlines():
            op, *params = instruction.split()
            dest = params[-1] if params else None
            if op == "upload":
                self.assertEqual(args[1], "--rw")
                self.disk[dest] = (Path(cwd) / params[0]).read_bytes()
            elif op == "chmod":
                self.modes[dest] = int(params[0], 8)
            elif op == "lstatns":
                kind = getattr(self, "special", {}).get(dest, 0o100000)
                output.extend([f"st_mode: {kind | self.modes[dest]}", "st_uid: 0", "st_gid: 0"])
            elif op == "mountpoints":
                output.extend(["/dev/sda1: /", "/dev/sda15: /boot/efi", "/dev/sda16: /boot"])
            elif op == "part-get-parttype":
                output.append("gpt")
            elif op == "part-get-gpt-type":
                self.assertEqual(params, ["/dev/sda", "15"])
                output.append(ESP)
            elif op == "file":
                output.append("PE32+ executable (EFI application) x86-64")
            elif op == "glob-expand":
                output.append("/boot/vmlinuz-6.8-test")
            elif op == "download":
                self.assertNotIn(params[0], getattr(self, "special", {}))
                host = {"host.dep": DRIVER + ":", "host.alias": "alias pci:v00001AE0d00000042sv* gve",
                        "host.config": "CONFIG_KVM=y\nCONFIG_KVM_INTEL=m\nCONFIG_BLK_DEV_NVME=m\nCONFIG_GVE=y"}
                if dest == "verified":
                    (Path(cwd) / dest).write_bytes(self.disk[params[0]])
                else:
                    (Path(cwd) / dest).write_text(host[dest])
            elif op == "debug":
                self.assertEqual(args[1], "--ro")
                self.assertRegex(instruction, r'^debug sh "e2fsck -fn /dev/sda(1|16) && echo FSCK_CLEAN"$')
                output.extend(["checked", "FSCK_CLEAN"])
            elif op == "exists":
                output.append(str(dest in self.disk).lower())
            elif op == "is-symlink":
                output.append("false")
            elif op == "is-file":
                output.append(str(dest in self.disk or dest.startswith(("/boot/", "/lib/modules/"))).lower())
            elif op == "checksum":
                self.assertEqual(args[1], "--ro")
                self.assertNotIn(dest, getattr(self, "special", {}))
                output.append(sha(self.disk[dest]) if dest != self.corrupt else "0" * 64)
            elif op == "sync":
                (Path(cwd) / "disk.raw").write_bytes(b"".join(self.disk.values()))
            else:
                self.assertIn(op, ("mkdir-p", "ln-sf", "chown", "umount-all"))
        return SimpleNamespace(stdout="\n".join(output) + "\n")

    def build(self, tag="v1"):
        directory = self.root / tag
        directory.mkdir()
        return images.build(self.binary, directory, self.spec, tag, "a" * 40)

    def test_installed_bytes_match_native_boot_contract_and_online_archive(self):
        artifact = self.build()
        self.assertEqual([call.args for call in self.execute.call_args_list],
                         [("guestfish", "--rw"), ("guestfish", "--ro")])
        raw = self.disk["/opt/boxlite/native.json"]
        self.assertEqual(sha(raw), artifact["native_sha256"])
        self.assertEqual("sha256:" + self.system_hash, artifact["image_digest"])
        self.assertEqual("sha256:" + candidate.digest(self.binary), artifact["binary_digest"])
        self.assertNotIn("/opt/boxlite/bin/mock-runner-env", self.disk)
        self.assertNotIn("audience", json.dumps(artifact))
        self.assertIn(b"/run/boxlite/runner.json", self.disk[native_image.UNIT])
        boot = runpy.run_path(str(native_image.SOURCE / "native_boot.py"))
        descriptor = json.loads(raw)
        self.assertEqual(set(descriptor["files"]), boot["FILES"])
        self.assertEqual((descriptor["schema"], descriptor["journal"]), (1, 3))
        for path, pin in descriptor["files"].items():
            self.assertEqual(sha(self.disk[path]), pin)
        for key, dest in native_image.INPUTS.items():
            self.assertEqual(sha(self.disk[dest]), self.spec["native"][key])
            self.assertEqual(self.modes[dest], 0o644 if key == "kernel" else 0o755)
        self.assertTrue(builder.reusable_runner(dict(runner_next=artifact), self.spec))
        self.assertEqual(builder.affected(["src/apps/deploy/release/native_image.py"]), {"runner"})
        self.spec["native"]["profile"]["queue"] += 1
        self.assertFalse(builder.reusable_runner(dict(runner_next=artifact), self.spec))
        other = self.build("v2")
        self.assertEqual(artifact["binary_digest"], other["binary_digest"])
        self.assertNotEqual(artifact["native_sha256"], other["native_sha256"])
        self.assertNotEqual(artifact["system_image"]["path"], other["system_image"]["path"])

    def test_reject_mismatched_elf_or_runtime_before_guest_writes(self):
        guest = self.root / "boxlite-guest"
        original = guest.read_bytes()
        guest.write_bytes(original + b"modified")
        with self.assertRaisesRegex(ValueError, "checksum"):
            self.build()
        for tag, bad in [("arch", original[:18] + b"\xb7" + original[19:]), ("short", original[:65])]:
            guest.write_bytes(bad)
            self.spec["native"]["guest"] = sha(bad)
            with self.assertRaisesRegex(ValueError, "ELF"):
                self.build(tag)
        self.execute.assert_not_called()
        self.publish.assert_not_called()

    def test_runner_env_is_pinned_and_validated_before_disk_build(self):
        baseline = self.build()
        profile = self.spec["native"]["profile"]
        profile["runner_env"] = {"BOXLITE_VMM_USE_THP": "1"}
        self.assertFalse(builder.reusable_runner(dict(runner_next=baseline), self.spec))
        changed = self.build("v2")
        self.assertNotEqual(changed["native_sha256"], baseline["native_sha256"])
        self.assertNotIn("runner_env", json.dumps(changed))
        self.assertEqual(json.loads(self.disk["/opt/boxlite/native.json"])["profile"], profile)
        self.execute.reset_mock()
        self.publish.reset_mock()
        profile["runner_env"]["PATH"] = "/tmp"
        with self.assertRaisesRegex(ValueError, "runner_env"):
            self.build("invalid")
        self.execute.assert_not_called()
        self.publish.assert_not_called()

    def test_binary_symlink_rejected_before_hashing_target(self):
        path = self.binary.rename(self.root / "target")
        self.binary.symlink_to(path)
        with patch.object(images, "digest", side_effect=AssertionError("read unverified input")):
            with self.assertRaisesRegex(ValueError, "regular"):
                self.build()
        self.execute.assert_not_called()

    def test_private_build_changes_invalidate_reuse_without_publishing_profile(self):
        artifact = self.build()
        self.assertFalse(builder.reusable_runner(dict(runner_next={}), self.spec))
        for key, change in [("base_raw_sha256", "c"*64), ("template_version", "next-v2"),
                            ("runtime", "v2"), ("bucket", "ultra-other")]:
            with self.subTest(key=key):
                self.assertFalse(builder.reusable_runner(dict(runner_next=artifact),
                                                         {**self.spec, key: change}))
        self.assertNotIn("ultra-builds", self.disk["/opt/boxlite/native.json"].decode())
        for key, change in (("runtime", "v2"), ("base_raw_sha256", "c"*64)):
            self.assertNotEqual(sha(native_image.manifest({**self.spec, key: change})), artifact["native_sha256"])
        self.spec["native"]["profile"]["audience"] = "https://api.dev.internal/runner"
        with self.assertRaisesRegex(ValueError, "audience"):
            native_image.manifest(self.spec)

    def test_reject_corrupt_readback_and_contaminated_base_before_publication(self):
        self.corrupt = native_image.INPUTS["kernel"]
        with self.assertRaisesRegex(ValueError, "readback"):
            self.build()
        self.corrupt = None
        self.disk["/opt/boxlite/bin/mock-runner-env"] = b"mock"
        with self.assertRaisesRegex(ValueError, "readback"):
            self.build("v2")
        self.upload.assert_not_called()
        self.publish.assert_not_called()

    def test_special_installed_runner_never_reaches_checksum_or_download(self):
        for mode in (0o010000, 0o120000):
            self.special = {"/opt/boxlite/bin/runner-next": mode}
            with self.subTest(mode=mode), self.assertRaisesRegex(ValueError, "type"):
                self.build(f"v{mode}")
        self.publish.assert_not_called()
        self.upload.assert_not_called()

    def test_refuse_cloned_credentials_before_publication(self):
        for index, name in enumerate(("rpc.key", "rpc.crt", "rpc-ca.crt", "rpc-issue.json")):
            path = "/etc/boxlite/tls/" + name
            self.disk[path] = b"contaminated"
            with self.subTest(name=name), self.assertRaisesRegex(ValueError, "readback"):
                self.build(f"v{index}")
            self.disk.pop(path)
        self.upload.assert_not_called()
        self.publish.assert_not_called()

    def test_issuer_trust_inputs_pinned_checked_and_read_back_without_private_keys(self):
        root = self.root.resolve()
        offline = root / "offline"
        offline.mkdir(mode=0o700)
        material.generate(root, offline, os.urandom(24).hex().encode() + b"\n")
        trust = root / "trust"
        self.enterContext(patch.dict(os.environ, CP_RUNNER_TRUST_DIR=str(trust)))
        with self.assertRaisesRegex(ValueError, "pinned"):
            native_image.manifest(self.spec)
        profile = self.spec["native"]["profile"]
        profile["trust_pub_sha256"] = "0" * 64
        with self.assertRaisesRegex(ValueError, "untrusted signing key"):
            native_image.manifest(self.spec)
        profile["trust_pub_sha256"] = sha((trust / "trust.pub").read_bytes())
        raw = native_image.manifest(self.spec)
        config = trust / "trust.json"
        original = config.read_bytes()
        config.write_bytes(original + b" ")
        with self.assertRaisesRegex(ValueError, "signature"):
            native_image.manifest(self.spec)
        config.write_bytes(original)
        ca = trust / "rpc-ca.crt"
        original = ca.read_bytes()
        ca.write_bytes(original + b" ")
        with self.assertRaisesRegex(ValueError, "trust configuration"):
            native_image.manifest(self.spec)
        ca.write_bytes(original)
        self.assertEqual(sha(raw), self.build()["native_sha256"])
        for path in trust.iterdir():
            dest = "/opt/boxlite/trust/" + path.name
            self.assertEqual(self.disk[dest], path.read_bytes())
            self.assertEqual(self.modes[dest], 0o644)
            self.assertEqual(json.loads(raw)["files"][dest], sha(path.read_bytes()))
        self.assertFalse(any(path.endswith(".key") for path in self.disk))

    def test_missing_host_tool_blocks_publication_even_with_guest_helpers(self):
        for index, name in enumerate(base_files()):
            self.disk.pop(name)
            with self.subTest(name=name), self.assertRaisesRegex(ValueError, "missing host tools"):
                self.build(f"v{index}")
            self.disk[name] = b"installed"
        self.upload.assert_not_called()
        self.publish.assert_not_called()

    def test_mock_keeps_its_own_unit_and_no_native_dependency(self):
        self.spec.pop("native")
        self.spec.update(mock_tag="mock-v1", bucket="ultra-mock-builds")
        artifact = self.build("mock-v1")
        self.assertNotIn("native_sha256", artifact)
        self.assertNotIn("/opt/boxlite/native.json", self.disk)
        self.assertIn("/opt/boxlite/bin/mock-runner-env", self.disk)
        self.assertEqual(self.disk[native_image.UNIT], (images.SOURCE / "runner-next.service").read_bytes())

    def test_incremental_native_manifest_published_to_private_bucket_only(self):
        runner = self.build()
        ref = "example/app@sha256:" + "b" * 64
        self.spec.update(upstream_images={k: ref for k in ("envoy", "otel-collector", "hyperdx")},
                         registry="example", compatibility={"minimum": "v1"},
                         runner=dict(archive="sha256:" + "b" * 64, manifest="sha256:" + "c" * 64))
        previous, _ = builder.compose("v1", "a"*40, self.spec, {}, {"api": ref, "autoscaler": ref},
                                      runner, *candidate.snapshots(), "local")
        args = SimpleNamespace(tag="v2", sha="d"*40, spec=self.root / "private.json",
                               previous="v1", previous_sha256=sha(previous), output=self.root / "candidate",
                               evidence="local")
        args.spec.write_text(json.dumps(self.spec))
        self.execute.reset_mock()
        self.upload.reset_mock()
        with patch.object(candidate, "download", return_value=(None, json.loads(previous))) as download, \
                patch.object(builder, "git", side_effect=[args.sha, args.sha, "", ""]):
            builder.build(args)
        self.assertEqual(download.call_args.kwargs, dict(environment="ultra", bucket=self.spec["bucket"]))
        self.execute.assert_not_called()
        self.upload.assert_called_once_with(args.output / "release-candidate.json",
                                            "gs://ultra-builds/releases/v2/release-candidate.json")
        self.assertEqual(json.loads((args.output / "release-candidate.json").read_bytes())["runner_next"], runner)
