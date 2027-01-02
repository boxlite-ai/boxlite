"""Exercise the real build script's Linux seccomp profile selection."""

import os
import subprocess
import tempfile
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
SECCOMP_DIR = ROOT / "src/boxlite/resources/seccomp"
SECCOMP_MODULE = ROOT / "src/boxlite/seccomp_profile.rs"


class SeccompProfileSelectionTest(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls._tmpdir = tempfile.TemporaryDirectory()
        root = Path(cls._tmpdir.name)
        wrapper = root / "driver.rs"
        wrapper.write_text(
            f'#[path = r#"{SECCOMP_MODULE}"#]\n'
            "mod seccomp_profile;\n"
            "use seccomp_profile::{resolve_seccomp_profile, SeccompProfileResolution};\n"
            "use std::env;\n"
            "use std::path::Path;\n"
            "fn main() {\n"
            '    let seccomp_dir = env::var("SECCOMP_DIR").unwrap();\n'
            '    let target = env::var("TARGET").unwrap();\n'
            '    let target_os = env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();\n'
            '    let target_arch = env::var("CARGO_CFG_TARGET_ARCH").unwrap_or_default();\n'
            '    let target_env = env::var("CARGO_CFG_TARGET_ENV").unwrap_or_default();\n'
            '    let target_abi = env::var("CARGO_CFG_TARGET_ABI").unwrap_or_default();\n'
            '    let target_ptr = env::var("CARGO_CFG_TARGET_POINTER_WIDTH").unwrap_or_default();\n'
            "    match resolve_seccomp_profile(\n"
            "        Path::new(&seccomp_dir),\n"
            "        &target,\n"
            "        &target_os,\n"
            "        &target_arch,\n"
            "        &target_env,\n"
            "        &target_abi,\n"
            "        &target_ptr,\n"
            "    ) {\n"
            "        Ok(SeccompProfileResolution::SkipNonLinux { target_os }) => {\n"
            '            println!("SKIP:{target_os}");\n'
            "        }\n"
            "        Ok(SeccompProfileResolution::Exact(path)) => {\n"
            '            println!("EXACT:{}", path.file_name().unwrap().to_string_lossy());\n'
            "        }\n"
            "        Ok(SeccompProfileResolution::Canonical(path)) => {\n"
            '            println!("CANONICAL:{}", path.file_name().unwrap().to_string_lossy());\n'
            "        }\n"
            "        Err(msg) => panic!(\"{msg}\"),\n"
            "    }\n"
            "}\n"
        )
        cls._binary = root / "driver"
        subprocess.run(
            ["rustc", "--edition=2021", str(wrapper), "-o", str(cls._binary)],
            check=True,
            capture_output=True,
            text=True,
        )

    @classmethod
    def tearDownClass(cls):
        cls._tmpdir.cleanup()

    def _run(
        self,
        *,
        target: str,
        target_os: str,
        target_arch: str,
        target_env: str = "",
        target_abi: str = "",
        target_ptr: str = "64",
    ) -> subprocess.CompletedProcess[str]:
        env = dict(
            os.environ,
            SECCOMP_DIR=str(SECCOMP_DIR),
            TARGET=target,
            CARGO_CFG_TARGET_OS=target_os,
            CARGO_CFG_TARGET_ARCH=target_arch,
            CARGO_CFG_TARGET_ENV=target_env,
            CARGO_CFG_TARGET_ABI=target_abi,
            CARGO_CFG_TARGET_POINTER_WIDTH=target_ptr,
        )
        return subprocess.run(
            [str(self._binary)],
            check=False,
            env=env,
            capture_output=True,
            text=True,
        )

    def test_unimplemented_allow_all_profile_is_removed(self):
        self.assertFalse((SECCOMP_DIR / "unimplemented.json").exists())

    def test_exact_match_profiles(self):
        for target, env_name in [
            ("x86_64-unknown-linux-gnu", "gnu"),
            ("x86_64-unknown-linux-musl", "musl"),
            ("aarch64-unknown-linux-gnu", "gnu"),
            ("aarch64-unknown-linux-musl", "musl"),
        ]:
            res = self._run(
                target=target,
                target_os="linux",
                target_arch=target.split("-")[0],
                target_env=env_name,
            )
            self.assertEqual(res.returncode, 0, res.stdout + res.stderr)
            self.assertEqual(res.stdout.strip(), f"EXACT:{target}.json")

    def test_canonical_x86_64_vendor_triple_fallback(self):
        for target, env_name in [
            ("x86_64-alpine-linux-musl", "musl"),
            ("x86_64-redhat-linux-gnu", "gnu"),
        ]:
            res = self._run(
                target=target,
                target_os="linux",
                target_arch="x86_64",
                target_env=env_name,
            )
            self.assertEqual(res.returncode, 0, res.stdout + res.stderr)
            self.assertEqual(
                res.stdout.strip(),
                f"CANONICAL:x86_64-unknown-linux-{env_name}.json",
            )

    def test_non_linux_target_is_skipped_on_linux_host(self):
        res = self._run(
            target="x86_64-pc-windows-gnu",
            target_os="windows",
            target_arch="x86_64",
            target_env="gnu",
        )
        self.assertEqual(res.returncode, 0, res.stdout + res.stderr)
        self.assertEqual(res.stdout.strip(), "SKIP:windows")

    def test_x32_abi_does_not_match_lp64_profile(self):
        res = self._run(
            target="x86_64-unknown-linux-gnux32",
            target_os="linux",
            target_arch="x86_64",
            target_env="gnu",
            target_abi="x32",
            target_ptr="32",
        )
        self.assertNotEqual(res.returncode, 0, res.stdout + res.stderr)
        self.assertIn("refusing to compile an allow-all fallback", res.stderr)

    def test_aarch64_vendor_triple_fails_closed_with_arm64_limitation(self):
        res = self._run(
            target="aarch64-alpine-linux-musl",
            target_os="linux",
            target_arch="aarch64",
            target_env="musl",
        )
        self.assertNotEqual(res.returncode, 0, res.stdout + res.stderr)
        self.assertIn("refusing to compile an allow-all fallback", res.stderr)
        self.assertIn("shim syscall parity", res.stderr)
        self.assertNotIn("build with a supported Linux target such as 'aarch64", res.stderr)

    def test_unknown_target_fails_closed(self):
        res = self._run(
            target="riscv64gc-unknown-linux-gnu",
            target_os="linux",
            target_arch="riscv64",
            target_env="gnu",
        )
        self.assertNotEqual(res.returncode, 0, res.stdout + res.stderr)
        self.assertIn("refusing to compile an allow-all fallback", res.stderr)
        self.assertIn("src/boxlite/resources/seccomp/", res.stderr)


if __name__ == "__main__":
    unittest.main()
