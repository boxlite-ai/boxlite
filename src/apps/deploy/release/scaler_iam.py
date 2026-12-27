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
        "compute.projects.get", "compute.zones.get", "compute.regionOperations.get",
        "compute.zoneOperations.get", "compute.zoneOperations.list", "compute.regionOperations.list",
        "monitoring.timeSeries.list", "cloudquotas.quotas.get"]
CREATE = ["compute.instances.create", "compute.disks.create"]
# A positive project-level answer here is unsafe for a shared deployment.
BROAD = ["compute.instances.delete", "compute.disks.delete", "compute.disks.resize",
         "iam.serviceAccounts.actAs", "resourcemanager.projects.setIamPolicy"]
INSTANCE = ["compute.instances.delete", "compute.instances.setLabels"]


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
                   ["compute.subnetworks.use"]),
        "template": (base + f"/global/instanceTemplates/{template}/testIamPermissions",
                     ["compute.instanceTemplates.get", "compute.instanceTemplates.useReadOnly"]),
    }
    for kind in ("system_image", "data_image"):
        path = candidate.match(rf"projects/{re.escape(project)}/global/images/ultra-(?!mock-)[a-z0-9-]+",
                               runner[kind]["path"])
        checks[kind] = ("https://compute.googleapis.com/compute/v1/" + path + "/testIamPermissions",
                        ["compute.images.get", "compute.images.useReadOnly"])
    if vm is not None:
        if vm["project"] != project or vm["channel"] != "release":
            raise ValueError("foreign IAM target")
        zone = candidate.match("us-east5-[a-z]", vm["zone"])
        name = candidate.match("ultra-next-[a-z0-9-]+-[0-9]{4}", vm["name"])
        checks["instance"] = (f"{base}/zones/{zone}/instances/{name}/testIamPermissions", INSTANCE)
    return checks


def assess(checks, grants):
    if grants.keys() != checks.keys():
        raise ValueError("incomplete workload permission reply")
    missing = {}
    for key, (_, expected) in checks.items():
        values = grants[key]
        if not isinstance(values, list) or not set(values) <= set(expected):
            raise ValueError("unexpected workload permission reply")
        absent = set(expected) - set(values)
        if key == "project":
            absent -= set(BROAD)
        if absent:
            missing[key] = sorted(absent)
    unsafe = sorted(set(grants["project"]) & set(BROAD))
    tested = "instance" in checks
    return dict(status="VERIFIED" if not missing and not unsafe and tested else "BLOCKED",
                missing=missing, unsafe_project_grants=unsafe, live_instance_checked=tested)


def inspect(client):
    if not isolation.managed() or client.env != "ultra":
        raise ValueError("workload probe requires the ultra management host")
    cluster = inspection.cluster(client)
    settings = state_config(cluster)
    pool = runner_ops.pool(client)
    if pool["verified"] is not True or pool["unresolved"] or pool["inflight"]:
        raise ValueError("unsettled pool")
    with tempfile.TemporaryDirectory() as tmp:
        _, manifest = candidate.download(pool["stable_candidate_tag"], pool["stable_manifest_sha256"],
                                         tmp, environment="ultra")
    hosts = client.discover()
    if len(hosts) != pool["instances"] or settings["gcp"]["bucket"] != inspection.stack(
            client, "runner-infra")["bucket"]:
        raise ValueError("incomplete VM inventory")
    vm = next(iter(hosts.values()), None)
    checks = requirements(settings["gcp"], manifest["runner_next"], vm)

    def account():
        obj = json.loads(cluster.kube("get", "serviceaccount", "autoscaler-next", "-o", "json"))
        meta = obj["metadata"]
        if (meta["namespace"] != "ultra" or meta["name"] != "autoscaler-next"
                or meta.get("deletionTimestamp") or "iam.gke.io/gcp-service-account" in meta.get("annotations", {})):
            raise ValueError("unverified service account")
        return state.identifier(meta["uid"])

    uid = account()
    # A rollout can replace the Deployment during inspection. Select one
    # running Pod by name and recheck the UID after the diagnostic.
    selector = "app=autoscaler,boxlite-pool=next,boxlite-stage=ultra,boxlite-channel=release"
    pods = json.loads(cluster.kube("get", "pods", "-l", selector, "-o", "json"))["items"]
    ready = [p for p in pods if not p["metadata"].get("deletionTimestamp")
             and p["spec"]["serviceAccountName"] == "autoscaler-next"
             and p["status"]["phase"] == "Running"
             and any(c["type"] == "Ready" and c["status"] == "True" for c in p["status"]["conditions"])]
    if len(ready) != 2 or len({p["metadata"]["uid"] for p in ready}) != 2:
        raise ValueError("two ready Autoscaler replicas required")
    dep = cluster.get("Deployment", "autoscaler-next")
    containers = dep["spec"]["template"]["spec"]["containers"]
    image, = [item["image"] for item in containers if item["name"] == "autoscaler"]
    candidate.match(rf"[a-z0-9-]+-docker\.pkg\.dev/{re.escape(isolation.PROJECT)}/ultra-(?!mock-)"
                    r"[a-z0-9-]+/autoscaler@sha256:" + candidate.HASH, image)
    for item in ready:
        if [c["image"] for c in item["spec"]["containers"] if c["name"] == "autoscaler"] != [image]:
            raise ValueError("unexpected Autoscaler deployment")
    pod = ready[0]["metadata"]
    name = candidate.match("autoscaler-next-[a-z0-9-]+", pod["name"])
    output = cluster.kube("exec", "-i", name, "-c", "autoscaler", "--", "python3", "-IB", "-",
                          json.dumps(checks), data=Path(iam_probe.__file__).read_text(), timeout=80)
    if (json.loads(cluster.kube("get", "pod", name, "-o", "json"))["metadata"]["uid"] != pod["uid"]
            or account() != uid or (vm and client.discover() != hosts)):
        raise ValueError("workload or target changed during IAM check")
    return assess(checks, json.loads(output, object_pairs_hook=candidate.distinct))


def state_config(cluster):
    settings = json.loads(cluster.get("ConfigMap", "ultra-pool")["data"]["pool.json"],
                          object_pairs_hook=candidate.distinct)
    regions.validate_scope(settings)
    if settings["gcp"]["bucket"].startswith("ultra-mock-"):
        raise ValueError("mock IAM probe forbidden")
    return settings
