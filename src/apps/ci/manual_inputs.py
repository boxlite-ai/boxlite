"""Transport only public Linux build outputs between branch CI and a private publisher."""
import argparse
import os
from pathlib import Path
import shutil
import stat
import subprocess
import sys
import tempfile
import zipfile

if __name__ == "__main__":
    apps = Path(__file__).resolve().parents[1]
    sys.path[:0] = [str(apps), str(apps / "deploy")]

from ci import candidate as builder, privacy, ultra_tag
from release import build_profile, candidate, native_image, state

WORKFLOW = ".github/workflows/control-plane.yml"
FILES = {"services": builder.PROGRAMS, "runtime": {
    key: Path(dest).name for key, dest in native_image.INPUTS.items()}}
LIMIT = 768 * 1024 * 1024


def head():
    return candidate.match("[0-9a-f]{40}", privacy.git("rev-parse", "HEAD").decode().strip())


def inventory(kind, sha, hashes):
    # Identify service values explicitly as checksums. Keep the native runtime format.
    if kind == "services":
        hashes = {name: {"sha256": checksum} for name, checksum in hashes.items()}
    return dict(commit=sha, files=hashes)


def export(kind, sha, source, output):
    # Copy only the exact ELF files. No logs, disks, configuration or credentials.
    output.mkdir(mode=0o700)
    hashes = {}
    for key, name in FILES[kind].items():
        src = source / name
        native_image.check_elf(src)
        dest = output / name
        shutil.copyfile(src, dest)
        privacy.artifact(dest)
        hashes[key] = candidate.digest(dest)
    record = inventory(kind, sha, hashes)
    if kind == "runtime" and state.read(source / "runtime.json") != record:
        raise ValueError("runtime build inventory changed")
    path = output / (kind + ".json")
    state.publish(path, record)
    privacy.artifact(path)


def pack(kind):
    sha = head()
    if (os.environ["GITHUB_REPOSITORY"] != ultra_tag.REPO or os.environ["GITHUB_SHA"] != sha
            or os.environ["GITHUB_EVENT_NAME"] != "push" or os.environ["CP_BUILDER_CONTEXT"] != "github-hosted"
            or os.environ["GITHUB_REF"] != "refs/heads/" + ultra_tag.BRANCH
            or os.environ["GITHUB_WORKFLOW_REF"] != f"{ultra_tag.REPO}/{WORKFLOW}@refs/heads/{ultra_tag.BRANCH}"):
        raise ValueError("expected a hosted branch build")
    privacy.git("diff", "--quiet", "HEAD")
    source = (Path(os.getenv("CARGO_TARGET_DIR") or candidate.APPS / "target") / "release"
              if kind == "services" else Path("target/cp-native-runtime"))
    export(kind, sha, source, Path("target/cp-manual-" + kind))


def unpack(archive, digest, output, kind, sha):
    if "sha256:" + candidate.digest(archive) != digest:
        raise ValueError("GitHub artifact checksum mismatch")
    names = set(FILES[kind].values()) | {kind + ".json"}
    output.mkdir(mode=0o700)
    with zipfile.ZipFile(archive) as package:
        entries = package.infolist()
        if (len(entries) != len(names) or set(package.namelist()) != names
                or sum(e.file_size for e in entries) > LIMIT):
            raise ValueError("unexpected release payload")
        for entry in entries:
            if (entry.orig_filename != entry.filename or entry.flag_bits & 1
                    or stat.S_IFMT(entry.external_attr >> 16) not in (0, stat.S_IFREG)):
                raise ValueError("invalid archive member")
            with package.open(entry) as src, (output / entry.filename).open("xb") as dst:
                shutil.copyfileobj(src, dst)
    pins = {}
    for key, name in FILES[kind].items():
        path = output / name
        native_image.check_elf(path)
        pins[key] = candidate.digest(path)
        path.chmod(0o700)
    if len(set(pins.values())) != len(pins) or state.read(output / (kind + ".json")) != inventory(kind, sha, pins):
        raise ValueError("unexpected commit or program digest")
    return pins


def retrieve(item, dest):
    number = candidate.match("[1-9][0-9]*", str(item["id"]))
    route = f"repos/{ultra_tag.REPO}/actions/artifacts/{number}/zip"
    with dest.open("xb") as archive:
        subprocess.run(["gh", "api", "--hostname", "github.com", route], stdout=archive,
                       stderr=subprocess.DEVNULL, timeout=600, check=True)


def fetch(sha, output, *, private=False):
    if head() != sha:
        raise ValueError("checkout differs from tool commit")
    pin = build_profile.approved_pin()
    if not pin and (private or "CP_MANUAL_PROFILE" in os.environ):
        raise ValueError("missing approved build profile SHA-256")
    run_id = ultra_tag.check_ci(sha)
    run = ultra_tag.api(f"actions/runs/{run_id}")
    attempt = int(run["run_attempt"])
    if run["id"] != run_id or run["head_sha"] != sha or not ultra_tag.successful(run):
        raise ValueError("workflow changed")
    jobs = ultra_tag.page(ultra_tag.api(f"actions/runs/{run_id}/attempts/{attempt}/jobs?per_page=100"), "jobs")
    artifacts = ultra_tag.page(ultra_tag.api(f"actions/runs/{run_id}/artifacts?per_page=100"), "artifacts")
    if (output.exists() or output.is_symlink() or not output.is_absolute() or output.resolve() != output
            or any((p / ".git").exists() for p in output.parents)):
        raise ValueError("use a new absolute directory")
    profile = None
    if pin:
        from cpctrl import workstation
        profile = build_profile.read_profile(pin, workstation.account)
    with tempfile.TemporaryDirectory(dir=output.parent) as tmp:
        stage = Path(tmp) / "inputs"
        stage.mkdir(mode=0o700)
        pins = {}
        for kind in FILES:
            job, = [j for j in jobs if j["name"] == "manual-" + kind]
            item, = [a for a in artifacts if a["name"] == f"cp-manual-{kind}-{sha}-{attempt}"]
            if (not ultra_tag.successful(job) or job["run_id"] != run_id or job["head_sha"] != sha
                    or item["expired"] or item["workflow_run"]["id"] != run_id
                    or item["workflow_run"]["head_sha"] != sha or not 0 < item["size_in_bytes"] <= LIMIT):
                raise ValueError("missing verified manual build")
            archive = Path(tmp) / (kind + ".zip")
            retrieve(item, archive)
            pins[kind] = unpack(archive, item["digest"], stage / kind, kind, sha)
        values = dict(programs={k: dict(commit=sha, sha256=v) for k, v in pins["services"].items()},
                      native=pins["runtime"])
        state.publish(stage / "pins.json", values)
        if profile:
            build_profile.restore(profile, stage, values)
        if head() != sha:
            raise ValueError("checkout changed")
        stage.rename(output)
    return dict(status="VERIFIED", sha=sha, run_id=run_id, attempt=attempt, profile_verified=bool(profile))


if __name__ == "__main__":
    parser = argparse.ArgumentParser()
    parser.add_argument("command", choices=["services", "runtime", "fetch"])
    args = parser.parse_args()
    try:
        if args.command == "fetch":
            result = fetch(head(), Path(os.environ["CP_MANUAL_DIR"]))
            print(f"Verified {result['sha']} from Actions run {result['run_id']}, attempt {result['attempt']}")
        else:
            pack(args.command)
    except (OSError, LookupError, TypeError, ValueError, subprocess.SubprocessError, zipfile.BadZipFile):
        sys.exit("Manual inputs blocked. Check branch CI, both artifacts, a fresh destination and any private profile settings.")
