"""Install from a verified, standalone Mac zipapp or a source checkout."""
import argparse
import fcntl
import json
import os
from pathlib import Path
import re
import shutil
import stat
import subprocess
import sys
import tempfile
import zipfile

PACKAGE = getattr(globals().get("__loader__"), "archive", None)
if PACKAGE:
    import ops_bundle
    from mac_launcher import PATH_SETUP
else:
    if __name__ == "__main__":
        apps = Path(__file__).resolve().parents[1]
        sys.path[:0] = [str(apps), str(apps / "deploy")]
    from ci import manual_inputs, ops_bundle, ultra_tag
    from ci.mac_launcher import PATH_SETUP
    from release import candidate, state

MARKER = "# cpctrl portable operator v1"
LEGACY_MARKER = "# cpctrl local ultra launcher v1"


def _download(work, commit, pin):
    run, attempt, jobs = ultra_tag.evidence(commit, operator_only=True)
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
    if any(job["name"] == "operator" for job in jobs):
        if ultra_tag.evidence(commit, operator_only=True)[:2] != (run, attempt):
            raise ValueError("operator workflow changed; verify the new attempt")
    else:
        manual_inputs.recheck(commit, run, attempt)
    return payload


def _checkout(root, commit):
    ops_bundle.checkout_tool(root, commit)


def _launcher(root, loader, commit, pin, *, standalone=False):
    if any(c.isspace() for c in sys.executable):
        raise ValueError("use a Python interpreter without whitespace in its path")
    # The immutable launcher contains the verified loader. Never import from a
    # mutable working tree before validating the exact bytes being executed.
    return f"""#!{sys.executable} -IB
{MARKER}
import os, sys
from pathlib import Path
os.umask(0o077)
{PATH_SETUP}
try:
    root = Path({str(root)!r})
    os.environ['CP_OPERATOR_CWD'] = os.getcwd()
    loader = dict(__name__='operator_loader')
    exec(compile({loader!r}, 'operator-loader', 'exec'), loader)
    if sys.argv[1:2] == ['update'] and 'update_operator' in loader:
        loader['update_operator'](sys.argv[2:])
    if {standalone!r}:
        files, manifest, digest = loader['operator_payload'](root, {commit!r}, {pin!r})
        root = loader['publication_source'](root, {commit!r}, files, sys.argv[1:])
    else:
        files, manifest, digest = loader['portable'](root, {commit!r}, {pin!r})
    os.chdir(root)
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
            _sync(command.parent)
        # Swap a single file. Existing processes retain the old version directory.
        os.replace(staged, command)
        _sync(command.parent)


def _sync(directory):
    fd = os.open(directory, os.O_RDONLY)
    try:
        os.fsync(fd)
    finally:
        os.close(fd)


def _private(directory):
    directory.mkdir(mode=0o700, exist_ok=True)
    info = directory.lstat()
    if (not stat.S_ISDIR(info.st_mode) or info.st_uid != os.getuid() or info.st_mode & 0o077
            or directory.resolve() != directory):
        raise ValueError("expected a private directory owned by the current user")
    return directory


def _unpack_installer(archive, dest):
    with zipfile.ZipFile(archive) as payload:
        for name in ("management.json", ops_bundle.ARCHIVE):
            (dest / name).write_bytes(payload.read(name))


def install(home, commit, pin, *, package=None):
    if (not re.fullmatch("[0-9a-f]{40}", commit) or commit == "0" * 40
            or not re.fullmatch("[0-9a-f]{64}", pin)):
        raise ValueError("set CP_TOOL_COMMIT and the independent CP_TOOL_MANIFEST from the approved release")
    base = _private(home / ".boxlite-cpctrl")
    versions = _private(base / "tools")
    verify = ops_bundle.operator_payload if package else ops_bundle.portable
    with os.fdopen(os.open(versions / "install.lock", os.O_RDWR | os.O_CREAT | os.O_NOFOLLOW, 0o600), "r+") as lock:
        fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
        command = _command(home)
        root = versions / ("bundle-" + pin if package else pin)
        if root.is_symlink():
            raise ValueError("unsafe tool directory")
        if not root.exists():
            with tempfile.TemporaryDirectory(dir=versions) as tmp:
                work = Path(tmp)
                stage = work / "source"
                dest = stage / ops_bundle.OUTPUT
                if package:
                    dest.mkdir(parents=True)
                    _unpack_installer(package, dest)
                else:
                    payload = _download(work, commit, pin)
                    _checkout(stage, commit)
                    dest.mkdir(parents=True)
                    for name in ("management.json", ops_bundle.ARCHIVE):
                        shutil.copyfile(payload / name, dest / name)
                verify(stage, commit, pin)
                stage.rename(root)
                _sync(versions)
        files, _, _ = verify(root, commit, pin)
        _activate(command, _launcher(root, files["src/apps/ci/ops_bundle.py"], commit, pin,
                                    standalone=bool(package)))
    print("Verified and installed ~/.local/bin/cpctrl", commit)


def failure(exc):
    if isinstance(exc, BlockingIOError):
        return "another installation is running; wait for its result"
    if isinstance(exc, FileNotFoundError) and exc.filename in ("gh", "git"):
        return f"missing {exc.filename}; install it or use the approved standalone cpctrl.pyz"
    if isinstance(exc, (subprocess.CalledProcessError, subprocess.TimeoutExpired)):
        step = {"gh": "GitHub download or CI evidence; check gh auth status, gh api rate_limit and artifact expiry",
                "git": "Git checkout; check repository access and commit ancestry"}
        return step.get(exc.cmd[0], "launcher self-test; verify the approved package and Python installation")
    if isinstance(exc, (zipfile.BadZipFile, KeyError, json.JSONDecodeError)):
        return "invalid tool archive or metadata; download the approved artifact again"
    return str(exc) if type(exc) is ValueError else type(exc).__name__


def main():
    os.umask(0o077)
    try:
        if sys.version_info < (3, 11) or sys.platform not in ("darwin", "linux"):
            raise ValueError("expected Python 3.11 or newer on macOS or Linux")
        if PACKAGE:
            parser = argparse.ArgumentParser(description="Install the approved cpctrl for this user",
                                             allow_abbrev=False)
            parser.add_argument("--keep-legacy", action="store_true", help="save old launcher as cpctrl-legacy")
            if parser.parse_args().keep_legacy:
                os.environ["CP_KEEP_LEGACY"] = "1"
            with zipfile.ZipFile(PACKAGE) as package:
                release = json.loads(package.read("management.json"))
                pin = package.read("management.sha256").decode().strip()
            install(Path.home().resolve(), release["commit"], pin, package=PACKAGE)
        else:
            if sys.platform != "darwin":
                raise ValueError("source installation requires macOS")
            install(Path.home().resolve(), os.getenv("CP_TOOL_COMMIT", ""), os.getenv("CP_TOOL_MANIFEST", ""))
    except (OSError, ValueError, KeyError, TypeError, zipfile.BadZipFile, subprocess.SubprocessError) as exc:
        sys.exit("Operator installation blocked: " + failure(exc))


if __name__ == "__main__":
    main()
