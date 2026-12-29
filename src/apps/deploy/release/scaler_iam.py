"""Inspect the live ultra workload's effective permissions without granting any."""
import json
from pathlib import Path
import re
import tempfile

from infra import inspection, isolation
from jobs import regions, runner_ops
from release import candidate, iam_probe, state

READ = ["compute.instances.list", "compute.instances.get", "compute.reservations.list",
        "compute.disks.list", "compute.disks.get", "compute.machineTypes.get", "compute.regions.get",
        "compute.networks.get", "resourcemanager.projects.get", "servicenetworking.services.get",
        "compute.projects.get", "compute.zones.get", "compute.globalOperations.list", "compute.regionOperations.get",
        "compute.zoneOperations.get", "compute.zoneOperations.list", "compute.regionOperations.list",
        "monitoring.timeSeries.list", "cloudquotas.quotas.get"]
CREATE = ["compute.instances.create", "compute.disks.create", "compute.instances.setMetadata"]
# A positive project-level answer here is unsafe for a shared deployment.
INSTANCE = ["compute.instances.delete", "compute.instances.setLabels",
            "compute.instances.setTags", "compute.instances.setServiceAccount"]
BROAD = [*INSTANCE, "compute.disks.delete", "compute.disks.resize",
         "iam.serviceAccounts.actAs", "resourcemanager.projects.setIamPolicy"]
MAX_HOSTS = 4


def requirements(cloud, runner, vm=None):
    project = candidate.match("[a-z][a-z0-9-]{4,28}[a-z0-9]", isolation.PROJECT)
    if (cloud["environment"], cloud["project"], cloud["region"], cloud["subnet"]) != (
            "ultra", project, "us-east5", "ultra"):
        raise ValueError("wrong IAM scope")
    bucket = candidate.match("ultra-(?!mock-)[a-z0-9-]+", cloud["bucket"])
    base = f"https://compute.googleapis.com/compute/v1/projects/{project}"
    template = candidate.match("ultra-runner-[a-z0-9-]+", cloud["template"])
    if template != "ultra-runner-" + runner["template_version"]:
        raise ValueError("unexpected template")
    checks = {
        "project": (f"https://cloudresourcemanager.googleapis.com/v1/projects/{project}:testIamPermissions",
                    READ + CREATE + BROAD),
        "artifacts": (f"https://storage.googleapis.com/storage/v1/b/{bucket}/iam/testPermissions",
                      ["storage.objects.get"]),
        "identity": (f"https://iam.googleapis.com/v1/projects/{project}/serviceAccounts/"
                     f"ultra-runner@{project}.iam.gserviceaccount.com:testIamPermissions",
                     ["iam.serviceAccounts.actAs"]),
        "subnet": (base + "/regions/us-east5/subnetworks/ultra/testIamPermissions",
                   ["compute.subnetworks.get", "compute.subnetworks.use"]),
        "peering_range": (base + "/global/addresses/ultra-services/testIamPermissions",
                          ["compute.globalAddresses.get"]),
        "template": (base + f"/global/instanceTemplates/{template}/testIamPermissions",
                     ["compute.instanceTemplates.get", "compute.instanceTemplates.useReadOnly"]),
    }
    for kind in ("system_image", "data_image"):
        path = candidate.match(rf"projects/{re.escape(project)}/global/images/ultra-(?!mock-)[a-z0-9-]+",
                               runner[kind]["path"])
        checks[kind] = ("https://compute.googleapis.com/compute/v1/" + path + "/testIamPermissions",
                        ["compute.images.get", "compute.images.useReadOnly"])
    if vm is not None:
        add_host(checks, project, vm, 0)
    return checks


def add_host(checks, project, vm, index):
    if vm["project"] != project or vm["channel"] != "release":
        raise ValueError("foreign IAM target")
    zone = candidate.match("us-east5-[a-z]", vm["zone"])
    name = candidate.match("ultra-next-[a-z0-9-]+-[0-9]{4}", vm["name"])
    base = f"https://compute.googleapis.com/compute/v1/projects/{project}/zones/{zone}"
    # Discovery already binds the ordered pair of disk IDs to the host. Only
    # the retained data disk is eligible for expansion.
    boot, data = vm["disks"]
    disk = candidate.match("[a-z][a-z0-9-]{0,62}", data.rsplit("/", 1)[-1])
    if boot == data or not data.endswith(f"/projects/{project}/zones/{zone}/disks/{disk}"):
        raise ValueError("unexpected data disk")
    suffix = f"_{index + 1}" if index else ""
    checks["instance" + suffix] = (f"{base}/instances/{name}/testIamPermissions", INSTANCE)
    checks["data_disk" + suffix] = (f"{base}/disks/{disk}/testIamPermissions", ["compute.disks.resize"])


def assess(checks, grants):
    if grants.keys() != checks.keys():
        raise ValueError("incomplete workload permission reply")
    missing = {}
    for key, (_, expected) in checks.items():
        values = grants[key]
        if not isinstance(values, list) or len(values) != len(set(values)) or not set(values) <= set(expected):
            raise ValueError("unexpected workload permission reply")
        absent = set(expected) - set(values)
        if key == "project":
            absent -= set(BROAD)
        if absent:
            missing[key] = sorted(absent)
    unsafe = sorted(set(grants["project"]) & set(BROAD))
    tested = "instance" in checks and "data_disk" in checks
    return dict(status="VERIFIED" if not missing and not unsafe and tested else "BLOCKED",
                missing=missing, unsafe_project_grants=unsafe, live_instance_checked=tested)


def replicas(cluster):
    obj = json.loads(cluster.kube("get", "serviceaccount", "autoscaler-next", "-o", "json"))
    meta = obj["metadata"]
    if (meta["namespace"] != "ultra" or meta["name"] != "autoscaler-next"
            or meta.get("deletionTimestamp") or "iam.gke.io/gcp-service-account" in meta.get("annotations", {})):
        raise ValueError("unverified service account")
    uid = state.identifier(meta["uid"])
    dep = cluster.get("Deployment", "autoscaler-next")
    template = dep["spec"]["template"]["spec"]
    if (dep["metadata"].get("deletionTimestamp") or template["serviceAccountName"] != "autoscaler-next"):
        raise ValueError("unexpected Autoscaler deployment")
    image, = [item["image"] for item in template["containers"] if item["name"] == "autoscaler"]
    candidate.match(rf"[a-z0-9-]+-docker\.pkg\.dev/{re.escape(isolation.PROJECT)}/ultra-(?!mock-)"
                    r"[a-z0-9-]+/autoscaler@sha256:" + candidate.HASH, image)
    selector = "app=autoscaler,boxlite-pool=next,boxlite-stage=ultra,boxlite-channel=release"
    pods = json.loads(cluster.kube("get", "pods", "-l", selector, "-o", "json"))
    if pods.get("metadata", {}).get("continue") or len(pods["items"]) != 2:
        raise ValueError("two ready Autoscaler replicas required")
    identities = {}
    for item in pods["items"]:
        pod, spec, status = item["metadata"], item["spec"], item["status"]
        name = candidate.match("autoscaler-next-[a-z0-9-]+", pod["name"])
        if (pod.get("deletionTimestamp") or pod["namespace"] != "ultra"
                or spec["serviceAccountName"] != "autoscaler-next" or status["phase"] != "Running"
                or not any(c["type"] == "Ready" and c["status"] == "True" for c in status["conditions"])
                or [c["image"] for c in spec["containers"] if c["name"] == "autoscaler"] != [image]):
            raise ValueError("unexpected Autoscaler replica")
        identities[name] = state.identifier(pod["uid"])
    if len(set(identities.values())) != 2:
        raise ValueError("two distinct Autoscaler replicas required")
    return uid, state.identifier(dep["metadata"]["uid"]), dep["metadata"]["generation"], image, identities


def inspect(client):
    if not isolation.managed() or client.env != "ultra":
        raise ValueError("workload probe requires the ultra management host")
    cluster = inspection.cluster(client)
    settings = state_config(cluster)
    pool = runner_ops.pool(client)
    if (pool["verified"] is not True or pool["unresolved"] or pool["inflight"]
            or type(pool["instances"]) is not int or not 0 <= pool["instances"] <= MAX_HOSTS):
        raise ValueError("unsettled pool")
    with tempfile.TemporaryDirectory() as tmp:
        _, manifest = candidate.download(pool["stable_candidate_tag"], pool["stable_manifest_sha256"],
                                         tmp, environment="ultra")
    hosts = client.discover()
    if len(hosts) != pool["instances"] or settings["gcp"]["bucket"] != inspection.stack(
            client, "runner-infra")["bucket"]:
        raise ValueError("incomplete VM inventory")
    checks = requirements(settings["gcp"], manifest["runner_next"])
    for index, vm in enumerate(hosts.values()):
        add_host(checks, isolation.PROJECT, vm, index)
    if len({url for url, _ in checks.values()}) != len(checks):
        raise ValueError("duplicate workload IAM target")
    before = replicas(cluster)
    script = Path(iam_probe.__file__).read_text()
    reports = []
    for name in sorted(before[-1]):
        output = cluster.kube("exec", "-i", name, "-c", "autoscaler", "--", "python3", "-IB", "-",
                              json.dumps(checks), data=script, timeout=80)
        reports.append(assess(checks, json.loads(output, object_pairs_hook=candidate.distinct)))
    if (replicas(cluster) != before or client.discover() != hosts or runner_ops.pool(client) != pool
            or state_config(cluster) != settings):
        raise ValueError("workload or target changed during IAM check")
    if reports[0] != reports[1]:
        return dict(status="BLOCKED", reason="REPLICA_PERMISSION_MISMATCH", reports=reports)
    return dict(reports[0], replicas_checked=2, instances_checked=len(hosts))


def state_config(cluster):
    settings = json.loads(cluster.get("ConfigMap", "ultra-pool")["data"]["pool.json"],
                          object_pairs_hook=candidate.distinct)
    regions.validate_scope(settings)
    if settings["gcp"]["bucket"].startswith("ultra-mock-"):
        raise ValueError("mock IAM probe forbidden")
    return settings
