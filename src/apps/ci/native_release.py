"""Exercise release bytes on a clean builder with no cloud identity or registry push."""
import argparse
import json
import os
from pathlib import Path
import platform
import shutil
import subprocess
import tarfile
import tempfile
import uuid

from release import candidate, images, native_image


def check_disk(folder):
    disk = folder / "disk.raw"
    images.prepare_data_disk(disk)
    # Exercise readback against a truncated copy without allocating a second disk.
    with disk.open("r+b") as stream:
        stream.truncate(images.DATA_SIZE - 4096)
    try:
        images.verify_data_disk(disk)
    except ValueError:
        print("Verified fresh ext4 data disk and rejected truncation")
        return
    raise RuntimeError("accepted truncated disk")


def expect_failure(command, message):
    result = subprocess.run(command, capture_output=True, timeout=60, check=False)
    if result.returncode != 1 or message not in result.stderr:
        raise RuntimeError("unexpected service startup result")


def runner_package(folder, binary):
    archive = folder / "runner-next.tar.gz"
    images.package(binary, archive)
    images.verify(archive, binary)
    installed = folder / "runner-next"
    with tarfile.open(archive, "r:gz") as package:
        package.extract("runner-next", folder, filter="data")
    if images.verify(archive, installed) != "sha256:" + candidate.digest(binary):
        raise ValueError("Runner package differs from build")
    expect_failure([installed], b"usage: cp-runner CONFIG.json")
    with installed.open("ab") as stream:
        stream.write(b"corrupt")
    try:
        images.verify(archive, installed)
    except ValueError:
        print("Verified Native Runner startup, package and tamper rejection")
        return
    raise RuntimeError("accepted a modified installation")


def service_image(folder, binary, component):
    context = folder / component
    context.mkdir()
    shutil.copyfile(binary, context / "program")
    tag = f"cp-{component}-local:" + uuid.uuid4().hex
    subprocess.run(["docker", "buildx", "build", "--load", "--platform=linux/amd64",
                    "--build-arg", f"COMPONENT={component}", "-t", tag, "-f",
                    images.SOURCE / "Dockerfile", context], timeout=900, check=True)
    try:
        isolated = ["docker", "run", "--rm", "--network=none", "--read-only"]
        if component == "api":
            expect_failure([*isolated, tag], b"CP_ENV required")
            subprocess.run([*isolated, "--entrypoint", "python3", tag, "-IB", "-c",
                            "import os; assert os.getuid() == 65532"], timeout=60, check=True)
            print("Verified unprivileged API image and startup guard")
            return
        expect_failure([*isolated, tag], b"CP_SCALER_CONFIG required")
        test = ("import os; from ortools.linear_solver import pywraplp; "
                "assert os.getuid() == 65532; s = pywraplp.Solver.CreateSolver('GLOP'); "
                "x = s.NumVar(0, 2, 'x'); s.Maximize(x); "
                "assert s.Solve() == s.OPTIMAL and x.solution_value() == 2")
        subprocess.run([*isolated, "--entrypoint", "python3", tag, "-IB", "-c", test],
                       timeout=60, check=True)
        print("Verified unprivileged Autoscaler image, startup guard and GLOP")
    finally:
        subprocess.run(["docker", "image", "rm", tag], timeout=60, check=True)


def runtime(folder, target):
    guest = target / "x86_64-unknown-linux-musl/release"
    sources = {"shim": target / "release/boxlite-shim", "guest": guest / "boxlite-guest",
               "guest-mke2fs": guest / "mke2fs", "guest-resize2fs": guest / "resize2fs",
               "kernel": target / "vmm/boot/x86_64/vmlinux"}
    out = target / "cp-native-runtime"
    pins = {}
    for key, dest in native_image.INPUTS.items():
        path = folder / Path(dest).name
        shutil.copy2(sources[key], path)
        native_image.check_elf(path)
        pins[key] = candidate.digest(path)
    commit = subprocess.check_output(["git", "rev-parse", "HEAD"], text=True).strip()
    (folder / "runtime.json").write_text(json.dumps(dict(commit=commit, files=pins), sort_keys=True))
    if out.exists():
        raise ValueError("use a fresh output directory for each runtime build")
    folder.rename(out)
    print("Verified five x86_64 runtime inputs for", commit)


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("check", choices=["disk", "services", "runtime"])
    args = parser.parse_args()
    if args.check != "disk" and (platform.system(), platform.machine()) != ("Linux", "x86_64"):
        raise ValueError("requires a Linux x86_64 builder")
    target = candidate.APPS.parents[1] / "target"
    target.mkdir(exist_ok=True)
    with tempfile.TemporaryDirectory(dir=target) as tmp:
        folder = Path(tmp)
        if args.check == "disk":
            check_disk(folder)
        elif args.check == "runtime":
            runtime(folder, target)
        else:
            release = Path(os.getenv("CARGO_TARGET_DIR", candidate.APPS / "target")) / "release"
            runner, scaler, api = release / "cp-runner", release / "autoscaler-next", release / "cp-api"
            for program in (runner, scaler, api):
                native_image.check_elf(program)
            runner_package(folder, runner)
            service_image(folder, api, "api")
            service_image(folder, scaler, "autoscaler")


if __name__ == "__main__":
    main()
