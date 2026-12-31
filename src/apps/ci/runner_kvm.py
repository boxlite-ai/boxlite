"""Stage the native Runner runtime and require a real guest lifecycle on KVM."""
import argparse
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile

ROOT = Path(__file__).resolve().parents[3]


def stage_runtime(dest):
    source = Path(os.environ.get("BOXLITE_RUNTIME_DIR", ROOT / "target/cp-native-runtime"))
    for name in ("boxlite-shim", "boxlite-guest", "guest-mke2fs", "guest-resize2fs",
                 "mke2fs", "debugfs"):
        binary = source / name
        # Native releases carry the guest tools. Host disk preparation also
        # needs e2fsprogs in the Runtime search path, even on a fresh host.
        if name in ("mke2fs", "debugfs") and not binary.exists():
            binary = Path(shutil.which(name) or f"/usr/sbin/{name}")
        if not binary.is_file() or not os.access(binary, os.X_OK):
            sys.exit(f"Missing executable for Runner KVM: {binary}")
        (dest / name).symlink_to(binary.resolve())


def main():
    parser = argparse.ArgumentParser()
    mode = parser.add_mutually_exclusive_group()
    mode.add_argument("--nested", action="store_true")
    mode.add_argument("--api", action="store_true")
    mode.add_argument("--snapshot", action="store_true")
    options = parser.parse_args()
    if options.snapshot:
        crate, target = "boxlite", "--features native --test app_snapshot_e2e"
        test = "kvm_e2e::runner_snapshot_create"
    elif options.api:
        crate, target = "cp-integration-tests", "--test api_runner_kvm"
        test = "http_create_stop_start_destroy_qcow2"
    else:
        crate, target = "cp-runner", "--lib"
        suffix = "nested_kvm" if options.nested else "native_shim_qcow2"
        test = f"next::tests::api::api_mock_tcp_{suffix}"
    if os.environ.get("BOXLITE_DEPS_STUB"):
        sys.exit("Unset BOXLITE_DEPS_STUB for Runner KVM")
    groups = Path(os.environ.get("RUNNER_CGROUP_PARENT", ""))
    parent = groups if groups.exists() else groups.parent
    if not options.snapshot and (not groups.is_absolute() or not (parent / "cgroup.controllers").is_file()
                                 or not os.access(parent, os.W_OK)):
        sys.exit("Set RUNNER_CGROUP_PARENT to Runtime's absolute BoxLite cgroup v2 directory")
    with tempfile.TemporaryDirectory() as runtime:
        stage_runtime(Path(runtime))
        args = f"{target} {test} -- --ignored --exact --nocapture --format pretty"
        command = ["make", "cp-test", f"CRATE={crate}", f"CP_TEST_ARGS={args}",
                   f"BOXLITE_RUNTIME_DIR={runtime}"]
        if options.snapshot:
            command.append("CP_MANIFEST=--manifest-path Cargo.toml --locked")
        result = subprocess.run(
            command, cwd=ROOT,
            stdout=subprocess.PIPE, text=True,
        )
        print(result.stdout, end="")
        if result.returncode or "test result: ok. 1 passed; 0 failed; 0 ignored;" not in result.stdout:
            sys.exit(f"Runner KVM requires one passing test: {test}")
        if options.snapshot and not all(f"snapshot restored {label} " in result.stdout
                                        for label in ("first", "second")):
            sys.exit("Missing first or second in-memory snapshot restore evidence")


if __name__ == "__main__":
    main()
