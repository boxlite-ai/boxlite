"""Single-request failure drills for the personal, mock-only ultra generation."""
from copy import deepcopy
from datetime import datetime, timezone
import json

from infra import isolation, rehearsal
from jobs import k8s_ops, regions, service_recovery
from release import candidate, lifecycle, plan, state


class LostMigrationResponse(TimeoutError):
    pass


class RegionDirectoryPublished(TimeoutError):
    pass


def prepare(ctx, doc, client, work, resume, constraints, prior):
    from cpctrl.workstation import Operator
    req, facts = doc["request"], doc["facts"]["target"]
    component = req["component"]
    if (not isinstance(ctx, Operator) or not rehearsal.enabled.get() or not isolation.personal()
            or isolation.writer.get() != ctx.actor or req["environment"] != "ultra"
            or not req["tag"].startswith("mock-") or req["action"] != "deploy"
            or req["options"].get("bootstrap") or component not in {"runner", "regions", "migrate"}
            or (resume and (component != "regions" or not prior
                            or prior.get("drill") != "rehearse-interruption"))
            or not {"action", "component", "request_id", "release_id"} <= (constraints or {}).keys()):
        raise ValueError("explicit single-request Mac mock drill required")
    record = lifecycle.current(ctx)
    lifecycle.check_channel(record)
    bucket = candidate.match(candidate.MOCK_BUCKET, record["rehearsal"]["bucket"])
    if component == "runner":
        from release.rollout import validate_interruption
        validate_interruption(req, facts)
        return
    pool = doc["facts"]["pool"]
    if (pool["stable_candidate_tag"], pool["stable_manifest_sha256"]) != (req["tag"], req["sha256"]):
        raise ValueError("expected current mock candidate")
    if component == "migrate":
        if req["options"] or service_recovery.reconcile(req, client, facts) != dict(status="VERIFIED", **facts):
            raise ValueError("only replay already verified migrations")
        return
    return Cutover(doc, client, work, bucket, resume)


def _identity(obj, name, raw, frozen):
    meta = obj["metadata"]
    if (meta["name"] != name or meta["namespace"] != "ultra" or meta.get("deletionTimestamp")
            or meta["labels"]["boxlite-stage"] != "ultra" or meta["labels"]["boxlite-pool"] != "next"
            or not meta["uid"] or not meta["resourceVersion"] or obj.get("immutable", False) is not frozen
            or obj.get("binaryData") or obj["data"] != {"pool.json": raw}):
        raise ValueError("region map changed")
    return {k: meta[k] for k in ("uid", "resourceVersion")}


def _holders(cluster, readers):
    lease = json.loads(cluster.kube("get", "lease", "autoscaler-next", "-o", "json"))
    spec, meta = lease["spec"], lease["metadata"]
    uid, nonce = spec["holderIdentity"].split(":")
    renewed = datetime.fromisoformat(spec["renewTime"].replace("Z", "+00:00"))
    age = (datetime.now(timezone.utc) - renewed).total_seconds()
    if (lease["kind"] != "Lease" or lease["apiVersion"] != "coordination.k8s.io/v1"
            or meta["name"] != "autoscaler-next" or meta["namespace"] != "ultra"
            or meta.get("deletionTimestamp") or not meta["uid"] or not nonce
            or uid not in readers or not 0 <= age < spec["leaseDurationSeconds"]):
        raise ValueError("invalid cutover Lease")


def _owner(meta, kind):
    [ref] = [r for r in meta["ownerReferences"] if r.get("controller") is True]
    if ref["kind"] != kind or ref["apiVersion"] != "apps/v1" or not ref["uid"]:
        raise ValueError("unexpected region reader owner")
    return ref["name"], ref["uid"]


def _readers(cluster, component, created):
    raw = cluster.kube("get", "pods", "-l", f"app={component},boxlite-pool=next", "-o", "json")
    readers = {}
    for item in json.loads(raw)["items"]:
        meta = item["metadata"]
        labels = meta["labels"]
        born = datetime.fromisoformat(meta["creationTimestamp"].replace("Z", "+00:00"))
        if (meta["namespace"] != "ultra" or meta.get("deletionTimestamp") or not meta["uid"]
                or labels["app"] != component or labels["boxlite-stage"] != "ultra"
                or labels["boxlite-pool"] != "next" or labels["boxlite-channel"] != "mock"
                or item["status"]["phase"] != "Running" or born.timestamp() >= created):
            raise ValueError("replacement or inactive region reader")
        readers[meta["name"]] = (meta["uid"], _owner(meta, "ReplicaSet"))
    return readers


def _live_consumers(cluster, version, created):
    # Between the directory CAS and the active map update, both scalers
    # intentionally fail readiness. /live still reports their loaded version.
    # Recreate the original proof from real observations, never synthetic readiness.
    result, pods = {}, {}
    for component, name, count in (("api", "api", 1), ("autoscaler", "autoscaler-next", 2)):
        dep = cluster.get("Deployment", name)
        ident = k8s_ops._identity(dep, component, cluster, name)
        spec, status = deepcopy(dep["spec"]), dep["status"]
        if (spec.pop("replicas") != count or status["observedGeneration"] != ident["generation"]
                or status["updatedReplicas"] != count or status["replicas"] != count
                or component == "api" and status.get("readyReplicas") != count):
            raise ValueError("region consumer rollout in progress")
        [main] = [c for c in spec["template"]["spec"]["containers"] if c["name"] == component]
        main.pop("resources", None)
        result[component] = (ident["uid"], ident["generation"],
                             k8s_ops.manifests.digest(json.dumps(spec, sort_keys=True).encode()))
        readers = _readers(cluster, component, created)
        [rs_ref] = {ref for _, ref in readers.values()}
        rs = cluster.get("ReplicaSet", rs_ref[0])["metadata"]
        if (len(readers) != count or len({uid for uid, _ in readers.values()}) != count
                or rs["uid"] != rs_ref[1] or rs.get("deletionTimestamp")
                or _owner(rs, "Deployment") != (name, ident["uid"])):
            raise ValueError("region reader identity changed")
        for pod in readers:
            endpoint = "config-version" if component == "api" else "live"
            path = f"/api/v1/namespaces/ultra/pods/{pod}:8080/proxy/{endpoint}"
            pods[pod] = cluster.kube("get", "--raw", path, timeout=8)
        if _readers(cluster, component, created) != readers:
            raise ValueError("region readers changed during inspection")
        if component == "autoscaler":
            _holders(cluster, {uid for uid, _ in readers.values()})
    if len(pods) != 3 or set(pods.values()) != {str(version)}:
        raise ValueError("unexpected live region versions")
    return plan.digest([result, pods])


def _consumers(cluster, version, *, recovering=None):
    result = {}
    for name in ("api", "autoscaler"):
        try:
            observed, *_ = k8s_ops._read(cluster, name)
        except ValueError as error:
            if (recovering is None or name != "autoscaler"
                    or str(error) != "Autoscaler leader is not a ready Pod"):
                raise
            return _live_consumers(cluster, version, recovering)
        if recovering is not None and name == "autoscaler" and not observed["ready"]:
            return _live_consumers(cluster, version, recovering)
        if not observed["ready"] or observed["channel"] != "mock":
            raise ValueError("mock consumers not ready")
        result[name] = (observed["uid"], observed["generation"], observed["template_sha256"])
    pods = cluster.version(version, ["api", "autoscaler"])
    if len(pods) != 3 or set(pods.values()) != {str(version)}:
        raise ValueError("unexpected region readers")
    return plan.digest([result, pods])


def _directory(settings):
    pool = settings["pool"].copy()
    [area] = pool.pop("regions")
    return [regions.canonical(dict(pool, region_order=[area["region_id"]])), regions.canonical(area)]


class Cutover:
    """Only advance the active map for the exact, interrupted version-only change."""

    def __init__(self, doc, client, work, bucket, resume):
        req = doc["request"]
        opts, facts = req["options"], doc["facts"]["target"]
        self.old = regions.integer(opts["expected_version"], 1)
        self.new = self.old + 1
        if (opts != dict(expected_version=self.old, config_version=self.new)
                or doc["facts"]["pool"]["config_version"] != self.old or facts["config_version"] != self.new):
            raise ValueError("only the next configuration version is allowed")
        self.name = regions.config_name("ultra")
        self.frozen = f"{self.name}-v{self.new}"
        self.rid = req["request_id"]
        self.proof = work / (self.rid + ".cutover.json")
        self.attempt = work / (self.rid + ".patch-once.json")
        self.region = client.region
        self.cluster = cluster = k8s_ops._cluster(client)
        active = cluster.get("ConfigMap", self.name)
        original = json.loads(active["data"]["pool.json"], object_pairs_hook=candidate.distinct)
        regions.validate_scope(original)
        cloud = original["gcp"]
        if (cloud["environment"] != "ultra" or cloud["project"] != client.project
                or cloud["region"] != self.region or cloud["bucket"] != bucket
                or cloud["config_version"] != self.old or original["pool"]["config_version"] != self.old
                or original["pool"]["regions"][0]["region_id"] != self.region):
            raise ValueError("changed active config")
        desired = deepcopy(original)
        desired["gcp"]["config_version"] = desired["pool"]["config_version"] = self.new
        if plan.digest(desired) != facts["snapshot_sha256"]:
            raise ValueError("drill cannot change region semantics")
        self.raw = regions.canonical(desired)
        self.before = regions.canonical(original)
        self.prior = _directory(original)
        self.after = _directory(desired)
        self.evidence = dict(request_id=self.rid, plan_sha256=plan.digest(doc),
                             consumers=_consumers(cluster, self.old, recovering=doc["created"] if resume else None),
                             **self._unchanged(cluster))
        if resume:
            self.evidence["snapshot"] = self._target(cluster)
            if state.read(self.proof) != self.evidence or self.attempt.exists():
                raise ValueError("missing cutover evidence or already attempted")
            self._verify_directory(cluster, self.after)
        else:
            if cluster.get("ConfigMap", self.frozen):
                raise ValueError("target revision already exists")
            self._verify_directory(cluster, self.prior)
            self._patch(dry_run=True)

    def _unchanged(self, cluster):
        prior = f"{self.name}-v{self.old}"
        return dict(active=_identity(cluster.get("ConfigMap", self.name), self.name, self.before, False),
                    previous=_identity(cluster.get("ConfigMap", prior), prior, self.before, True))

    def _target(self, cluster):
        snapshot = cluster.get("ConfigMap", self.frozen)
        if snapshot["metadata"]["annotations"]["boxlite.io/release-request"] != self.rid:
            raise ValueError("foreign frozen config")
        return _identity(snapshot, self.frozen, self.raw, True)

    def _verify_directory(self, cluster, expected):
        key = "bl:v1:ultra:regions"
        if cluster.redis("HLEN", key) != 2 or cluster.redis("HMGET", key, "meta", self.region) != expected:
            raise ValueError("unexpected region directory")

    def freeze(self, cluster, raw):
        if raw != self.raw or self._unchanged(cluster) != {k: self.evidence[k] for k in ("active", "previous")}:
            raise ValueError("source config changed")
        labels = {"boxlite-pool": "next", "boxlite-stage": "ultra"}
        meta = dict(name=self.frozen, namespace="ultra", labels=labels,
                    annotations={"boxlite.io/release-request": self.rid})
        obj = dict(apiVersion="v1", kind="ConfigMap", metadata=meta, immutable=True, data={"pool.json": raw})
        cluster.kube("create", "-f", "-", data=json.dumps(obj))
        self.evidence["snapshot"] = self._target(cluster)
        return self.prior

    def stop(self, cluster):
        state.publish(self.proof, self.evidence)
        raise RegionDirectoryPublished()

    def _patch(self, *, dry_run):
        tests = {"/metadata/" + k: v for k, v in self.evidence["active"].items()}
        tests["/data/pool.json"] = self.before
        ops = [dict(op="test", path=k, value=v) for k, v in tests.items()]
        ops.append(dict(op="replace", path="/data/pool.json", value=self.raw))
        flags = ["--dry-run=server"] if dry_run else []
        raw = self.cluster.kube("patch", "configmap", self.name, "--type=json", "--patch-file=/dev/stdin",
                                *flags, "-o", "json", data=json.dumps(ops))
        actual = _identity(json.loads(raw), self.name, self.raw, False)
        if actual["uid"] != self.evidence["active"]["uid"]:
            raise ValueError("config identity changed")

    def finish(self):
        # The caller still holds the original release lock. A lost patch response
        # can only be reconciled read-only, never by issuing a second patch.
        self._verify_directory(self.cluster, self.after)
        state.publish(self.attempt, self.evidence)
        self._patch(dry_run=False)
