"""Package the public tool once. Never put a project, identity or SDK binary in the Mac zipapp."""
import json
import os
from pathlib import Path
import sys
import tempfile
import zipfile

if __name__ == "__main__":
    sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

from ci import ops_bundle, privacy


def build(root, source, commit, pin, destination):
    if not privacy.is_commit_id(commit):
        raise ValueError("expected the immutable tool revision")
    files = {}
    for name in ("management.json", "management.sha256", ops_bundle.ARCHIVE):
        path = source / name
        if path.resolve() != path or not path.is_file():
            raise ValueError("invalid management asset")
        files[name] = path.read_bytes()
    if (ops_bundle.sha256(files["management.json"]) != pin
            or files["management.sha256"] != (pin + "\n").encode()):
        raise ValueError("unexpected tool manifest")
    release = json.loads(files["management.json"])
    if (release["commit"] != commit or release["format"] != 1 or release["platform"] != "linux-x86_64"
            or release["tag"] != "ops-" + commit
            or release["files"][ops_bundle.ARCHIVE] != ops_bundle.sha256(files[ops_bundle.ARCHIVE])):
        raise ValueError("unexpected management payload")
    payload = ops_bundle.unpack(files[ops_bundle.ARCHIVE])
    ops_bundle.verify_source(root, commit, payload)
    files["ops_bundle.py"] = payload["src/apps/ci/ops_bundle.py"]
    files["mac_launcher.py"] = (root / "src/apps/ci/mac_launcher.py").read_bytes()
    files["__main__.py"] = (root / "src/apps/ci/install_operator.py").read_bytes()
    destination.parent.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(dir=destination.parent) as tmp:
        package = Path(tmp) / "cpctrl.pyz"
        with zipfile.ZipFile(package, "x") as out:
            for name, data in sorted(files.items()):
                privacy.inspect(data)
                out.writestr(zipfile.ZipInfo(name), data)
        digest = ops_bundle.sha256(package.read_bytes())
        package.replace(destination)
    return digest


if __name__ == "__main__":
    root = Path.cwd()
    dest = root / "target/cp-operator/cpctrl.pyz"
    digest = build(root, root / "target/cp-management", os.environ["GITHUB_SHA"],
                   os.environ["CP_TOOL_MANIFEST"], dest)
    privacy.artifact(dest)
    print("CP_INSTALLER_SHA256=" + digest)
