"""Install the reviewed Python operator CLI without rebuilding the Linux bundle."""
import fcntl
import os
from pathlib import Path
import re
import shutil
import stat
import subprocess
import sys
import tempfile
import zipfile

if __name__ == "__main__":
    apps = Path(__file__).resolve().parents[1]
    sys.path[:0] = [str(apps), str(apps / "deploy")]

from ci import manual_inputs, ops_bundle, privacy, ultra_tag
from cpctrl import workstation
from release import candidate, state

MARKER = "# cpctrl portable operator v1"
LEGACY_MARKER = "# cpctrl local ultra launcher v1"


def _download(work, commit, pin):
    run, attempt, jobs = ultra_tag.evidence(commit)
    item = manual_inputs.artifact(commit, "management", run, attempt, jobs, manual_inputs.artifacts_for(run))
    archive, payload = work / "management.zip", work / "management"
    manual_inputs.retrieve(item, archive)
    manual_inputs.extract(archive, item["digest"], payload,
                          {"management.json", "management.sha256", "cp-scaler", ops_bundle.ARCHIVE})
    manifest = payload / "management.json"
    if (candidate.digest(manifest) != pin or (payload / "management.sha256").read_bytes() != (pin + "\n").encode()
            or state.read(manifest)["files"] != {name: candidate.digest(payload / name)
                                                for name in ("cp-scaler", ops_bundle.ARCHIVE)}):
        raise ValueError("management archive disagrees with the independently approved digest")
    manual_inputs.recheck(commit, run, attempt)
    return payload


def _checkout(root, commit):
    # A private detached checkout keeps both manual_inputs.check_tool and git fetch
    # independent of the user's current branch, hooks and uncommitted changes.
    def git(*args):
        subprocess.run(["git", "-c", "core.hooksPath=/dev/null", *args], check=True,
                       stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, timeout=300)

    git("clone", "--single-branch", "--branch", ultra_tag.BRANCH, "--no-tags", "--no-checkout",
        "https://github.com/" + ultra_tag.REPO + ".git", str(root))
    git("-C", str(root), "merge-base", "--is-ancestor", commit, "HEAD")
    git("-C", str(root), "checkout", "--detach", commit)


def _launcher(root, loader, commit, pin):
    if any(c.isspace() for c in sys.executable):
        raise ValueError("use a Python interpreter without whitespace in its path")
    # The immutable launcher contains the verified loader. Never import from a
    # mutable working tree before validating the exact bytes being executed.
    return f"""#!{sys.executable} -IB
{MARKER}
import os, sys
from pathlib import Path
os.umask(0o077)
try:
    root = Path({str(root)!r})
    os.environ['CP_OPERATOR_CWD'] = os.getcwd()
    os.chdir(root)
    os.environ['PATH'] = {str(Path(sys.executable).parent)!r} + ':/opt/homebrew/bin:/opt/homebrew/share/google-cloud-sdk/bin:/usr/local/bin:/usr/bin:/bin'
    loader = dict(__name__='operator_loader')
    exec(compile({loader!r}, 'operator-loader', 'exec'), loader)
    files, manifest, digest = loader['portable'](root, {commit!r}, {pin!r})
    os.environ.update(CP_TOOL_MANIFEST={pin!r}, CP_OPS_SHA256=digest)
    sys.argv.insert(1, 'run')
    loader['run'](root, files, manifest)
except Exception:
    sys.exit('cpctrl: installed tool failed verification or execution')
""".encode()


def _command(home):
    directory = home / ".local/bin"
    for folder in (directory.parent, directory):
        folder.mkdir(mode=0o700, exist_ok=True)
        if folder.resolve() != folder or folder.stat().st_uid != os.getuid() or folder.stat().st_mode & 0o022:
            raise ValueError("unsafe command directory")
    command = directory / "cpctrl"
    _validate_command(command)
    return command


def _validate_command(command):
    if not command.exists() and not command.is_symlink():
        return None
    info = command.lstat()
    if not stat.S_ISREG(info.st_mode) or info.st_uid != os.getuid() or info.st_mode & 0o077:
        raise ValueError("another or unsafe ~/.local/bin/cpctrl exists")
    with command.open("rb") as current:
        current.readline(512)
        marker = current.readline(512).strip()
    if marker == MARKER.encode():
        return None
    if marker != LEGACY_MARKER.encode():
        raise ValueError("another ~/.local/bin/cpctrl exists")
    if os.getenv("CP_KEEP_LEGACY") != "1":
        raise ValueError("old ultra launcher detected, use CP_KEEP_LEGACY=1 to preserve it as cpctrl-legacy")
    legacy = command.with_name("cpctrl-legacy")
    if legacy.is_symlink() or (legacy.exists() and not legacy.samefile(command)):
        raise ValueError("refusing to replace an existing cpctrl-legacy")
    return legacy


def _activate(command, script):
    with tempfile.TemporaryDirectory(dir=command.parent) as tmp:
        staged = Path(tmp) / "cpctrl"
        staged.write_bytes(script)
        staged.chmod(0o700)
        subprocess.run([str(staged), "--help"], check=True, capture_output=True, timeout=30)
        legacy = _validate_command(command)
        if legacy and not legacy.exists():
            os.link(command, legacy, follow_symlinks=False)
            state.sync(command.parent)
        # Swap a single file. Existing processes retain the old version directory.
        os.replace(staged, command)
        state.sync(command.parent)


def install(home, commit, pin):
    if not privacy.is_commit_id(commit) or not re.fullmatch(candidate.HASH, pin):
        raise ValueError("set CP_TOOL_COMMIT and the independent CP_TOOL_MANIFEST from the approved release")
    base = workstation.private(home / ".boxlite-cpctrl")
    versions = workstation.private(base / "tools")
    with os.fdopen(os.open(versions / "install.lock", os.O_RDWR | os.O_CREAT | os.O_NOFOLLOW, 0o600), "r+") as lock:
        fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
        command = _command(home)
        root = versions / pin
        if root.is_symlink():
            raise ValueError("unsafe tool directory")
        if not root.exists():
            with tempfile.TemporaryDirectory(dir=versions) as tmp:
                work = Path(tmp)
                payload = _download(work, commit, pin)
                stage = work / "source"
                _checkout(stage, commit)
                dest = stage / ops_bundle.OUTPUT
                dest.mkdir(parents=True)
                for name in ("management.json", ops_bundle.ARCHIVE):
                    shutil.copyfile(payload / name, dest / name)
                ops_bundle.portable(stage, commit, pin)
                stage.rename(root)
                state.sync(versions)
        files, _, _ = ops_bundle.portable(root, commit, pin)
        _activate(command, _launcher(root, files["src/apps/ci/ops_bundle.py"], commit, pin))
    print("Verified and installed ~/.local/bin/cpctrl", commit)


if __name__ == "__main__":
    os.umask(0o077)
    try:
        if sys.platform != "darwin" or sys.version_info < (3, 11):
            raise ValueError("expected macOS with Python 3.11 or newer")
        install(Path.home().resolve(), os.getenv("CP_TOOL_COMMIT", ""), os.getenv("CP_TOOL_MANIFEST", ""))
    except (OSError, ValueError, KeyError, TypeError, zipfile.BadZipFile, subprocess.SubprocessError) as exc:
        reason = str(exc) if type(exc) is ValueError else type(exc).__name__
        sys.exit("Operator installation blocked: " + reason)
