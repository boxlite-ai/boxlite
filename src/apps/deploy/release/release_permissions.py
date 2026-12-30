"""Read-only, identity-specific diagnostics before preparing release artifacts."""
from concurrent.futures import ThreadPoolExecutor
import json
import subprocess
from urllib.error import HTTPError, URLError

from infra import isolation
from jobs import k8s_ops
from release import lifecycle, runner_clients

PROJECT = {"resourcemanager.projects.get", "container.clusters.get", "container.deployments.update"}
NETWORK = {"compute.networks.get", "compute.subnetworks.get", "compute.globalAddresses.get",
           "compute.firewalls.get", "compute.routers.get", "dns.managedZones.list"}
ERRORS = (OSError, RuntimeError, ValueError, LookupError, subprocess.SubprocessError)


def category(exc):
    if isinstance(exc, HTTPError):
        return "DENIED" if exc.code in (401, 403) else "UNCONFIRMED"
    if isinstance(exc, (URLError, TimeoutError, ConnectionError, subprocess.TimeoutExpired)):
        return "UNREACHABLE"
    return "UNCONFIRMED"


def project(token):
    response = runner_clients.request(
        f"https://cloudresourcemanager.googleapis.com/v1/projects/{isolation.PROJECT}:testIamPermissions",
        token, method="POST", body={"permissions": sorted(PROJECT | NETWORK)})
    return (PROJECT | NETWORK).difference(response.get("permissions", []))


def rules(component):
    yield "get", "", "services", "autoscaler-next"
    yield "list", "", "pods", ""
    yield "create", "", "pods/portforward", ""
    if component == "runner":
        yield "create", "", "pods/exec", ""
        yield "get", "", "configmaps", "ultra-pool"
        yield "get", "apps", "deployments", "autoscaler-next"
    if component in ("api", "autoscaler"):
        name = "autoscaler-next" if component == "autoscaler" else "api"
        yield "get", "apps", "deployments", name
        yield "patch", "apps", "deployments", name
        yield "get", "", "configmaps", "ultra-pool"
        yield "get", "", "pods/proxy", ""
        yield "list", "autoscaling", "horizontalpodautoscalers", ""
        if component == "autoscaler":
            yield "get", "coordination.k8s.io", "leases", name
        else:
            yield "get", "autoscaling", "horizontalpodautoscalers", "api"
            yield "patch", "autoscaling", "horizontalpodautoscalers", "api"


def review(cluster, rule):
    verb, group, kind, name = rule
    resource, _, sub = kind.partition("/")
    attrs = dict(namespace="ultra", group=group, resource=resource, verb=verb)
    if name:
        attrs["name"] = name
    if sub:
        attrs["subresource"] = sub
    body = dict(apiVersion="authorization.k8s.io/v1", kind="SelfSubjectAccessReview",
                spec=dict(resourceAttributes=attrs))
    try:
        data = cluster.kube("create", "--raw", "/apis/authorization.k8s.io/v1/selfsubjectaccessreviews",
                            "-f", "-", data=json.dumps(body), timeout=12)
        status = json.loads(data)["status"]
        if status.get("evaluationError") or type(status.get("allowed")) is not bool:
            return "UNCONFIRMED"
        return "VERIFIED" if status["allowed"] else "DENIED"
    except ERRORS as exc:
        return category(exc)


def inspect(ctx, component):
    """No Kubernetes access until the exact generation and network have been verified."""
    lifecycle.current(ctx)
    failures = {}
    try:
        token = lifecycle.token()
        missing = project(token)
    except ERRORS as exc:
        return {"project.testIamPermissions": category(exc), "resources": "NOT_CHECKED", "rbac": "NOT_CHECKED"}
    for name in missing & PROJECT:
        failures[name] = "DENIED"
    try:
        lifecycle.connect(ctx)
    except ERRORS as exc:
        failures.update({name: "UNCONFIRMED" for name in missing & NETWORK})
        return dict(failures, resources=category(exc), rbac="NOT_CHECKED")
    # Resource-level access can succeed even when a project-level test cannot confirm it.
    try:
        region = ctx.region
        path = f"projects/{isolation.PROJECT}/locations/{region}/clusters/ultra"
        cluster = runner_clients.request("https://container.googleapis.com/v1/" + path, token, fields="name,location")
        if cluster != dict(name="ultra", location=region):
            failures["cluster"] = "UNCONFIRMED"
    except ERRORS as exc:
        failures["cluster"] = category(exc)
    from types import SimpleNamespace
    kube = k8s_ops._cluster(SimpleNamespace(env="ultra", project=isolation.PROJECT, region=ctx.region))
    checks = list(rules(component))
    with ThreadPoolExecutor(max_workers=4) as pool:
        for rule, result in zip(checks, pool.map(lambda item: review(kube, item), checks)):
            if result != "VERIFIED":
                verb, group, kind, name = rule
                failures["rbac." + verb + "." + kind + ("/" + name if name else "")] = result
    return failures


def personal_checks(client, manifest, bucket):
    """Resolve resource URLs locally. No permission or endpoint comes from SSH."""
    from release import scaler_iam
    runner = manifest["runner_next"]
    cloud = dict(environment="ultra", project=client.project, region=client.region, subnet="ultra",
                 bucket=bucket, template="ultra-runner-" + runner["template_version"])
    scopes = scaler_iam.requirements(cloud, runner)
    checks = {key: scopes[key] for key in ("identity", "template", "system_image", "data_image")}
    checks["subnet"] = scopes["subnet"][0], ["compute.subnetworks.use"]
    checks["project"] = scopes["project"][0], [
        *scaler_iam.CREATE, "compute.instances.setServiceAccount", "compute.instances.setLabels",
        "compute.instances.list", "compute.disks.list", "compute.regions.get"]
    hosts = client.discover()
    if not 1 <= len(hosts) <= 2:
        raise ValueError("unexpected replacement cohort")
    for i, host in enumerate(hosts.values()):
        permissions = {}
        scaler_iam.add_host(permissions, client.project, host, i)
        key = "instance" + (f"_{i+1}" if i else "")
        checks[key] = permissions[key][0], ["compute.instances.get", "compute.instances.delete"]
    return checks


def personal(operator, base, bucket):
    """Read-only prediction. The provider still authorizes each individual write."""
    import tempfile
    from release import candidate, candidate_delivery
    try:
        client = candidate_delivery._Mac(operator)
        with tempfile.TemporaryDirectory() as tmp:
            _, manifest = candidate.download(base["tag"], base["sha256"], tmp, environment="ultra", bucket=bucket)
        checks = personal_checks(client, manifest, bucket)
    except ERRORS as exc:
        return {"personal.scope": category(exc)}

    def probe(item):
        name, (url, required) = item
        try:
            grants = runner_clients.request(url, client.token, method="POST", body={"permissions": required})
            return {"personal." + name + "." + rule: "DENIED" for rule in set(required) - set(grants.get("permissions", []))}
        except ERRORS as exc:
            return {"personal." + name: category(exc)}

    with ThreadPoolExecutor(max_workers=4) as pool:
        return {k: v for report in pool.map(probe, checks.items()) for k, v in report.items()}
