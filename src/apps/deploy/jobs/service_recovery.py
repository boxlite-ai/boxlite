"""Recover the outcome of one dispatched component job using only observations."""
from copy import deepcopy
import json
from pathlib import Path
import tempfile

from infra import run as infra
from jobs import components, k8s_ops, migrate, regions
from release import candidate, dispatch, plan, state


def _probe_path(req):
    return Path(req["evidence_dir"]) / (state.identifier(req["request_id"]) + ".probe.json")


def _probe_identity(req, actual):
    return dict(request_id=req["request_id"], component=req["component"], sha256=req["sha256"],
                uid=actual["metadata"]["uid"], generation=actual["metadata"]["generation"],
                spec_sha256=plan.digest(actual["spec"]))


def save_probe(req, actual, result):
    data = _probe_identity(req, actual)
    data["probe"] = result["dual_entry"] if req["component"] == "envoy" else result["otlp_probe"]
    state.publish(_probe_path(req), data)


def _migrations(client, facts, database):
    # SQL contains only the environment and region validated against the Stack.
    # Never run the migration script again to find out whether COMMIT succeeded.
    env = candidate.match("ultra", client.env)
    region = candidate.match("[a-z]+-[a-z]+[0-9]+", client.region)
    sql = f"""BEGIN READ ONLY;
SELECT name, sha256 FROM cp_migrations
 WHERE EXISTS (SELECT FROM pool_control WHERE env='{env}'
               AND region_id='{region}' AND pool_id='{env}-{region}-next')
 ORDER BY name;
COMMIT;
"""
    if not facts["migrations"]:
        return {"status": "UNKNOWN"}
    checksums = migrate.apply(sql, database, facts["migrations"])
    return dict(status="VERIFIED", migrations=checksums)


def _directory(req, client, facts, cluster):
    version = regions.integer(facts["config_version"], 1)
    name = regions.config_name(client.env)
    active = cluster.get("ConfigMap", name)
    frozen = cluster.get("ConfigMap", f"{name}-v{version}")
    if not active or not frozen or not frozen.get("immutable") or frozen["data"] != active["data"]:
        return {"status": "UNKNOWN"}
    settings = json.loads(active["data"]["pool.json"], object_pairs_hook=candidate.distinct)
    regions.validate_scope(settings)
    if (plan.digest(settings) != facts["snapshot_sha256"] or settings["pool"]["config_version"] != version
            or settings["gcp"]["environment"] != client.env or settings["gcp"]["project"] != client.project
            or settings["gcp"]["region"] != client.region or settings["gcp"]["config_version"] != version):
        return {"status": "UNKNOWN"}
    directory = settings["pool"].copy()
    [area] = directory.pop("regions")
    expected = [regions.canonical(dict(directory, region_order=[client.region])), regions.canonical(area)]
    key = f"bl:v1:{client.env}:regions"
    if (area["region_id"] != client.region or cluster.redis("HLEN", key) != 2
            or cluster.redis("HMGET", key, "meta", client.region) != expected):
        return {"status": "UNKNOWN"}
    result = dict(status="VERIFIED", config_version=version, sha256=facts["snapshot_sha256"])
    if req["options"].get("bootstrap"):
        result["pending_initial_consumers"] = ["api", "autoscaler"]
    else:
        result["loaded"] = cluster.version(version, ["api", "autoscaler"])
    return result


def _contains(actual, expected):
    # Kubernetes defaults fields not present in the requested manifests.
    if isinstance(expected, dict):
        return isinstance(actual, dict) and all(
            k in actual and _contains(actual[k], value) for k, value in expected.items())
    if isinstance(expected, list):
        return isinstance(actual, list) and len(actual) == len(expected) and all(
            _contains(a, e) for a, e in zip(actual, expected))
    return type(actual) is type(expected) and actual == expected


def _matches(actual, desired):
    if desired["kind"] == "Deployment":
        actual, desired = deepcopy(actual), deepcopy(desired)
        for obj in (actual, desired):
            container = obj["spec"]["template"]["spec"]["containers"][0]
            container["resources"] = k8s_ops._normalized(container["resources"])
    return _contains(actual, desired)


def _workload(req, client, facts, cluster):
    # Regenerate the exact approved manifests against the pinned candidate.
    component = req["component"]
    with tempfile.TemporaryDirectory() as tmp:
        preview = dict(req, action="preview", rollback_preview=req["action"] == "rollback")
        docs = dispatch.perform(preview, Path(tmp), client)["resources"]
    if plan.digest(docs) != facts["desired_sha256"]:
        return {"status": "UNKNOWN"}
    approved_hpa = None
    for doc in docs:
        kind, name = doc["kind"], doc["metadata"]["name"]
        obj = cluster.get(kind, name)
        prior = facts["before"][kind + "/" + name]
        if (not obj or (prior and prior["uid"] != obj["metadata"]["uid"]) or not _matches(obj, doc)):
            return {"status": "UNKNOWN"}
        if kind == "HorizontalPodAutoscaler":
            approved_hpa = (obj["metadata"]["uid"], doc["spec"])
    current, actual, _, hpa = k8s_ops._read(cluster, component)
    if approved_hpa != ((hpa["metadata"]["uid"], hpa["spec"]) if hpa else None):
        return {"status": "UNKNOWN"}
    if (actual["metadata"].get("annotations", {}).get("boxlite.io/release-request") != req["request_id"]
            or current["image"] != facts["image"] or actual["metadata"]["uid"] != obj["metadata"]["uid"]
            or current["generation"] != obj["metadata"]["generation"]
            or (facts["replicas"] is None) != bool(current["hpa"])):
        return {"status": "UNKNOWN"}
    policy = current["hpa"]
    if not current["ready"] or (policy and (
            not policy["active"] or not policy["min"] <= current["replicas"] <= policy["max"])):
        return dict(status="ACCEPTED", workload=current)
    result = dict(status="VERIFIED", workload=current)
    if component in ("api", "autoscaler"):
        name = regions.config_name(client.env)
        config = cluster.get("ConfigMap", name)
        before = facts["before"]["ConfigMap/" + name]
        if (not config or not before or before["uid"] != config["metadata"]["uid"]
                or plan.digest(config["data"]) != before["digest"]):
            return {"status": "UNKNOWN"}
        version = json.loads(config["data"]["pool.json"])["pool"]["config_version"]
        result["loaded"] = cluster.version(version, [component])
        if component == "autoscaler" and current["channel"] == "release":
            result["leader"] = k8s_ops.verify_controller(cluster, actual, result["loaded"])
    if component in ("envoy", "otel-collector"):
        if "evidence_dir" not in req or not _probe_path(req).is_file():
            return {"status": "UNKNOWN"}
        record = state.read(_probe_path(req))
        probe = record.pop("probe")
        if record != _probe_identity(req, actual):
            return {"status": "UNKNOWN"}
        if component == "envoy":
            if probe is not True:
                return {"status": "UNKNOWN"}
            result["dual_entry"] = True
        elif not probe.get("trace_id") or probe["accepted"] != ["logs", "traces", "metrics"]:
            return {"status": "UNKNOWN"}
        else:
            result["otlp_probe"] = probe
    return result


def reconcile(request, client, facts):
    if (request["environment"] != client.env or client.env != "ultra"
            or request["release_id"] != client.release_id or request["action"] not in ("deploy", "rollback")):
        raise ValueError("wrong service recovery scope")
    component = request["component"]
    module = "alloydb" if component == "migrate" else "gke"
    target = components.scope(client.env, infra.outputs(client.env, [module]))
    if target["project"] != client.project or target["region"] != client.region:
        raise ValueError("Stack recovery scope mismatch")
    if component == "migrate":
        return _migrations(client, facts, target)
    cluster = components.Cluster(target)
    if component == "regions":
        return _directory(request, client, facts, cluster)
    if component in candidate.CONFIG:
        return _workload(request, client, facts, cluster)
    raise ValueError("unknown service")
