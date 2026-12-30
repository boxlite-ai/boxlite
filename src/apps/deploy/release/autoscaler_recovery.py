"""Restore one verified ultra controller image while the normal admin API is down."""
from copy import deepcopy
import json
import os
from pathlib import Path
import tempfile

from infra import isolation, run as infra
from jobs import components, k8s_ops, regions
from release import candidate, delivery, plan, service_versions, state

NAME = "autoscaler-next"
MARKER = "boxlite.io/release-request"
# The release operator cannot infer an idle pool from missing heartbeats.
# Use the primary, and reject unknown or partially committed work.
POOL = """
BEGIN READ ONLY;
SELECT json_build_object(
    'revision', c.revision, 'tag', c.stable_candidate_tag, 'sha256', c.stable_manifest_sha256,
    'migrations', (SELECT json_object_agg(name, sha256) FROM cp_migrations))
FROM pool_control c
WHERE c.env='ultra' AND c.region_id='us-east5' AND c.pool_id='ultra-us-east5-next'
  AND NOT pg_is_in_recovery() AND c.pause_state='active' AND c.release_id IS NULL
  AND NOT EXISTS (SELECT FROM scaling_plan p WHERE p.env=c.env AND p.pool_id=c.pool_id
        AND p.status NOT IN ('delivered','deleted','failed','cancelled','expired'));
COMMIT;
"""


def _guard(req, client):
    if (not isolation.managed() or client.env != "ultra" or req["environment"] != client.env
            or client.project != candidate.ULTRA_PROJECT or client.region != "us-east5"
            or req["release_id"] != client.release_id or req["component"] != "autoscaler"
            or req["action"] != "rollback" or req["options"] != {"controller_recovery": True}
            or req["options"]["controller_recovery"] is not True):
        raise ValueError("expected a managed ultra controller rollback only")


def _verified(directory, rid, client):
    """Follow the deployed marker back to an immutable plan and its successful receipt."""
    rid = state.identifier(rid)
    intent = state.read(directory / f"intent-{rid}.json")
    pid = state.identifier(intent["plan_id"])
    doc = state.read(directory / f"plan-{pid}.json")
    req, scope = doc["request"], doc["scope"]
    release = state.identifier(req["release_id"])
    folder = directory / release
    if folder.is_symlink():
        raise ValueError("foreign release history")
    receipt = state.read(folder / f"{rid}.json")
    if (req["request_id"] != rid or req["component"] != "autoscaler" or req["environment"] != "ultra"
            or req["action"] not in ("deploy", "rollback") or doc["plan_id"] != pid
            or intent["request"] != req or plan.digest(doc) != intent["digest"]
            or scope["generation"] != state.identifier(os.environ["CP_LOCAL_RUN"])
            or scope["project"] != client.project or scope["region"] != client.region
            or scope["environment"] != client.env or receipt["entry"] != "managed-iam"
            or any(receipt[k] != intent[k] for k in (
                "digest", "plan_id", "request_id", "release_id", "action", "component", "tag", "manifest_sha256"))
            or any(receipt[k] != req[k] for k in ("action", "component", "tag"))
            or receipt["manifest_sha256"] != req["sha256"]
            or receipt["request_id"] != rid or receipt["release_id"] != release
            or receipt["status"] != "VERIFIED"):
        raise ValueError("unverified controller history")
    return doc


def _previous(directory, client, req, deployment, pool):
    meta = deployment["metadata"]
    current = _verified(directory, meta["annotations"][MARKER], client)
    facts = current["facts"]["target"]
    # A newer ConfigMap alone cannot prove what an unreachable leader loaded.
    # Only reuse a configuration already verified with this controller.
    bound = facts["before"].get("ConfigMap/ultra-pool") or facts.get("pool")
    if not bound or any(bound[k] != pool[k] for k in ("uid", "digest")):
        raise ValueError("unconfirmed controller freeze")
    prior = facts["before"]["Deployment/" + NAME]
    image = deployment["spec"]["template"]["spec"]["containers"][0]["image"]
    if facts["image"] != image or (prior and prior["uid"] != meta["uid"]):
        raise ValueError("foreign or changed controller")
    # A restart uses the last verified pin. Only its direct predecessor may
    # replace that image. Older plans have no predecessor ID, so also check
    # their exact previous image against the prior verified plan.
    if not _matches(current, req):
        if not prior or not prior["image"]:
            raise ValueError("missing previous verified release")
        if prior.get("request_id"):
            previous = _verified(directory, prior["request_id"], client)
        else:
            previous = _legacy_previous(directory, client, current)
        if (not _matches(previous, req) or prior["image"] != previous["facts"]["target"]["image"]
                or previous["created"] >= current["created"]):
            raise ValueError("not the preceding verified controller")
        current = previous
    return current


def _matches(doc, req):
    return all(doc["request"][key] == req[key] for key in ("tag", "sha256"))


def _legacy_previous(directory, client, current):
    candidates = []
    for path in directory.glob("intent-*.json"):
        intent = state.read(path)
        if (intent.get("component") != "autoscaler" or intent["started"] >= current["created"]
                or intent["action"] not in ("deploy", "rollback")):
            continue
        doc = state.read(directory / ("plan-" + state.identifier(intent["plan_id"]) + ".json"))
        if doc["scope"].get("generation") == current["scope"]["generation"]:
            candidates.append((intent["started"], intent["request_id"]))
    candidates.sort()
    if not candidates or (len(candidates) > 1 and candidates[-1][0] == candidates[-2][0]):
        raise ValueError("ambiguous previous controller")
    return _verified(directory, candidates[-1][1], client)


def _frozen(cluster, client, database):
    active = cluster.get("ConfigMap", "ultra-pool")
    settings = json.loads(active["data"]["pool.json"], object_pairs_hook=candidate.distinct)
    regions.validate_scope(settings)
    cloud = settings["gcp"]
    version = cloud["config_version"]
    frozen = cluster.get("ConfigMap", f"ultra-pool-v{version}")
    if (cloud["environment"] != client.env or cloud["project"] != client.project
            or cloud["region"] != client.region or cloud["bucket"] != os.environ["CP_RELEASE_BUCKET"]
            or settings["mode"] != "observe" or frozen["immutable"] is not True
            or frozen["data"] != active["data"]):
        raise ValueError("controller configuration must be frozen in observe mode")
    # No write or delegation token is issued. The query must produce exactly one row.
    raw = delivery.query(database, "", "", POOL)
    pool = json.loads(raw, object_pairs_hook=candidate.distinct)
    candidate.match(candidate.TAG, pool["tag"])
    candidate.match(candidate.HASH, pool["sha256"])
    return dict(config_version=version, uid=active["metadata"]["uid"], frozen_uid=frozen["metadata"]["uid"],
                digest=plan.digest(active["data"]), **pool)


def _live(cluster):
    dep = cluster.get("Deployment", NAME)
    identity = k8s_ops._identity(dep, "autoscaler", cluster, NAME)
    pod = dep["spec"]["template"]["spec"]
    if (dep["metadata"]["labels"]["boxlite-channel"] != "release" or dep["spec"]["replicas"] != 2
            or pod["serviceAccountName"] != NAME or len(pod["containers"]) != 1
            or pod["containers"][0]["name"] != "autoscaler"
            or not any(v["name"] == "config" and v["configMap"]["name"] == "ultra-pool" for v in pod["volumes"])):
        raise ValueError("unexpected controller workload")
    return dep, dict(uid=identity["uid"], generation=identity["generation"], digest=plan.digest(dep["spec"]),
                     image=pod["containers"][0]["image"], request_id=dep["metadata"]["annotations"][MARKER])


def _scope(client):
    stacks = infra.outputs("ultra", ["gke", "alloydb"])
    gke = components.scope(client.env, stacks)
    if gke["project"] != client.project or gke["region"] != client.region:
        raise ValueError("foreign recovery stack")
    return components.Cluster(gke), stacks["alloydb"]


def _expected(dep, req, image):
    spec = deepcopy(dep["spec"])
    template = spec["template"]
    template["metadata"]["annotations"][MARKER] = req["request_id"]
    template["spec"]["containers"][0]["image"] = image
    return spec


def preview(req, client, directory):
    _guard(req, client)
    cluster, database = _scope(client)
    dep, before = _live(cluster)
    pool = _frozen(cluster, client, database)
    previous = _previous(directory, client, req, dep, pool)
    with tempfile.TemporaryDirectory() as tmp:
        _, target = candidate.download(req["tag"], req["sha256"], Path(tmp) / "target", environment="ultra")
        _, base = candidate.download(pool["tag"], pool["sha256"], Path(tmp) / "base", environment="ultra")
    image = target["images"]["autoscaler"]
    config = dep["spec"]["template"]["metadata"]["annotations"]["boxlite/config"]
    configs, migrations = candidate.snapshots()
    pin_path = (directory / previous["scope"]["generation"] / "versions" / "autoscaler"
                / (candidate.match(candidate.HASH, req["sha256"]) + ".json"))
    if pin_path.exists():
        pin = state.read(pin_path)
        if (pin["generation"] != previous["scope"]["generation"] or pin["component"] != "autoscaler"
                or pin["sha256"] != req["sha256"] or pin["tag"] != req["tag"]):
            raise ValueError("wrong controller pin")
    else:
        # Pre-index receipts require the original candidate's exact migration set.
        pin = dict(config=config, migrations=target["migrations"])
    service_versions.check_compatibility(base, target, pin, "autoscaler", configs, migrations)
    if (image != previous["facts"]["target"]["image"] or config != target["configs"]["autoscaler"]
            or pool["migrations"] != migrations or not migrations):
        raise ValueError("incompatible verified controller")
    return dict(image=image, approved_by=previous["plan_id"], pool=pool, before={"Deployment/" + NAME: before},
                desired_sha256=plan.digest(_expected(dep, req, image)))


def execute(req, facts, work, client, *, recovering=False):
    _guard(req, client)
    cluster, database = _scope(client)
    before = facts["before"]["Deployment/" + NAME]
    if not recovering:
        # Only the release engine can dispatch. Recheck ownership and use
        # Kubernetes CAS so a raced Deployment edit aborts the patch.
        owner = state.read(work.parent / "active.json")
        if (work.name != req["release_id"] or any(owner[k] != req[k] for k in (
                "request_id", "release_id", "component", "action", "tag", "sha256"))):
            raise ValueError("controller recovery lost ownership")
        dep, current = _live(cluster)
        desired = _expected(dep, req, facts["image"])
        if (before != current or plan.digest(desired) != facts["desired_sha256"]
                or _frozen(cluster, client, database) != facts["pool"]):
            raise ValueError("controller recovery changed")
        patch = [dict(op="test", path="/metadata/" + k, value=dep["metadata"][k]) for k in ("uid", "resourceVersion")]
        patch += [dict(op="replace", path="/spec/template/spec/containers/0/image", value=facts["image"])]
        for prefix in ("", "/spec/template"):
            patch.append(dict(op="add", path=prefix + "/metadata/annotations/boxlite.io~1release-request",
                              value=req["request_id"]))
        cluster.kube("patch", "deployment", NAME, "--type=json", "--patch-file=/dev/stdin", data=json.dumps(patch))
        cluster.kube("rollout", "status", "deployment/" + NAME, "--timeout=600s", timeout=620)
    actual, current = _live(cluster)
    if (current["uid"] != before["uid"] or current["generation"] != before["generation"] + 1
            or current["digest"] != facts["desired_sha256"] or current["request_id"] != req["request_id"]):
        return "UNKNOWN", {}
    loaded = cluster.version(facts["pool"]["config_version"], ["autoscaler"])
    leader = k8s_ops.verify_controller(cluster, actual, loaded)
    if _frozen(cluster, client, database) != facts["pool"]:
        return "UNKNOWN", {}
    return "VERIFIED", dict(image=facts["image"], loaded=loaded, leader=leader, generation=current["generation"])
