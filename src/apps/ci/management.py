"""Package the tested Linux admin tools without a cloud identity or checkout on the VM."""
import json
import os
from pathlib import Path
import platform
import re
import subprocess
import sys
import tempfile

if __name__ == "__main__":
    apps = Path(__file__).resolve().parents[1]
    sys.path[:0] = [str(apps), str(apps / "deploy")]

from ci import ops_bundle, privacy
from release.native_image import check_elf


def source(commit, files):
    if not re.fullmatch("[0-9a-f]{40}", commit) or privacy.git("rev-parse", "HEAD").decode().strip() != commit:
        raise ValueError("management checkout moved")
    privacy.git("diff", "--exit-code", "--quiet", commit)
    names = set(privacy.git("ls-files", "-z", "src/apps").decode().split("\0"))
    if set(files) - {"cpctrl", "ops.json"} - names:
        raise ValueError("untracked management source")
    return dict(infra_tree=privacy.git("rev-parse", "HEAD^{tree}").decode().strip(),
                infra_sha256=ops_bundle.sha256(privacy.git("archive", "HEAD", "src/apps/infra")))


def build(root, output, binary, commit):
    if platform.system() != "Linux" or platform.machine() != "x86_64":
        raise ValueError("Linux x86_64 builder required")
    files, manifest = ops_bundle.snapshot(root)
    if manifest["commit"] != commit or not all(manifest["dependencies"].values()):
        raise ValueError("expected the tested revision and installed infrastructure SDKs")
    pins = source(commit, files)
    if binary.is_symlink() or not binary.is_file():
        raise ValueError("expected a regular cp-scaler executable")
    check_elf(binary)
    output.parent.mkdir(exist_ok=True, parents=True)
    if output.exists() or output.is_symlink():
        raise ValueError("fresh management output required")
    with tempfile.TemporaryDirectory(dir=output.parent) as work:
        stage = Path(work) / "payload"
        stage.mkdir()
        assets = {ops_bundle.ARCHIVE: ops_bundle.archive(files), "cp-scaler": binary.read_bytes()}
        release = dict(format=1, commit=commit, tag="ops-" + commit, platform="linux-x86_64",
                       python=manifest["python"], files={k: ops_bundle.sha256(v) for k, v in assets.items()},
                       **pins)
        assets["management.json"] = (json.dumps(release, sort_keys=True, indent=2) + "\n").encode()
        digest = ops_bundle.sha256(assets["management.json"])
        assets["management.sha256"] = (digest + "\n").encode()
        # Only publish an allowlist. Even an ignored file in the build directory
        # must not be picked up by the CI artifact uploader.
        for name, data in assets.items():
            path = stage / name
            path.write_bytes(data)
            privacy.artifact(path)
        stage.rename(output)
    return digest


if __name__ == "__main__":
    try:
        binary = Path(os.environ.get("CARGO_TARGET_DIR", "src/apps/target")) / "release/cp-scaler"
        pin = build(Path.cwd(), Path("target/cp-management"), binary, os.environ["GITHUB_SHA"])
        print("CP_MANAGEMENT_SHA256=" + pin)
    except (OSError, KeyError, ValueError, subprocess.SubprocessError):
        sys.exit("Management build blocked. Check the tested revision, platform, dependencies and privacy gate.")
