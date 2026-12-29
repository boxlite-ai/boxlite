"""Test peer for the Rust Autoscaler. Real CSR, HTTPS, trust and host installation."""
import hashlib
import importlib.util
import os
from pathlib import Path
import sys
from urllib.parse import parse_qs


def issue(directory, tls, port, identity):
    script = Path(__file__).resolve().parents[1] / "runner-image/native_boot.py"
    spec = importlib.util.spec_from_file_location("native_boot", script)
    boot = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(boot)
    boot.ROOT = Path(directory)
    boot.ROOT_UID = os.geteuid()
    boot.TLS = Path(tls)
    boot.BOOT_BINDING = boot.TLS / "boxlite-native.binding"
    boot.issuer_address = lambda: ("127.0.0.1", int(port))
    attrs = {"instance/id": "2501", "instance/name": "ultra-next-test-0001",
             "instance/attributes/boxlite-environment": "ultra",
             "project/project-id": "example-ultra", "instance/zone": "projects/7/zones/us-east5-a",
             "instance/service-accounts/default/email": "ultra-runner@example-ultra.iam.gserviceaccount.com"}

    def metadata(path):
        if path in attrs:
            return attrs[path]
        endpoint, query = path.split("?", 1)
        params = parse_qs(query)
        if (endpoint != "instance/service-accounts/default/identity" or params["format"] != ["full"]
                or not params["audience"][0].startswith(boot.ISSUER + boot.ISSUE_PATH + "/")):
            raise ValueError("wrong issuer metadata request")
        return "fixture.jwt.proof"

    if boot.runner_id(*boot.instance_identity(metadata)[:4]) != identity:
        raise ValueError("unexpected fixture Runner identity")
    public = (boot.ROOT / "trust/trust.pub").read_bytes()
    pin = hashlib.sha256(public).hexdigest()
    boot.ensure_rpc_cert(identity, "ultra", {"trust_pub_sha256": pin}, metadata)


if __name__ == "__main__":
    issue(*sys.argv[1:])
