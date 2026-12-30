"""Read target evidence without applying the proposed change."""
import json
from pathlib import Path
import tempfile

from infra import run as infra
from jobs import components, operations, regions, runner_ops
from release import candidate, dispatch, plan, rollout, smoke, state

INFRA = state.INFRA | {"clickhouse"}


def adapter(component):
    if component in INFRA:
        from jobs import infra_ops
        return infra_ops
    return operations


def actions(component):
    supported = set(adapter(component).ACTIONS.get(component, ()))
    if component in state.INFRA:
        supported.add("apply")
    elif component in state.SERVICES:
        supported.add("deploy")
        if component != "migrate":
            supported.add("rollback")
        if component == "runner":
            supported.update(("abort", "mock-smoke", "bind"))
    if not supported:
        raise ValueError("unsupported component")
    return sorted(supported)


def validate(req):
    plan.check_request(req)
    component, action, opts = req["component"], req["action"], req["options"]
    if action not in actions(component):
        raise ValueError("unsupported action")
    if action in adapter(component).ACTIONS.get(component, ()):
        if "bootstrap" in opts:
            raise ValueError("bootstrap unavailable for operations")
        if component not in INFRA and (req.get("tag") or req.get("sha256")):
            raise ValueError("unexpected candidate on operational action")
        return
    state.validate(req)
    allowed = {"bootstrap"}
    if component in candidate.CONFIG:
        allowed.update(("cpu", "memory"))
        if component == "autoscaler" and "native_delivery" in opts:
            if opts["native_delivery"] != "mac":
                raise ValueError("invalid native delivery mode")
            allowed.add("native_delivery")
        if component in ("api", "envoy"):
            allowed.add("replicas")
        if component == "api":
            allowed.add("hpa")
            if "hpa" in opts and set(opts["hpa"]) != {"min", "max"}:
                raise ValueError("invalid HPA")
    if component == "regions":
        allowed.update(("config_version", "previous_version", "expected_version"))
    if component == "runner":
        allowed = set() if action == "bind" else {"previous_tag", "previous_sha256"}
        if "replacement" in opts:
            if (action != "deploy" or opts["replacement"] is not True
                    or set(opts) != {"previous_tag", "previous_sha256", "replacement"}):
                raise ValueError("invalid replacement target")
            candidate.match(candidate.TAG, opts["previous_tag"])
            candidate.match(candidate.HASH, opts["previous_sha256"])
            allowed.add("replacement")
        if action == "mock-smoke":
            allowed.update(("bootstrap", "zone", "disk_ids", "plan_id", "instance_id"))
    if set(opts) - allowed:
        raise ValueError("unknown component options")


def _runner(req, client, tmp, directory):
    opts, action = req["options"], req["action"]
    if opts.get("replacement"):
        from infra import isolation
        from release import native_replacement
        if not isolation.managed():
            raise ValueError("replacement requires an ultra management session")
        return native_replacement.preview(req, client)
    _, manifest = candidate.download(req["tag"], req["sha256"], tmp, environment=client.env)
    candidate.validate(manifest)
    dispatch.check_component(req, manifest, tmp, client)
    if isinstance(manifest["evidence"], dict) and "api_base" in manifest["evidence"]:
        raise ValueError("API-only release cannot deploy a Runner")
    facts = dict(binary_digest=manifest["runner_next"]["binary_digest"])
    if action != "bind":
        _, old = candidate.download(opts["previous_tag"], opts["previous_sha256"], tmp / "previous",
                                    environment=client.env)
        facts["previous_digest"] = old["runner_next"]["binary_digest"]
        if action == "mock-smoke":
            facts["host"], _ = smoke.inspect_host(client, opts, old["runner_next"])
            return facts
        rollout.check_native_pair(old["runner_next"], manifest["runner_next"])
        path = directory / client.release_id / "rollout.json"
        if action in ("rollback", "abort"):
            record = state.read(path)
            identity = record["identity"]
            if (record.get("outcome") or identity["release_id"] != client.release_id
                    or rollout.pair(identity["candidate"]) != rollout.pair(req)
                    or rollout.pair(identity["previous"]) !=
                    dict(tag=opts["previous_tag"], sha256=opts["previous_sha256"])):
                raise ValueError("no matching unfinished rollout")
            facts["journal"] = plan.digest(record)
        elif path.exists():
            raise ValueError("use the original rollout plan")
        mock = rollout.mock_pair(client.env, rollout.rollout_target(old, opts["previous_sha256"]),
                                 rollout.rollout_target(manifest, req["sha256"]))
        facts["policy"] = rollout.options(rollout.rollout_options(state.read(regions.MSTAGE), client.env), mock=mock)
    facts["hosts"] = client.discover()
    rollout.check_native_hosts(facts["hosts"], manifest["runner_next"])
    if action == "bind" and facts["hosts"]:
        raise ValueError("unexpected Runner VM during first binding")
    return facts


def _service(req, client, tmp):
    component = req["component"]
    preview = dict(req, action="preview")
    if component == "regions":
        preview = dict(req, preview_only=True)
    result = dispatch.perform(preview, tmp, client)
    if component == "migrate":
        return result
    if component == "regions":
        snapshot = result["snapshot"]
        return dict(config_version=snapshot["pool"]["config_version"], snapshot_sha256=plan.digest(snapshot))
    gke = infra.outputs(client.env, ["gke"])["gke"]
    cluster = components.Cluster(gke)
    resources = result["resources"]
    names = {(doc["kind"], doc["metadata"]["name"]) for doc in resources}
    if component == "api":
        names.add(("HorizontalPodAutoscaler", "api"))
    if component in ("api", "autoscaler"):
        names.add(("ConfigMap", regions.config_name(client.env)))
    before = {}
    for kind, name in sorted(names):
        obj = cluster.get(kind, name)
        ref = kind + "/" + name
        if not obj:
            before[ref] = None
            continue
        meta = obj["metadata"]
        before[ref] = dict(uid=meta["uid"], generation=meta.get("generation"),
                           digest=plan.digest(obj.get("spec", obj.get("data"))))
        if kind == "Deployment":
            before[ref]["image"] = obj["spec"]["template"]["spec"]["containers"][0]["image"]
    dep = resources[-1]["spec"]
    return dict(before=before, desired_sha256=plan.digest(resources),
                image=dep["template"]["spec"]["containers"][0]["image"],
                replicas=dep.get("replicas"), resources=dep["template"]["spec"]["containers"][0]["resources"])


def inspect(req, client, directory):
    component, action = req["component"], req["action"]
    if component in INFRA and dispatch.source() != (req["tag"], req["sha256"]):
        raise ValueError("infra source drift")
    result = {}
    if not req["options"].get("bootstrap"):
        pool = runner_ops.pool(client)
        state.check_pause(req, pool)
        result["pool"] = {key: pool.get(key) for key in (
            "pool_id", "revision", "config_version", "pause_state", "release_id",
            "stable_candidate_tag", "stable_manifest_sha256")}
        if component == "runner" and action == "bind" and (
                pool["mode"] != "observe" or pool["verified"] is not True or pool["unresolved"]
                or pool["instances"] or pool["stable_candidate_tag"] or pool["stable_manifest_sha256"]):
            raise ValueError("initial binding requires empty verified observe pool")
    module = adapter(component)
    if action in module.ACTIONS.get(component, ()):
        facts = module.preview(req, client)
    else:
        with tempfile.TemporaryDirectory() as tmp:
            if component in INFRA:
                facts = dispatch.perform(dict(req, action="preview", planned_preview=True), Path(tmp), client)
            elif component == "runner":
                facts = _runner(req, client, Path(tmp), directory)
            else:
                facts = _service(req, client, Path(tmp))
    result["target"] = facts
    return json.loads(plan.canonical(result))
