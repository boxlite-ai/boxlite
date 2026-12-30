"""Transport only public Linux build outputs between branch CI and a private publisher."""
import argparse
from concurrent.futures import ThreadPoolExecutor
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

from ci import candidate as builder, ops_bundle, privacy, ultra_tag
from release import build_profile, candidate, native_image, state

WORKFLOW = ultra_tag.WORKFLOW
FILES = {"services": builder.PROGRAMS, "runtime": {
    key: Path(dest).name for key, dest in native_image.INPUTS.items()}}
LIMIT = 768 * 1024 * 1024


def head():
    return candidate.match("[0-9a-f]{40}", privacy.git("rev-parse", "HEAD").decode().strip())


def check_tool(sha):
    """A different source commit may change programs, never the installed tool inputs."""
    if not privacy.is_commit_id(sha):
        raise ValueError("expected a full source commit")
    tool = head()
    if tool != os.getenv("CP_OPS_COMMIT", tool):
        raise ValueError("checkout differs from tool commit")
    if sha == tool:
        return
    if os.getenv("CP_OPS_ISOLATED") != "1" or os.getenv("CP_OPS_COMMIT") != tool:
        raise ValueError("a verified tool is required for another commit")
    paths = [":(top,glob)src/apps/" + p for p in ops_bundle.PATTERNS]
    try:
        if privacy.git("--no-replace-objects", "cat-file", "-t", sha).strip() != b"commit":
            raise ValueError("expected a local commit object")
        for refs in ((tool, sha), (tool,)):
            privacy.git("--no-replace-objects", "diff", "--quiet", "--no-ext-diff",
                        "--no-textconv", *refs, "--", *paths)
        if privacy.git("ls-files", "--others", "--", *paths):
            raise ValueError("untracked tool sources")
    except subprocess.CalledProcessError:
        raise ValueError("source commit unavailable or tool inputs changed") from None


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


def hosted():
    sha = head()
    if (os.environ["GITHUB_REPOSITORY"] != ultra_tag.REPO or os.environ["GITHUB_SHA"] != sha
            or os.environ["GITHUB_EVENT_NAME"] != "push" or os.environ["CP_BUILDER_CONTEXT"] != "github-hosted"
            or os.environ["GITHUB_REF"] != "refs/heads/" + ultra_tag.BRANCH
            or os.environ["GITHUB_WORKFLOW_REF"] != f"{ultra_tag.REPO}/{WORKFLOW}@refs/heads/{ultra_tag.BRANCH}"):
        raise ValueError("expected a hosted branch build")
    privacy.git("diff", "--quiet", "HEAD")
    return sha


def source_dir(kind):
    if kind == "runtime":
        return Path("target/cp-native-runtime")
    return Path(os.getenv("CARGO_TARGET_DIR") or candidate.APPS / "target") / "release"


def pack(kind):
    export(kind, hosted(), source_dir(kind), Path("target/cp-manual-" + kind))


def extract(archive, digest, output, names):
    if archive.stat().st_size > LIMIT or "sha256:" + candidate.digest(archive) != digest:
        raise ValueError("GitHub artifact checksum mismatch")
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


def unpack(archive, digest, output, kind, sha):
    extract(archive, digest, output, set(FILES[kind].values()) | {kind + ".json"})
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


def artifact(sha, kind, run_id, attempt, jobs, artifacts, *, part=None):
    job = "management" if kind == "management" else "manual-" + kind
    ultra_tag.require_job(jobs, job, run_id, sha)
    label = "input-" + part if part else job
    item, = [a for a in artifacts if a["name"] == f"cp-{label}-{sha}-{attempt}"]
    if (item["expired"] is not False or item["workflow_run"]["id"] != run_id
            or item["workflow_run"]["head_sha"] != sha or not 0 < item["size_in_bytes"] <= LIMIT):
        raise ValueError("missing verified manual build")
    candidate.match("sha256:" + candidate.HASH, item["digest"])
    return item


def artifacts_for(run_id):
    return ultra_tag.page(ultra_tag.api(f"actions/runs/{run_id}/artifacts?per_page=100"), "artifacts")


def recheck(sha, run_id, attempt):
    run = ultra_tag.api(f"actions/runs/{run_id}")
    if (run["id"] != run_id or run["head_sha"] != sha or run["run_attempt"] != attempt
            or not ultra_tag.successful(run)):
        raise ValueError("workflow changed")


def unpack_part(archive, digest, output, part, sha):
    """Read only a service executable or the public Runtime inventory."""
    kind = "runtime" if part == "runtime" else "services"
    index = kind + ".json"
    names = {index}
    if kind == "services":
        names.add(builder.PROGRAMS[part])
    extract(archive, digest, output, names)
    record = state.read(output / index)
    pins = {}
    for name in FILES[kind]:
        value = record["files"][name]
        pins[name] = candidate.match(candidate.HASH, value["sha256"] if kind == "services" else value)
    if len(set(pins.values())) != len(pins) or record != inventory(kind, sha, pins):
        raise ValueError("inconsistent component inventory")
    if kind == "runtime":
        return pins
    path = output / builder.PROGRAMS[part]
    native_image.check_elf(path)
    if candidate.digest(path) != pins[part]:
        raise ValueError("component checksum mismatch")
    path.chmod(0o700)
    return {part: pins[part]}


def download(sha, kind, item, work, output, *, part=None):
    archive = work / ((part or kind) + ".zip")
    retrieve(item, archive)
    if part:
        return unpack_part(archive, item["digest"], output, part, sha)
    return unpack(archive, item["digest"], output, kind, sha)


def parts_available(artifacts):
    # A workflow run has one source commit. Never silently fall back on a
    # partial upload, mismatched attempt, or corrupt component archive.
    return any(a["name"].startswith("cp-input-") for a in artifacts)


def fetch(sha, output, *, private=False, component=None):
    if component is not None and component not in candidate.COMPONENTS:
        raise ValueError("unsupported release component")
    check_tool(sha)
    pin = build_profile.approved_pin()
    if not pin and (private or "CP_MANUAL_PROFILE" in os.environ):
        raise ValueError("missing approved build profile SHA-256")
    run_id, attempt, jobs = ultra_tag.evidence(sha)
    artifacts = artifacts_for(run_id)
    # Retain both full-archive gates for all clients, including compact reads.
    items = {kind: artifact(sha, kind, run_id, attempt, jobs, artifacts) for kind in FILES}
    parts = {}
    if component and parts_available(artifacts):
        parts = {"runtime": "runtime"}
        if component in builder.PROGRAMS:
            parts["services"] = component
        items = {kind: artifact(sha, kind, run_id, attempt, jobs, artifacts, part=part)
                 for kind, part in parts.items()}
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
        with ThreadPoolExecutor(max_workers=2) as pool:
            tasks = {kind: pool.submit(download, sha, kind, item, Path(tmp), stage / kind, part=parts.get(kind))
                     for kind, item in items.items()}
            pins = {kind: task.result() for kind, task in tasks.items()}
        values = dict(programs={k: dict(commit=sha, sha256=v) for k, v in pins.get("services", {}).items()},
                      native=pins["runtime"])
        state.publish(stage / "pins.json", values)
        if profile:
            build_profile.restore(profile, stage, values)
        recheck(sha, run_id, attempt)
        check_tool(sha)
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
