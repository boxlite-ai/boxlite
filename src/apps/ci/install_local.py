"""Install a scoped Mac command from one committed, scanned ops bundle."""
import json
import os
from pathlib import Path
import stat
import sys
import tempfile

ROOT = Path.cwd()
APPS = ROOT / "src/apps"
sys.path[:0] = [str(APPS), str(APPS / "deploy")]
from ci import ops_bundle as bundle, privacy
from cpctrl import workstation as mac

MARKER = "# cpctrl local ultra launcher v1"


def pin_binary(source, directory):
    if not source.is_file():
        return "", ""
    if source.is_symlink() or source.resolve() != source or not os.access(source, os.X_OK):
        raise ValueError("unsafe local adapter")
    data = source.read_bytes()
    digest = bundle.sha256(data)
    path = directory / (source.name + "-" + digest)
    write(path, data, 0o700)
    return str(path), digest


def launcher(binding_hash, pin, loader, scaler, probe, transfer=None):
    # The verified loader lives inside this private launcher. Never import an
    # unverified Python file from a checkout that could have changed overnight.
    return f"""#!{sys.executable} -IB
{MARKER}
import hashlib, json, os, sys
from pathlib import Path
os.umask(0o077)
os.chdir({str(ROOT)!r})
os.environ['PATH'] = {str(Path(sys.executable).parent)!r} + ':/opt/homebrew/bin:/opt/homebrew/share/google-cloud-sdk/bin:/usr/local/bin:/usr/bin:/bin'
try:
    data = (Path.home() / '.boxlite-cpctrl/operator.json').read_bytes()
    if hashlib.sha256(data).hexdigest() != {binding_hash!r}:
        sys.exit('cpctrl: local binding changed')
    project = json.loads(data)['project']
    if os.environ.get('CP_ULTRA_PROJECT', project) != project:
        sys.exit('cpctrl: unexpected project')
    os.environ.update(CP_ULTRA_PROJECT=project, CP_OPS_SHA256={pin!r})
    sys._cpctrl_region_transfer = {transfer!r}
    os.environ["CP_LOCAL_SCALER"] = {scaler[0]!r}
    os.environ["CP_LOCAL_SCALER_HASH"] = {scaler[1]!r}
    os.environ["CP_LOCAL_PROBE"] = {probe[0]!r}
    os.environ["CP_LOCAL_PROBE_HASH"] = {probe[1]!r}
    sys.argv[1:1] = ['run', '--local-ultra']
    exec(compile({loader!r}, 'cpctrl-loader', 'exec'))
except Exception:
    sys.exit('cpctrl: local verification failed')
"""


def write(path, data, mode):
    with tempfile.NamedTemporaryFile(dir=path.parent, delete=False) as file:
        file.write(data)
        os.fchmod(file.fileno(), mode)
    os.replace(file.name, path)


def install():
    mac.check_host("ultra", mac.REGION)
    email = mac.account()
    files, manifest = bundle.snapshot(ROOT)
    pin = os.environ["CP_OPS_SHA256"]
    bundle.verify(bundle.OUTPUT, files, pin)
    if not all(manifest["dependencies"].values()):
        raise ValueError("install the Infra dependencies")
    if privacy.git("symbolic-ref", "HEAD").decode().strip() != privacy.BRANCH:
        raise ValueError("wrong checkout")
    for name, data in files.items():
        if name.startswith("src/") and privacy.git("show", manifest["commit"] + ":" + name) != data:
            raise ValueError("uncommitted source")
    privacy.artifact(bundle.OUTPUT / bundle.ARCHIVE)
    home = Path.home().resolve()
    base = mac.private(home / ".boxlite-cpctrl")
    path = base / "operator.json"
    if path.exists() or path.is_symlink():
        if path.is_symlink() or mac.verify_local(base, json.loads(path.read_bytes())["tool"]) != email:
            raise ValueError("operator changed")
    bin_dir = home / ".local/bin"
    bin_dir.mkdir(parents=True, exist_ok=True)
    for folder in (bin_dir.parent, bin_dir):
        if folder.resolve() != folder or folder.stat().st_uid != os.getuid() or folder.stat().st_mode & 0o022:
            raise ValueError("unsafe command directory")
    command = bin_dir / "cpctrl"
    if command.is_symlink() or (command.exists() and (
            not stat.S_ISREG(command.stat().st_mode) or command.stat().st_uid != os.getuid()
            or MARKER not in command.read_text().splitlines()[:2])):
        raise ValueError("refusing to overwrite another command")
    tool = dict(commit=manifest["commit"], sha256=pin, python=manifest["python"])
    mode = os.getenv("CP_LOCAL_MODE", "read-only")
    config = (json.dumps(mac.binding(email, tool, mode), sort_keys=True) + "\n").encode()
    # A subsequent workspace build must not replace a running release's tools.
    adapters = mac.private(base / "adapters")
    scaler = pin_binary(APPS / "target/debug/cp-scaler", adapters)
    probe = pin_binary(APPS / "target/debug/examples/ultra_probe", adapters)
    transfer = None
    if plan_id := os.getenv("CP_TRANSFER_REGION_PLAN"):
        from release import region_transfer
        if mode != "iam":
            raise ValueError("region transfer requires local IAM")
        transfer = region_transfer.pin(base, email, tool, plan_id)
    script = launcher(bundle.sha256(config), pin, files["src/apps/ci/ops_bundle.py"], scaler, probe, transfer)
    write(path, config, 0o600)
    write(command, script.encode(), 0o700)
    print("Installed ultra command", mode, manifest["commit"])


if __name__ == "__main__":
    try:
        install()
    except Exception as error:
        sys.exit("Local installation blocked: " + (str(error) if type(error) is ValueError else type(error).__name__))
