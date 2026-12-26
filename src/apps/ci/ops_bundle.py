"""Build one deterministic cpctrl payload for a trusted checkout and pinned interpreter."""
import gzip
import hashlib
from importlib import metadata
import io
import json
import os
from pathlib import Path
import platform
import re
import runpy
import subprocess
import sys
import tarfile
import tempfile


OUTPUT = Path("target/cp-ops")
ARCHIVE = "cpctrl.tar.gz"
LAUNCHER = b'#!/bin/sh\nexec python3 -IB src/apps/ci/ops_bundle.py run "$@"\n'
PATTERNS = (
    "ci/ops_bundle.py", "deploy/cpctrl/*.py", "deploy/jobs/*.py", "deploy/release/*.py",
    "deploy/kubernetes/*.py", "deploy/envoy/config.json", "deploy/observability/collector.yaml",
    "deploy/observability/hyperdx.json", "infra/*.py", "infra/*/*.py", "infra/*/Pulumi*.yaml",
    "infra/requirements.txt", "migrations/*.sql",
    "deploy/runner-image/runner-next.service", "deploy/runner-image/runner-metadata",
    "deploy/runner-image/native-runner.service", "deploy/runner-image/native_boot.py",
    "deploy/runner-image/mock-runner-env", "deploy/runner-image/ultra-first-boot",
    "deploy/scripts/install-runner-next",
)


def sha256(data):
    return hashlib.sha256(data).hexdigest()


def requirements(raw):
    versions = {}
    for line in raw.decode().splitlines():
        name = re.split(r"[=<>]", line)[0].strip()
        if not name or name.startswith("#"):
            continue
        try:
            versions[name] = metadata.version(name)
        except metadata.PackageNotFoundError:
            # The standalone CLI only requires the stdlib. Pulumi runs in a separate process.
            versions[name] = None
    return versions


def snapshot(root):
    commit = subprocess.check_output(["git", "rev-parse", "HEAD"], cwd=root, text=True).strip()
    files = {"cpctrl": LAUNCHER}
    for pattern in PATTERNS:
        matches = sorted((root / "src/apps").glob(pattern))
        if not matches:
            raise ValueError(f"missing ops sources for {pattern}")
        for path in matches:
            if path.parent.name == "tests":
                continue
            if path.resolve() != path or not path.is_file():
                raise ValueError("expected regular ops source files")
            files[path.relative_to(root).as_posix()] = path.read_bytes()
    if "src/apps/deploy/cpctrl/__main__.py" not in files:
        raise ValueError("missing cpctrl entry point")
    manifest = dict(format=1, commit=commit, python=platform.python_version(),
                    dependencies=requirements(files["src/apps/infra/requirements.txt"]),
                    files={name: sha256(data) for name, data in files.items()})
    files["ops.json"] = (json.dumps(manifest, sort_keys=True, indent=2) + "\n").encode()
    return files, manifest


def archive(files):
    buffer = io.BytesIO()
    with gzip.GzipFile(filename="", mode="wb", fileobj=buffer, mtime=0, compresslevel=6) as gz:
        with tarfile.open(mode="w", fileobj=gz, format=tarfile.USTAR_FORMAT) as tar:
            for name, data in sorted(files.items()):
                member = tarfile.TarInfo(name)
                member.size = len(data)
                member.mode = 0o755 if name == "cpctrl" else 0o644
                tar.addfile(member, io.BytesIO(data))
    return buffer.getvalue()


def build(output, files):
    data = archive(files)
    checksum = f"{sha256(data)}  {ARCHIVE}\n"
    output.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(dir=output) as tmp:
        for name, payload in ((ARCHIVE, data), (ARCHIVE + ".sha256", checksum.encode()),
                              ("ops.json", files["ops.json"]), ("cpctrl", LAUNCHER)):
            path = Path(tmp) / name
            path.write_bytes(payload)
            path.chmod(0o755 if name == "cpctrl" else 0o644)
            path.replace(output / name)
    return checksum.strip()


def verify(output, files, pin):
    # A sidecar delivered with the archive cannot authorize its own contents.
    if (not re.fullmatch("[0-9a-f]{64}", pin) or sha256((output / ARCHIVE).read_bytes()) != pin
            or sha256(archive(files)) != pin or (output / "cpctrl").read_bytes() != LAUNCHER
            or (output / "ops.json").read_bytes() != files["ops.json"]):
        raise ValueError("untrusted ops bundle, checkout or dependency version")


def run(root, files, manifest):
    stage = root / "apps/infra/.mstage.config.json"
    if stage.resolve() != stage:
        raise ValueError("unexpected configuration path")
    os.environ.update(CP_OPS_ISOLATED="1", CP_OPS_COMMIT=manifest["commit"], CP_OPS_PYTHON=manifest["python"],
                      CP_MSTAGE_PATH=str(stage))
    # Execute precisely the bytes just verified, even if another job replaces the checkout.
    with tempfile.TemporaryDirectory(prefix="cpctrl-") as tmp:
        for name, data in files.items():
            path = Path(tmp) / name
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_bytes(data)
        apps = Path(tmp) / "src/apps"
        sys.path[:0] = [str(apps / "deploy"), str(apps)]
        os.environ["PYTHONPATH"] = os.pathsep.join(sys.path[:2])
        sys.argv = ["cpctrl", *sys.argv[2:]]
        runpy.run_module("cpctrl", run_name="__main__")


def main():
    root = Path.cwd()
    files, manifest = snapshot(root)
    if sys.argv[1:] == ["build"]:
        print(build(OUTPUT, files))
        return
    verify(OUTPUT, files, os.environ.get("CP_OPS_SHA256", ""))
    if sys.argv[1:] == ["verify"]:
        print("Verified", manifest["commit"], os.environ["CP_OPS_SHA256"])
    elif sys.argv[1:2] == ["run"]:
        run(root, files, manifest)
    else:
        raise ValueError("expected build, verify or run")


if __name__ == "__main__":
    try:
        main()
    except (OSError, ValueError, subprocess.CalledProcessError) as exc:
        sys.exit(f"cpctrl: {exc}")
