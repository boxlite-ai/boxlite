"""Exercise runtime release packaging without a native build."""

import json
import os
from pathlib import Path
import shutil
import stat
import subprocess
import tarfile
import tempfile
import unittest


ROOT = Path(__file__).resolve().parents[2]
BINARIES = ("boxlite-shim", "boxlite-guest", "guest-mke2fs", "guest-resize2fs")


class PackageRuntimeTest(unittest.TestCase):
    def setUp(self):
        self.workspace = Path(self.enterContext(tempfile.TemporaryDirectory()))
        self.scripts = self.workspace / "scripts" / "build"
        self.scripts.mkdir(parents=True)
        for name in ("package-runtime.sh", "cargo-runtime-dir.sh"):
            shutil.copyfile(ROOT / "scripts" / "build" / name, self.scripts / name)
        (self.workspace / "Cargo.toml").write_text('[workspace.package]\nversion = "0.1.0"\n')
        self.archive = self.workspace / "boxlite-runtime-v0.1.0-linux-x64-gnu.tar.gz"

        runtime = self.workspace / "out" / "runtime"
        runtime.mkdir(parents=True)
        for name in BINARIES:
            executable = runtime / name
            executable.write_text("#!/bin/sh\nexit 0\n")
            executable.chmod(0o755)
        firmware = runtime.parent / "firmware.so"
        firmware.write_bytes(b"runtime data")
        (runtime / "libkrunfw.so").symlink_to(firmware)

        cargo = self.workspace / "cargo"
        cargo.write_text(
            '#!/bin/sh\n'
            'case "$1" in\n'
            '  pkgid) if [ "$3" = boxlite-cli ]; then echo "${TEST_CLI_PACKAGE_ID:-$TEST_PACKAGE_ID}"; exit 0; fi; '
            'printf "%s\\n" "$TEST_PACKAGE_ID" ;;\n'
            '  build) printf "%s\\n" "$TEST_BUILD_MESSAGE" ;;\n'
            '  *) exit 2 ;;\n'
            'esac\n'
        )
        cargo.chmod(0o755)
        package_id = "path+file:///boxlite#0.1.0"
        self.env = dict(os.environ, PATH=f"{self.workspace}:{os.environ['PATH']}")
        self.env["TEST_PACKAGE_ID"] = package_id
        self.env["TEST_BUILD_MESSAGE"] = json.dumps({
            "reason": "build-script-executed",
            "package_id": package_id,
            "out_dir": str(runtime.parent),
        })

    def package(self, target="linux-x64-gnu"):
        return subprocess.run(
            ["bash", str(self.scripts / "package-runtime.sh"), target],
            env=self.env, capture_output=True, text=True, timeout=30, umask=0o077,
        )

    def test_build_leaves_only_a_host_readable_archive(self):
        before = set(self.workspace.iterdir())
        result = self.package()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(set(self.workspace.iterdir()) - before, {self.archive})
        self.assertEqual(oct(stat.S_IMODE(self.archive.stat().st_mode)), "0o644")
        with tarfile.open(self.archive) as archive:
            for executable in BINARIES:
                member = archive.getmember(f"boxlite-runtime/{executable}")
                self.assertTrue(member.isfile())
                self.assertEqual(member.mode, 0o755)
            firmware = archive.getmember("boxlite-runtime/libkrunfw.so")
            self.assertTrue(firmware.isfile())
            with archive.extractfile(firmware) as contents:
                self.assertEqual(contents.read(), b"runtime data")
            self.assertNotIn("boxlite-runtime/guest-initramfs.cpio", archive.getnames())
            self.assertNotIn("boxlite-runtime/guest-vmlinux", archive.getnames())

    @unittest.skipUnless(os.uname().sysname == "Linux", "Linux host binaries")
    def test_linux_runtime_keeps_separate_shims_and_manager(self):
        for name in ("build-runtime.sh", "build-shim.sh", "build-gvproxy.sh"):
            shutil.copyfile(ROOT / "scripts/build" / name, self.scripts / name)
        for name in ("common.sh", "colors.sh", "util.sh"):
            shutil.copyfile(ROOT / "scripts" / name, self.scripts.parent / name)

        # Stand in for the compilers and guest build. Run the real host build,
        # runtime assembly, stable link publication and archive scripts.
        cargo = self.workspace / "cargo"
        cargo.rename(self.workspace / "cargo-runtime")
        cargo.write_text(
            '#!/bin/bash\nset -eu\n'
            'if [[ " $* " != *" -p boxlite-shim "* ]]; then exec cargo-runtime "$@"; fi\n'
            'dir="target/$(uname -m)-unknown-linux-gnu/release"\nmkdir -p "$dir"\n'
            'if [[ " $* " == *" --no-default-features "* ]]; then mode=shared; else mode=embedded; fi\n'
            'printf %s "$mode" > "$dir/$mode"\nchmod +x "$dir/$mode"\n'
            'ln -f "$dir/$mode" "$dir/boxlite-shim"\n'
        )
        cargo.chmod(0o755)
        bridge = self.workspace / "src/deps/libgvproxy-sys/gvproxy-bridge"
        bridge.mkdir(parents=True)
        (bridge / "go-with-gvproxy-patch.sh").write_text(
            'set -eu\n[[ $1 == build ]]\nwhile [[ $1 != -o ]]; do shift; done\n'
            'printf manager > "$2"\nchmod +x "$2"\n'
        )
        for name in ("build-guest.sh", "build-guest-deps.sh"):
            (self.scripts / name).write_text(
                'set -eu\ncd "$PROJECT_ROOT"\nmkdir -p "target/$GUEST_TARGET/release"\n'
                'for name in boxlite-guest mke2fs resize2fs; do\n'
                '  cp "$PROJECT_ROOT/cargo" "target/$GUEST_TARGET/release/$name"\n'
                'done\n'
            )
        kernel = self.workspace / "kernel"
        kernel.write_bytes(b"\x7fELF\x02\x01" + bytes(12) + b"\x3e" + bytes(45))
        self.env.update(VMM_KERNEL=str(kernel), SKIP_SHIM_BUILD="0", SKIP_GUEST_BUILD="0")
        build = ["bash", str(self.scripts / "build-runtime.sh")]
        # Cargo hard-links unchanged outputs. Publish twice to cover incremental builds.
        for _ in range(2):
            result = subprocess.run(build, env=self.env, capture_output=True, text=True, timeout=30)
            self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        result = self.package()
        self.assertEqual(result.returncode, 0, result.stderr)
        profile = self.workspace / "target/release"
        with tarfile.open(self.archive) as archive:
            for binary, expected in (("boxlite-shim", b"embedded"),
                                     ("boxlite-shim-shared", b"shared"),
                                     ("boxlite-gvproxy", b"manager")):
                self.assertEqual((profile / "runtime" / binary).read_bytes(), expected)
                self.assertEqual(archive.extractfile(f"boxlite-runtime/{binary}").read(), expected)

        self.env["SKIP_SHIM_BUILD"] = "1"
        (profile / "boxlite-shim-shared").unlink()
        result = subprocess.run(build, env=self.env, capture_output=True, text=True, timeout=30)
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("boxlite-shim-shared", result.stdout)

    def test_local_archive_uses_cargo_without_tomllib(self):
        (self.workspace / "Cargo.toml").write_text("[workspace.package]\nversion = '0.16.3'\n")
        (self.workspace / "tomllib.py").write_text('raise ModuleNotFoundError("no tomllib on this interpreter")\n')
        self.env["PYTHONPATH"] = str(self.workspace)
        archive = self.workspace / "boxlite-runtime-v0.16.3-linux-x64-gnu.tar.gz"
        for fragment in ("0.16.3", "boxlite-cli@0.16.3"):
            with self.subTest(fragment=fragment):
                self.env["TEST_CLI_PACKAGE_ID"] = "path+file:///repo/cli#" + fragment
                result = self.package()
                self.assertEqual(result.returncode, 0, result.stderr)
                with tarfile.open(archive) as contents:
                    self.assertTrue(contents.getmember("boxlite-runtime/boxlite-shim").isfile())
                archive.unlink()

    def test_tar_failure_removes_temporary_output(self):
        tar = self.workspace / "tar"
        tar.write_text('#!/bin/sh\nprintf partial > "$2"\nexit 23\n')
        tar.chmod(0o755)
        before = set(self.workspace.iterdir())
        result = self.package()
        self.assertEqual(result.returncode, 23, result.stderr)
        self.assertEqual(set(self.workspace.iterdir()), before)

    def test_sidecar_assets_are_not_required_even_with_builder_files(self):
        boxlite_dir = self.workspace / "src" / "boxlite"
        boxlite_dir.mkdir(parents=True)
        (boxlite_dir / "build_initramfs.rs").write_text("// fixture\n")
        (boxlite_dir / "build_kernel.rs").write_text("// fixture\n")
        for target in ("linux-x64-gnu", "linux-arm64-gnu", "darwin-arm64"):
            with self.subTest(target=target):
                result = self.package(target)
                self.assertEqual(result.returncode, 0, result.stderr)
                archive_path = self.workspace / f"boxlite-runtime-v0.1.0-{target}.tar.gz"
                with tarfile.open(archive_path) as archive:
                    for executable in BINARIES:
                        self.assertTrue(archive.getmember(f"boxlite-runtime/{executable}").isfile())
                    self.assertNotIn("boxlite-runtime/guest-initramfs.cpio", archive.getnames())
                    self.assertNotIn("boxlite-runtime/guest-vmlinux", archive.getnames())
                archive_path.unlink()

    def test_excludes_stale_boot_sidecars_from_archive(self):
        runtime = self.workspace / "out" / "runtime"
        (runtime / "guest-vmlinux").write_bytes(b"stale kernel")
        (runtime / "guest-initramfs.cpio").write_bytes(b"stale initramfs")
        result = self.package()
        self.assertEqual(result.returncode, 0, result.stderr)
        with tarfile.open(self.archive) as archive:
            names = archive.getnames()
            for executable in BINARIES:
                self.assertTrue(archive.getmember(f"boxlite-runtime/{executable}").isfile())
            self.assertNotIn("boxlite-runtime/guest-initramfs.cpio", names)
            self.assertNotIn("boxlite-runtime/guest-vmlinux", names)
