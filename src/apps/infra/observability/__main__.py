"""Protected ClickHouse storage and OTLP ingress. Collector and HyperDX roll separately."""
import os
import re
import pulumi
import pulumi_gcp as gcp
import pulumi_kubernetes as k8s
import pulumi_random as random
from infra.isolation import require_bucket
from infra.shared import cfg, cluster_provider, endpoint, env, namespace, prerequisite, protected, publish, retain, region

net = prerequisite("network")
cluster = prerequisite("gke")
provider = cluster_provider(cluster)
zone = f"{region}-a"
capacity = cfg.require_int("storageGiB")
retention = cfg.require_int("retentionDays")
image = os.environ["CP_CLICKHOUSE_IMAGE"]
if not re.fullmatch(r"[a-zA-Z0-9._:/-]+@sha256:[0-9a-f]{64}", image):
    raise ValueError("ClickHouse image must be digest pinned")
disk = gcp.compute.Disk("telemetry", name=f"{namespace}-telemetry",
                        type="pd-balanced", size=capacity, zone=zone, opts=protected)
schedule = gcp.compute.ResourcePolicy(
    "backup", name=f"{namespace}-telemetry", region=region,
    snapshot_schedule_policy={
        "schedule": {"daily_schedule": {"days_in_cycle": 1, "start_time": "04:00"}},
        "retention_policy": {"max_retention_days": retention,
                             "on_source_disk_delete": "KEEP_AUTO_SNAPSHOTS"},
    }, opts=protected)
gcp.compute.DiskResourcePolicyAttachment("telemetry", disk=disk.name,
                                         name=schedule.name, zone=zone, opts=protected)
k = pulumi.ResourceOptions(provider=provider, protect=retain)
if env == "ultra":
    bucket = os.environ["CP_RELEASE_BUCKET"]
    require_bucket(bucket)
    if not bucket.startswith("ultra-mock-"):
        from infra.observability.hyperdx import metadata

        metadata(cfg.require("mongoImage"), namespace, zone, protected, k)
pv = k8s.core.v1.PersistentVolume("telemetry", metadata={"name": f"{namespace}-telemetry"}, spec={
    "capacity": {"storage": f"{capacity}Gi"}, "accessModes": ["ReadWriteOnce"],
    "persistentVolumeReclaimPolicy": "Retain", "storageClassName": "",
    "claimRef": {"namespace": namespace, "name": "telemetry"},
    "csi": {"driver": "pd.csi.storage.gke.io", "volumeHandle": disk.id, "fsType": "ext4"},
    "nodeAffinity": {"required": {"nodeSelectorTerms": [{"matchExpressions": [
        {"key": "topology.kubernetes.io/zone", "operator": "In", "values": [zone]}]}]}},
}, opts=k)
claim = k8s.core.v1.PersistentVolumeClaim("telemetry",
    metadata={"name": "telemetry", "namespace": namespace},
    spec={"accessModes": ["ReadWriteOnce"], "volumeName": pv.metadata.name,
          "storageClassName": "", "resources": {"requests": {"storage": f"{capacity}Gi"}}}, opts=k)
password = random.RandomPassword("telemetry", length=40, special=False)
secret = k8s.core.v1.Secret("credentials", metadata={"name": "cp-clickhouse", "namespace": namespace},
                           string_data={"username": "otel", "password": password.result},
                           opts=pulumi.ResourceOptions.merge(k, pulumi.ResourceOptions(
                               additional_secret_outputs=["data", "stringData"])))
labels = {"app": "clickhouse"}
meta = {"name": "clickhouse", "namespace": namespace}
ingress = [{"from": [{"podSelector": {"matchLabels": {"app": client}}}],
            "ports": [{"protocol": "TCP", "port": port}]}
           for client, port in (("otel-collector", 9000), ("hyperdx", 8123))]
mounts = [{"name": "data", "mountPath": "/var/lib/clickhouse"}]
volumes = [{"name": "data", "persistentVolumeClaim": {"claimName": claim.metadata.name}}]
if env == "ultra" and cfg.get_bool("ckReader") is True:
    from infra.observability import reader
    if bucket.startswith("ultra-mock-"):
        raise ValueError("reader requires native ultra")
    management_ip = os.environ["CP_ULTRA_MANAGEMENT_IP"]
    reader.attach(ingress, mounts, volumes, cfg.require("ckReaderSecret"),
                  net["cidr"].apply(lambda cidr: reader.management_cidr(management_ip, cidr)))
k8s.networking.v1.NetworkPolicy("telemetry", metadata=meta, spec={
    "podSelector": {"matchLabels": labels}, "policyTypes": ["Ingress"],
    "ingress": ingress,
}, opts=k)
k8s.core.v1.Service("clickhouse", metadata=meta, spec={
    "selector": labels, "ports": [{"name": "http", "port": 8123}, {"name": "native", "port": 9000}]
}, opts=k)
k8s.apps.v1.StatefulSet("clickhouse", metadata=meta, spec={
    "serviceName": "clickhouse", "replicas": 1, "selector": {"matchLabels": labels},
    "template": {"metadata": {"labels": labels}, "spec": {
        "automountServiceAccountToken": False,
        "containers": [{"name": "clickhouse", "image": image,
            "env": [{"name": name, "valueFrom": {"secretKeyRef": {
                "name": secret.metadata.name, "key": key}}}
                for name, key in (("CLICKHOUSE_USER", "username"), ("CLICKHOUSE_PASSWORD", "password"))],
            "resources": {"requests": {
                "cpu": (cfg.get("cpu") or "1") if env == "ultra" else "1",
                "memory": (cfg.get("memory") or "2Gi") if env == "ultra" else "2Gi"}},
            "readinessProbe": {"httpGet": {"path": "/ping", "port": 8123}},
            "volumeMounts": mounts}],
        "volumes": volumes,
    }},
}, opts=k)
otlp = endpoint(provider, net, "otel", "otel-collector", 4318, "http")
publish(otlp=otlp, clickhouse=f"clickhouse.{namespace}.svc.cluster.local",
        retention_days=retention, snapshot_policy=schedule.name)
