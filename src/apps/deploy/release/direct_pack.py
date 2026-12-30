"""Send a single create-only upload session over the verified IAP management channel."""
import hashlib
import json
import os
from pathlib import Path
import subprocess
from urllib.parse import parse_qs, urlencode, urlsplit
from urllib.request import ProxyHandler, Request, build_opener

from infra import isolation
from release import candidate, image_import, images, managed_network, plan, runner_clients, state
from release.mac_cloud import Cloud


def publisher_host(project, zone, generation):
    if project != isolation.PROJECT:
        raise ValueError("unexpected management project")
    cloud = Cloud(runner_clients.access_token(), region="us-east5")
    instance = managed_network.host(cloud, zone, generation)
    candidate.match("[1-9][0-9]*", instance)
    base = f"{cloud.compute}/zones/{zone}"
    disks = []
    for name, size in (("ultra-management", 20), ("ultra-management-work", 80)):
        disk = cloud.get(f"{base}/disks/{name}", "id,sizeGb,type,users")
        if (int(disk["sizeGb"]) != size or not disk["type"].endswith(f"/zones/{zone}/diskTypes/pd-balanced")
                or len(disk["users"]) != 1 or not disk["users"][0].endswith(
                    f"/projects/{project}/zones/{zone}/instances/ultra-management")):
            raise ValueError("unexpected management disk")
        disks.append(candidate.match("[1-9][0-9]*", disk["id"]))
    return instance, disks


def _session(bucket, name):
    path = f"/upload/storage/v1/b/{bucket}/o"
    params = urlencode(dict(uploadType="resumable", name=name, ifGenerationMatch="0"))
    req = Request("https://storage.googleapis.com" + path + "?" + params, method="POST",
                  data=json.dumps({"contentType": "application/octet-stream"}).encode(),
                  headers={"Authorization": "Bearer " + runner_clients.access_token(),
                           "Content-Type": "application/json", "X-Upload-Content-Type": "application/octet-stream"})
    with build_opener(ProxyHandler({}), runner_clients.NoRedirect()).open(req, timeout=30) as response:
        url = response.getheader("Location", "")
        parts = urlsplit(url)
        query = parse_qs(parts.query, keep_blank_values=True, strict_parsing=True)
        if (response.status != 200 or parts.scheme != "https" or parts.netloc != "storage.googleapis.com"
                or parts.path != path or parts.fragment or query.get("uploadType") != ["resumable"]
                or len(query.get("upload_id", [])) != 1 or not query["upload_id"][0]
                or query.get("name", [name]) != [name] or query.get("ifGenerationMatch", ["0"]) != ["0"]):
            raise ValueError("unexpected storage upload session")
        return url


class ManagementJob:
    def __init__(self, generation, job, project, bucket, tag, *, zone=None):
        self.generation = state.identifier(generation)
        self.job = state.identifier(job)
        self.project = candidate.match("[a-z][a-z0-9-]{4,28}[a-z0-9]", project)
        self.bucket = candidate.match("ultra-(?!mock-)[a-z0-9-]+", bucket)
        self.tag = candidate.match(candidate.TAG, tag)
        if zone is not None:
            self.zone = candidate.match("us-east5-[abc]", zone)
            self.vm, disks = publisher_host(project, zone, generation)
            data = json.loads(self._run("publisher"), object_pairs_hook=candidate.distinct)
            expected = dict(status="VERIFIED", generation=generation, instance=self.vm, zone=zone,
                            commit=os.environ["CP_OPS_COMMIT"], sha256=os.environ["CP_OPS_SHA256"],
                            bucket_sha256=plan.digest(bucket), disks=disks)
            if any(data[k] != v for k, v in expected.items()):
                raise ValueError("management publisher mismatch")
            return
        receipt = Path.home() / ".boxlite-cpctrl" / "management" / (self.generation + ".json")
        if receipt.resolve() != receipt or receipt.stat().st_mode & 0o077:
            raise ValueError("expected private management receipt")
        host = state.read(receipt)
        if (host["generation"] != self.generation or host["project"] != hashlib.sha256(project.encode()).hexdigest()
                or host["machine_type"] != "e2-standard-2" or not host["work_disk"]):
            raise ValueError("management receipt mismatch")
        self.zone = candidate.match("us-east5-[abc]", host["zone"])
        self.vm = candidate.match("[1-9][0-9]*", host["vm"])

    def _run(self, action, payload=None):
        command = f"sudo -n /usr/local/bin/cp-pack-job {self.generation} {self.vm} {action} {self.job}"
        if action == "publisher":
            command = "sudo -n -u cpctrl -H /usr/local/bin/cpctrl --output json env publisher ultra"
        # Session URLs are bearer capabilities. Keep them off argv, logs and disk.
        result = subprocess.run(
            ["gcloud", "compute", "ssh", "ultra-management", "--quiet", "--project", self.project,
             "--zone", self.zone, "--tunnel-through-iap", "--strict-host-key-checking=yes",
             "--command", command, "--", "-T", "-o", "BatchMode=yes", "-o", "ForwardAgent=no",
             "-o", "HostKeyAlgorithms=ssh-ed25519", "-o", f"HostKeyAlias=compute.{self.vm}"],
            input=json.dumps(payload).encode() if payload else b"", stdout=subprocess.PIPE,
            stderr=subprocess.DEVNULL, timeout=1800)
        if result.returncode or not 0 < len(result.stdout) <= 65536:
            raise RuntimeError("management transfer unconfirmed")
        return result.stdout

    def receipt(self):
        return self._run("receipt")

    def transfer(self, uri, raw, checksum):
        prefix = f"gs://{self.bucket}/"
        name = uri.removeprefix(prefix)
        if uri != prefix + name or not name.startswith(f"releases/{self.tag}/ultra-runner-next-"):
            raise ValueError("upload outside approved release")
        pin = hashlib.sha256(raw).hexdigest()
        try:
            reply = self._run("transfer", dict(session=_session(self.bucket, name), object=name, pack_sha256=pin))
            record = json.loads(reply, object_pairs_hook=candidate.distinct)
            generation = candidate.match("[1-9][0-9]{0,19}", record["generation"])
            size = record["size"]
            if (type(size) is int and 0 < size <= 16 * 2**30
                    and record == dict(status="VERIFIED", job=self.job, bucket=self.bucket, object=name,
                                       generation=generation, size=size, sha256=checksum,
                                       pack_sha256=pin, pack_json=raw.decode())
                    and image_import._generation(images.execute, uri) == generation):
                return generation
        except (OSError, ValueError, KeyError, TypeError, RuntimeError, subprocess.SubprocessError):
            pass
        raise RuntimeError("unconfirmed direct upload; inspect original claim before recovery")
