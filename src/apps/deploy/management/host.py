"""Provision the single ultra operator host from a trusted workstation."""
import argparse
import fcntl
import hashlib
import ipaddress
import json
import os
from pathlib import Path
import re
import subprocess
import sys
import tempfile
import uuid
from urllib.request import HTTPRedirectHandler, ProxyHandler, Request, build_opener

HOST = "ultra-management"
WORK = HOST + "-work"
SHARED = "e2-standard-2"
LEGACY = "e2-small"
RULE = HOST + "-iap"
REGION = "us-east5"
IAP = "35.235.240.0/20"
TOKEN_CREATOR = "roles/iam.serviceAccountTokenCreator"


def require(value):
    if not value:
        raise ValueError("missing or mismatched ultra evidence")


def cloud(*args):
    raw = subprocess.check_output(["gcloud", *args, "--quiet", "--format=json"],
                                  stderr=subprocess.PIPE, timeout=300)
    return json.loads(raw) if raw.strip() else None


def sha(text):
    return hashlib.sha256(text.encode()).hexdigest()


def tunnel(number, zone, instance, operator):
    # Use the VM resource rather than modifying the project IAM policy.
    require(re.fullmatch(r"[1-9][0-9]*", number))
    base = f"https://iap.googleapis.com/v1/projects/{number}/iap_tunnel/zones/{zone}/instances/{instance['id']}"
    token = subprocess.check_output(["gcloud", "auth", "print-access-token"],
                                    stderr=subprocess.PIPE, timeout=30).decode().strip()

    class NoRedirect(HTTPRedirectHandler):
        def redirect_request(self, *args):
            return None

    def post(action, payload):
        req = Request(base + ":" + action, json.dumps(payload).encode(),
                      {"Authorization": "Bearer " + token, "Content-Type": "application/json"})
        with build_opener(ProxyHandler({}), NoRedirect()).open(req, timeout=30) as response:
            return json.load(response)

    policy = post("getIamPolicy", {"options": {"requestedPolicyVersion": 3}})
    ip = ipaddress.IPv4Address(instance["networkInterfaces"][0]["networkIP"])
    grant = dict(role="roles/iap.tunnelResourceAccessor", members=[operator],
                 condition=dict(title="ultra-management-ssh",
                                expression=f'destination.ip == "{ip}" && destination.port == 22'))
    if policy.get("bindings") == [grant]:
        return
    require(policy.get("etag") and not policy.get("bindings"))
    policy.update(version=3, bindings=[grant])
    require(post("setIamPolicy", {"policy": policy}).get("bindings") == [grant])


class Host:
    def __init__(self, project, zone, generation, receipt):
        require(re.fullmatch("[a-z][a-z0-9-]{4,28}[a-z0-9]", project)
                and re.fullmatch(REGION + "-[abc]", zone)
                and str(uuid.UUID(generation)) == generation)
        self.project, self.zone, self.receipt = project, zone, receipt
        self.generation = generation
        self.description = "cpctrl/" + generation
        self.domain = "@" + project + ".iam.gserviceaccount.com"
        self.identity = HOST + self.domain
        self.data = dict(generation=generation, project=sha(project), zone=zone)
        if receipt.exists():
            require(not receipt.is_symlink() and receipt.stat().st_uid == os.getuid()
                    and not receipt.stat().st_mode & 0o077)
            saved = json.loads(receipt.read_bytes())
            require(self.data.items() <= saved.items())
            self.data = saved

    def run(self, *args):
        return cloud(*args, "--project=" + self.project)

    def save(self, **fields):
        self.data.update(fields)
        with tempfile.NamedTemporaryFile(dir=self.receipt.parent, delete=False) as f:
            f.write(json.dumps(self.data).encode())
            f.flush()
            os.fsync(f.fileno())
        os.replace(f.name, self.receipt)

    def check_network(self):
        network = self.run("compute", "networks", "describe", "ultra")
        require(network["description"] == self.description and network["name"] == "ultra"
                and network["selfLink"].endswith(f"/projects/{self.project}/global/networks/ultra"))
        subnet = self.run("compute", "networks", "subnets", "describe", "ultra", "--region=" + REGION)
        require(subnet["network"] == network["selfLink"] and subnet["privateIpGoogleAccess"] is True)
        if "network" in self.data:
            require(self.data["network"] == [network["id"], subnet["id"]])
        else:
            self.save(network=[network["id"], subnet["id"]])
        self.subnet = subnet

    def check_identity(self):
        sa = self.run("iam", "service-accounts", "describe", self.identity)
        require(sa["uniqueId"] == self.data["sa"] and sa["description"] == self.description
                and sa["email"] == self.identity and not sa.get("disabled"))

    def identity_create(self):
        require("sa" not in self.data)
        self.save(sa="pending")
        self.run("iam", "service-accounts", "create", HOST, "--description=" + self.description)
        sa = self.run("iam", "service-accounts", "describe", self.identity)
        require(sa["email"] == self.identity and sa["description"] == self.description and sa["uniqueId"].isdigit())
        self.save(sa=sa["uniqueId"])

    def delegate(self, remove=False):
        self.check_identity()
        require(self.data.get("delegated", False) == remove)
        self.save(delegated="pending")
        verb = "remove-iam-policy-binding" if remove else "add-iam-policy-binding"
        for role in ("infra", "release"):
            target = "ultra-" + role + self.domain
            self.run("iam", "service-accounts", verb, target,
                     "--member=serviceAccount:" + self.identity, "--role=" + TOKEN_CREATOR,
                     "--condition=None")
        self.save(delegated=not remove)

    def create(self, image, image_id):
        require("vm" not in self.data and "firewall" not in self.data
                and re.fullmatch(r"ubuntu-2404-noble-amd64-v[0-9]{8}[a-z0-9-]*", image)
                and image_id.isdigit())
        self.check_identity()
        source = cloud("compute", "images", "describe", image, "--project=ubuntu-os-cloud")
        require(source["id"] == image_id and source["status"] == "READY")
        self.save(firewall="pending", image=image_id)
        self.run("compute", "firewall-rules", "create", RULE, "--network=ultra", "--direction=INGRESS",
                 "--allow=tcp:22", "--source-ranges=" + IAP, "--target-service-accounts=" + self.identity,
                 "--description=" + self.description)
        firewall = self.rule()
        self.save(firewall=firewall["id"], vm="pending", machine_type=SHARED, work_disk="pending")
        self.run("compute", "instances", "create", HOST, "--zone=" + self.zone, "--machine-type=" + SHARED,
                 "--boot-disk-size=20GB", "--boot-disk-type=pd-balanced", "--no-boot-disk-auto-delete",
                 f"--create-disk=name={WORK},device-name={WORK},size=80GB,type=pd-balanced,auto-delete=no",
                 "--no-address", "--subnet=ultra", "--image=" + image, "--image-project=ubuntu-os-cloud",
                 "--service-account=" + self.identity, "--scopes=cloud-platform", "--shielded-secure-boot",
                 "--shielded-vtpm", "--shielded-integrity-monitoring", "--description=" + self.description,
                 "--labels=boxlite-stage=ultra,boxlite-role=management",
                 "--metadata=enable-oslogin=TRUE,block-project-ssh-keys=TRUE,cp-pack-generation=" + self.generation)
        vm = self.machine()
        disk = self.disk()
        work = self.work_disk(attached=True)
        require(work["id"] != disk["id"])
        self.save(vm=vm["id"], disk=disk["id"], work_disk=work["id"])

    def rule(self):
        f = self.run("compute", "firewall-rules", "describe", RULE)
        require(f["description"] == self.description and f["network"] == self.subnet["network"]
                and f["targetServiceAccounts"] == [self.identity] and f["sourceRanges"] == [IAP]
                and f["allowed"] == [{"IPProtocol": "tcp", "ports": ["22"]}])
        return f

    def disk(self):
        d = self.run("compute", "disks", "describe", HOST, "--zone=" + self.zone)
        require(d["sourceImageId"] == self.data["image"] and int(d["sizeGb"]) == 20)
        return d

    def work_disk(self, *, attached):
        disk = self.run("compute", "disks", "describe", WORK, "--zone=" + self.zone)
        suffix = f"/projects/{self.project}/zones/{self.zone}"
        require(disk["name"] == WORK and disk["id"].isdigit() and int(disk["sizeGb"]) == 80
                and disk["type"].endswith(suffix + "/diskTypes/pd-balanced")
                and not any(disk.get(key) for key in ("sourceImageId", "sourceSnapshotId", "sourceDiskId")))
        users = disk.get("users", [])
        if attached:
            require(len(users) == 1 and users[0].endswith(suffix + "/instances/" + HOST))
        else:
            require(not users)
        return disk

    def machine(self):
        vm = self.run("compute", "instances", "describe", HOST, "--zone=" + self.zone)
        nic, = vm["networkInterfaces"]
        disk, = [d for d in vm["disks"] if d["boot"]]
        attributes = {item["key"]: item["value"] for item in vm["metadata"]["items"]}
        machine_type = self.data.get("machine_type", LEGACY)
        if machine_type == SHARED:
            work, = [d for d in vm["disks"] if not d["boot"]]
            prefix = f"/projects/{self.project}/zones/{self.zone}/disks/"
            require(disk["source"].endswith(prefix + HOST) and work["source"].endswith(prefix + WORK)
                    and work["deviceName"] == WORK and work["mode"] == "READ_WRITE"
                    and work["type"] == "PERSISTENT" and not work["autoDelete"]
                    and attributes.get("cp-pack-generation") == self.generation)
        else:
            require(machine_type == LEGACY and len(vm["disks"]) == 1 and "work_disk" not in self.data)
        require(vm["description"] == self.description and vm["id"].isdigit()
                and vm["machineType"].endswith("/machineTypes/" + machine_type)
                and [s["email"] for s in vm["serviceAccounts"]] == [self.identity]
                and nic["subnetwork"] == self.subnet["selfLink"] and not nic.get("accessConfigs")
                and not nic.get("ipv6AccessConfigs") and not vm.get("canIpForward")
                and ipaddress.IPv4Address(nic["networkIP"]) in ipaddress.IPv4Network(self.subnet["ipCidrRange"])
                and disk["boot"] and not disk["autoDelete"] and disk["source"].endswith("/disks/" + HOST)
                and attributes.get("enable-oslogin") == attributes.get("block-project-ssh-keys") == "TRUE")
        return vm

    def verify(self):
        self.check_identity()
        vm = self.machine()
        require(self.data["vm"] == vm["id"] and self.data["disk"] == self.disk()["id"]
                and self.data["firewall"] == self.rule()["id"])
        if self.data.get("machine_type") == SHARED:
            require(self.data["work_disk"] == self.work_disk(attached=True)["id"])
        return vm

    def operator(self, email):
        require(re.fullmatch(r"[a-zA-Z0-9._+-]+@[a-zA-Z0-9.-]+", email)
                and not email.endswith("gserviceaccount.com"))
        principal = "user:" + email
        require(self.data.get("operator", sha(email)) == sha(email))
        self.check_identity()
        self.save(operator=sha(email))
        self.run("iam", "service-accounts", "add-iam-policy-binding", self.identity,
                 "--member=" + principal, "--role=roles/iam.serviceAccountUser", "--condition=None")

    def access(self, email):
        require(self.data["operator"] == sha(email))
        principal = "user:" + email
        vm = self.verify()
        tunnel(self.run("projects", "describe", self.project)["projectNumber"], self.zone, vm, principal)
        self.run("compute", "instances", "add-iam-policy-binding", HOST, "--zone=" + self.zone,
                 "--member=" + principal, "--role=roles/compute.osAdminLogin", "--condition=None")

    def delete(self, receipt, *, before_handoff=False):
        # Serialize against the Mac's export-network command, including when
        # installation failed before the VM could accept a handoff.
        directory = self.receipt.parent.parent / "ultra/iam"
        with os.fdopen(os.open(directory / "core.lock", os.O_RDWR | os.O_NOFOLLOW), "r+") as lock:
            fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
            owner = json.loads((directory / "environment.json").read_bytes())
            require(owner["environment"] == "ultra" and owner["project"] == self.project
                    and owner["region"] == REGION and owner["id"] == self.generation
                    and owner["phase"] == "ready" and set(owner["stacks"]) == {"network"}
                    and owner["stacks"]["network"]["phase"] == "ready"
                    and "rehearsal" not in owner and "deleting" not in self.data
                    and not (directory / "active.json").exists())
            if before_handoff:
                require(receipt is None and "delegated" not in owner)
            else:
                self.check_handoff(owner, receipt)
            self.verify()
            require(os.path.samestat(os.fstat(lock.fileno()), (directory / "core.lock").lstat()))
            self.remove_host()

    def check_handoff(self, owner, receipt):
        proof = receipt["handoff"]
        original = owner["delegated"]
        require(original["zone"] == self.zone and original["proof"]["stage"] == "attached"
                and proof == dict(original["proof"], stage="retained")
                and receipt["status"] == "VERIFIED" and receipt["phase"] == "destroying"
                and receipt["retained"] == ["network"]
                and proof["generation"] == self.generation and proof["stage"] == "retained"
                and proof["host"] == sha(self.data["vm"]))

    def remove_host(self):
        self.save(deleting="vm")
        self.run("compute", "instances", "delete", HOST, "--zone=" + self.zone, "--keep-disks=all")
        disk = self.disk()
        require(not disk.get("users") and disk["id"] == self.data["disk"])
        if self.data.get("machine_type") == SHARED:
            require(self.data["work_disk"] == self.work_disk(attached=False)["id"])
            self.save(deleting="work_disk")
            self.run("compute", "disks", "delete", WORK, "--zone=" + self.zone)
        self.save(deleting="disk")
        self.run("compute", "disks", "delete", HOST, "--zone=" + self.zone)
        require(self.rule()["id"] == self.data["firewall"])
        self.save(deleting="firewall")
        self.run("compute", "firewall-rules", "delete", RULE)
        self.save(deleting="removed")

    def remove_identity(self):
        require((self.data.get("deleting") == "removed" or "firewall" not in self.data)
                and "removed" not in self.data and not self.data.get("delegated"))
        self.check_identity()
        self.save(removed="pending")
        self.run("iam", "service-accounts", "delete", self.identity)
        self.save(removed=True)


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("phase", choices=["identity", "operator", "delegate", "create", "access", "verify",
                                          "delete", "abort-before-handoff", "undelegate", "remove-identity"])
    parser.add_argument("--generation", required=True)
    parser.add_argument("--zone", required=True)
    parser.add_argument("--image", default="")
    parser.add_argument("--image-id", default="")
    parser.add_argument("--apply", action="store_true")
    args = parser.parse_args()
    root = Path.home() / ".boxlite-cpctrl/management"
    require(str(uuid.UUID(args.generation)) == args.generation)
    path = root / (args.generation + ".json")
    if not args.apply:
        target = Host(os.environ["CP_ULTRA_PROJECT"], args.zone, args.generation, path)
        shared = "vm" not in target.data or target.data.get("machine_type") == SHARED
        shape = SHARED + ", 20GB boot + 80GB work" if shared else LEGACY + ", 20GB boot"
        print("Preview only. No cloud access.", args.phase, HOST, args.zone, shape, "private, IAP SSH")
        return
    root.mkdir(mode=0o700, parents=True, exist_ok=True)
    require(root.resolve() == root and root.stat().st_uid == os.getuid() and not root.stat().st_mode & 0o077)
    lock = os.open(root / "exclusive", os.O_CREAT | os.O_RDWR | os.O_NOFOLLOW, 0o600)
    fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
    host = Host(os.environ["CP_ULTRA_PROJECT"], args.zone, args.generation, path)
    host.check_network()
    actions = {"identity": host.identity_create, "delegate": host.delegate,
               "operator": lambda: host.operator(os.environ["CP_MANAGEMENT_OPERATOR"]),
               "create": lambda: host.create(args.image, args.image_id),
               "access": lambda: host.access(os.environ["CP_MANAGEMENT_OPERATOR"]),
               "verify": host.verify, "delete": lambda: host.delete(json.load(sys.stdin)),
               "abort-before-handoff": lambda: host.delete(None, before_handoff=True),
               "undelegate": lambda: host.delegate(remove=True), "remove-identity": host.remove_identity}
    try:
        actions[args.phase]()
    finally:
        os.close(lock)
    print("Completed ultra management step", args.phase)


if __name__ == "__main__":
    try:
        main()
    except Exception:
        sys.exit("Management operation blocked or unconfirmed. Inspect the private receipt and cloud inventory before retrying.")
