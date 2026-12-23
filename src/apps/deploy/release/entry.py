"""One entry point for the private deployment runner and GitHub Actions."""
import argparse
import contextlib
import fcntl
import hashlib
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import time
import uuid

from infra import run as infra
from release import candidate, smoke
from release.rollout import write_record
from release.runner_clients import Clients

INFRA = {*infra.DEPENDENCIES, "all"}
SERVICES = {*candidate.CONFIG, "runner", "regions", "migrate"}
ENVIRONMENTS = {"dev", "stage", "prod", "ultra"}
REQUIRED_STACKS = {
    "api": ("gke",), "autoscaler": ("gke",), "envoy": ("gke", "valkey"),
    "otel-collector": ("gke", "observability"), "hyperdx": ("gke", "observability"),
    "regions": ("gke", "network", "observability", "runner-infra"),
    "migrate": ("alloydb",),
}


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
        if str(uuid.UUID(request[key])) != request[key] or not uuid.UUID(request[key]).int:
            raise ValueError("expected canonical UUID")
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
    with (directory / "core.lock").open("a") as lock:
        fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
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
        active.unlink()


def bind(client, request):
    before = client.scaler("status")
    target = request["tag"], request["sha256"]
    if (before["stable_candidate_tag"], before["stable_manifest_sha256"]) != target:
        if (before["stable_candidate_tag"] is not None or before["stable_manifest_sha256"] is not None
                or before["mode"] != "observe" or not before["verified"]
                or before["instances"] or before["unresolved"]):
            raise RuntimeError("initial binding requires a verified empty pool in observe mode")
        client.scaler("set-stable", tag=target[0], sha256=target[1],
                      expected_revision=before["revision"], release_id=request["release_id"],
                      request_id=request["request_id"])
    after = client.scaler("status")
    if (after["stable_candidate_tag"], after["stable_manifest_sha256"]) != target:
        raise RuntimeError("unconfirmed stable pointer")
    return dict(before=before, after=after)


def runner(request, work, path, client, manifest):
    action = request["action"]
    if action == "bind":
        return bind(client, request)
    if action == "preview":
        return dict(status=client.scaler("status"), hosts=client.discover())
    options = request["options"]
    old_tag, old_hash = options["previous_tag"], options["previous_sha256"]
    previous, old = candidate.download(old_tag, old_hash, work / "previous", environment=client.env)
    if action == "mock-smoke":
        return smoke.rehearse(client, work, request, old, manifest)
    command = [sys.executable, "-B", str(candidate.APPS / "deploy/release/rollout.py"),
               "--env", client.env, "--project", client.project, "--region", client.region,
               "--release-id", client.release_id, "--state", str(work / "rollout.json"),
               "--candidate", str(path), "--sha256", request["sha256"],
               "--previous", str(previous), "--previous-sha256", old_hash, "--action", action,
               "--config", str(candidate.APPS.parents[1] / "apps/infra/.mstage.config.json")]
    subprocess.run(command, check=True)
    return dict(record="rollout.json", after=client.scaler("status"))


def perform(request, work, client):
    component = request["component"]
    if component in INFRA:
        if subprocess.check_output(["git", "rev-parse", "HEAD^{tree}"], text=True).strip() != request["tag"]:
            raise RuntimeError("infra checkout changed")
        archive = subprocess.check_output(["git", "archive", "HEAD", "src/apps/infra"])
        if hashlib.sha256(archive).hexdigest() != request["sha256"]:
            raise RuntimeError("infra archive digest mismatch")
        subprocess.run(["git", "diff", "--exit-code", "--quiet", "HEAD", "--", "src/apps/infra"], check=True)
        if "resume" in request["options"]:
            raise ValueError("only a local failure receipt may authorize Stack recovery")
        failure = work / (request["request_id"] + ".failure.json")
        if (component == "all" or request["environment"] == "ultra") and request["action"] == "apply" and failure.exists():
            request = dict(request, options=dict(request["options"], resume=json.loads(failure.read_bytes())))
        return infra.run(request, {}, {})
    path, manifest = candidate.download(request["tag"], request["sha256"], work / "candidate" / request["tag"],
                                        environment=request["environment"])
    candidate.validate(manifest)
    if component == "runner":
        return runner(request, work, path, client, manifest)
    from jobs.components import run
    stacks = (infra.outputs("ultra", REQUIRED_STACKS[component]) if request["environment"] == "ultra"
              else infra.outputs(request["environment"]))
    if any(s["region"] != client.region or s["project"] != client.project for s in stacks.values()):
        raise RuntimeError("Stack outputs belong to a different project or region")
    return run(request, manifest, stacks)


def main():
    parser = argparse.ArgumentParser()
    for field in ("environment", "component", "action", "request-id", "release-id", "tag", "sha256"):
        parser.add_argument("--" + field, required=True)
    parser.add_argument("--options", type=json.loads, default={})
    request = vars(parser.parse_args())
    validate(request)
    env = request["environment"]
    if env != os.environ["CP_ENVIRONMENT"]:
        raise ValueError("deployment identity does not match environment")
    project = candidate.match("[a-z0-9-]+", os.environ["CP_GCP_PROJECT"])
    region = candidate.match("[a-z0-9-]+", os.environ["CP_REGION"])
    if env == "ultra":
        role = "infra" if request["component"] in INFRA else "release"
        if os.environ[f"CP_{role.upper()}_IDENTITY"] != f"ultra-{role}@{candidate.ULTRA_PROJECT}.iam.gserviceaccount.com":
            raise ValueError("unexpected ultra deployment account")
        if role == "release":
            mock = request["tag"].startswith("mock-")
            bucket = candidate.match("ultra-[a-z0-9-]+", os.environ["CP_RELEASE_BUCKET"])
            if mock != bucket.startswith("ultra-mock-"):
                raise ValueError("wrong ultra channel for this agent")
    client = Clients(env, project, region, request["release_id"])
    def status():
        value = client.scaler("status")
        if value["region"] != region:
            raise RuntimeError("wrong scaler region")
        return value
    with transaction(os.environ["CP_STATE_ROOT"], request, status,
                     initializing=request["options"].get("bootstrap") is True) as work:
        receipt = work / (request["request_id"] + ".json")
        if receipt.exists():
            result = json.loads(receipt.read_bytes())
            if result["request"] != request:
                raise RuntimeError("different request with the same ID")
        else:
            try:
                output = perform(request, work, client)
            except RuntimeError as exc:
                if request["component"] in INFRA:
                    try:
                        failure = json.loads(str(exc))
                    except ValueError:
                        raise exc
                    write_record(work / (request["request_id"] + ".failure.json"), failure)
                raise
            result = dict(request=request, run=os.getenv("GITHUB_RUN_ID"), result=output)
            write_record(receipt, result)
    print(json.dumps(dict(status="verified", request_id=request["request_id"],
                          release_id=request["release_id"], **({"preview": result["result"]}
                          if request["action"] == "preview" else {"receipt": str(receipt)}))))


if __name__ == "__main__":
    main()
