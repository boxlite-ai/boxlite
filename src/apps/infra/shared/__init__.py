"""Only same-environment providers and dependencies are admissible."""
import json
import os
import re

import pulumi
import pulumi_gcp as gcp

from infra import isolation
from infra.run import DEPENDENCIES, scope, validate

cfg = pulumi.Config("cp")
env = cfg.require("environment")
region = cfg.require("region")
module = pulumi.get_project().removeprefix("cp-")
namespace = isolation.namespace(env)
shared_project = env == isolation.ENV
project = os.environ["CP_GCP_PROJECT"]
if pulumi.get_stack() != env or pulumi.get_project() != f"cp-{module}" or region != os.environ["CP_REGION"]:
    raise ValueError("project and stack configuration disagree")
scope(env, module)
if not re.fullmatch(r"[a-z][a-z0-9-]{4,28}[a-z0-9]", project):
    raise ValueError("invalid GCP project")
# Only the generation lifecycle sets these in its isolated Pulumi subprocess.
generation = os.environ.get("CP_PERSONAL_RUN")
managed = os.environ.get("CP_MANAGED_RUN")
if managed:
    backend = isolation.MANAGEMENT_ROOT / "ultra" / managed / "state"
    if (generation or module == "network" or not shared_project or not re.fullmatch(r"[0-9a-f-]{36}", managed)
            or backend.resolve() != backend or not backend.is_dir()
            or os.environ.get("PULUMI_BACKEND_URL") != backend.as_uri()
            or not os.environ.get("GOOGLE_OAUTH_ACCESS_TOKEN") or os.getenv("GITHUB_ACTIONS")
            or os.getenv("CLOUDSDK_CORE_ACCOUNT") != "ultra-management" + isolation.DOMAIN
            or os.getenv("CLOUDSDK_AUTH_IMPERSONATE_SERVICE_ACCOUNT") != "ultra-infra" + isolation.DOMAIN
            or os.getenv("CP_INFRA_IDENTITY") != "ultra-infra" + isolation.DOMAIN):
        raise ValueError("verified management provider required")
    generation = managed
elif generation:
    from pathlib import Path
    backend = (Path.home().resolve() / ".boxlite-cpctrl/ultra/iam" / generation / "state")
    if (not shared_project or not re.fullmatch(r"[0-9a-f-]{36}", generation)
            or os.environ.get("PULUMI_BACKEND_URL") != backend.as_uri()
            or backend.resolve() != backend or not backend.is_dir()
            or not os.environ.get("GOOGLE_OAUTH_ACCESS_TOKEN") or not os.getenv("CLOUDSDK_CORE_ACCOUNT")
            or os.getenv("CP_INFRA_IDENTITY") or os.getenv("GITHUB_ACTIONS")):
        raise ValueError("temporary resources require a private Mac backend")
retain = not generation
identity = None if generation else f"{namespace}-{module}@{project}.iam.gserviceaccount.com"
provider = gcp.Provider(module, project=project, region=region,
                        impersonate_service_account=identity,
                        **({"default_labels": {"boxlite-stage": env}} if shared_project else {}))
options = pulumi.ResourceOptions(provider=provider)
protected = pulumi.ResourceOptions(provider=provider, protect=retain)


def prerequisite(key):
    if key not in DEPENDENCIES[module]:
        raise ValueError("unexpected upstream Stack")
    if managed and key == "network":
        from infra.run import managed_network
        return pulumi.Output.from_input(managed_network(env))
    stack = pulumi.StackReference(scope(env, key))

    def verify(data):
        if validate(env, key, data)["region"] != region:
            raise ValueError("region mismatch")
        return data
    return stack.outputs.apply(verify)


def cluster_provider(cluster):
    import pulumi_kubernetes as k8s

    def config(values):
        endpoint, cert = values
        return json.dumps({
            "apiVersion": "v1", "kind": "Config", "current-context": namespace,
            "clusters": [{"name": namespace, "cluster": {
                "server": f"https://{endpoint}", "certificate-authority-data": cert,
                **(isolation.private_proxy() if generation else {})}}],
            "contexts": [{"name": namespace, "context": {
                "cluster": namespace, "user": namespace}}],
            "users": [{"name": namespace, "user": {"exec": {
                "apiVersion": "client.authentication.k8s.io/v1beta1",
                "command": "gke-gcloud-auth-plugin",
                "env": [] if generation else [{"name": "CLOUDSDK_AUTH_IMPERSONATE_SERVICE_ACCOUNT",
                         "value": identity}]}}}],
        })
    return k8s.Provider("private-cluster", kubeconfig=pulumi.Output.all(
        cluster["endpoint"], cluster["certificate"]).apply(config), enable_server_side_apply=True)


def publish(**fields):
    for key, value in dict(environment=env, project=project, region=region,
                           module=module, **fields).items():
        pulumi.export(key, value)


def member(key, role, principal):
    if shared_project:
        raise ValueError("project-level IAM is not managed by ultra")
    return gcp.projects.IAMMember(key, project=project, role=role, member=principal, opts=options)


def workload_account(account):
    if shared_project:
        raise ValueError("ultra workload permissions require a separately scoped binding")
    return (f"principal://iam.googleapis.com/projects/{number}/locations/global/"
            f"workloadIdentityPools/{project}.svc.id.goog/subject/ns/{namespace}/sa/{account}")


def endpoint(provider, net, name, app, port, protocol, *, target=None, dependencies=(), dispatch=None):
    import pulumi_kubernetes as k8s

    ports = [{"name": name, "port": port, "targetPort": target or port}]
    if dispatch is not None:
        if (not shared_project or name != "api" or app != "api" or type(dispatch) is not int
                or not 1024 <= dispatch <= 65535 or dispatch in (port, 8080)):
            raise ValueError("invalid ultra private dispatch listener")
        ports.append({"name": "dispatch", "port": dispatch, "targetPort": dispatch})
    address = gcp.compute.Address(name, address_type="INTERNAL", region=region,
                                  subnetwork=net["subnet_id"], opts=protected,
                                  **({"name": f"{namespace}-{name}"} if shared_project else {}))
    issuer = shared_project and name == "autoscaler"
    k8s.core.v1.Service(name, metadata={
        "name": f"{app}-internal", "namespace": namespace,
        "annotations": {"networking.gke.io/load-balancer-type": "Internal",
                        "pulumi.com/skipAwait": "true"},
    }, spec={
        "type": "LoadBalancer", "loadBalancerIP": address.address,
        "loadBalancerSourceRanges": [net["cidr"]] if issuer else [net["cidr"], net["pod_cidr"]],
        **({"externalTrafficPolicy": "Local"} if issuer else {}),
        "selector": ({"app": app, "boxlite-stage": "ultra", "boxlite-pool": "next",
                      "boxlite-channel": "release"} if issuer else {"app": app}),
        "ports": ports,
    }, opts=pulumi.ResourceOptions(provider=provider, depends_on=list(dependencies)))
    fqdn = f"{name}.{env}.internal"
    gcp.dns.RecordSet(name, name=f"{fqdn}.", type="A", ttl=30,
                      managed_zone=net["private_dns"], rrdatas=[address.address], opts=options)
    return f"{protocol}://{fqdn}:{port}"


# A project-wide billing alert would include unrelated dev/stage spend.
# Ultra uses pre-provisioned billing monitoring and a separate runtime cap.
if not shared_project:
    number = gcp.organizations.get_project(project_id=project,
                                          opts=pulumi.InvokeOptions(provider=provider)).number
    gcp.billing.Budget("budget", billing_account=os.environ["CP_BILLING_ACCOUNT"],
                       display_name=f"{namespace}-{module}",
                       amount={"specified_amount": {"currency_code": "USD",
                                                    "units": str(cfg.require_int("budgetUsd"))}},
                       budget_filter={"projects": [f"projects/{number}"]},
                       threshold_rules=[{"threshold_percent": n} for n in (0.5, 0.8, 1.0)],
                       opts=options)
