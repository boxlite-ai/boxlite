#!/usr/bin/env python3
"""Verify build_vmm_kernel() input-fingerprint checks without compiling Linux."""

import hashlib
import os
from pathlib import Path
import shutil
import struct
import subprocess
import tempfile
import unittest


ROOT = Path(__file__).resolve().parents[4]
BUILD_RUNTIME = ROOT / "scripts/build/build-runtime.sh"


def make_elf64_x86_64(payload: bytes = b"") -> bytes:
    """Build a minimal little-endian x86_64 ELF64 binary with an optional tag."""
    header = bytearray(64)
    header[0:4] = b"\x7fELF"
    header[4] = 2  # ELFCLASS64
    header[5] = 1  # ELFDATA2LSB
    struct.pack_into("<H", header, 18, 62)  # EM_X86_64
    return bytes(header) + payload


def sha256_of(path: Path) -> str:
    return hashlib.sha256(path.read_bytes()).hexdigest()


def load_build_runtime_lib() -> str:
    lines = BUILD_RUNTIME.read_text().splitlines(keepends=True)
    if not lines or lines[-1].strip() != 'main "$@"':
        raise AssertionError("expected build-runtime.sh to end with 'main \"$@\"'")
    return "".join(lines[:-1])


class RuntimeKernelFingerprintTests(unittest.TestCase):
    def setUp(self):
        self.temporary = tempfile.TemporaryDirectory(prefix="boxlite-runtime-kernel-test-")
        self.addCleanup(self.temporary.cleanup)
        self.fixture = Path(self.temporary.name)
        self.repo = self.fixture / "repo"

        scripts_build = self.repo / "scripts/build"
        scripts_build.mkdir(parents=True)
        shutil.copy(ROOT / "scripts/common.sh", self.repo / "scripts/common.sh")
        shutil.copy(ROOT / "scripts/colors.sh", self.repo / "scripts/colors.sh")

        self.runtime_lib = scripts_build / "build-runtime.sh"
        self.runtime_lib.write_text(load_build_runtime_lib())

        inputs = self.repo / "src/vmm/boot"
        inputs.mkdir(parents=True)
        self.kernel_lock = inputs / "kernel.lock"
        self.kernel_config = inputs / "kernel.config"
        self.kernel_patch = inputs / "boxlite-anon-rss.patch"
        self.kernel_patch.write_text("patch fixture\n")
        self.build_script = scripts_build / "build-vmm-boot.sh"
        self.marker = self.fixture / "build-vmm-boot-called"

        self.kernel_lock.write_text("KERNEL_VERSION=6.12.0\n")
        self.kernel_config.write_text("CONFIG_X86_64=y\n")
        self.build_script.write_text(
            "#!/usr/bin/env bash\n"
            "set -euo pipefail\n"
            'echo called >> "$TEST_BUILD_MARKER"\n'
            'repo="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"\n'
            'out="$repo/target/vmm/boot/x86_64"\n'
            'mkdir -p "$out"\n'
            'cp "$TEST_ELF_SRC" "$out/vmlinux"\n'
            "python3 - \"$repo\" \"$out/build-info.txt\" <<'PY'\n"
            "import hashlib, pathlib, sys\n"
            "repo = pathlib.Path(sys.argv[1])\n"
            "inputs = [\n"
            '    ("kernel.lock", repo / "src/vmm/boot/kernel.lock"),\n'
            '    ("kernel.config", repo / "src/vmm/boot/kernel.config"),\n'
            '    ("boxlite-anon-rss.patch", repo / "src/vmm/boot/boxlite-anon-rss.patch"),\n'
            '    ("build-vmm-boot.sh", repo / "scripts/build/build-vmm-boot.sh"),\n'
            "]\n"
            'lines = [f"{hashlib.sha256(p.read_bytes()).hexdigest()}  {n}" for n, p in inputs]\n'
            'pathlib.Path(sys.argv[2]).write_text("\\n".join(lines) + "\\n")\n'
            "PY\n"
        )
        self.build_script.chmod(0o755)

        self.elf_src = self.fixture / "valid-vmlinux"
        self.elf_src.write_bytes(make_elf64_x86_64(b"fresh"))

        self.boot_dir = self.repo / "target/vmm/boot/x86_64"
        self.boot_dir.mkdir(parents=True)
        self.default_kernel = self.boot_dir / "vmlinux"
        self.build_info = self.boot_dir / "build-info.txt"

        self.stub_bin = self.fixture / "bin"
        self.stub_bin.mkdir()
        uname_stub = self.stub_bin / "uname"
        uname_stub.write_text("#!/bin/sh\nif [ \"$1\" = -m ]; then echo x86_64; else echo Linux; fi\n")
        uname_stub.chmod(0o755)

    def write_matching_build_info(self, overrides=None):
        entries = {
            "kernel.lock": sha256_of(self.kernel_lock),
            "kernel.config": sha256_of(self.kernel_config),
            "boxlite-anon-rss.patch": sha256_of(self.kernel_patch),
            "build-vmm-boot.sh": sha256_of(self.build_script),
        }
        if overrides:
            entries.update(overrides)
        lines = [
            "kernel_version=6.12.0",
            "host_arch=x86_64",
            "target=x86_64-linux-gnu",
            "gcc=gcc fixture 1.0",
            f"{entries['kernel.lock']}  kernel.lock",
            f"{entries['kernel.config']}  kernel.config",
            f"{entries['boxlite-anon-rss.patch']}  boxlite-anon-rss.patch",
            f"{entries['build-vmm-boot.sh']}  build-vmm-boot.sh",
        ]
        self.build_info.write_text("\n".join(lines) + "\n")

    def run_build_vmm_kernel(self, extra_env=None):
        env = {
            "PATH": f"{self.stub_bin}:{os.environ.get('PATH', '/usr/bin:/bin')}",
            "TEST_BUILD_MARKER": str(self.marker),
            "TEST_ELF_SRC": str(self.elf_src),
        }
        if extra_env:
            env.update(extra_env)
        command = [
            "bash",
            "-c",
            f'set -e; source "{self.runtime_lib}"; OS=linux; build_vmm_kernel',
        ]
        return subprocess.run(command, cwd=self.repo, env=env, text=True, capture_output=True, timeout=20)

    def build_calls(self) -> int:
        if not self.marker.exists():
            return 0
        return len(self.marker.read_text().splitlines())

    def reset_marker(self):
        if self.marker.exists():
            self.marker.unlink()

    def test_default_valid_kernel_with_matching_fingerprint_is_reused(self):
        self.default_kernel.write_bytes(make_elf64_x86_64())
        self.write_matching_build_info()

        result = self.run_build_vmm_kernel()
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn("Using pre-built VMM kernel", result.stdout)
        self.assertEqual(self.build_calls(), 0)

        # SKIP_VMM_KERNEL_BUILD=1 also reuses when fingerprints match.
        result = self.run_build_vmm_kernel({"SKIP_VMM_KERNEL_BUILD": "1"})
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertEqual(self.build_calls(), 0)

    def test_default_missing_or_mismatched_fingerprint_triggers_rebuild(self):
        cases = [
            ("missing-build-info", lambda: self.build_info.unlink() if self.build_info.exists() else None),
            ("kernel-lock-changed", lambda: self.kernel_lock.write_text("KERNEL_VERSION=6.12.1\n")),
            ("kernel-config-changed", lambda: self.kernel_config.write_text("CONFIG_X86_64=y\nCONFIG_FOO=y\n")),
            ("kernel-patch-changed", lambda: self.kernel_patch.write_text("different patch\n")),
            ("build-script-changed", lambda: self.build_script.write_text(self.build_script.read_text() + "# changed\n")),
            ("missing-field", lambda: self.build_info.write_text(
                f"{sha256_of(self.kernel_lock)}  kernel.lock\n"
                f"{sha256_of(self.kernel_config)}  kernel.config\n"
            )),
            ("malformed-digest", lambda: self.write_matching_build_info({"kernel.lock": "not-a-sha256"})),
            ("duplicate-entry", lambda: self.build_info.write_text(
                self.build_info.read_text() + f"{sha256_of(self.kernel_lock)}  kernel.lock\n"
            )),
        ]
        for label, mutate in cases:
            with self.subTest(label=label):
                self.reset_marker()
                stale_elf = make_elf64_x86_64(b"stale")
                self.default_kernel.write_bytes(stale_elf)
                self.kernel_lock.write_text("KERNEL_VERSION=6.12.0\n")
                self.kernel_config.write_text("CONFIG_X86_64=y\n")
                self.write_matching_build_info()
                mutate()

                result = self.run_build_vmm_kernel()
                self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
                self.assertEqual(self.build_calls(), 1)
                self.assertIn("stale", result.stdout + result.stderr)
                self.assertEqual(self.default_kernel.read_bytes(), self.elf_src.read_bytes())

                # Second call observes the refreshed build-info.txt and reuses without rebuilding.
                second = self.run_build_vmm_kernel()
                self.assertEqual(second.returncode, 0, second.stdout + second.stderr)
                self.assertIn("Using pre-built VMM kernel", second.stdout)
                self.assertEqual(self.build_calls(), 1)

    def test_default_stale_or_missing_fingerprint_fails_when_skip_set(self):
        cases = [
            ("missing-build-info", {}, lambda: self.build_info.unlink() if self.build_info.exists() else None),
            ("mismatched-fingerprint", {}, lambda: self.kernel_lock.write_text("KERNEL_VERSION=6.12.9\n")),
            ("missing-field", {}, lambda: self.build_info.write_text(
                f"{sha256_of(self.kernel_lock)}  kernel.lock\n"
            )),
            (
                "non-normalized-default-path",
                {"VMM_KERNEL": "target/vmm/boot/x86_64/../x86_64/vmlinux"},
                lambda: self.kernel_lock.write_text("KERNEL_VERSION=6.12.9\n"),
            ),
        ]
        for label, extra_env, mutate in cases:
            with self.subTest(label=label):
                self.reset_marker()
                self.default_kernel.write_bytes(make_elf64_x86_64(b"stale"))
                self.kernel_lock.write_text("KERNEL_VERSION=6.12.0\n")
                self.kernel_config.write_text("CONFIG_X86_64=y\n")
                self.write_matching_build_info()
                mutate()

                env = {"SKIP_VMM_KERNEL_BUILD": "1", **extra_env}
                result = self.run_build_vmm_kernel(env)
                self.assertNotEqual(result.returncode, 0, result.stdout + result.stderr)
                self.assertEqual(self.build_calls(), 0)
                self.assertIn("stale", result.stdout + result.stderr)

    def test_explicit_custom_vmm_kernel_skips_fingerprint_check(self):
        custom = self.fixture / "custom-vmlinux"
        custom.write_bytes(make_elf64_x86_64())
        # Ensure no build-info.txt exists beside custom kernel or default kernel.
        if self.build_info.exists():
            self.build_info.unlink()

        for extra_env in (
            {"VMM_KERNEL": str(custom)},
            {"VMM_KERNEL": str(custom), "SKIP_VMM_KERNEL_BUILD": "1"},
        ):
            with self.subTest(extra_env=extra_env):
                self.reset_marker()
                result = self.run_build_vmm_kernel(extra_env)
                self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
                self.assertIn(f"Using pre-built VMM kernel: {custom}", result.stdout)
                self.assertEqual(self.build_calls(), 0)


if __name__ == "__main__":
    unittest.main(verbosity=2)
