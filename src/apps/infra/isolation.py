"""Scope the shared project to resources owned by the ultra stack."""
import os
import re
from contextvars import ContextVar

ENV = "ultra"
PROJECT = os.getenv("CP_ULTRA_PROJECT", "")
DOMAIN = f"@{PROJECT}.iam.gserviceaccount.com"
workstation = ContextVar("ultra_workstation", default=None)


def namespace(env):
    return ENV if env == ENV else f"cp-{env}"


def require_project():
    if not re.fullmatch(r"[a-z][a-z0-9-]{4,28}[a-z0-9]", PROJECT) or os.environ["CP_GCP_PROJECT"] != PROJECT:
        raise ValueError("ultra must use its declared shared project")


def require_infra_identity():
    require_project()
    if os.getenv("CP_INFRA_IDENTITY") != "ultra-infra" + DOMAIN:
        raise ValueError("ultra infrastructure requires its dedicated identity")


def require_bucket(bucket):
    if not re.fullmatch(r"ultra-[a-z0-9](?:[a-z0-9-]{0,55}[a-z0-9])?", bucket):
        raise ValueError("an ultra release bucket is required")


def check_disk(bucket, image):
    prefix = f"projects/{PROJECT}/global/images/ultra-"
    if (not image.startswith(prefix)
            or image.startswith(prefix + "mock-") != bucket.startswith("ultra-mock-")):
        raise ValueError("disk image does not belong to this ultra release channel")


def check_outputs(module, data):
    """Stack metadata alone cannot make another environment's network safe."""
    require_project()
    region = data["region"]
    if module == "network":
        root = f"projects/{PROJECT}"
        subnet = f"{root}/regions/{region}/subnetworks/ultra"
        expected = dict(network=ENV, subnet=ENV, private_dns=ENV,
                        network_id=f"{root}/global/networks/ultra", subnet_id=subnet,
                        psc_subnet_id=subnet + "-psc")
    elif module == "gke":
        expected = dict(cluster=ENV, namespace=ENV, api="https://api.ultra.internal:8443",
                        envoy="redis://envoy.ultra.internal:6379")
    elif module == "runner-infra":
        require_bucket(data.get("bucket", ""))
        expected = dict(template=f"ultra-runner-{data['template_version']}")
    elif module == "observability":
        expected = dict(otlp="http://otel.ultra.internal:4318",
                        clickhouse="clickhouse.ultra.svc.cluster.local")
    elif module == "valkey":
        expected = dict(instance="ultra-valkey")
    elif module == "alloydb":
        expected = dict(cluster=f"projects/{PROJECT}/locations/{region}/clusters/ultra")
    else:
        return
    if any(data.get(key) != value for key, value in expected.items()):
        raise ValueError(f"unexpected ultra resource in {module} outputs")


def check_step(step):
    # Ultra consumes pre-provisioned identities. Even a correctly named URN
    # cannot authorize a change to a project-wide IAM or OS Config policy.
    urn = step["urn"]
    parts = urn.split("::")
    if len(parts) != 4:
        raise ValueError("incomplete resource identity")
    module = parts[1].removeprefix("cp-")
    kind = parts[2].split("$")[-1]
    if kind.startswith(("gcp:projects/", "gcp:organizations/", "gcp:billing/",
                        "gcp:osconfig/", "gcp:serviceaccount/")) or "Iam" in kind or "IAM" in kind:
        raise ValueError("shared project administration is outside ultra infrastructure")
    for key in ("oldState", "newState"):
        state = step.get(key) or {}
        values = state.get("inputs") or {}
        if state.get("importID") or state.get("importId") or values.get("importId"):
            raise ValueError("ultra cannot adopt existing resources")
        if not values:
            continue
        if kind.startswith("kubernetes:"):
            metadata = values.get("metadata", {})
            if kind.endswith(":Namespace"):
                owned = metadata.get("name") == ENV
            elif kind.endswith(":PersistentVolume"):
                owned = metadata.get("name") == "ultra-telemetry"
            else:
                owned = metadata.get("namespace") == ENV
            if not owned:
                raise ValueError("foreign Kubernetes namespace in ultra plan")
        if not (kind.startswith("gcp:") or kind == "pulumi:providers:gcp"):
            continue
        if values.get("project", PROJECT) != PROJECT:
            raise ValueError("foreign project in ultra plan")
        if kind == "pulumi:providers:gcp":
            identity = values.get("impersonateServiceAccount")
            if identity != f"ultra-{module}{DOMAIN}":
                raise ValueError("unexpected ultra provider identity")
        for field in ("name", "secretId", "clusterId", "instanceId"):
            name = values.get(field)
            if name and not (name == ENV or name.startswith("ultra-") or name.endswith(".ultra.internal.")):
                raise ValueError("unscoped resource in ultra plan")
