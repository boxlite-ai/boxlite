"""Prepare one native component from verified CI inputs, then publish at most once."""
from contextlib import contextmanager
import os
from pathlib import Path
import subprocess
import tempfile
from types import SimpleNamespace
import uuid

from ci import candidate as builder, ultra_tag
from cpctrl import publisher, workstation
from release import build_profile, candidate, operator_progress, plan, state


def version(request_id):
    """Retries use the exact same create-only claim, even across restarts."""
    return "manual-v0.0.0-rc." + str(uuid.UUID(state.identifier(request_id)).int)


def _fetch_source(commit):
    # The installed tool has its own detached clone. Never switch the user's
    # working tree or invoke repository hooks as part of a publication.
    git = ["git", "--no-replace-objects", "-c", "core.hooksPath=/dev/null"]
    branch = ultra_tag.BRANCH
    for args in (["fetch", "--no-tags", "origin", f"refs/heads/{branch}:refs/remotes/origin/{branch}"],
                 ["merge-base", "--is-ancestor", commit, f"refs/remotes/origin/{branch}"]):
        subprocess.run(git + args, check=True, stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL,
                       stderr=subprocess.PIPE, timeout=300)


def _scope(directory):
    build_profile.private_path(directory)
    stat = directory.stat()
    if not directory.is_dir() or stat.st_uid != os.getuid() or stat.st_mode & 0o077:
        raise ValueError("private candidate directory required")
    if os.getenv("CP_MANUAL_PROFILE"):
        raise ValueError("remove the local build profile override")
    return dict(operator=workstation.operator(workstation.account()),
                tool=candidate.match(candidate.HASH, os.environ["CP_OPS_SHA256"]),
                tool_commit=candidate.match("[a-f0-9]{40}", os.environ["CP_OPS_COMMIT"]),
                profile=candidate.match(candidate.HASH, os.environ["CP_MANUAL_PROFILE_SHA256"]),
                destination=plan.digest([candidate.ULTRA_PROJECT, os.environ["CP_ULTRA_RELEASE_BUCKET"],
                                         os.environ["CP_ULTRA_REGISTRY"]]))


def _run(verb, req, **fields):
    return publisher.run(SimpleNamespace(verb=verb, env="ultra", local_ultra=False, managed_ultra=False,
                                         region=None, source_commit=req["sha"], version=req["tag"], **fields))


@contextmanager
def _build_paths(inputs):
    # The existing OCI/host verifier selects its signed trust roots via these
    # settings. The operator runs a single component per process.
    paths = dict(CP_NATIVE_RUNTIME_DIR=str(inputs / "runtime"), CP_RUNNER_TRUST_DIR=str(inputs / "trust"))
    before = {key: os.environ.get(key) for key in paths}
    os.environ.update(paths)
    try:
        yield
    finally:
        for key, value in before.items():
            if value is None:
                os.environ.pop(key, None)
            else:
                os.environ[key] = value


def _build(directory, req, *, preflight):
    inputs = directory / "inputs"
    component = req["component"]
    spec = inputs / "spec.json"
    if (inputs.resolve() != inputs or spec.is_symlink() or candidate.digest(spec) != req["spec_sha256"]
            or req["scope"] != _scope(directory)):
        raise ValueError("candidate inputs or operator changed")
    files = {}
    if component in builder.PROGRAMS:
        files[component] = inputs / "services" / builder.PROGRAMS[component]
    with _build_paths(inputs):
        return _run("publish-" + component, req, preflight=preflight, spec=spec, output_dir=directory / "receipt",
                    base_version=req["base_tag"], base_sha256=req["base_sha256"],
                    base_data_location=req["location"], **files)


def _identity(result, req, published):
    if (result["status"] != "VERIFIED" or result["tag"] != req["tag"] or result["sha"] != req["sha"]
            or result["published"] is not published):
        raise ValueError("candidate response did not match request")


def prepare(directory, component, commit, version, base_tag, base_sha256, data_location):
    """Download CI artifacts and verify destinations. No cloud write or tag reservation."""
    directory = Path(directory)
    scope = _scope(directory)
    if (any(directory.iterdir()) or component not in candidate.COMPONENTS
            or version == base_tag or data_location not in ("us", "us-east5")):
        raise ValueError("expected a new private workspace and one native component")
    req = dict(scope=scope, component=component, sha=candidate.match("[a-f0-9]{40}", commit),
               tag=candidate.match(publisher.VERSION, version), base_tag=candidate.match(publisher.VERSION, base_tag),
               base_sha256=candidate.match(candidate.HASH, base_sha256),
               location="us" if data_location == "us" else None)
    operator_progress.checkpoint("source")
    _fetch_source(commit)
    # Commit inputs and their provenance together. A failed preflight leaves
    # the request empty, and rename cannot replace a nonempty submission.
    with tempfile.TemporaryDirectory(dir=directory.parent) as scratch:
        stage = Path(scratch)
        inputs = stage / "inputs"
        operator_progress.checkpoint("inputs")
        ci = _run("fetch-inputs", req, output_dir=inputs, component=component)
        if ci["status"] != "VERIFIED" or ci["sha"] != commit or ci["profile_verified"] is not True:
            raise ValueError("unverified build inputs")
        req["spec_sha256"] = candidate.digest(inputs / "spec.json")
        operator_progress.checkpoint("preflight")
        result = _build(stage, req, preflight=True)
        _identity(result, req, False)
        state.publish(stage / "prepared.json", req)
        stage.rename(directory)
        state.sync(directory.parent)
    return dict(result, run_id=ci["run_id"], attempt=ci["attempt"])


def _unknown(req, exc):
    return dict(status="UNKNOWN", tag=req["tag"], sha=req["sha"], sha256=None,
                issue=operator_progress.diagnosis(exc),
                reason="candidate submission unconfirmed; inspect the original request, do not republish")


def _receipt(directory, req):
    folder = directory / "receipt"
    if folder.resolve() != folder:
        raise ValueError("unexpected candidate receipt directory")
    checksum = candidate.match(candidate.HASH, (folder / "release-candidate.sha256").read_text().strip())
    manifest = candidate.parse((folder / "release-candidate.json").read_bytes(), req["tag"], checksum)
    base = dict(tag=req["base_tag"], sha256=req["base_sha256"], data_location=req["location"])
    field = "api_base" if req["component"] == "api" else "component_base"
    if field == "component_base":
        base["component"] = req["component"]
    evidence = manifest["evidence"]
    if (manifest["sha"] != req["sha"] or evidence[field] != base
            or any(evidence[k] != req["scope"][k] for k in ("tool", "tool_commit"))):
        raise ValueError("wrong candidate provenance")
    return checksum


def recover(directory):
    """Read only. Neither a cloud tag nor a local sidecar alone proves success."""
    operator_progress.checkpoint("readback")
    directory = Path(directory)
    scope = _scope(directory)
    req = state.read(directory / "prepared.json")
    if scope != req["scope"] or state.read(directory / "submitted.json") != req:
        raise ValueError("publication intent or operator changed")
    try:
        checksum = _receipt(directory, req)
        result = _run("verify", req, sha256=checksum, base_data_location=req["location"])
        _identity(result, req, True)
        if result["sha256"] != checksum:
            raise ValueError("wrong candidate digest")
        return result
    except (ValueError, RuntimeError, OSError, LookupError, TypeError, subprocess.SubprocessError) as exc:
        return _unknown(req, exc)


def publish(directory):
    directory = Path(directory)
    scope = _scope(directory)
    req = state.read(directory / "prepared.json")
    if scope != req["scope"]:
        raise ValueError("publication scope changed")
    try:
        # Atomic create-only intent precedes even the GCS build claim. A
        # second process may observe the first, but can never repeat its push.
        state.publish(directory / "submitted.json", req)
    except FileExistsError:
        return recover(directory)
    try:
        result = _build(directory, req, preflight=False)
        _identity(result, req, True)
        if result["sha256"] != _receipt(directory, req):
            raise ValueError("wrong candidate digest")
        return result
    except (ValueError, RuntimeError, OSError, LookupError, TypeError, subprocess.SubprocessError) as exc:
        return _unknown(req, exc)
