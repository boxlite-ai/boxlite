"""Attach the test grant to a native ultra API without opening a Service."""
from hashlib import sha256
from pathlib import Path
import re

from .server import MAX_ORGANIZATIONS, PORT

ROOT = Path(__file__).resolve().parent
BASE = f"http://127.0.0.1:{PORT}"
NAME = "mock-commerce"


def attach(pod, container, image):
    """Return the script ConfigMap and wire the API Pod to its own test double."""
    labels = pod["topologySpreadConstraints"][0]["labelSelector"]["matchLabels"]
    env = {item["name"]: item for item in container["env"]}
    token = {"name": "ultra-api", "key": "CP_COMMERCE_TOKEN"}
    if (labels != {"app": "api", "boxlite-pool": "next", "boxlite-stage": "ultra",
                   "boxlite-channel": "release"}
            or pod["containers"] != [container] or container["name"] != "api"
            or env["CP_ENV"].get("value") != "ultra" or env["CP_REGION"].get("value") != "us-east5"
            or env["CP_COMMERCE_TOKEN"]["valueFrom"]["secretKeyRef"] != token
            or image != container["image"] or not re.fullmatch(r"[a-z0-9./:_-]+@sha256:[a-f0-9]{64}", image)
            or any(port["containerPort"] == PORT for port in container["ports"])):
        raise ValueError("mock Commerce requires a native ultra API and dedicated loopback port")
    for key in ("CP_COMMERCE_PUBLIC_URL", "CP_COMMERCE_INTERNAL_URL"):
        env[key].clear()
        env[key].update(name=key, value=BASE)
    script = (ROOT / "server.py").read_text()
    name = NAME + "-" + sha256(script.encode()).hexdigest()[:20]
    pod.setdefault("volumes", []).append({"name": NAME, "configMap": {"name": name}})
    probe = {"exec": {"command": ["python3", "-IB", "-c",
             f"import socket;socket.create_connection(('127.0.0.1',{PORT}),timeout=2).close()"]},
             "periodSeconds": 15, "timeoutSeconds": 4}
    pod["containers"].append({
        "name": NAME, "image": image, "command": ["python3", "-IBu", "/mock/server.py"],
        "env": [dict(name="CP_ENV", value="ultra"),
                dict(name="CP_MOCK_ORGANIZATION_COUNT", value=str(MAX_ORGANIZATIONS)),
                dict(name="CP_COMMERCE_TOKEN", valueFrom=dict(secretKeyRef=token)),
                dict(name="CP_COMMERCE_ORGANIZATION_ID", valueFrom=dict(secretKeyRef=dict(
                    name="ultra-api", key="CP_COMMERCE_ORGANIZATION_ID")))],
        "volumeMounts": [{"name": NAME, "mountPath": "/mock", "readOnly": True}],
        "resources": {"requests": {"cpu": "125m", "memory": "128Mi"},
                      "limits": {"cpu": "500m", "memory": "512Mi"}},
        "securityContext": {"allowPrivilegeEscalation": False, "readOnlyRootFilesystem": True,
                            "capabilities": {"drop": ["ALL"]}, "runAsNonRoot": True,
                            "runAsUser": 65532, "seccompProfile": {"type": "RuntimeDefault"}},
        "readinessProbe": probe, "livenessProbe": dict(probe, failureThreshold=5),
    })
    return {"kind": "ConfigMap", "apiVersion": "v1", "immutable": True,
            "metadata": {"name": name, "namespace": "ultra", "labels": dict(labels)},
            "data": {"server.py": script}}
