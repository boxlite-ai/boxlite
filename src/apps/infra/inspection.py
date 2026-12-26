"""Bounded, read-only probes of the resources backing approved stack outputs."""
from ipaddress import ip_address
import json
import os
import re

from infra import run
from jobs.components import Cluster, command
from release import runner_clients


def stack(client, module):
    if (client.project != os.environ["CP_GCP_PROJECT"] or client.region != os.environ["CP_REGION"]
            or client.env != os.environ["CP_ENVIRONMENT"]):
        raise ValueError("client scope differs from stack")
    return run.read(client.env, module)


def resource(client, service, name):
    params = {"view": "INSTANCE_VIEW_FULL"} if service == "alloydb" else {}
    result = runner_clients.request(f"https://{service}.googleapis.com/v1/{name}", client.token(), **params)
    if result["name"] != name or not result.get("uid"):
        raise ValueError("unconfirmed resource identity")
    return result


def alloydb(client, stack, *, reader=False):
    ns = run.namespace(client.env)
    root = f"projects/{client.project}/locations/{client.region}/clusters/{ns}"
    if stack["cluster"] != root:
        raise ValueError("foreign AlloyDB cluster")
    obj = resource(client, "alloydb", f"{root}/instances/{ns}-{'read' if reader else 'primary'}")
    if (obj["instanceType"] != ("READ_POOL" if reader else "PRIMARY") or
            (not reader and obj["ipAddress"] != stack["database_ip"])):
        raise ValueError("unexpected AlloyDB endpoint")
    result = dict(resource=obj["name"], uid=obj["uid"], state=obj["state"], etag=obj.get("etag"),
                  healthy=obj["state"] == "READY" and not obj.get("reconciling"),
                  cpus=obj["machineConfig"]["cpuCount"])
    if reader:
        result["read_nodes"] = obj["readPoolConfig"]["nodeCount"]
        result["healthy"] &= len(obj.get("nodes", [])) == result["read_nodes"]
    else:
        writer = obj.get("writableNode", {})
        replicas = sorted(node["id"] for node in obj.get("nodes", [])
                          if node.get("id") and node["id"] != writer.get("id")
                          and node.get("zoneId") and node["zoneId"] != writer.get("zoneId")
                          and node.get("state") in {"HEALTHY", "RUNNING:HEALTHY"})
        # A zonal primary can expose only the writable zone even in FULL view.
        # Report instance readiness separately from eligibility for promotion.
        zone = writer.get("zoneId") or ""
        regional = obj.get("availabilityType") == "REGIONAL"
        # Some regional FULL responses expose only the writer zone and one
        # explicit hot standby. Keep zone evidence distinct from node IDs.
        nodes = obj.get("nodes", [])
        peer = nodes[0] if len(nodes) == 1 else {}
        standby_zone = peer.get("zoneId") or ""
        by_zone = (regional and set(writer) == {"zoneId"}
                   and set(peer) == {"zoneId", "isHotStandby"} and peer["isHotStandby"] is True
                   and bool(re.fullmatch(re.escape(client.region) + "-[a-z]", standby_zone))
                   and standby_zone != zone)
        result.update(writer=writer.get("id"), writer_zone=zone, ha=regional,
                      standby=replicas if regional and writer.get("id") else [])
        if by_zone:
            result["hot_standby_zone"] = standby_zone
        in_region = bool(re.fullmatch(re.escape(client.region) + "-[a-z]", zone))
        result["healthy"] &= (in_region and ip_address(obj["ipAddress"]).is_private
                              and writer.get("state") in (None, "HEALTHY", "RUNNING:HEALTHY")
                              and (obj.get("availabilityType") == "ZONAL" or
                                   (regional and bool(writer.get("id"))) or by_zone))
    return result


def valkey(client, data):
    name = run.namespace(client.env) + "-valkey"
    root = f"projects/{client.project}/locations/{client.region}/instances/{name}"
    obj = resource(client, "memorystore", root)
    endpoints = [connection["pscAutoConnection"] for endpoint in obj.get("endpoints", [])
                 for connection in endpoint["connections"]
                 if connection.get("pscAutoConnection", {}).get("connectionType") == "CONNECTION_TYPE_DISCOVERY"]
    if (len(endpoints) != 1 or endpoints[0]["ipAddress"] != data["valkey_host"]
            or endpoints[0]["port"] != data["valkey_port"] or not ip_address(data["valkey_host"]).is_private):
        raise ValueError("foreign discovery endpoint")
    return dict(resource=root, uid=obj["uid"], state=obj["state"], healthy=obj["state"] == "ACTIVE",
                shards=obj["shardCount"], replicas=obj.get("replicaCount", 0), version=obj["engineVersion"])


def slots(data):
    # Read only the cluster topology at discovery. Application data stays behind Envoy.
    from release import private_link
    with private_link.forward(data["valkey_host"], data["valkey_port"], stack=data) as (host, port):
        raw = command(["redis-cli", "--json", "-h", host, "-p", str(port), "CLUSTER", "SLOTS"], timeout=15)
    result, start = [], 0
    for first, last, owner, *replicas in sorted(json.loads(raw)):
        if first != start or not first <= last < 16384 or not replicas or not owner[2]:
            raise ValueError("incomplete Valkey slot coverage")
        result.append([first, last, owner[2]])
        start = last + 1
    if start != 16384:
        raise ValueError("missing Valkey slots")
    return result


def gke(client, data):
    ns = run.namespace(client.env)
    if data["cluster"] != ns or data["namespace"] != ns:
        raise ValueError("foreign GKE cluster")
    path = f"projects/{client.project}/locations/{client.region}/clusters/{ns}/nodePools/{ns}"
    url = f"https://container.googleapis.com/v1/{path}"
    obj = runner_clients.request(url, client.token())
    if (obj["name"] != ns or obj["selfLink"] != url or not obj.get("etag")
            or not obj["locations"] or any(not zone.startswith(client.region + "-") for zone in obj["locations"])):
        raise ValueError("unconfirmed GKE node pool identity")
    return dict(resource=path, etag=obj["etag"], state=obj["status"], healthy=obj["status"] == "RUNNING",
                machine_type=obj["config"]["machineType"], node_limit=obj["autoscaling"]["totalMaxNodeCount"],
                zones=sorted(obj["locations"]))


def cluster(client):
    data = stack(client, "gke")
    if data["namespace"] != run.namespace(client.env) or data["cluster"] != data["namespace"]:
        raise ValueError("unexpected workload namespace")
    return Cluster(data)


def clickhouse(client):
    k = cluster(client)
    workload = json.loads(k.kube("get", "statefulset", "clickhouse", "-o", "json"))
    claim = json.loads(k.kube("get", "pvc", "telemetry", "-o", "json"))
    pods = json.loads(k.kube("get", "pods", "-o", "json"))["items"]
    owners = [p for p in pods if any(v.get("persistentVolumeClaim", {}).get("claimName") == "telemetry"
                                     for v in p["spec"].get("volumes", []))]
    if (len(owners) != 1 or workload["spec"]["replicas"] != 1
            or any(o["metadata"]["namespace"] != k.ns for o in (claim, workload, *owners))
            or claim["spec"]["volumeName"] != f"{k.ns}-telemetry"
            or claim["spec"]["accessModes"] != ["ReadWriteOnce"] or claim["status"]["phase"] != "Bound"):
        raise ValueError("unconfirmed exclusive ClickHouse volume ownership")
    pod = owners[0]
    meta = pod["metadata"]
    if (meta["name"] != "clickhouse-0" or meta.get("deletionTimestamp")
            or not any(owner.get("controller") and owner["uid"] == workload["metadata"]["uid"]
                       for owner in meta["ownerReferences"])):
        raise ValueError("unconfirmed ClickHouse pod ownership")
    container = next(c for c in pod["spec"]["containers"] if c["name"] == "clickhouse")
    limits = container["resources"]["requests"]
    size = re.fullmatch(r"([1-9][0-9]*)Gi", claim["status"]["capacity"]["storage"])
    if not size:
        raise ValueError("unknown ClickHouse capacity")
    ready = any(c["type"] == "Ready" and c["status"] == "True" for c in pod["status"]["conditions"])
    ready &= workload["status"]["observedGeneration"] == workload["metadata"]["generation"]
    ready &= workload["status"]["currentRevision"] == workload["status"]["updateRevision"]
    storage = claim["spec"].get("storageClassName")
    expandable = False
    if storage:
        provisioner = json.loads(k.kube("get", "storageclass", storage, "-o", "json"))
        expandable = provisioner.get("allowVolumeExpansion") is True
    return dict(resource=workload["metadata"]["uid"], generation=workload["metadata"]["generation"],
                uid=claim["metadata"]["uid"], pod=meta["uid"], storage_gib=int(size[1]),
                expandable=expandable, healthy=ready, cpu=limits["cpu"], memory=limits["memory"],
                image=container["image"])


def health(component, client, *, reader=False):
    if component == "all":
        values = {m: health(m, client) for env, m in run.discover() if env == client.env}
        return dict(healthy=bool(values) and all(v["healthy"] for v in values.values()), modules=values)
    module = "observability" if component == "clickhouse" else component
    data = stack(client, module)
    if module == "gke":
        return gke(client, data)
    if module == "valkey":
        return valkey(client, data)
    if module == "alloydb":
        return alloydb(client, data, reader=reader)
    if module == "observability":
        return clickhouse(client)
    ns = run.namespace(client.env)
    if module == "network":
        name, path = ns, "global/networks/"
    elif module == "runner-infra" and re.fullmatch(r"[a-z0-9-]+", data["template_version"]):
        name = f"{ns}-runner-{data['template_version']}"
        path = "global/instanceTemplates/" if client.env == "ultra" else f"regions/{client.region}/instanceTemplates/"
    else:
        raise ValueError("unsupported stack")
    obj = client.gce(f"compute/v1/projects/{client.project}/{path}{name}")
    if obj["name"] != name or not obj["id"]:
        raise ValueError("unexpected cloud resource")
    return dict(resource=name, uid=obj["id"], healthy=True, evidence="resource-present")
