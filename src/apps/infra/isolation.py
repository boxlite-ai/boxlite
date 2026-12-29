"""Scope the shared project to resources owned by the ultra stack."""
import os
import re
from contextvars import ContextVar
from pathlib import Path

ENV = "ultra"
PROJECT = os.getenv("CP_ULTRA_PROJECT", "")
DOMAIN = f"@{PROJECT}.iam.gserviceaccount.com"
workstation = ContextVar("ultra_workstation", default=None)
writer = ContextVar("ultra_writer", default=None)
management = ContextVar("ultra_management", default=None)
MANAGEMENT_ROOT = Path("/var/lib/boxlite-management")


def managed():
    """A VM invocation must never inherit a workstation, CI or alternate credential."""
    actor = management.get()
    if actor is None:
        return False
    require_project()
    if (writer.get() or workstation.get() or os.getenv("GITHUB_ACTIONS")
            or os.getenv("CP_ENVIRONMENT") != ENV or os.getenv("CP_REGION") != "us-east5"
            or os.getenv("CP_OPS_ISOLATED") != "1"
            or os.getenv("CP_STATE_ROOT") != str(MANAGEMENT_ROOT)
            or os.getenv("CLOUDSDK_CORE_ACCOUNT") != "ultra-management" + DOMAIN
            or os.getenv("CLOUDSDK_AUTH_IMPERSONATE_SERVICE_ACCOUNT") not in
            ("ultra-infra" + DOMAIN, "ultra-release" + DOMAIN)):
        raise ValueError("unbound management session")
    return True


ULTRA_MASTER = "172.16.1.0/28"


def personal():
    if writer.get() is None:
        return False
    import hashlib
    email = workstation.get()
    if (not email or os.getenv("CLOUDSDK_CORE_ACCOUNT") != email
            or "operator-" + hashlib.sha256(email.encode()).hexdigest() != writer.get()
            or os.getenv("CP_ENVIRONMENT") != ENV or os.getenv("CP_REGION") != "us-east5"
            or os.getenv("CP_OPS_ISOLATED") != "1"):
        raise ValueError("unbound personal IAM identity")
    require_project()
    return True


def authorized_networks(cidr, generation):
    from ipaddress import IPv4Address, IPv4Network
    if generation:
        host = IPv4Address(os.environ["CP_ULTRA_MANAGEMENT_IP"])
        if not host.is_private or host not in IPv4Network(cidr):
            raise ValueError("expected the private management host in the ultra subnet")
        cidr = f"{host}/32"
    return {"cidr_blocks": [{"cidr_block": cidr, "display_name": "ultra-admin"}],
            "gcp_public_cidrs_access_enabled": False, "private_endpoint_enforcement_enabled": True}


def private_proxy():
    """Optional loopback SSH tunnel for the private Kubernetes API only."""
    port = os.getenv("CP_ULTRA_KUBE_PROXY_PORT")
    if port is None:
        return {}
    if not re.fullmatch(r"[1-9][0-9]{3,4}", port) or not 1024 <= int(port) <= 65535:
        raise ValueError("invalid private Kubernetes tunnel port")
    return {"proxy-url": f"socks5://127.0.0.1:{port}"}


def namespace(env):
    return ENV if env == ENV else f"cp-{env}"


def require_project():
    if not re.fullmatch(r"[a-z][a-z0-9-]{4,28}[a-z0-9]", PROJECT) or os.environ["CP_GCP_PROJECT"] != PROJECT:
        raise ValueError("ultra must use its declared shared project")


def require_infra_identity():
    require_project()
    if not personal() and os.getenv("CP_INFRA_IDENTITY") != "ultra-infra" + DOMAIN:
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
        if "runner_issuer" in data:
            expected["runner_issuer"] = "https://autoscaler.ultra.internal:8443"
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
                if urn == "urn:pulumi:ultra::cp-observability::kubernetes:core/v1:PersistentVolume::hyperdx-mongo":
                    claim = values.get("spec", {}).get("claimRef", {})
                    owned = (metadata.get("name") == "ultra-hyperdx-mongo"
                             and claim.get("namespace") == ENV and claim.get("name") == "hyperdx-mongo")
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
            if personal() or managed():
                if identity or values.get("project") != PROJECT or values.get("region") != os.environ["CP_REGION"]:
                    raise ValueError("unexpected generation provider")
            elif identity != f"ultra-{module}{DOMAIN}":
                raise ValueError("unexpected ultra provider identity")
        for field in ("name", "secretId", "clusterId", "instanceId"):
            name = values.get(field)
            if name and not (name == ENV or name.startswith("ultra-") or name.endswith(".ultra.internal.")):
                raise ValueError("unscoped resource in ultra plan")
