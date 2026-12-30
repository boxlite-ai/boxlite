#!/usr/bin/env python3
"""Exercise the production kernel build script without downloading or compiling Linux."""

import hashlib
import json
from pathlib import Path
import shutil
import subprocess
import sys
import tarfile
import tempfile
import unittest


ROOT = Path(__file__).resolve().parents[4]
ARTIFACTS = {"vmlinux", "kernel.config", "build-info.txt", "SHA256SUMS"}

# Tool substitutes provide the external boundaries. The real script still owns
# configuration, caching, verification, metadata and publication. They run under
# this suite's interpreter, which need not be /usr/bin/python3.
TOOL = f"#!{sys.executable}\n" + r'''import json, os, pathlib, shutil, sys
name = pathlib.Path(sys.argv[0]).name
args = sys.argv[1:]
mode = os.environ.get("BOOT_TEST_MODE", "")
fixture = pathlib.Path(os.environ["BOOT_TEST_FIXTURE"])
with (fixture / "calls").open("a") as stream:
    stream.write(json.dumps([name, args]) + "\n")
if name == "uname":
    if args == ["-s"]:
        print("Darwin" if mode == "macos" else "Linux")
    else:
        print("aarch64" if mode == "arm64-native" else "x86_64")
elif args == ["--version"]:
    print(name + " fixture 1.0")
elif name in ("gcc", "x86_64-linux-gnu-gcc"):
    if args == ["-dumpmachine"]:
        print(os.environ.get("BOOT_TEST_MACHINE", "x86_64-linux-gnu"))
    else:
        pathlib.Path(args[args.index("-o") + 1]).write_bytes(b"fixture probe")
elif name == "readelf":
    print("Class: ELF64\nMachine: Advanced Micro Devices X86-64\nEntry point address: "
          + ("0x200000" if mode == "wrong-entry" else "0x1000000"))
elif name == "curl":
    destination = pathlib.Path(args[args.index("--output") + 1])
    if mode == "bad-download":
        destination.write_bytes(b"incorrect tarball")
    else:
        shutil.copyfile(fixture / "source.tar.xz", destination)
elif name == "x86_64-linux-gnu-strip":
    target = pathlib.Path(args[-1])
    target.write_bytes(target.read_bytes() + b" stripped")
elif name == "make":
    options = dict(arg.split("=", 1) for arg in args if "=" in arg)
    build = pathlib.Path(options["O"])
    if "allnoconfig" in args:
        assert (pathlib.Path(args[1]) / "Makefile").read_text() == "# patched kernel\n"
        config = pathlib.Path(options["KCONFIG_ALLCONFIG"]).read_text()
        if mode == "drop-config":
            config = config.replace("CONFIG_BLK_DEV_INITRD=y", "# CONFIG_BLK_DEV_INITRD is not set")
        # Kconfig derives the load address from the fragment's disabled RANDOMIZE_BASE.
        (build / ".config").write_text(config + "CONFIG_PHYSICAL_START=0x1000000\n")
    else:
        assert not (build / "built-once").exists(), "build directory was reused"
        (build / "built-once").touch()
        (build / "vmlinux").write_bytes(b"fixture kernel")
'''


# The host script needs GNU date and patch. macOS can also ship sha256sum.
@unittest.skipUnless(sys.platform == "linux", "the host kernel build requires Linux")
class BootBuildContract(unittest.TestCase):
    def setUp(self):
        self.temporary = tempfile.TemporaryDirectory(prefix="boxlite-boot-test-")
        self.addCleanup(self.temporary.cleanup)
        self.fixture = Path(self.temporary.name)
        self.repo = self.fixture / "repo"
        inputs = self.repo / "src/vmm/boot"
        inputs.mkdir(parents=True)
        self.script = self.repo / "scripts/build/build-vmm-boot.sh"
        self.script.parent.mkdir(parents=True)
        shutil.copy(ROOT / "scripts/build/build-vmm-boot.sh", self.script)
        shutil.copy(ROOT / "src/vmm/boot/kernel.config", inputs / "kernel.config")
        self.patch = inputs / "boxlite-anon-rss.patch"
        self.patch.write_text("--- a/Makefile\n+++ b/Makefile\n@@ -1 +1 @@\n"
                              "-# fixture kernel sources\n+# patched kernel\n")
        source = self.fixture / "linux-fixture"
        source.mkdir()
        (source / "Makefile").write_text("# fixture kernel sources\n")
        archive = self.fixture / "source.tar.xz"
        with tarfile.open(archive, "w:xz") as stream:
            stream.add(source, arcname="linux-fixture")
        (inputs / "kernel.lock").write_text("KERNEL_VERSION=fixture\nSOURCE_DATE_EPOCH=1234567890\n"
                                            f"KERNEL_SHA256={hashlib.sha256(archive.read_bytes()).hexdigest()}\n")
        self.cache = self.repo / "target/vmm/boot/.cache/linux-fixture.tar.xz"
        self.output = self.repo / "target/vmm/boot/x86_64"
        self.tmp, self.bin = self.fixture / "tmp", self.fixture / "bin"
        for directory in (self.tmp, self.bin):
            directory.mkdir()
        for name in ("bash", "dirname", "getconf", "date", "mkdir", "cp", "mv", "rm", "mktemp", "install",
                     "tar", "xz", "patch", "sha256sum", "grep"):
            (self.bin / name).symlink_to(shutil.which(name))
        for name in ("gcc", "x86_64-linux-gnu-gcc", "x86_64-linux-gnu-ld", "x86_64-linux-gnu-as",
                     "make", "bc", "bison", "flex", "curl", "perl", "readelf", "uname"):
            (self.bin / name).write_text(TOOL)
            (self.bin / name).chmod(0o755)
        self.env = {"PATH": str(self.bin), "TMPDIR": str(self.tmp), "BOOT_TEST_FIXTURE": str(self.fixture)}

    def run_build(self, *args, mode="", expected=0, extra_env=None):
        env = {**self.env, "BOOT_TEST_MODE": mode}
        if extra_env:
            env.update(extra_env)
        result = subprocess.run(["/bin/bash", str(self.script), "--jobs", "2", *args], cwd=self.repo,
                                env=env, text=True, capture_output=True, timeout=20)
        self.assertEqual(result.returncode, expected, result.stdout + result.stderr)
        return result

    def calls(self, name):
        return [args for tool, args in map(json.loads, (self.fixture / "calls").read_text().splitlines())
                if tool == name]

    def outputs(self):
        return {path.name: path.read_bytes() for path in self.output.iterdir()}

    def test_native_kernel_includes_docker_and_nested_kvm(self):
        self.run_build()
        fragment = ROOT / "scripts/build/dind-kernel.config"
        required = {line.strip() for line in fragment.read_text().splitlines()
                    if line.strip() and not line.lstrip().startswith("#")}
        required.update({"VETH", "IPV6", "INOTIFY_USER", "KVM", "KVM_INTEL", "KVM_AMD"})
        builtins = set((self.output / "kernel.config").read_text().splitlines())
        self.assertEqual({f"CONFIG_{key}=y" for key in required} - builtins, set())

    def test_native_kernel_enables_tickless_idle(self):
        self.run_build()
        builtins = set((self.output / "kernel.config").read_text().splitlines())
        self.assertIn("CONFIG_NO_HZ_IDLE=y", builtins)

    def test_fresh_builds_publish_verified_artifacts_from_the_cached_source(self):
        self.run_build()
        first = self.outputs()
        self.assertEqual(first.keys(), ARTIFACTS)
        self.assertEqual(first["vmlinux"], b"fixture kernel")
        self.assertNotIn(str(self.fixture).encode(), first["build-info.txt"])
        digest = hashlib.sha256(self.patch.read_bytes()).hexdigest()
        self.assertIn(f"{digest}  boxlite-anon-rss.patch", first["build-info.txt"].decode().splitlines())
        for line in first["SHA256SUMS"].decode().splitlines():
            digest, name = line.split()
            self.assertEqual(digest, hashlib.sha256(first[name]).hexdigest())
        self.run_build()
        self.assertEqual(first, self.outputs())
        self.assertEqual(len(self.calls("curl")), 1)
        builds = {args[2] for args in self.calls("make") if args[-1] == "vmlinux"}
        self.assertEqual(len(builds), 2)
        for build in builds:
            self.assertEqual(Path(build[2:]).parent.parent, self.tmp)
        self.assertEqual(list(self.tmp.iterdir()), [])

    def test_patch_mismatch_stops_before_build(self):
        self.patch.write_text(self.patch.read_text().replace("fixture kernel", "other kernel"))
        self.run_build(expected=1)
        self.assertFalse(self.calls("make"))
        self.assertFalse(self.output.exists())

    def test_rejected_hosts_sources_and_kernels_publish_nothing(self):
        for mode, message in (("macos", "Linux host required"),
                              ("bad-download", "SHA256 mismatch"),
                              ("drop-config", "did not retain CONFIG_BLK_DEV_INITRD=y"),
                              ("wrong-entry", "unexpected kernel entry 0x200000")):
            with self.subTest(mode=mode):
                self.assertIn(message, self.run_build(mode=mode, expected=1).stderr)
                self.assertFalse(self.output.exists())
                self.assertEqual(list(self.tmp.iterdir()), [])
                self.assertEqual(self.cache.exists(), mode not in ("macos", "bad-download"))
        self.assertIn("positive integer", self.run_build("--jobs", "0", expected=1).stderr)

    def test_strip_vmlinux_uses_strip_debug_and_warns_when_unavailable(self):
        unstripped = self.run_build()
        self.assertIn("no x86_64-capable strip tool found", unstripped.stderr)
        self.assertEqual(self.outputs()["vmlinux"], b"fixture kernel")
        self.assertEqual(len(self.calls("readelf")), 1)

        strip_stub = self.bin / "x86_64-linux-gnu-strip"
        strip_stub.write_text(TOOL)
        strip_stub.chmod(0o755)
        stripped = self.run_build()
        self.assertNotIn("no x86_64-capable strip tool found", stripped.stderr)
        strip_calls = self.calls("x86_64-linux-gnu-strip")
        self.assertEqual(len(strip_calls), 1)
        self.assertEqual(strip_calls[0][0], "--strip-debug")
        self.assertTrue(strip_calls[0][1].endswith("/vmlinux"))
        # Second build verifies ELF both after compilation and after stripping.
        self.assertEqual(len(self.calls("readelf")), 3)
        artifacts = self.outputs()
        self.assertEqual(artifacts["vmlinux"], b"fixture kernel stripped")
        checksums = dict(line.split()[::-1] for line in artifacts["SHA256SUMS"].decode().splitlines())
        self.assertEqual(checksums["vmlinux"], hashlib.sha256(artifacts["vmlinux"]).hexdigest())

    def _remove_cross_tools(self):
        for name in ("x86_64-linux-gnu-gcc", "x86_64-linux-gnu-ld", "x86_64-linux-gnu-as"):
            (self.bin / name).unlink()

    def _install_native_binutils(self):
        for name in ("ld", "as"):
            (self.bin / name).write_text(TOOL)
            (self.bin / name).chmod(0o755)

    def test_native_x86_64_linux_falls_back_to_native_toolchain(self):
        self._remove_cross_tools()
        self._install_native_binutils()
        self.run_build(extra_env={"BOOT_TEST_MACHINE": "x86_64-unknown-linux-gnu"})
        make_calls = [args for args in self.calls("make") if args != ["--version"]]
        self.assertEqual(len(make_calls), 2)
        for args in make_calls:
            self.assertIn("CC=gcc", args)
            self.assertIn("CROSS_COMPILE=", args)
            self.assertNotIn("CC=x86_64-linux-gnu-gcc", args)
            self.assertNotIn("CROSS_COMPILE=x86_64-linux-gnu-", args)
        metadata = (self.output / "build-info.txt").read_text().splitlines()
        self.assertEqual([line for line in metadata if line.startswith("gcc=")], ["gcc=gcc fixture 1.0"])
        self.assertIn("ld=ld fixture 1.0", metadata)
        self.assertIn("make=make fixture 1.0", metadata)
        self.assertFalse(any(line.startswith("x86_64-linux-gnu-") for line in metadata))

    def test_native_fallback_rejects_mismatched_host_or_machine(self):
        self._remove_cross_tools()
        self._install_native_binutils()
        for label, mode, machine in (("non-x86_64", "arm64-native", "x86_64-unknown-linux-gnu"),
                                     ("musl-target", "", "x86_64-linux-musl"),
                                     ("arm64-target", "", "aarch64-linux-gnu")):
            with self.subTest(label=label):
                result = self.run_build(mode=mode, extra_env={"BOOT_TEST_MACHINE": machine}, expected=1)
                self.assertIn("missing x86_64-linux-gnu-gcc", result.stderr)
                self.assertFalse(self.output.exists())

    def test_native_fallback_requires_ld_and_as(self):
        self._remove_cross_tools()
        self._install_native_binutils()
        for missing in ("ld", "as"):
            with self.subTest(missing=missing):
                (self.bin / missing).unlink()
                result = self.run_build(extra_env={"BOOT_TEST_MACHINE": "x86_64-unknown-linux-gnu"}, expected=1)
                self.assertIn(f"missing {missing}", result.stderr)
                self.assertFalse(self.output.exists())
                (self.bin / missing).write_text(TOOL)
                (self.bin / missing).chmod(0o755)

    def test_partial_cross_toolchain_falls_back_to_complete_native_toolchain(self):
        (self.bin / "x86_64-linux-gnu-ld").unlink()
        self._install_native_binutils()
        self.run_build(extra_env={"BOOT_TEST_MACHINE": "x86_64-unknown-linux-gnu"})
        make_calls = [args for args in self.calls("make") if args != ["--version"]]
        self.assertEqual(len(make_calls), 2)
        for args in make_calls:
            self.assertIn("CC=gcc", args)
            self.assertIn("CROSS_COMPILE=", args)
            self.assertNotIn("CC=x86_64-linux-gnu-gcc", args)
            self.assertNotIn("CROSS_COMPILE=x86_64-linux-gnu-", args)
        metadata = (self.output / "build-info.txt").read_text().splitlines()
        self.assertEqual([line for line in metadata if line.startswith("gcc=")], ["gcc=gcc fixture 1.0"])
        self.assertIn("ld=ld fixture 1.0", metadata)
        self.assertFalse(any(line.startswith("x86_64-linux-gnu-") for line in metadata))


if __name__ == "__main__":
    unittest.main(verbosity=2)
