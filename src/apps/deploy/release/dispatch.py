"""Adapters for existing component jobs and Runner rollout."""
import hashlib
import json
import os
import subprocess
import sys

from infra import run as infra
from jobs.regions import MSTAGE
from release import candidate, service_versions, smoke
from release.state import INFRA

REQUIRED_STACKS = {
    "api": ("gke",), "autoscaler": ("gke",), "envoy": ("gke", "valkey"),
    "otel-collector": ("gke", "observability"), "hyperdx": ("gke", "observability"),
    "regions": ("gke", "network", "observability", "runner-infra"),
    "migrate": ("alloydb",),
}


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
    from infra import isolation
    if "interrupt_after_withdrawal" in request and not isolation.personal():
        raise ValueError("mock interruption requires the Mac rehearsal")
    if isolation.personal() or isolation.managed():
        from release import rollout
        path = work / "rollout.json"
        config = rollout.rollout_options(json.loads(MSTAGE.read_bytes()), "ultra") if not path.exists() else {}
        job = rollout.Rollout(client, path, rollout.rollout_target(old, old_hash),
                              rollout.rollout_target(manifest, request["sha256"]), config)
        stop = None
        if "interrupt_after_withdrawal" in request:
            hosts = request["interrupt_after_withdrawal"]
            rollout.validate_interruption(request, dict(hosts=hosts,
                previous_digest=job.old["runner"]["binary_digest"], binary_digest=job.new["runner"]["binary_digest"]))
            if (not rollout.mock_pair(client.env, job.old, job.new) or client.discover() != hosts
                    or request["release_id"] != client.release_id):
                raise ValueError("interruption scope changed")
            stop = request["request_id"], hosts
        job.run(action, interruption=stop)
        return dict(record="rollout.json", after=client.scaler("status"))
    command = [sys.executable, "-B", str(candidate.APPS / "deploy/release/rollout.py"),
               "--env", client.env, "--project", client.project, "--region", client.region,
               "--release-id", client.release_id, "--state", str(work / "rollout.json"),
               "--candidate", str(path), "--sha256", request["sha256"],
               "--previous", str(previous), "--previous-sha256", old_hash, "--action", action,
               "--config", str(MSTAGE)]
    subprocess.run(command, check=True, stdout=subprocess.PIPE)
    return dict(record="rollout.json", after=client.scaler("status"))


def source():
    from infra import isolation
    if isolation.managed():
        # The standalone launcher verifies these against the pinned build.
        if os.environ.get("CP_OPS_ISOLATED") != "1":
            raise ValueError("isolated management bundle required")
        return (candidate.match("[0-9a-f]{40}", os.environ["CP_INFRA_TREE"]),
                candidate.match(candidate.HASH, os.environ["CP_INFRA_SHA256"]))
    tree = subprocess.check_output(["git", "rev-parse", "HEAD^{tree}"], text=True).strip()
    archive = subprocess.check_output(["git", "archive", "HEAD", "src/apps/infra"])
    if subprocess.run(["git", "diff", "--quiet", "HEAD", "--", "src/apps/infra"]).returncode:
        raise ValueError("Infra sources must match the committed revision")
    return tree, hashlib.sha256(archive).hexdigest()


def check_component(request, manifest, work, client):
    evidence = manifest["evidence"]
    if not isinstance(evidence, dict) or "component_base" not in evidence:
        return
    base = evidence["component_base"]
    if (request["environment"] != "ultra" or request["options"].get("bootstrap")
            or request["component"] != base["component"] or request["action"] == "bind"):
        raise ValueError("component candidate outside approved scope")
    expected = (base["tag"], base["sha256"])
    if request["component"] == "runner":
        options = request["options"]
        if (options.get("previous_tag"), options.get("previous_sha256")) != expected:
            raise ValueError("Runner base differs from rollout")
    else:
        status = client.scaler("status")
        if (status["stable_candidate_tag"], status["stable_manifest_sha256"]) != expected:
            service_versions.require_compatible(request, manifest, client, status, work)
    _, previous = candidate.download(*expected, work / "component-base" / base["tag"], environment="ultra")
    candidate.check_component_base(manifest, previous)


def perform(request, work, client):
    from infra import isolation
    component = request["component"]
    if component in INFRA:
        if source() != (request["tag"], request["sha256"]):
            raise RuntimeError("infra checkout or digest changed")
        if "resume" in request["options"]:
            raise ValueError("only a local failure receipt may authorize Stack recovery")
        failure = work / (request["request_id"] + ".failure.json")
        if (component == "all" or request["environment"] == "ultra") and request["action"] == "apply" and failure.exists():
            request = dict(request, options=dict(request["options"], resume=json.loads(failure.read_bytes())))
        if request.get("planned_preview"):
            return infra.preview(request)
        return infra.run(request, {}, {})
    path, manifest = candidate.download(request["tag"], request["sha256"], work / "candidate" / request["tag"],
                                        environment=request["environment"])
    candidate.validate(manifest)
    check_component(request, manifest, work, client)
    evidence = manifest["evidence"]
    if isinstance(evidence, dict) and "api_base" in evidence:
        if (component != "api" or request["environment"] != "ultra"
                or request["options"].get("bootstrap")):
            raise ValueError("API-only candidate requires an existing ultra pool")
        base = evidence["api_base"]
        status = client.scaler("status")
        if (status["stable_candidate_tag"], status["stable_manifest_sha256"]) != (base["tag"], base["sha256"]):
            service_versions.require_compatible(request, manifest, client, status, work)
        _, previous = candidate.download(base["tag"], base["sha256"], work / "base", environment="ultra")
        candidate.check_api_base(manifest, previous)
    if isolation.managed() and (request["options"].get("bootstrap") or request["action"] == "bind"):
        verify_initial_images(client, manifest["runner_next"])
    if component == "runner":
        return runner(request, work, path, client, manifest)
    from jobs.components import run
    stacks = (infra.outputs("ultra", REQUIRED_STACKS[component]) if request["environment"] == "ultra"
              else infra.outputs(request["environment"]))
    if any(s["region"] != client.region or s["project"] != client.project for s in stacks.values()):
        raise RuntimeError("Stack outputs belong to a different project or region")
    if request["environment"] == "ultra" and request["action"] != "preview" and not request.get("preview_only"):
        request = dict(request, evidence_dir=work)
    return run(request, manifest, stacks)


def verify_initial_images(client, runner):
    """An image path can be reused. Match both GCE IDs before the first component write."""
    stack = infra.read("ultra", "runner-infra")
    if (stack["bucket"] != os.environ["CP_RELEASE_BUCKET"]
            or stack["template_version"] != runner["template_version"]
            or stack["project"] != client.project or stack["region"] != client.region):
        raise ValueError("bootstrap template scope mismatch")
    for key, setting in (("system_image", "CP_SYSTEM_IMAGE"), ("data_image", "CP_DATA_IMAGE")):
        image = runner[key]
        if image["path"] != os.environ[setting]:
            raise ValueError("initial image differs from the provisioned template")
        actual = client.gce("compute/v1/" + image["path"], fields="id,status")
        if actual["id"] != image["id"] or actual["status"] != "READY":
            raise ValueError("unexpected initial disk image identity")
