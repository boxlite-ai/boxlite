import pulumi
import pulumi_gcp as gcp
from infra.shared import cfg, namespace, prerequisite, project, protected, publish, retain, region, shared_project

net = prerequisite("network")
policy = gcp.networkconnectivity.ServiceConnectionPolicy(
    "valkey", name=f"{namespace}-valkey", location=region, service_class="gcp-memorystore",
    network=net["network_id"], psc_config={"subnetworks": [net["psc_subnet_id"]]}, opts=protected)
cluster = gcp.memorystore.Instance(
    "valkey", instance_id=f"{namespace}-valkey", location=region,
    engine_version=cfg.require("engineVersion") if shared_project else "VALKEY_7_2",
    shard_count=cfg.require_int("shards"), replica_count=cfg.require_int("replicas"),
    node_type="STANDARD_SMALL", deletion_protection_enabled=retain,
    desired_auto_created_endpoints=[{"network": net["network_id"], "project_id": project}],
    opts=pulumi.ResourceOptions.merge(protected, pulumi.ResourceOptions(depends_on=[policy])))


def discovery(endpoints):
    matches = [conn.psc_auto_connection for ep in endpoints for conn in ep.connections
               if conn.psc_auto_connection and
               conn.psc_auto_connection.connection_type == "CONNECTION_TYPE_DISCOVERY"]
    if len(matches) != 1:
        raise ValueError("no unique Valkey discovery endpoint")
    return {"host": matches[0].ip_address, "port": matches[0].port}


address = cluster.endpoints.apply(discovery)
publish(valkey_host=address["host"], valkey_port=address["port"],
        **({"instance": cluster.instance_id} if shared_project else {}))
