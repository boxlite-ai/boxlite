"""Consume the Autoscaler's actual bulkInsert metadata without any external services."""
import importlib.util
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
from unittest.mock import patch

source = Path(__file__).resolve().parents[1] / "runner-image/native_boot.py"
spec = importlib.util.spec_from_file_location("native_boot", source)
boot = importlib.util.module_from_spec(spec)
spec.loader.exec_module(boot)


def run(attributes):
    metadata = {"instance/attributes/" + key: value for key, value in attributes.items()}
    metadata.update({
        "instance/id": "123", "instance/name": "next-p1-0001",
        "project/project-id": "example-next", "instance/zone": "projects/1/zones/us-east5-a",
        "instance/service-accounts/default/email": "cp-dev-runner@example-next.iam.gserviceaccount.com",
        "instance/network-interfaces/0/ip": "10.0.0.8",
    })
    budget = dict(items=4096, bytes=67108864, age_seconds=120)
    profile = dict(api_port=50052, listen_port=50051, queue=1024, results=budget, events=budget,
                   reserved_cpu_milli=500, reserved_mem_mib=512, capabilities=["kvm"],
                   audience="https://api.{environment}.internal/runner")
    boot.validate_profile(profile)
    with patch.object(boot, "reachable", side_effect=lambda host, port: f"10.0.0.9:{port}"):
        config, env = boot.machine(metadata.__getitem__, profile)
    if env["RUNNER_REDIS_URL"] != attributes["boxlite-envoy"] or config["environment"] != "dev":
        raise ValueError("unexpected Native Runner endpoint or scope")
    runner = os.getenv("CP_NATIVE_TEST_RUNNER")
    if not runner:
        print("bulkInsert metadata accepted by native boot")
        return
    with tempfile.TemporaryDirectory() as tmp:
        path = Path(tmp) / "runner.json"
        config.update(data_dir=tmp, disk_identity="test", identity_proof=[1, 2, 3],
                      cpu_milli=4000, mem_mib=8192, disk_bytes=8 << 30)
        path.write_text(json.dumps(config))
        # Parsing precedes both platform detection and VMM_KERNEL lookup.
        # Deliberately stop there, before opening a VM, database or connection.
        result = subprocess.run([runner, path], env={}, capture_output=True, text=True, timeout=15)
        if result.returncode != 1 or not any(s in result.stderr for s in (
                "native Runner requires Linux x86_64 with KVM", "missing VMM_KERNEL")):
            raise RuntimeError("Native Runner did not accept the generated JSON before host checks")
        del config["identity_proof"]
        path.write_text(json.dumps(config))
        result = subprocess.run([runner, path], env={}, capture_output=True, text=True, timeout=15)
        if result.returncode != 1 or "missing field `identity_proof`" not in result.stderr:
            raise RuntimeError("Native Runner did not reject incomplete credentials")
        print("cp-runner parsed launch configuration and rejected missing identity_proof")


if __name__ == "__main__":
    run(json.loads(sys.argv[1]))
