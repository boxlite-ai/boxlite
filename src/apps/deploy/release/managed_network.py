"""Delegate use of a freshly created ultra network, never its deletion rights."""
import hashlib
import json
import os
import sys

from infra import isolation, run
from release import candidate, lifecycle, state
from release.mac_cloud import Cloud
from release.rollout import write_record


def fingerprint(instance):
    return hashlib.sha256(candidate.match(r"[1-9][0-9]{0,19}", instance).encode("ascii")).hexdigest()


def receipt(generation, network, instance):
    return dict(stage="attached", generation=state.identifier(generation),
                network=run.digest(network), host=fingerprint(instance))


def receive():
    raw = sys.stdin.read(65537)
    if len(raw) > 65536:
        raise ValueError("oversized network handoff")
    document = json.loads(raw, object_pairs_hook=candidate.distinct)
    if document["status"] != "VERIFIED":
        raise ValueError("unconfirmed network handoff")
    return document


def host(cloud, zone, generation):
    candidate.match(r"us-east5-[abc]", zone)
    vm = cloud.get(f"{cloud.compute}/zones/{zone}/instances/ultra-management",
                   "id,status,description,labels,serviceAccounts(email),networkInterfaces(network,subnetwork,accessConfigs,ipv6AccessConfigs)")
    if vm is None:
        return None
    [nic] = vm["networkInterfaces"]
    if (vm["status"] != "RUNNING" or vm["description"] != "cpctrl/" + generation
            or vm["labels"].get("boxlite-stage") != "ultra" or vm["labels"].get("boxlite-role") != "management"
            or nic.get("accessConfigs") or nic.get("ipv6AccessConfigs")
            or not nic["network"].endswith(f"/{cloud.project}/global/networks/ultra")
            or not nic["subnetwork"].endswith(f"/{cloud.project}/regions/{cloud.region}/subnetworks/ultra")
            or vm["serviceAccounts"] != [{"email": "ultra-management" + isolation.DOMAIN}]):
        raise ValueError("unexpected management host")
    return vm["id"]


def transfer(ctx, zone=None):
    """Mac only. Freeze generation changes until the VM returns a teardown receipt."""
    if not isolation.personal():
        raise ValueError("original network operator required")
    with state.locked(ctx.directory) as fence:
        record = lifecycle.current(ctx)
        if ((ctx.directory / "active.json").exists() or "rehearsal" in record
                or set(record["stacks"]) != {"network"} or record["phase"] != "ready"
                or record["stacks"]["network"]["phase"] != "ready"):
            raise ValueError("handoff needs an idle network-only generation")
        cloud = lifecycle.setup(ctx, record)
        cloud.check_network(record["id"], record["network"])
        if lifecycle.inventory("network") != record["stacks"]["network"]["inventory"]:
            raise ValueError("network inventory changed")
        if zone:
            machine = host(cloud, zone, record["id"])
            if not machine:
                raise ValueError("create the management VM before handoff")
            proof = receipt(record["id"], record["network"], machine)
            ticket = dict(zone=zone, proof=proof)
            if record.get("delegated", ticket) != ticket:
                raise ValueError("network already delegated")
            record["delegated"] = ticket
        else:
            ticket = record["delegated"]
            result = receive()
            proof = dict(ticket["proof"], stage="retained")
            if (result.get("handoff") != proof or result.get("phase") != "destroying"
                    or result.get("retained") != ["network"] or host(cloud, ticket["zone"], record["id"]) is not None):
                raise ValueError("teardown receipt and management VM removal required")
            cloud.require_no_runner_vms(final=True)
            del record["delegated"]
        fence()
        write_record(ctx.directory / "environment.json", record)
        return dict(status="VERIFIED", handoff=proof)


def outputs(cloud):
    """Reconstruct the fixed public subset of the network Stack from live GCE data."""
    base = cloud.project
    subnet = f"{base}/regions/{cloud.region}/subnetworks/ultra"
    network = f"{base}/global/networks/ultra"
    live = cloud.get(f"{cloud.regional}/subnetworks/ultra", "network,ipCidrRange,secondaryIpRanges")
    if not live["network"].endswith("/" + network):
        raise ValueError("unexpected subnet parent")
    cidr = live["ipCidrRange"]
    isolation.authorized_networks(cidr, True)
    [pods] = [x["ipCidrRange"] for x in live["secondaryIpRanges"] if x["rangeName"] == "pods"]
    return run.validate("ultra", "network", dict(
        environment="ultra", project=isolation.PROJECT, module="network", region=cloud.region,
        network="ultra", network_id=network, subnet="ultra", subnet_id=subnet, psc_subnet_id=subnet + "-psc",
        cidr=cidr, pod_cidr=pods, private_dns="ultra"))


def attach(ctx, instance):
    """No imported Pulumi objects or operator credentials cross the boundary."""
    if not isolation.managed():
        raise ValueError("management VM required")
    proof = receive()["handoff"]
    with state.locked(ctx.directory) as fence:
        ctx.check_mount()
        if (ctx.directory / "active.json").exists():
            raise ValueError("release in progress")
        path = ctx.directory / "environment.json"
        cloud = Cloud(lifecycle.token())
        generation = state.identifier(proof["generation"])
        network = cloud.check_network(generation)
        if receipt(generation, network, instance) != proof:
            raise ValueError("network or management host changed")
        bucket = os.environ["CP_RELEASE_BUCKET"]
        isolation.require_bucket(bucket)
        if bucket.startswith("ultra-mock-"):
            raise ValueError("native release bucket required")
        record = dict(id=generation, environment="ultra", project=isolation.PROJECT, region=ctx.region,
                      owner=ctx.actor, mount=ctx.mount, phase="ready", network=network, handoff=proof,
                      bucket=bucket, outputs=outputs(cloud),
                      stacks={"network": dict(phase="ready", inventory={})})
        if path.exists():
            if lifecycle.current(ctx) != record:
                raise ValueError("cannot adopt an existing generation")
        else:
            lifecycle.setup(ctx, record, fresh=True)
            fence()
            state.publish(path, record)
        return dict(status="VERIFIED", phase="ready", retained=["network"])
