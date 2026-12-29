"""Cluster, identities and stable entry points. CD owns Deployment and HPA specs."""
import pulumi
import pulumi_gcp as gcp
import pulumi_kubernetes as k8s
from infra.isolation import ULTRA_MASTER, authorized_networks
from infra.shared import (
    cfg, cluster_provider, endpoint, generation, member, namespace, options, prerequisite,
    project, protected, publish, retain, region, shared_project, workload_account,
)

net = prerequisite("network")
minimum = cfg.require_int("nodeMinimum") if shared_project else 2
limit = cfg.require_int("nodeLimit")
if not 1 <= minimum <= limit:
    raise ValueError("invalid regional GKE node range")
if shared_project:
    # The management runner may attach this identity but cannot grant roles.
    node_email = f"{namespace}-nodes@{project}.iam.gserviceaccount.com"
else:
    nodes = gcp.serviceaccount.Account("nodes", account_id=f"{namespace}-nodes", opts=options)
    node_email = nodes.email
    for role in ("container.defaultNodeServiceAccount", "artifactregistry.reader"):
        member(f"node-{role}", f"roles/{role}", pulumi.Output.concat("serviceAccount:", node_email))

cluster = gcp.container.Cluster(
    "cluster", name=namespace, location=region, network=net["network_id"],
    subnetwork=net["subnet_id"], remove_default_node_pool=True, initial_node_count=1,
    private_cluster_config={"enable_private_nodes": True, "enable_private_endpoint": True,
                            "master_ipv4_cidr_block": ULTRA_MASTER if shared_project else "172.16.0.0/28"},
    **({"master_authorized_networks_config": net["cidr"].apply(lambda cidr: authorized_networks(cidr, generation))} if shared_project else {}),
    node_config={"service_account": node_email},
    workload_identity_config={"workload_pool": f"{project}.svc.id.goog"},
    ip_allocation_policy={"cluster_secondary_range_name": "pods",
                          "services_secondary_range_name": "services"},
    datapath_provider="ADVANCED_DATAPATH", deletion_protection=retain, opts=protected)
node_type = cfg.get("machineType") if shared_project else None
pool = gcp.container.NodePool(
    "nodes", name=namespace, location=region, cluster=cluster.name,
    autoscaling={"total_min_node_count": minimum, "total_max_node_count": limit},
    node_config={"machine_type": node_type or "e2-standard-4", "service_account": node_email,
                 "workload_metadata_config": {"mode": "GKE_METADATA"},
                 "oauth_scopes": ["https://www.googleapis.com/auth/cloud-platform"]},
    opts=options)
credentials = {"endpoint": cluster.endpoint, "certificate": cluster.master_auth.cluster_ca_certificate}
provider = cluster_provider(credentials)
ns = k8s.core.v1.Namespace(namespace, metadata={"name": namespace},
                          opts=pulumi.ResourceOptions(provider=provider, depends_on=[pool], protect=retain))
scaler = "autoscaler-next"
scoped = pulumi.ResourceOptions(provider=provider, depends_on=[ns])
meta = {"name": scaler, "namespace": namespace}
accounts = {name: k8s.core.v1.ServiceAccount(name,
            metadata={"name": name, "namespace": namespace}, opts=scoped)
            for name in (scaler, "api", "envoy", "otel-collector", "hyperdx")}
role = k8s.rbac.v1.Role("scaler", metadata=meta, rules=[
    {"apiGroups": ["coordination.k8s.io"], "resources": ["leases"],
     "resourceNames": [scaler], "verbs": ["get", "update"]},
    {"apiGroups": [""], "resources": ["pods"], "verbs": ["list"]},
], opts=scoped)
k8s.rbac.v1.RoleBinding("scaler", metadata=meta,
                        role_ref={"apiGroup": "rbac.authorization.k8s.io", "kind": "Role", "name": scaler},
                        subjects=[{"kind": "ServiceAccount", **meta}],
                        opts=pulumi.ResourceOptions(provider=provider, depends_on=[role, accounts[scaler]]))
k8s.coordination.v1.Lease("scaler", metadata=meta,
                          opts=pulumi.ResourceOptions(provider=provider, depends_on=[ns],
                                                      ignore_changes=["spec"], protect=retain))
if not shared_project:
    member("api-db", "roles/alloydb.client", workload_account("api"))
    member("scaler-db", "roles/alloydb.client", workload_account(scaler))
    member("api-filestore", "roles/file.viewer", workload_account("api"))
    inventory = gcp.projects.IAMCustomRole("api-inventory", role_id=namespace.replace("-", "_") + "_inventory",
        title="Runner instance inventory", permissions=["compute.instances.get", "compute.instances.list"],
        opts=options)
    member("api-inventory", inventory.name, workload_account("api"))
# The native API Pod must bind the exact port published on its private address.
dispatch = cfg.get_int("nativeDispatchPort") if shared_project else None
api = endpoint(provider, net, "api", "api", 8443, "https", dependencies=[ns], dispatch=dispatch)
envoy = endpoint(provider, net, "envoy", "envoy", 6379, "redis", dependencies=[ns])
publish(cluster=cluster.name, namespace=namespace, api=api, envoy=envoy, **credentials)
if dispatch is not None:
    pulumi.export("native_dispatch_port", dispatch)
    if cfg.get_bool("mockCommerce"):
        pulumi.export("mock_commerce", True)

issuer_ingress = []
if shared_project and cfg.get_bool("runnerIssuer") is True:
    if dispatch is None:
        raise ValueError("ultra issuer needs the native dispatch listener")
    issuer = endpoint(provider, net, "autoscaler", "autoscaler", 8443, "https", dependencies=[ns])
    pulumi.export("runner_issuer", issuer)
    issuer_ingress.append({"ports": [{"protocol": "TCP", "port": 8443}],
                           "from": [{"ipBlock": {"cidr": net["cidr"]}}]})

# Only the two elected peers, the private release jobs and the operations
# client Pods can reach the administrative listener. Health checks remain
# available to probes and peer discovery.
k8s.networking.v1.NetworkPolicy("scaler-ingress",
    metadata={"name": "scaler-ingress", "namespace": namespace}, spec={
        "podSelector": {"matchLabels": {"app": "autoscaler"}},
        "policyTypes": ["Ingress"],
        "ingress": [{"ports": [{"protocol": "TCP", "port": 8080}]},
                    {"ports": [{"protocol": "TCP", "port": 8081}],
                     "from": [{"podSelector": {"matchLabels": {"app": app}}}
                              for app in ("autoscaler", "cp-release", "cp-ops")]}] + issuer_ingress,
    }, opts=scoped)
