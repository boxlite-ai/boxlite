"""Rehearse two mock Runner packages on the local CPU without a cloud client."""
from pathlib import Path
import os
import shutil
import subprocess
import tempfile

from release import candidate, images


def build(folder, version):
    env = dict(os.environ, CP_MOCK_VERSION=version)
    subprocess.run(["make", "cp-build", "CRATE=cp-integration-tests",
                    "CP_BUILD_ARGS=--bin mock-runner"], env=env, check=True)
    program = Path(env.get("CARGO_TARGET_DIR", candidate.APPS / "target")) / "debug/mock-runner"
    directory = folder / version
    directory.mkdir()
    installed = directory / "runner-next"
    shutil.copy2(program, installed)
    archive = directory / "runner-next.tar.gz"
    images.package(installed, archive)
    digest = images.verify(archive, installed)
    print(version, digest, "package", candidate.digest(archive), flush=True)
    return installed, archive, digest


def rehearse(folder):
    old = build(folder, "mock-v1")
    new = build(folder, "mock-v2")
    if old[2] == new[2]:
        raise RuntimeError("mock tags produced identical executables")
    for running, package in ((old, new), (new, old)):
        try:
            images.verify(package[1], running[0])
        except ValueError as error:
            if "executable differs" not in str(error):
                raise
        else:
            raise RuntimeError("accepted a package from a different version")
    for program, archive, expected in (old, new, old):
        measured = subprocess.check_output([program, "--digest"], text=True, timeout=20).strip()
        if measured != expected or images.verify(archive, program) != measured:
            raise RuntimeError("running mock executable does not match the package")
        print("verified mock process", measured)


if __name__ == "__main__":
    with tempfile.TemporaryDirectory(prefix="ultra-packages-") as tmp:
        try:
            rehearse(Path(tmp))
        finally:
            # Restore the ordinary local binary in Cargo's shared debug directory.
            subprocess.run(["make", "cp-build", "CRATE=cp-integration-tests",
                            "CP_BUILD_ARGS=--bin mock-runner"], check=True)
