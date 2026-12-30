"""Restore public Linux binaries only from a fully admitted ancestor workflow."""
import argparse
from concurrent.futures import ThreadPoolExecutor
import hashlib
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import zipfile

if __name__ == "__main__":
    apps = Path(__file__).resolve().parents[1]
    sys.path[:0] = [str(apps), str(apps / "deploy")]

from ci import manual_inputs as manual, ops_bundle, privacy, ultra_tag
from release import candidate, native_image, state

SERVICES = set(manual.FILES["services"])
APPS = SERVICES | {"management"}
ALL = APPS | {"runtime"}


def consumers(path):
    """Unknown inputs invalidate everything. Runner also links the host library."""
    if path.startswith("src/apps/"):
        part = path.split("/")[2]
        if path.endswith(("/Cargo.toml", "/Cargo.lock")):
            return APPS
        if path == "src/apps/autoscaler/src/bin/cp-scaler.rs":
            return {"management"}
        if path == "src/apps/autoscaler/src/main.rs":
            return {"autoscaler"}
        if part in SERVICES:
            return {part, "management"} if part == "autoscaler" else {part}
        if path in ("src/apps/ci/ci_reuse.py", "src/apps/ci/manual_inputs.py",
                    "src/apps/ci/native_release.py", "src/apps/ci/ultra_tag.py"):
            return ALL
        # These are packaged or run afresh, outside the Rust build.
        if part in ("ci", "deploy", "infra", "local", "migrations", "tests", "bench"):
            return set()
        return APPS
    if path.startswith(("src/", "libs/", "sdks/", "openapi/")):
        return {"runner", "runtime"}
    if path.startswith(("docs/", "examples/", "apps/")) or path.endswith(".md"):
        return set()
    return ALL


def fingerprints(commit):
    # ls-tree includes mode, object ID (also submodule commits) and path.
    # Hashing the two complete snapshots covers deletes, renames and skipped pushes.
    if not privacy.is_commit_id(commit):
        raise ValueError("expected an immutable commit")
    hashes = {name: hashlib.sha256() for name in ALL}
    tree = privacy.git("--no-replace-objects", "ls-tree", "-r", "-z", commit)
    for record in tree.split(b"\0"):
        if record:
            path = record.split(b"\t", 1)[1].decode()
            for name in consumers(path):
                hashes[name].update(record + b"\0")
    return {name: value.hexdigest() for name, value in hashes.items()}


def scaler(archive, digest, output, sha):
    # Never import code from the old archive. The new cpctrl and its pinned
    # infrastructure snapshot are always packaged from the current checkout.
    manual.extract(archive, digest, output,
                   {"management.json", "management.sha256", "cp-scaler", ops_bundle.ARCHIVE})
    descriptor = output / "management.json"
    release = state.read(descriptor)
    if ((output / "management.sha256").read_bytes() != (candidate.digest(descriptor) + "\n").encode()
            or release["format"] != 1 or release["platform"] != "linux-x86_64"
            or release["commit"] != sha or release["tag"] != "ops-" + sha
            or release["files"] != {k: candidate.digest(output / k) for k in ("cp-scaler", ops_bundle.ARCHIVE)}):
        raise ValueError("invalid management payload")
    native_image.check_elf(output / "cp-scaler")
    (output / "cp-scaler").chmod(0o700)


def restore(kind, sha, work):
    recent = ultra_tag.api("actions/workflows/control-plane.yml/runs?"
                           f"branch={ultra_tag.BRANCH}&event=push&status=success&per_page=1")
    run, = recent["workflow_runs"]
    base = run["head_sha"]
    if not privacy.is_commit_id(base) or base == sha:
        raise ValueError("expected a previous commit")
    privacy.git("--no-replace-objects", "merge-base", "--is-ancestor", base, sha)
    before, after = fingerprints(base), fingerprints(sha)
    wanted = SERVICES if kind == "services" else {kind}
    selected = sorted(k for k in wanted if before[k] == after[k])
    if not selected:
        return []
    run_id, attempt, jobs = ultra_tag.evidence(base)
    if run["id"] != run_id or run["run_attempt"] != attempt:
        raise ValueError("prior attempt changed")
    item = manual.artifact(base, kind, run_id, attempt, jobs, manual.artifacts_for(run_id))
    archive, payload = work / "input.zip", work / "payload"
    manual.retrieve(item, archive)
    if kind == "management":
        scaler(archive, item["digest"], payload, base)
    else:
        pins = manual.unpack(archive, item["digest"], payload, kind, base)
    manual.recheck(base, run_id, attempt)

    stage = work / "verified"
    stage.mkdir()
    if kind == "runtime":
        for name in manual.FILES[kind].values():
            (payload / name).rename(stage / name)
        state.publish(stage / "runtime.json", manual.inventory(kind, sha, pins))
    else:
        for key in selected:
            name = "cp-scaler" if key == "management" else manual.FILES[kind][key]
            (payload / name).rename(stage / name)
    # One audited source per job. Every run uploads a new self-contained set,
    # so future restores need no links to older or expired artifacts.
    with Path(os.environ["GITHUB_STEP_SUMMARY"]).open("a") as log:
        print(f"Reused from commit {base}, run {run_id}, attempt {attempt}, archive {item['digest']}", file=log)
        for key in selected:
            print(f"- {key} inputs {after[key]}", file=log)
        for path in sorted(stage.iterdir()):
            if path.suffix != ".json":
                print(f"- {path.name} SHA-256 {candidate.digest(path)}", file=log)
    stage.rename(manual.source_dir(kind))
    return selected


def reuse(kind):
    sha = manual.hosted()
    dest = manual.source_dir(kind)
    if dest.exists() or dest.is_symlink():
        raise ValueError("expected fresh build directory")
    dest.parent.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(dir=dest.parent) as tmp:
        try:
            return restore(kind, sha, Path(tmp))
        except (OSError, LookupError, TypeError, ValueError, subprocess.SubprocessError, zipfile.BadZipFile):
            print("No verified previous payload available. Building from source.")
            return []


def verify(kind):
    # The independent native jobs read back exactly what was uploaded.
    sha = manual.hosted()
    run_id, attempt = int(os.environ["GITHUB_RUN_ID"]), int(os.environ["GITHUB_RUN_ATTEMPT"])
    jobs = ultra_tag.page(ultra_tag.api(f"actions/runs/{run_id}/attempts/{attempt}/jobs?per_page=100"), "jobs")
    artifacts = manual.artifacts_for(run_id)
    item = manual.artifact(sha, kind, run_id, attempt, jobs, artifacts)
    with tempfile.TemporaryDirectory() as tmp:
        work = Path(tmp)
        with ThreadPoolExecutor(max_workers=4) as pool:
            full = pool.submit(manual.download, sha, kind, item, work, work / "payload")
            checks = {}
            if manual.parts_available(artifacts):
                (work / "payloads").mkdir()
                for part in sorted(SERVICES) if kind == "services" else ["runtime"]:
                    compact = manual.artifact(sha, kind, run_id, attempt, jobs, artifacts, part=part)
                    checks[part] = pool.submit(manual.download, sha, kind, compact,
                                               work / "payloads", work / part, part=part)
            expected = full.result()
            for part, result in checks.items():
                if (result.result() != (expected if part == "runtime" else {part: expected[part]})
                        or state.read(work / part / (kind + ".json")) != manual.inventory(kind, sha, expected)):
                    raise ValueError("component and full CI archives differ")


if __name__ == "__main__":
    parser = argparse.ArgumentParser()
    parser.add_argument("command", choices=["reuse", "verify"])
    parser.add_argument("kind", choices=["services", "runtime", "management"])
    args = parser.parse_args()
    if args.command == "verify":
        verify(args.kind)
    else:
        restored = reuse(args.kind)
        with Path(os.environ["GITHUB_OUTPUT"]).open("a") as outputs:
            print("reused=" + " ".join(restored), file=outputs)
