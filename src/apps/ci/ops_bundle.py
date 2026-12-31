"""Build one deterministic cpctrl payload for a trusted checkout and pinned interpreter."""
import gzip
import hashlib
from importlib import metadata
import io
import json
import os
from pathlib import Path, PurePosixPath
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
    "ci/manual_inputs.py", "ci/privacy.py", "ci/ultra_tag.py",
    "ci/candidate.py", "Cargo.lock", "runner/src/next/store/schema.sql", "deploy/runner-image/Dockerfile",
    "ci/ops_bundle.py", "deploy/cpctrl/*.py", "deploy/jobs/*.py", "deploy/release/*.py",
    "deploy/kubernetes/*.py", "deploy/kubernetes/ultra-api-runtime.json",
    "deploy/certificates/*.py", "deploy/commerce/*.py",
    "deploy/envoy/config.json", "deploy/observability/collector.yaml",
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


def managed(output, pin):
    """Start without Git on a trusted Linux host from independently pinned release bytes."""
    def read(name):
        path = output / name
        if path.resolve() != path or not path.is_file():
            raise ValueError("unexpected management file path")
        return path.read_bytes()

    raw = read("management.json")
    if not re.fullmatch("[0-9a-f]{64}", pin) or sha256(raw) != pin:
        raise ValueError("untrusted management manifest")
    release = json.loads(raw)
    if (release["format"] != 1 or release["platform"] != "linux-x86_64"
            or platform.system() != "Linux" or platform.machine() != "x86_64"
            or release["python"] != platform.python_version()
            or not re.fullmatch("[0-9a-f]{40}", release["commit"])
            or not re.fullmatch("[0-9a-f]{40}", release["infra_tree"])
            or not re.fullmatch("[0-9a-f]{64}", release["infra_sha256"])):
        raise ValueError("incompatible management host or source")
    content = read(ARCHIVE)
    scaler = output / "cp-scaler"
    scaler_hash = sha256(read("cp-scaler"))
    if (release["files"] != {ARCHIVE: sha256(content), "cp-scaler": scaler_hash}
            or os.environ["CP_OPS_SHA256"] != release["files"][ARCHIVE]
            or not os.access(scaler, os.X_OK)):
        raise ValueError("management artifact mismatch")

    files = unpack(content)
    manifest = json.loads(files["ops.json"])
    if (manifest["format"] != 1 or manifest["commit"] != release["commit"]
            or manifest["python"] != release["python"]
            or manifest["dependencies"] != requirements(files["src/apps/infra/requirements.txt"])
            or manifest["files"] != {k: sha256(v) for k, v in files.items() if k != "ops.json"}
            or files["cpctrl"] != LAUNCHER or read("cpctrl") != LAUNCHER
            or files["ops.json"] != read("ops.json")
            or files["src/apps/ci/ops_bundle.py"] != Path(__file__).read_bytes()):
        raise ValueError("management launcher or dependencies differ from the approved build")
    os.environ.update(CP_INFRA_TREE=release["infra_tree"], CP_INFRA_SHA256=release["infra_sha256"],
                      CP_LOCAL_SCALER=str(scaler), CP_LOCAL_SCALER_HASH=scaler_hash,
                      PATH=str(output) + os.pathsep + os.environ["PATH"])
    return files, manifest


def unpack(content):
    files = {}
    with tarfile.open(fileobj=io.BytesIO(content), mode="r:gz") as tar:
        for item in tar:
            path = PurePosixPath(item.name)
            if (not item.isfile() or path.is_absolute() or ".." in path.parts
                    or str(path) != item.name or item.name in files):
                raise ValueError("invalid management archive")
            files[item.name] = tar.extractfile(item).read()
    return files


def operator_payload(root, commit, pin):
    """Verify the entire immutable tool before running it on an operator machine."""
    output = root / OUTPUT
    for name in ("management.json", ARCHIVE):
        path = output / name
        if path.resolve() != path or not path.is_file():
            raise ValueError("unsafe operator payload path")
    raw = (output / "management.json").read_bytes()
    if not re.fullmatch("[a-f0-9]{64}", pin) or sha256(raw) != pin:
        raise ValueError("untrusted management manifest")
    release = json.loads(raw)
    content = (output / ARCHIVE).read_bytes()
    if (release["format"] != 1 or release["platform"] != "linux-x86_64"
            or release["tag"] != "ops-" + commit or release["commit"] != commit
            or release["files"][ARCHIVE] != sha256(content)):
        raise ValueError("operator tool identity mismatch")
    files = unpack(content)
    manifest = json.loads(files["ops.json"])
    if (manifest["commit"] != commit or manifest["format"] != 1 or manifest["python"] != release["python"]
            or manifest["files"] != {k: sha256(v) for k, v in files.items() if k != "ops.json"}
            or files["cpctrl"] != LAUNCHER):
        raise ValueError("operator bundle differs from the approved source")
    return files, dict(manifest, python=platform.python_version()), release["files"][ARCHIVE]


def verify_source(root, commit, files):
    local, source = snapshot(root)
    # Python and Pulumi versions describe the CI host. Compare the entire source
    # inventory, including launcher and loader, independently of those versions.
    if (source["commit"] != commit or set(files) != set(local)
            or any(files[name] != local[name] for name in source["files"])):
        raise ValueError("operator checkout or bundle differs from the approved source")


def portable(root, commit, pin):
    """Retain the original checkout comparison for source installations."""
    result = operator_payload(root, commit, pin)
    verify_source(root, commit, result[0])
    return result


def checkout_tool(dest, commit):
    def git(*args):
        subprocess.run(["git", "-c", "core.hooksPath=/dev/null", *args],
                       check=True, stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL,
                       stderr=subprocess.DEVNULL, timeout=300)

    git("clone", "--single-branch", "--branch", "milion-boxes", "--no-tags",
        "--no-checkout", "https://github.com/boxlite-ai/boxlite.git", str(dest))
    git("-C", str(dest), "merge-base", "--is-ancestor", commit, "HEAD")
    git("-C", str(dest), "checkout", "--detach", commit)


def publication_source(root, commit, files, argv):
    """Only publishers need the detached checkout for candidate provenance."""
    while argv and argv[0].startswith("-"):
        argv = argv[2:] if argv[0] in ("--output", "--region", "--env") else argv[1:]
    if (not argv or "--help" in argv or "-h" in argv or argv[0] not in ("deploy", "release")
            or argv[:1] == ["release"] and argv[1:2] in (["status"], ["watch"], ["inspect"])):
        return root
    import fcntl
    dest = root / "source"
    with os.fdopen(os.open(root / "checkout.lock", os.O_CREAT | os.O_RDWR | os.O_NOFOLLOW, 0o600), "r+") as lock:
        fcntl.flock(lock, fcntl.LOCK_EX)
        if dest.is_symlink():
            raise ValueError("unsafe checkout path")
        if not dest.exists():
            with tempfile.TemporaryDirectory(dir=root) as tmp:
                checkout = Path(tmp) / "repo"
                try:
                    checkout_tool(checkout, commit)
                except (OSError, subprocess.SubprocessError):
                    sys.exit("cpctrl: cannot prepare publisher checkout; check Git, network and branch ancestry")
                verify_source(checkout, commit, files)
                checkout.rename(dest)
        else:
            verify_source(dest, commit, files)
    return dest


def update_operator(argv):
    import argparse
    parser = argparse.ArgumentParser(prog="cpctrl update", allow_abbrev=False)
    parser.add_argument("--package", type=Path, required=True)
    parser.add_argument("--sha256", required=True, help="independently approved cpctrl.pyz digest")
    args = parser.parse_args(argv)
    path = args.package
    if path.is_symlink() or not path.is_file() or path.stat().st_size > 16 * 1024 * 1024:
        parser.error("expected a regular cpctrl.pyz file")
    raw = path.read_bytes()
    if sha256(raw) != args.sha256:
        parser.error("installer digest mismatch; retain the previous tool")
    # Execute the exact verified bytes even if the download path changes.
    with tempfile.TemporaryDirectory() as tmp:
        installer = Path(tmp) / "cpctrl.pyz"
        installer.write_bytes(raw)
        sys.exit(subprocess.run([sys.executable, "-IB", str(installer)]).returncode)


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
    if "CP_MANAGEMENT_SHA256" in os.environ:
        files, manifest = managed(root / OUTPUT, os.environ["CP_MANAGEMENT_SHA256"])
    else:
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
