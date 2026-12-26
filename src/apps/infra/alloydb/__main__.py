import pulumi
import pulumi_gcp as gcp
import pulumi_random as random
from infra.shared import cfg, env, namespace, prerequisite, protected, publish, retain, region

network = prerequisite("network")
# Only the bootstrap database administrator can retrieve this credential.
# Runtime and migration roles receive their own credentials out of band.
admin = random.RandomPassword("postgres", length=40, special=False,
                              opts=pulumi.ResourceOptions(protect=retain))
secret = gcp.secretmanager.Secret("postgres", secret_id=f"{namespace}-postgres",
                                  replication={"auto": {}}, deletion_protection=retain,
                                  opts=protected)
version = gcp.secretmanager.SecretVersion("postgres", secret=secret.id,
                                          secret_data=admin.result, opts=protected)
cluster = gcp.alloydb.Cluster(
    "cluster", cluster_id=namespace, location=region, deletion_protection=retain,
    initial_user={"user": "postgres", "password": admin.result},
    network_config={"network": network["network_id"]},
    automated_backup_policy={
        "enabled": True, "location": region, "quantity_based_retention": {"count": 14},
        "weekly_schedule": {"days_of_weeks": ["MONDAY", "TUESDAY", "WEDNESDAY", "THURSDAY",
                                              "FRIDAY", "SATURDAY", "SUNDAY"],
                            "start_times": [{"hours": 4, "minutes": 0, "seconds": 0, "nanos": 0}]}},
    opts=pulumi.ResourceOptions.merge(protected, pulumi.ResourceOptions(depends_on=[version])))
machine = {"cpu_count": cfg.require_int("cpus")}
primary = gcp.alloydb.Instance(
    "primary", cluster=cluster.name, instance_id=f"{namespace}-primary",
    instance_type="PRIMARY", machine_config=machine,
    availability_type=((cfg.get("availabilityType") or "ZONAL") if env == "ultra"
                       else "ZONAL" if env == "dev" else "REGIONAL"),
    opts=protected)
if cfg.require_bool("readPool"):
    gcp.alloydb.Instance(
        "read", cluster=cluster.name, instance_id=f"{namespace}-read",
        instance_type="READ_POOL", machine_config=machine,
        read_pool_config={"node_count": (cfg.get_int("readNodes") or 1) if env == "ultra" else 1},
        opts=pulumi.ResourceOptions.merge(protected, pulumi.ResourceOptions(depends_on=[primary])))
publish(database_ip=primary.ip_address, database_port=5432, cluster=cluster.name)
