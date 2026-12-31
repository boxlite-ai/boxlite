"""Independent jobs. Run only behind release.entry's environment lock."""
from concurrent.futures import ThreadPoolExecutor
import json
import secrets
import subprocess
import time
from urllib.parse import urlsplit

from release import candidate
from jobs import migrate, regions, telemetry
from kubernetes import workload_tuning, manifests


def scope(env, stacks):
    gke = stacks.get("gke")
    context = gke or stacks["alloydb"]
    region, project = context["region"], context["project"]
    expected = "ultra" if env == "ultra" else "cp-" + env
    if (env not in ("dev", "stage", "prod", "ultra")
            or (gke and gke["namespace"] != expected)
            or (env == "ultra" and (project != candidate.ULTRA_PROJECT or (gke and gke["cluster"] != expected)))
            or any(s["environment"] != env or s["region"] != region or s["project"] != project
                   or s["module"] != name for name, s in stacks.items())):
        raise ValueError("inconsistent stack outputs")
    return context


def command(argv, data=None, timeout=120):
    return subprocess.run(argv, input=data, text=True, capture_output=True,
                          timeout=timeout, check=True).stdout.strip()


class Cluster:
    def __init__(self, gke):
        self.ns = gke["namespace"]
        self.context = "gke_{project}_{region}_{cluster}".format(**gke)
        self.env = gke["environment"]
        self.internal = regions.endpoint(gke["envoy"], "envoy", self.env, "redis")

    def kube(self, *args, data=None, timeout=120):
        return command(["kubectl", "--context", self.context, "--namespace", self.ns, *args],
                       data=data, timeout=timeout)

    def get(self, kind, name):
        raw = self.kube("get", kind, name, "--ignore-not-found", "-o", "json")
        if not raw:
            return None
        resource = json.loads(raw)
        meta = resource["metadata"]
        if (meta["labels"].get("boxlite-pool") != "next" or (self.env == "ultra"
                and (meta.get("namespace") != "ultra" or meta["labels"].get("boxlite-stage") != "ultra"))):
            raise RuntimeError("refusing to adopt resource outside the next pool")
        return resource

    def apply(self, obj):
        kind, name = obj["kind"], obj["metadata"]["name"]
        current = self.get(kind, name)
        if current and obj.get("immutable"):
            if current["data"] != obj["data"] or not current.get("immutable"):
                raise RuntimeError("immutable configuration replaced")
            return
        if current and kind == "Deployment":
            # JSON merge patch omits spec.replicas while the HPA owns it.
            # A concurrent edit aborts the change instead of replacing it.
            obj["metadata"]["resourceVersion"] = current["metadata"]["resourceVersion"]
            self.kube("patch", kind, name, "--type", "merge", "--patch-file=/dev/stdin",
                      data=json.dumps(obj))
        else:
            self.kube("apply", "--server-side", "--field-manager=cp-deploy", "-f", "-",
                      data=json.dumps(obj))

    def config(self, name, raw, immutable):
        labels = {"boxlite-pool": "next"}
        if self.env == "ultra":
            labels["boxlite-stage"] = "ultra"
        self.apply(dict(kind="ConfigMap", apiVersion="v1", immutable=immutable,
                        metadata=dict(name=name, namespace=self.ns, labels=labels),
                        data={"pool.json": raw}))

    def redis(self, *args, origin=None):
        u = urlsplit(origin or self.internal)
        from release import private_link
        if private_link.active() and u.hostname == "envoy.ultra.svc" and u.port == 6379:
            spec = self.get("Deployment", "envoy")["spec"]["template"]["spec"]
            if (spec.get("automountServiceAccountToken") is not False
                    or [c["image"] for c in spec["containers"] if c["name"] == "cache-probe"]
                    != [private_link.probe_image()]):
                raise ValueError("isolated cache probe required")
            return json.loads(self.kube("exec", "deployment/envoy", "-c", "cache-probe", "--",
                                        "redis-cli", "--json", "-2", "-h", u.hostname, "-p",
                                        str(u.port), *args, timeout=12))
        from infra import isolation
        via_cluster = isolation.managed() and (u.hostname, u.port) == ("envoy.ultra.svc", 6379)
        link = private_link.cluster_port("envoy") if via_cluster else private_link.forward(u.hostname, u.port)
        with link as (host, port):
            return json.loads(command(["redis-cli", "--json", "-2", "-h", host, "-p",
                                       str(port), *args], timeout=10))

    def probe_cache(self):
        # Use a single-slot, expiring key in a reserved prefix. Each command
        # reconnects, including the cross-entry readback.
        service = f"redis://envoy.{self.ns}.svc:6379"
        nonce = secrets.token_hex(16)
        key = f"bl:v1:{self.env}:release:{{{nonce}}}"
        for entry, other in [(service, self.internal), (self.internal, service)]:
            value = secrets.token_hex(16)
            if self.redis("SET", key, value, "EX", "60", origin=entry) != "OK":
                raise RuntimeError("Envoy write failed")
            if self.redis("EVAL", "return redis.call('GET',KEYS[1])", "1", key, origin=other) != value:
                raise RuntimeError("Envoy cross-entry readback failed")

    def version(self, version, components):
        """Verify a single ready Pod cohort across all reads under one deadline."""
        deadline = time.monotonic() + 240

        def read(args):
            remaining = deadline - time.monotonic()
            if remaining <= 0:
                raise TimeoutError("replica verification deadline elapsed")
            return self.kube("get", *args, timeout=min(8, remaining))

        with ThreadPoolExecutor(max_workers=6) as workers:
            def cohort():
                requests = []
                for label in components:
                    name = "autoscaler-next" if label == "autoscaler" else label
                    requests.extend([("deployment", name, "-o", "json"),
                                     ("pods", "-l", f"app={label},boxlite-pool=next", "-o", "json")])
                raw = list(workers.map(read, requests))
                members = {}
                for label, dep, pods in zip(components, raw[::2], raw[1::2]):
                    group = _readers(self.ns, label, json.loads(dep), json.loads(pods)["items"])
                    if not group or members.keys() & group.keys():
                        return {}
                    members.update(group)
                return members

            while time.monotonic() < deadline:
                try:
                    before = cohort()
                    paths = [("--raw", f"/api/v1/namespaces/{self.ns}/pods/{pod}:8080/proxy/config-version")
                             for pod in before]
                    observed = dict(zip(before, workers.map(read, paths)))
                    if (observed and all(v == str(version) for v in observed.values())
                            and before == cohort() and time.monotonic() < deadline):
                        return observed
                except (subprocess.CalledProcessError, subprocess.TimeoutExpired):
                    pass
                time.sleep(max(0, min(3, deadline - time.monotonic())))
        raise TimeoutError("not all API and autoscaler replicas loaded the selected config")

    def check_images(self, runner, settings):
        gcp = settings["gcp"]
        if runner["template_version"] != gcp["template_version"]:
            raise ValueError("template version mismatch")
        for key, size in (("system_image", "boot_gib"), ("data_image", "data_gib")):
            image = runner[key]
            _, project, _, _, name = image["path"].split("/")
            actual = json.loads(command(["gcloud", "compute", "images", "describe", name,
                                         "--project", project, "--format=json"]))
            if (actual["id"] != image["id"] or actual["status"] != "READY"
                    or int(actual["diskSizeGb"]) > gcp["storage"][size]):
                raise ValueError("wrong image ID, readiness or minimum capacity")
            if self.env == "ultra" and "native_sha256" in runner:
                from release import image_import
                image_import.check_image(actual, project, name, image["id"], gcp["region"],
                                         key == "system_image")


def _readers(namespace, component, deployment, pods):
    meta, spec, status = deployment["metadata"], deployment["spec"], deployment.get("status", {})
    name = "autoscaler-next" if component == "autoscaler" else component
    expected = spec["replicas"]
    if (meta["namespace"] != namespace or meta["name"] != name or not meta["uid"]
            or meta.get("deletionTimestamp") or meta["labels"]["boxlite-pool"] != "next"
            or meta["labels"]["app"] != component or status.get("observedGeneration") != meta["generation"]
            or expected < 1 or (component == "autoscaler" and expected != 2)
            or any(status.get(key) != expected for key in (
                "readyReplicas", "updatedReplicas", "availableReplicas", "replicas"))):
        return {}
    readers = {}
    for pod in pods:
        item = pod["metadata"]
        if item.get("deletionTimestamp"):
            continue
        if (not item["uid"] or item["namespace"] != namespace or item["name"] in readers
                or any(item["labels"].get(key) != value for key, value in spec["selector"]["matchLabels"].items())
                or not any(c["type"] == "Ready" and c["status"] == "True"
                           for c in pod.get("status", {}).get("conditions", []))):
            return {}
        readers[item["name"]] = (item["uid"], meta["uid"], meta["generation"])
    return readers if len(readers) == len(set(readers.values())) == expected else {}


def wait_api_hpa(cluster, desired):
    # A new Deployment can finish its first rollout at one replica before the
    # HPA observes it. Wait for the requested bounds and all serving replicas.
    from jobs import k8s_ops

    deadline = time.monotonic() + 240
    while time.monotonic() < deadline:
        state, deployment, _, hpa = k8s_ops._read(cluster, "api")
        if hpa and hpa["spec"] != desired:
            raise RuntimeError("API HPA policy mismatch")
        if (hpa and state["hpa"]["active"] and state["ready"]
                and desired["minReplicas"] <= state["replicas"] <= desired["maxReplicas"]):
            return deployment
        time.sleep(3)
    raise TimeoutError("API autoscaling or replicas not ready")


def check_delivery(settings, previous, options):
    delegated = options.get("native_delivery") == "mac"
    if previous:
        container = previous["spec"]["template"]["spec"]["containers"][0]
        if not delegated and any(row["name"] == "CP_ULTRA_NATIVE_DELIVERY"
                                 for row in container.get("env", [])):
            raise ValueError("cannot silently drop Native delivery delegation")
    if not delegated:
        return
    cloud, pool = settings["gcp"], settings["pool"]
    [area] = pool["regions"]
    if (settings["mode"] not in ("observe", "scale_out")
            or cloud["region"] != "us-east5" or cloud["bucket"].startswith("ultra-mock-")
            or max(pool["max_instances"], area["max_instances"]) > 4
            or area["machine_types"] != ["n4-standard-32"]
            or cloud["storage"]["boot_gib"] != 100 or cloud["storage"]["data_gib"] != 640
            or not cloud["machines"] or any(m["machine"] != "n4-standard-32"
                or not 0 < m["cost"] <= 3_750_000 for m in cloud["machines"])):
        raise ValueError("Native delivery outside the qualified pool")


def deploy(request, manifest, stacks, cluster):
    docs = manifests.resources(request, manifest, stacks)
    workload_tuning.configure(request, manifest, docs[-1])
    if request["action"] == "preview":
        return {"resources": docs}
    dep = docs[-1]
    name = dep["metadata"]["name"]
    component = request["component"]
    tracked = request["environment"] == "ultra" and "request_id" in request
    if tracked:
        dep["metadata"]["annotations"] = {"boxlite.io/release-request": request["request_id"]}
    previous = cluster.get("Deployment", name)
    before = previous["spec"]["template"]["spec"]["containers"][0]["image"] if previous else None
    if request["environment"] == "ultra" and component in {"api", "autoscaler"}:
        config = cluster.get("ConfigMap", "ultra-pool")
        settings = json.loads(config["data"]["pool.json"])
        regions.validate_scope(settings)
        if settings["gcp"]["environment"] != "ultra":
            raise ValueError("unexpected ultra pool")
        candidate.check_channel(manifest, "ultra", settings["gcp"]["bucket"])
        channel = dep["metadata"]["labels"]["boxlite-channel"]
        if component == "autoscaler" and channel == "release":
            check_delivery(settings, previous, request.get("options", {}))
        for doc in docs:
            existing = cluster.get(doc["kind"], doc["metadata"]["name"])
            if existing and existing["metadata"]["labels"].get("boxlite-channel") != channel:
                raise ValueError("refusing to replace another channel")
        if component == "api" and channel == "mock" and cluster.get("hpa", "api"):
            raise ValueError("unexpected HPA on mock API")
    if component == "api" and "replicas" in dep["spec"] and cluster.get("hpa", "api"):
        cluster.kube("delete", "hpa", "api", "--wait=true")
    for obj in docs:
        cluster.apply(obj)
    cluster.kube("rollout", "status", "deployment/" + name, "--timeout=600s", timeout=620)
    hpa = next((obj for obj in docs if obj["kind"] == "HorizontalPodAutoscaler"), None)
    actual = (wait_api_hpa(cluster, hpa["spec"]) if hpa and request["environment"] == "ultra"
              else cluster.get("Deployment", name))
    image = actual["spec"]["template"]["spec"]["containers"][0]["image"]
    if image != manifest["images"][component] or not actual["status"].get("availableReplicas"):
        raise RuntimeError("deployment readback mismatch")
    if tracked:
        marker = actual["metadata"].get("annotations", {}).get("boxlite.io/release-request")
        config_hash = actual["spec"]["template"]["metadata"]["annotations"]["boxlite/config"]
        if marker != request["request_id"] or config_hash != manifest["configs"][component]:
            raise RuntimeError("deployment request or configuration readback mismatch")
    previous_config = (previous["spec"]["template"]["metadata"]["annotations"]["boxlite/config"]
                       if previous else None)
    result = dict(component=component, previous_image=before, image=image,
                  previous_config_sha256=previous_config, config_sha256=manifest["configs"][component],
                  previous_replicas=previous["spec"].get("replicas") if previous else None,
                  replicas=actual["spec"].get("replicas"), generation=actual["metadata"]["generation"])
    if component == "otel-collector":
        url = regions.endpoint(stacks["observability"]["otlp"], "otel", request["environment"], "http")
        result["otlp_probe"] = telemetry.probe(url, request["environment"], image)
    if component == "envoy":
        cluster.probe_cache()
        result["dual_entry"] = True
    if component in ("api", "autoscaler"):
        current = cluster.get("ConfigMap", regions.config_name(request["environment"]))
        version = json.loads(current["data"]["pool.json"])["pool"]["config_version"]
        result["loaded"] = cluster.version(version, [component])
        if component == "autoscaler" and request["environment"] == "ultra" and channel == "release":
            from jobs import k8s_ops
            result["leader"] = k8s_ops.verify_controller(cluster, actual, result["loaded"])
    if tracked and "evidence_dir" in request and component in {"envoy", "otel-collector"}:
        # These two probes write temporary data. Never repeat them from an
        # observation-only recovery path after losing the final receipt.
        from jobs.service_recovery import save_probe
        save_probe(request, actual, result)
    return result


def _check_directory(cluster, expected, cloud):
    # The final Lua CAS still arbitrates writers. Detect pre-existing drift
    # before a failed CAS could leave an immutable snapshot behind.
    env, region = cloud["environment"], cloud["region"]
    key = f"bl:v1:{env}:regions"
    active = cluster.get("ConfigMap", regions.config_name(env))
    if expected == 0 and active is None and cluster.redis("HLEN", key) == 0:
        return
    if not active or expected == 0:
        raise ValueError("unexpected region directory state")
    current = json.loads(active["data"]["pool.json"], object_pairs_hook=candidate.distinct)
    regions.validate_scope(current)
    pool = current["pool"].copy()
    [area] = pool.pop("regions")
    meta = regions.canonical(dict(pool, region_order=[region]))
    if (any(current["gcp"][k] != cloud[k] for k in ("environment", "region", "project", "bucket"))
            or regions.integer(current["gcp"]["config_version"], 1) != expected
            or regions.integer(pool["config_version"], 1) != expected
            or area["region_id"] != region or cluster.redis("HLEN", key) != 2
            or cluster.redis("HMGET", key, "meta", region) != [meta, regions.canonical(area)]):
        raise ValueError("stale or inconsistent region directory")


def configure(request, manifest, stacks, cluster):
    env = request["environment"]
    opts = request["options"]
    version, expected = opts["config_version"], opts["expected_version"]
    if regions.integer(version, 1) <= regions.integer(expected):
        raise ValueError("configuration version must increase")
    if request["action"] == "rollback":
        source = regions.integer(opts["previous_version"], 1, expected - 1)
        previous = cluster.get("ConfigMap", f"{regions.config_name(env)}-v{source}")
        if not previous["immutable"]:
            raise ValueError("rollback requires an immutable prior snapshot")
        settings = json.loads(previous["data"]["pool.json"])
        cloud = settings["gcp"]
        if (cloud["environment"] != env or cloud["region"] != stacks["gke"]["region"]
                or cloud["project"] != stacks["gke"]["project"]
                or cloud["config_version"] != source or settings["pool"]["config_version"] != source):
            raise ValueError("wrong rollback scope")
        # A rollback of a placement policy is a new revision of that policy.
        # Readers reject both backwards config and backwards policy numbers.
        prior = cluster.get("ConfigMap", f"{regions.config_name(env)}-v{expected}")
        active = json.loads(prior["data"]["pool.json"])
        if (not prior["immutable"] or active["pool"]["config_version"] != expected
                or active["gcp"]["pool_id"] != cloud["pool_id"]):
            raise ValueError("unconfirmed current policy")
        old = active["pool"]["regions"][0]["policy_version"]
        policy = settings["pool"]["regions"][0]
        if old > policy["policy_version"]:
            policy["policy_version"] = regions.integer(old + 1, 1)
        cloud["config_version"] = settings["pool"]["config_version"] = version
    else:
        stage = json.loads(regions.MSTAGE.read_bytes())["stages"][env]["deploy"]
        settings = regions.compile_pool(env, stage, stacks, version)
    regions.validate_scope(settings)
    if env == "ultra":
        candidate.check_channel(manifest, env, settings["gcp"]["bucket"])
        if settings["gcp"]["bucket"] != stacks["runner-infra"]["bucket"]:
            raise ValueError("ultra release bucket changed")
        if request["action"] != "preview":
            _check_directory(cluster, expected, settings["gcp"])
    if request["action"] == "preview" or request.get("preview_only"):
        return {"snapshot": settings}
    bootstrap = opts.get("bootstrap") is True
    if bootstrap and (settings["mode"] != "observe" or expected != 0):
        raise ValueError("initial configuration must start in observe mode")
    cluster.check_images(manifest["runner_next"], settings)
    regions.publish(settings, expected, cluster, trial=request.get("region_trial"))
    result = {"config_version": version, "sha256": manifests.digest(regions.canonical(settings).encode())}
    if bootstrap:
        result["pending_initial_consumers"] = ["api", "autoscaler"]
    else:
        result["loaded"] = cluster.version(version, ["api", "autoscaler"])
    return result


def run(request, manifest, stacks):
    gke = scope(request["environment"], stacks)
    action = request["action"]
    if action not in {"preview", "deploy", "rollback"}:
        raise ValueError("unexpected component action")
    if request["component"] == "migrate":
        if action == "rollback":
            raise ValueError("schema changes are forward-only")
        sql = migrate.script(manifest, gke["environment"], gke["region"],
                             replay_only=request.get("replay_only") is True)
        if action == "preview":
            return {"migrations": manifest["migrations"]}
        return {"migrations": migrate.apply(sql, stacks["alloydb"], manifest["migrations"])}
    cluster = Cluster(gke)
    if request["component"] == "regions":
        return configure(request, manifest, stacks, cluster)
    return deploy(request, manifest, stacks, cluster)
