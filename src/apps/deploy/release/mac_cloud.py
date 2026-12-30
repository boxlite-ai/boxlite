"""Read through the bound operator's gcloud session. Never infer absence from 403."""
from concurrent.futures import ThreadPoolExecutor
from ipaddress import ip_network
import os
import shutil

from infra import isolation
from release import candidate, runner_clients

PERMISSIONS = {
    "network": ["compute.networks", "compute.subnetworks", "compute.firewalls", "compute.routers",
                "compute.globalAddresses", "dns.managedZones"],
    "gke": ["container.clusters", "compute.addresses"],
    "alloydb": ["alloydb.clusters", "alloydb.instances", "secretmanager.secrets"],
    "valkey": ["memorystore.instances", "networkconnectivity.serviceConnectionPolicies"],
    "runner-infra": ["compute.instanceTemplates", "storage.buckets"],
    "observability": ["compute.disks", "compute.resourcePolicies", "compute.addresses"],
}


PEERING = "servicenetworking.services.addPeering"


def verify_permissions(token, modules, *, creating=False, cleanup=False):
    requested = {"resourcemanager.projects.get"}
    verbs = ("get", "delete") if cleanup else ("get", "create", "delete")
    for module in modules:
        for resource in PERMISSIONS[module]:
            requested.update(f"{resource}.{op}" for op in verbs)
    if "network" in modules:
        # GCP checks this separately from compute.networks.addPeering.
        # A denied create must never prevent cleanup of a partial network.
        if creating:
            requested.update((PEERING, "compute.networks.addPeering",
                              "compute.globalAddresses.createInternal", "dns.networks.bindPrivateDNSZone"))
        requested.update(("compute.networks.updatePolicy", "compute.networks.use",
                          "compute.networks.removePeering", "compute.globalAddresses.deleteInternal",
                          "compute.routers.update", "compute.subnetworks.use",
                          "dns.managedZones.list", "servicenetworking.services.use",
                          "servicenetworking.services.get",
                          "servicenetworking.services.deleteConnection"))
    if not modules:
        requested.update(("container.clusters.get", "container.deployments.update"))
    access = runner_clients.request(
        f"https://cloudresourcemanager.googleapis.com/v1/projects/{isolation.PROJECT}:testIamPermissions",
        token, method="POST", body={"permissions": sorted(requested)})
    missing = requested.difference(access.get("permissions", []))
    if missing:
        raise ValueError("missing project permissions: " + ", ".join(sorted(missing)))


class Cloud:
    def __init__(self, token, *, region=None):
        self.token = token
        self.project = f"projects/{isolation.PROJECT}"
        self.compute = f"https://compute.googleapis.com/compute/v1/{self.project}"
        self.region = region or os.environ["CP_REGION"]
        self.regional = f"{self.compute}/regions/{self.region}"

    def get(self, url, fields):
        return runner_clients.request(url, self.token, missing=True, fields=fields)

    def pages(self, path, fields, key="items"):
        seen = set()
        params = dict(fields=fields + ",nextPageToken")
        while True:
            data = runner_clients.request(path if path.startswith("https://") else self.compute + path,
                                          self.token, **params)
            yield data.get(key, {})
            token = data.get("nextPageToken")
            if not token:
                break
            if token in seen or len(seen) >= 100:
                raise ValueError("incomplete project inventory")
            seen.add(token)
            params["pageToken"] = token

    def ranges(self, base):
        # Reserve the subnet, pods, services, PSC and optional file service.
        blocks = [ip_network(f"10.{i}.0.0/16") for i in range(base, base + 5)]
        blocks.append(ip_network(isolation.ULTRA_MASTER))
        def check(value):
            if any(net.overlaps(ip_network(value)) for net in blocks):
                raise ValueError("shared network allocation conflict")

        for groups in self.pages("/aggregated/subnetworks",
                                 "items/*/subnetworks(ipCidrRange,secondaryIpRanges)"):
            for group in groups.values():
                for row in group.get("subnetworks", []):
                    check(row["ipCidrRange"])
                    for subnet in row.get("secondaryIpRanges", []):
                        check(subnet["ipCidrRange"])
        for rows in self.pages("/global/addresses", "items(address,prefixLength,addressType)"):
            for row in rows:
                if row.get("addressType") == "INTERNAL":
                    check(f'{row["address"]}/{row.get("prefixLength") or 32}')
        for rows in self.pages("/global/routes", "items(destRange)"):
            for row in rows:
                if ip_network(row["destRange"]).prefixlen:
                    check(row["destRange"])

    def inventory(self):
        paths = {
            "vpc": self.compute + "/global/networks/ultra",
            "services": self.compute + "/global/addresses/ultra-services",
            "subnet": self.regional + "/subnetworks/ultra",
            "psc": self.regional + "/subnetworks/ultra-psc",
            "router": self.regional + "/routers/ultra",
            "rpc": self.compute + "/global/firewalls/ultra-runner-rpc",
            "nfs": self.compute + "/global/firewalls/ultra-nfs",
            "dns": f"https://dns.googleapis.com/dns/v1/{self.project}/managedZones/ultra",
        }
        def read(pair):
            key, url = pair
            if key == "dns":
                zones = [zone for page in self.pages(url.rsplit("/", 1)[0],
                         "managedZones(name,id)", "managedZones") for zone in page if zone["name"] == "ultra"]
                if len(zones) > 1:
                    raise ValueError("ambiguous DNS identity")
                row = zones[0] if zones else None
            else:
                row = self.get(url, "id,description" if key == "vpc" else "id")
            if row is None:
                return key, None
            if not row.get("id"):
                raise ValueError("ambiguous network resource")
            return key, [str(row["id"]), row.get("description")]
        with ThreadPoolExecutor(max_workers=4) as executor:
            return {k: v for k, v in executor.map(read, paths.items()) if v is not None}

    def ready(self, modules, fresh, *, preview=False):
        verify_permissions(self.token, modules, creating=not preview)
        if fresh:
            if self.inventory():
                raise ValueError("ultra network resources predate this run")
            from infra import run
            settings = (run.ROOT / "network/Pulumi.ultra.yaml").read_text().splitlines()
            base, = [int(line.split(": ")[-1]) for line in settings if line.strip().startswith("cp:octet:")]
            self.ranges(base)
        missing = []
        for module, name in (("gke", "nodes"), ("runner-infra", "runner")):
            if module not in modules:
                continue
            email = "ultra-" + name + isolation.DOMAIN
            row = self.get(f"https://iam.googleapis.com/v1/{self.project}/serviceAccounts/{email}",
                           "email,disabled")
            if not row or row.get("email") != email or row.get("disabled"):
                missing.append(name + " identity")
        if "gke" in modules and not shutil.which("gke-gcloud-auth-plugin"):
            missing.append("GKE auth plugin")
        if "observability" in modules:
            if not os.getenv("CP_CLICKHOUSE_IMAGE"):
                missing.append("ClickHouse image")
            else:
                candidate.match(candidate.IMAGE, os.environ["CP_CLICKHOUSE_IMAGE"])
        if "runner-infra" in modules:
            bucket = os.environ.get("CP_RELEASE_BUCKET", "")
            if bucket:
                isolation.require_bucket(bucket)
                if not self.get("https://storage.googleapis.com/storage/v1/b/" + bucket, "id"):
                    missing.append("release bucket")
            else:
                missing.append("release bucket")
            for key in ("CP_SYSTEM_IMAGE", "CP_DATA_IMAGE"):
                image = os.environ.get(key, "")
                if not image or not bucket:
                    missing.append(key)
                    continue
                isolation.check_disk(bucket, image)
                if "/" in image.split("/images/")[-1]:
                    raise ValueError("invalid image")
                result = self.get(f"https://compute.googleapis.com/compute/v1/{image}", "id,status")
                if not result or result.get("status") != "READY" or not result.get("id"):
                    missing.append(key)
        if missing:
            raise ValueError("missing: " + ", ".join(missing))

    def check_network(self, generation, expected=None):
        found = self.inventory()
        if (len(found) != 8 or found["vpc"][1] != "cpctrl/" + generation
                or (expected is not None and found != expected)):
            raise ValueError("live network identities changed")
        return found

    def require_no_runner_vms(self, *, final=False):
        """Destroying the control plane cannot strand active native Runner VMs."""
        fields = "items/*(warning/code,instances(name,labels,networkInterfaces(network)))"
        for groups in self.pages("/aggregated/instances", fields):
            for group in groups.values():
                if "warning" in group and group["warning"].get("code") != "NO_RESULTS_ON_PAGE":
                    raise ValueError("incomplete ultra VM inventory")
                for vm in group.get("instances", []):
                    if (vm["name"].startswith("ultra-next-")
                            or ((final or vm["name"] != "ultra-management") and any(
                                nic["network"].endswith(f"/{self.project}/global/networks/ultra")
                                for nic in vm["networkInterfaces"]))):
                        if (not final and vm.get("labels", {}).get("goog-k8s-cluster-name") == "ultra"
                                and vm["name"].startswith("gke-ultra-")):
                            continue
                        raise ValueError("retire Runner instances before destroying managed stacks")
