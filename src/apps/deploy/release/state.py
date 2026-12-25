"""Shared filesystem protocol used by manual and workflow releases."""
import contextlib
import fcntl
import json
import os
from pathlib import Path
import tempfile
import time
import uuid

from infra import run as infra
from release import candidate, smoke
from release.rollout import write_record

INFRA = {*infra.DEPENDENCIES, "all"}
SERVICES = {*candidate.CONFIG, "runner", "regions", "migrate"}
ENVIRONMENTS = {"dev", "stage", "prod", "ultra"}


def identifier(value):
    if str(uuid.UUID(value)) != value or not uuid.UUID(value).int:
        raise ValueError("expected canonical UUID")
    return value


def read(path):
    if path.is_symlink():
        raise ValueError("unexpected link in state volume")
    return json.loads(path.read_bytes(), object_pairs_hook=candidate.distinct)


def sync(directory):
    fd = os.open(directory, os.O_RDONLY)
    try:
        os.fsync(fd)
    finally:
        os.close(fd)


def publish(path, value):
    """Publish complete immutable data, even when two preview processes race."""
    with tempfile.TemporaryDirectory(dir=path.parent) as tmp:
        source = Path(tmp) / "record"
        write_record(source, value)
        os.link(source, path)
        sync(path.parent)


@contextlib.contextmanager
def locked(directory):
    path = directory / "core.lock"
    with os.fdopen(os.open(path, os.O_CREAT | os.O_RDWR | os.O_NOFOLLOW, 0o600), "r+") as lock:
        fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
        def fence():
            if not os.path.samestat(os.fstat(lock.fileno()), path.lstat()):
                raise RuntimeError("environment lock changed")
        fence()
        yield fence


def validate(request):
    env = request["environment"]
    component = request["component"]
    action = request["action"]
    allowed = {"apply", "preview"} if component in INFRA else {"preview", "deploy", "rollback"}
    if component == "runner":
        allowed |= {"bind", "abort"}
        if env == "ultra" and request.get("tag", "").startswith("mock-"):
            allowed.add("mock-smoke")
    if (env not in ENVIRONMENTS or component not in INFRA | SERVICES or action not in allowed
            or (component == "migrate" and action == "rollback")):
        raise ValueError("unsupported target or action")
    for key in ("request_id", "release_id"):
        identifier(request[key])
    candidate.match(candidate.HASH, request["sha256"])
    if component in SERVICES:
        candidate.match(candidate.TAG, request["tag"])
        if request["tag"].startswith("mock-") and env != "ultra":
            raise ValueError("mock candidates are restricted to ultra")
    if not isinstance(request.get("options"), dict):
        raise ValueError("options must be an object")
    if action == "mock-smoke" and (request["options"].get("bootstrap") is not True
            or not request["options"].get("previous_tag", "").startswith("mock-")):
        raise ValueError("mock-smoke requires an isolated bootstrap and previous mock version")


def check_pause(request, status):
    env, component = request["environment"], request["component"]
    if (status["env"] != env or status["pool_id"] != f"{env}-{status['region']}-next"
            or status["pause_state"] not in ("active", "pausing", "paused")):
        raise ValueError("wrong pool or unknown state")
    if status["pause_state"] != "active":
        if component != "runner" or status["release_id"] != request["release_id"]:
            raise RuntimeError("another release owns this pool")
    elif status.get("release_id") is not None:
        raise RuntimeError("inconsistent pause ownership")


@contextlib.contextmanager
def transaction(root, request, status, *, initializing=False):
    """The shared private state volume must support flock and atomic rename."""
    validate(request)
    env = request["environment"]
    if not Path(root).is_absolute() or not Path(root).is_dir():
        raise ValueError("a mounted absolute release state directory is required")
    directory = Path(root) / env
    directory.mkdir(mode=0o700, parents=True, exist_ok=True)
    change = request["action"] != "preview"
    if not change:
        with tempfile.TemporaryDirectory(dir=directory) as tmp:
            yield Path(tmp)
        return
    work = directory / request["release_id"]
    work.mkdir(mode=0o700, exist_ok=True)
    with locked(directory) as fence:
        active = directory / "active.json"
        identity = {k: request[k] for k in ("environment", "component", "release_id", "tag", "sha256")}
        if active.exists() and json.loads(active.read_bytes()) != identity:
            raise RuntimeError("resume the unfinished release first")
        if request["action"] == "mock-smoke":
            if not initializing:
                raise RuntimeError("mock-smoke requires bootstrap")
            smoke.authorize(directory, request, time.time())
        elif initializing:
            # An offline scaler is never positive evidence of a new pool.
            ticket = directory / "initializing.json"
            if (request["component"] == "runner" or (directory / "initialized").exists()
                    or json.loads(ticket.read_bytes()) != dict(environment=env, release_id=request["release_id"])):
                raise RuntimeError("explicit empty environment authorization required")
        else:
            check_pause(request, status())
        # Bind the request to its parameters before a dispatch can leave the runner.
        intent = directory / ("intent-" + request["request_id"] + ".json")
        if intent.exists():
            if json.loads(intent.read_bytes()) != request:
                raise RuntimeError("request ID was used with different parameters")
        else:
            write_record(intent, request)
        write_record(active, identity)
        yield work
        if not initializing:
            after = status()
            check_pause(request, after)
            if after["pause_state"] != "active":
                raise RuntimeError("operation finished without resuming the pool")
            write_record(directory / "initialized", {"release_id": request["release_id"]})
        fence()
        active.unlink()
        sync(directory)
