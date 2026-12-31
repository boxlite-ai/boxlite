"""Update only release-managed Deployment resources or existing HPA bounds."""
from copy import deepcopy
from datetime import datetime, timezone
import json
import os
import re
import time

from infra import run as infra
from jobs import components
from kubernetes import workload_tuning, manifests
from release import candidate

ACTIONS = {component: {"resize", "scale"} for component in manifests.PORT}
ACTIONS["autoscaler"] = {"resize"}
ACTIONS["api"].add("configure")
MARKER = "boxlite.io/operation"


def _cluster(client):
    gke = components.scope(client.env, infra.outputs(client.env, ["gke"]))
    namespace = "ultra" if client.env == "ultra" else "cp-" + client.env
    if (gke["region"] != client.region or gke["project"] != client.project
            or gke["cluster"] != namespace):
        raise ValueError("wrong cluster or project")
    return components.Cluster(gke)


def _identity(obj, component, cluster, name, *, hpa=False):
    meta = obj["metadata"]
    labels = meta["labels"]
    if (meta["name"] != name or meta["namespace"] != cluster.ns or meta.get("deletionTimestamp")
            or not meta["uid"] or not meta["resourceVersion"] or labels["app"] != component
            or labels["boxlite-pool"] != "next"):
        raise ValueError("unverified workload identity")
    if cluster.env == "ultra":
        if labels["boxlite-stage"] != "ultra":
            raise ValueError("wrong ultra workload")
        if component in {"api", "autoscaler"}:
            bucket = candidate.match("ultra-[a-z0-9-]+", os.environ["CP_RELEASE_BUCKET"])
            channel = "mock" if bucket.startswith("ultra-mock-") else "release"
            if labels["boxlite-channel"] != channel:
                raise ValueError("wrong ultra channel")
    generation = meta.get("generation")
    if not (hpa and "generation" not in meta) and (type(generation) is not int or generation < 1):
        raise ValueError("invalid workload generation")
    return dict(uid=meta["uid"], generation=generation, name=name,
                operation=meta.get("annotations", {}).get(MARKER))


def _hpa(cluster, name):
    # Check by scaleTargetRef, not by HPA name. Never compete with a second
    # controller even when its resource has a different name or labels.
    items = json.loads(cluster.kube("get", "hpa", "-o", "json"))["items"]
    targets = [item for item in items if item["spec"]["scaleTargetRef"]["name"] == name
               and item["spec"]["scaleTargetRef"]["kind"] == "Deployment"]
    if not targets:
        return None
    if len(targets) != 1 or name != "api" or targets[0]["spec"]["scaleTargetRef"]["apiVersion"] != "apps/v1":
        raise ValueError("conflicting HPA ownership")
    return targets[0]


def _leader(cluster, *, image=None, loaded=None):
    # Pulumi's Lease has no workload labels. Verify the fixed scope, holder
    # Pod UID and actual renewal instead of inferring a leader from replicas.
    lease = json.loads(cluster.kube("get", "lease", "autoscaler-next", "-o", "json"))
    spec, meta = lease["spec"], lease["metadata"]
    pod_uid, nonce = spec["holderIdentity"].split(":")
    stamp = datetime.fromisoformat(spec["renewTime"].replace("Z", "+00:00"))
    age = (datetime.now(timezone.utc) - stamp).total_seconds()
    if (lease["apiVersion"] != "coordination.k8s.io/v1" or lease["kind"] != "Lease"
            or meta["name"] != "autoscaler-next" or meta["namespace"] != cluster.ns
            or meta.get("deletionTimestamp") or not meta["uid"] or not nonce or not pod_uid
            or not 0 <= age < spec["leaseDurationSeconds"]):
        raise ValueError("invalid or expired Autoscaler Lease")
    raw = cluster.kube("get", "pods", "-l", "app=autoscaler,boxlite-pool=next", "-o", "json")
    active = [p for p in json.loads(raw)["items"] if not p["metadata"].get("deletionTimestamp")]
    pods = [p for p in active if p["metadata"]["uid"] == pod_uid
            and p["metadata"]["namespace"] == cluster.ns and any(
                c["type"] == "Ready" and c["status"] == "True" for c in p["status"]["conditions"])]
    if len(pods) != 1:
        raise ValueError("Autoscaler leader is not a ready Pod")
    proof = dict(pod=pods[0]["metadata"]["name"], holder=spec["holderIdentity"],
                 lease_uid=meta["uid"], transitions=spec["leaseTransitions"])
    if image is None:
        return proof
    readers = {}
    for pod in active:
        metadata = pod["metadata"]
        main, = [c for c in pod["spec"]["containers"] if c["name"] == "autoscaler"]
        if (metadata["namespace"] != cluster.ns or not metadata["uid"] or main["image"] != image
                or metadata["labels"]["boxlite-stage"] != "ultra"
                or metadata["labels"]["boxlite-channel"] != "release"
                or pod["spec"]["serviceAccountName"] != "autoscaler-next"
                or not any(c["type"] == "Ready" and c["status"] == "True" for c in pod["status"]["conditions"])):
            raise ValueError("Autoscaler reader outside verified rollout")
        readers[metadata["name"]] = metadata["uid"]
    if len(active) != 2 or len(set(readers.values())) != 2 or readers.keys() != loaded.keys():
        raise ValueError("Autoscaler reader identities changed")
    return dict(proof, readers=readers), stamp


def verify_controller(cluster, deployment, loaded):
    """Observe an actual renewal by the new cohort, even after a lost deploy response."""
    image = deployment["spec"]["template"]["spec"]["containers"][0]["image"]
    deadline = time.monotonic() + 30
    previous = None
    while time.monotonic() < deadline:
        try:
            current, stamp = _leader(cluster, image=image, loaded=loaded)
        except ValueError:
            # A rolling update may complete before the retiring lease expires.
            previous = None
        else:
            if previous == current and stamp > initial:
                latest = cluster.get("Deployment", "autoscaler-next")
                if (any(latest["metadata"][k] != deployment["metadata"][k] for k in ("uid", "generation"))
                        or latest["spec"] != deployment["spec"] or latest["metadata"].get("deletionTimestamp")
                        or latest["status"]["observedGeneration"] != latest["metadata"]["generation"]
                        or any(latest["status"].get(k) != 2 for k in (
                            "readyReplicas", "updatedReplicas", "replicas", "availableReplicas"))):
                    raise ValueError("Autoscaler rollout changed during Lease verification")
                return current
            if previous != current:
                previous, initial = current, stamp
        time.sleep(1)
    raise TimeoutError("new Autoscaler leader renewal not confirmed")


def _active(hpa, replicas):
    status = hpa.get("status", {})
    conditions = status.get("conditions", [])
    def healthy(name):
        return [c.get("status") for c in conditions if c.get("type") == name] == ["True"]

    if not healthy("ScalingActive"):
        return False
    if "generation" in hpa["metadata"]:
        observed = status.get("observedGeneration")
        return type(observed) is int and observed == hpa["metadata"]["generation"]
    # Some GKE autoscaling/v2 objects omit both generation fields. Require a
    # real CPU sample and convergence on the target Deployment instead.
    if ("observedGeneration" in status or hpa.get("apiVersion") != "autoscaling/v2"
            or not healthy("AbleToScale") or any(type(status.get(k)) is not int or status[k] != replicas
                                                 for k in ("currentReplicas", "desiredReplicas"))):
        return False
    metrics = status.get("currentMetrics", [])
    if len(metrics) != 1 or metrics[0].get("type") != "Resource":
        return False
    resource = metrics[0].get("resource", {})
    value = resource.get("current", {}).get("averageUtilization")
    return (resource.get("name") == "cpu" and type(value) is int and value >= 0
            and hpa["spec"].get("minReplicas", 1) <= replicas <= hpa["spec"]["maxReplicas"])


def _read(cluster, component):
    first = _observe(cluster, component)
    state = first[0]
    if not state["hpa"] or state["hpa"]["generation"] is not None or not state["hpa"]["active"]:
        return first
    second = _observe(cluster, component)
    # Resource versions and CPU readings may change. Identity, policy,
    # rollout, operation marker and replica bounds must all remain stable.
    if state != second[0]:
        raise ValueError("workload changed during HPA verification")
    return second


def _template_digest(spec, index, runtime=None):
    # Fingerprint everything except fields controlled by scaling and sizing.
    fixed = deepcopy(spec)
    del fixed["replicas"]
    main = fixed["template"]["spec"]["containers"][index]
    main.pop("resources", None)
    if runtime is not None:
        main["env"] = workload_tuning.replace(main, runtime)
    return manifests.digest(json.dumps(fixed, sort_keys=True).encode())


def _observe(cluster, component):
    name = "autoscaler-next" if component == "autoscaler" else component
    dep = cluster.get("Deployment", name)
    if not dep:
        raise ValueError("workload absent")
    state = _identity(dep, component, cluster, name)
    spec, status = dep["spec"], dep.get("status", {})
    labels = dep["metadata"]["labels"]
    state["channel"] = labels.get("boxlite-channel")
    if any(spec["template"]["metadata"]["labels"].get(k) != labels.get(k) for k in
           ("app", "boxlite-stage", "boxlite-pool", "boxlite-channel")):
        raise ValueError("deployment and pod identity mismatch")
    containers = spec["template"]["spec"]["containers"]
    index, = [i for i, c in enumerate(containers) if c["name"] == component]
    main = containers[index]
    count = manifests.replicas(spec["replicas"])
    if component == "autoscaler" and count != 2:
        raise ValueError("Autoscaler requires two replicas")
    state.update(namespace=cluster.ns, replicas=count, image=candidate.match(candidate.IMAGE, main["image"]),
                 template_sha256=_template_digest(spec, index),
                 resources=main.get("resources", {}), hpa=None,
                 available=status.get("availableReplicas", 0),
                 ready=(status.get("observedGeneration") == state["generation"]
                        and all(status.get(k) == count for k in (
                            "readyReplicas", "updatedReplicas", "replicas", "availableReplicas"))))
    hpa = _hpa(cluster, name)
    if component == "api" and state["channel"] == "mock" and (hpa or count != 1):
        raise ValueError("mock API requires a single fixed replica")
    if hpa:
        item = _identity(hpa, component, cluster, name, hpa=True)
        policy = {k: v for k, v in hpa["spec"].items() if k not in ("minReplicas", "maxReplicas")}
        item["policy_sha256"] = manifests.digest(json.dumps(policy, sort_keys=True).encode())
        item.update(min=hpa["spec"].get("minReplicas", 1), max=hpa["spec"]["maxReplicas"],
                    active=_active(hpa, count))
        state["hpa"] = item
    if component == "autoscaler":
        state["leader"] = _leader(cluster)
    return state, dep, index, hpa


def health(component, client):
    return _read(_cluster(client), component)[0]


def _quantity(kind, value):
    pattern = r"([1-9][0-9]*)(m?)" if kind == "cpu" else r"([1-9][0-9]*)(Mi|Gi)"
    match = re.fullmatch(pattern, value) if isinstance(value, str) else None
    if not match:
        raise ValueError("invalid resource quantity")
    return int(match[1]) * {"": 1000, "m": 1, "Mi": 1, "Gi": 1024}[match[2]]


def _resize(resources, opts):
    suffixes = {"requests": "", "limits": "_limit"}
    result = deepcopy(resources)
    if not opts or set(opts) - {"cpu", "memory", "cpu_limit", "memory_limit"}:
        raise ValueError("invalid resize options")
    for kind in ("cpu", "memory"):
        sizes = {}
        for group, suffix in suffixes.items():
            if kind + suffix in opts:
                result.setdefault(group, {})[kind] = opts[kind + suffix]
            if kind in result.get(group, {}):
                sizes[group] = _quantity(kind, result[group][kind])
        if "limits" in sizes and sizes.get("requests", 0) > sizes["limits"]:
            raise ValueError("request exceeds limit")
    return result


def _plan(request, state, dep, index):
    if not state["ready"]:
        raise ValueError("workload rollout incomplete")
    opts = request["options"]
    if request["action"] == "configure":
        if (request["component"] != "api" or request["environment"] != "ultra"
                or state["channel"] != "release" or state["namespace"] != "ultra"
                or set(opts) != {"api_runtime"} or state["hpa"] and not state["hpa"]["active"]):
            raise ValueError("configuration requires the ready native ultra API")
        runtime = workload_tuning.validate(opts["api_runtime"])
        main = dep["spec"]["template"]["spec"]["containers"][index]
        previous = workload_tuning.observed(main)
        if previous == runtime:
            raise ValueError("API runtime already configured")
        change = dict(api_runtime=runtime, previous_runtime=previous,
                      template_sha256=_template_digest(dep["spec"], index, runtime))
    elif request["action"] == "resize":
        change = dict(resources=_resize(state["resources"], opts))
    elif state["hpa"]:
        if set(opts) != {"hpa_min", "hpa_max"} or not state["hpa"]["active"]:
            raise ValueError("HPA controls replicas and must be active")
        low, high = manifests.replicas(opts["hpa_min"]), manifests.replicas(opts["hpa_max"])
        if low > high:
            raise ValueError("invalid HPA bounds")
        change = dict(min=low, max=high)
    else:
        if set(opts) != {"replicas"}:
            raise ValueError("fixed replica workload")
        if state["name"] == "api" and state["channel"] == "mock":
            raise ValueError("mock API cannot be scaled")
        change = dict(replicas=manifests.replicas(opts["replicas"]))
    return dict(before=state, change=change)


def preview(request, client):
    state, dep, index, _ = _read(_cluster(client), request["component"])
    return _plan(request, state, dep, index)


def execute(request, client, facts):
    cluster = _cluster(client)
    state, dep, index, hpa = _read(cluster, request["component"])
    if _plan(request, state, dep, index) != facts:
        raise ValueError("workload changed since approval")
    change = facts["change"]
    if "api_runtime" in change:
        kind, obj = "deployment", dep
        main = dep["spec"]["template"]["spec"]["containers"][index]
        fields = {f"/spec/template/spec/containers/{index}/env": workload_tuning.replace(main, change["api_runtime"])}
    elif "min" in change:
        kind, obj = "hpa", hpa
        fields = {"/spec/minReplicas": change["min"], "/spec/maxReplicas": change["max"]}
    else:
        kind, obj = "deployment", dep
        fields = ({f"/spec/template/spec/containers/{index}/resources": change["resources"]}
                  if "resources" in change else {"/spec/replicas": change["replicas"]})
    meta = obj["metadata"]
    patch = [dict(op="test", path="/metadata/" + key, value=meta[key]) for key in ("uid", "resourceVersion")]
    if not meta.get("annotations"):
        fields["/metadata/annotations"] = {MARKER: request["request_id"]}
    else:
        fields["/metadata/annotations/" + MARKER.replace("/", "~1")] = request["request_id"]
    patch.extend(dict(op="add", path=path, value=value) for path, value in fields.items())
    cluster.kube("patch", kind, state["name"], "--type=json", "--patch-file=/dev/stdin",
                 data=json.dumps(patch))
    return reconcile(request, client, facts)


def _normalized(resources):
    # Kubernetes canonicalizes e.g. 1000m to 1 and 1024Mi to 1Gi.
    normalized = deepcopy(resources)
    for group in ("requests", "limits"):
        for kind in ("cpu", "memory"):
            if kind in normalized.get(group, {}):
                normalized[group][kind] = _quantity(kind, normalized[group][kind])
    return normalized


def reconcile(request, client, facts):
    current = health(request["component"], client)
    before, change = facts["before"], facts["change"]
    if (before["uid"] != current["uid"]
            or change.get("template_sha256", before["template_sha256"]) != current["template_sha256"]
            or _normalized(current["resources"]) != _normalized(change.get("resources", before["resources"]))
            or any((before["hpa"] or {}).get(k) != (current["hpa"] or {}).get(k)
                   for k in ("uid", "policy_sha256"))):
        return dict(status="UNKNOWN")
    if "min" in change:
        selected = current["hpa"]
        applied = all(selected[k] == value for k, value in change.items())
        ready = selected["active"] and change["min"] <= current["replicas"] <= change["max"]
    else:
        selected = current
        applied = (current["hpa"] == before["hpa"] and
                   (current["hpa"] is not None or current["replicas"] == change.get("replicas", before["replicas"])))
        ready = True
    if selected["operation"] != request["request_id"] or not applied:
        return dict(status="UNKNOWN")
    return dict(status="VERIFIED" if ready and current["ready"] else "ACCEPTED", workload=current)
