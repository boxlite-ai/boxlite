"""Package a static nested KVM probe as a local, network-free OCI image."""
import gzip
import hashlib
import io
import json
from pathlib import Path
import sys
import tarfile

probe, bundle, child, kernel = map(Path, sys.argv[1:])
blobs = bundle / "blobs" / "sha256"
blobs.mkdir(parents=True, exist_ok=True)


def blob(kind, value):
    data = value if isinstance(value, bytes) else json.dumps(value).encode()
    digest = hashlib.sha256(data).hexdigest()
    (blobs / digest).write_bytes(data)
    return {"mediaType": f"application/vnd.oci.image.{kind}", "size": len(data),
            "digest": f"sha256:{digest}"}


layer = io.BytesIO()
with tarfile.open(fileobj=layer, mode="w") as archive:
    # A mount at this alias reaches /dev only when the guest resolves it.
    alias = tarfile.TarInfo("device-alias")
    alias.type = tarfile.SYMTYPE
    alias.linkname = "/dev"
    archive.addfile(alias)
    archive.add(probe, arcname="probe")
    archive.add(child, arcname="child")
    archive.add(kernel, arcname="vmlinux")
    for name in ("dev", "proc", "sys", "etc", "tmp", "run", "root"):
        entry = tarfile.TarInfo(name)
        entry.type = tarfile.DIRTYPE
        entry.mode = 0o755
        archive.addfile(entry)

diff_id = hashlib.sha256(layer.getvalue()).hexdigest()
config = blob("config.v1+json", {
    "architecture": "amd64", "os": "linux", "config": {"WorkingDir": "/", "Cmd": ["/probe", "idle"]},
    "rootfs": {"type": "layers", "diff_ids": ["sha256:" + diff_id]},
})
manifest = blob("manifest.v1+json", {
    "schemaVersion": 2, "config": config,
    "layers": [blob("layer.v1.tar+gzip", gzip.compress(layer.getvalue(), mtime=0))],
})
(bundle / "oci-layout").write_text('{"imageLayoutVersion":"1.0.0"}')
(bundle / "index.json").write_text(json.dumps({"schemaVersion": 2, "manifests": [manifest]}))
