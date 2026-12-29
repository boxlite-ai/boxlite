"""Private HyperDX metadata for the native ultra release channel."""
import re


NAME = "hyperdx-mongo"
INIT = """const h = db.getSiblingDB("hyperdx");
h.createUser({user: "hyperdx", pwd: process.env.HYPERDX_DB_PASSWORD,
              roles: [{role: "readWrite", db: "hyperdx"}]});
"""
CHECK = """const h = db.getSiblingDB("hyperdx");
if (!h.auth("hyperdx", process.env.HYPERDX_DB_PASSWORD).ok ||
    !h.runCommand({listCollections: 1, nameOnly: true}).ok) quit(1);
"""


def metadata(image, namespace, zone, protected, k):
    import pulumi
    import pulumi_gcp as gcp
    import pulumi_kubernetes as k8s
    import pulumi_random as random

    if namespace != "ultra" or not re.fullmatch("docker[.]io/library/mongo@sha256:[0-9a-f]{64}", image):
        raise ValueError("expected the digest-pinned ultra MongoDB image")
    meta = {"name": NAME, "namespace": namespace}
    labels = {"app": NAME, "boxlite-pool": "next", "boxlite-stage": namespace}
    volume = f"{namespace}-{NAME}"
    disk = gcp.compute.Disk(NAME, name=volume, type="pd-balanced", size=10, zone=zone, opts=protected)
    pv = k8s.core.v1.PersistentVolume(NAME, metadata={"name": volume}, spec={
        "capacity": {"storage": "10Gi"}, "accessModes": ["ReadWriteOnce"],
        "persistentVolumeReclaimPolicy": "Retain", "storageClassName": "", "claimRef": meta,
        "csi": {"driver": "pd.csi.storage.gke.io", "volumeHandle": disk.id, "fsType": "ext4"},
        "nodeAffinity": {"required": {"nodeSelectorTerms": [{"matchExpressions": [
            {"key": "topology.kubernetes.io/zone", "operator": "In", "values": [zone]}]}]}},
    }, opts=k)
    claim = k8s.core.v1.PersistentVolumeClaim(NAME, metadata=meta, spec={
        "accessModes": ["ReadWriteOnce"], "volumeName": pv.metadata.name,
        "storageClassName": "", "resources": {"requests": {"storage": "10Gi"}},
    }, opts=k)

    # The upstream entrypoint creates users only on an empty disk. Keep the
    # initial password and application encryption key through Pod replacements.
    passwords = pulumi.ResourceOptions.merge(k, pulumi.ResourceOptions(
        additional_secret_outputs=["data", "stringData"]))
    root = random.RandomPassword("mongo-root", length=40, special=False)
    user = random.RandomPassword("hyperdx-user", length=40, special=False)
    bootstrap = k8s.core.v1.Secret(NAME, metadata=meta, immutable=True, string_data={
        "MONGO_INITDB_ROOT_USERNAME": "metadata-admin",
        "MONGO_INITDB_ROOT_PASSWORD": root.result,
        "HYPERDX_DB_PASSWORD": user.result,
    }, opts=passwords)
    k8s.core.v1.Secret("hyperdx", metadata={"name": "cp-hyperdx", "namespace": namespace},
        immutable=True, string_data={
            "MONGO_URI": pulumi.Output.concat("mongodb://hyperdx:", user.result,
                f"@{NAME}.{namespace}.svc.cluster.local:27017/hyperdx?authSource=hyperdx"),
            "EXPRESS_SESSION_SECRET": random.RandomBytes("hyperdx-session", length=32).hex,
            "TOKEN_ENCRYPTION_KEY": random.RandomBytes("hyperdx-encryption", length=32).hex,
        }, opts=passwords)
    script = k8s.core.v1.ConfigMap(NAME, metadata=meta, data={"create-user.js": INIT}, opts=k)
    ingress = k8s.networking.v1.NetworkPolicy(NAME, metadata=meta, spec={
        "podSelector": {"matchLabels": labels}, "policyTypes": ["Ingress", "Egress"], "egress": [],
        "ingress": [{"from": [{"podSelector": {"matchLabels": {
            **labels, "app": "hyperdx", "boxlite-channel": "release"}}}],
            "ports": [{"protocol": "TCP", "port": 27017}]}],
    }, opts=k)
    # Let Pulumi submit the headless Service and its only endpoint together.
    # Waiting for Service readiness before creating the Pod can deadlock.
    k8s.core.v1.Service(NAME, metadata=meta, spec={
        "clusterIP": "None", "selector": labels, "ports": [{"name": "mongodb", "port": 27017}],
    }, opts=k)
    k8s.apps.v1.StatefulSet(NAME, metadata=meta, spec={
        "serviceName": NAME, "replicas": 1, "selector": {"matchLabels": labels},
        "template": {"metadata": {"labels": labels}, "spec": {
            "automountServiceAccountToken": False,
            "securityContext": {"fsGroup": 999, "runAsUser": 999, "runAsGroup": 999, "runAsNonRoot": True},
            "containers": [{
                "name": "mongo", "image": image,
                "args": ["mongod", "--auth", "--bind_ip_all", "--nounixsocket", "--wiredTigerCacheSizeGB", "0.25"],
                "envFrom": [{"secretRef": {"name": bootstrap.metadata.name}}],
                "env": [{"name": "HOME", "value": "/tmp"}],
                "securityContext": {"allowPrivilegeEscalation": False, "readOnlyRootFilesystem": True,
                                    "capabilities": {"drop": ["ALL"]}},
                "resources": {"requests": {"cpu": "250m", "memory": "512Mi"},
                              "limits": {"cpu": "1", "memory": "1Gi"}},
                "readinessProbe": {"exec": {"command": ["mongosh", "--host", "127.0.0.1", "--norc",
                                                        "--quiet", "--eval", CHECK]},
                                   "periodSeconds": 20, "timeoutSeconds": 8},
                "volumeMounts": [{"name": "data", "mountPath": "/data/db"},
                                 {"name": "tmp", "mountPath": "/tmp"},
                                 {"name": "init", "mountPath": "/docker-entrypoint-initdb.d", "readOnly": True}],
            }],
            "volumes": [{"name": "data", "persistentVolumeClaim": {"claimName": claim.metadata.name}},
                        {"name": "tmp", "emptyDir": {"sizeLimit": "64Mi"}},
                        {"name": "init", "configMap": {"name": script.metadata.name}}],
        }},
    }, opts=pulumi.ResourceOptions.merge(k, pulumi.ResourceOptions(depends_on=[ingress])))
