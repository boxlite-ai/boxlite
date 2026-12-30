"""Operator cleanup of a registered, disposable mock. Never retires a business host."""
import re
import time
import uuid

from infra import isolation
from release import candidate, state
from release.discovery import check_version, name, require


def assert_empty(records):
    _, snap, ledger = records
    for data, prefixes in ((snap, ("allocated", "reserved", "usage", "pending_start")),
                           (ledger, ("allocated", "held", "held_estimate"))):
        for prefix in prefixes:
            # The shared native hash projects reserved onto CPU and memory.
            # Disk obligations are carried by allocated, pending and held.
            dimensions = ("cpu_milli", "mem_mib")
            if prefix != "reserved":
                dimensions += ("disk_bytes",)
            for dimension in dimensions:
                require(data[prefix + "_" + dimension] == "0", "mock capacity still in use")
    require(snap["event_seq"] == snap["acked_seq"] == ledger["applied_through"] == snap["sampled_through"]
            and snap["pending_exec_events"] == snap["pending_write_bytes"] == "0",
            "unsettled mock operations")


def sample(client, host, digest, stopped):
    key = host["id"]
    inventory = client.api("inventory")
    require(inventory.get("mock") is True, "only a mock API may participate")
    records = client.registry()[key]
    identity = check_version(host, records, inventory["instances"][key], int(time.time()*1000),
                             digest=digest, stopped=stopped)
    require(identity["runner_id"] == "mock-" + key, "not a mock Runner")
    assert_empty(records)
    reply = client.api("probe", hosts={key: identity}, stopped=stopped)
    require(reply.get("mock") is True and reply["hosts"] == {key: identity}
            and reply["reconciled"] is True and reply["operations_settled"] is True
            and reply["other_stops_cleared"] is True and reply["release_owns_stop"] is stopped
            and reply["accepting"] is not stopped, "unconfirmed admission or stop ownership")
    return identity


def disk(client, host, batch, index, attached):
    link = host["disks"][index]
    image = batch[("system_image", "data_image")[index]]
    path = f"compute/v1/projects/{client.project}/zones/{host['zone']}/disks/{name(link.split('/')[-1])}"
    row = client.gce(path, fields="id,selfLink,sourceImageId,sourceImage,users")
    require(row["id"] == host["disk_ids"][index] and row["selfLink"] == link
            and row["sourceImageId"] == image["id"] and row["sourceImage"].endswith("/" + image["path"])
            and row.get("users", []) == attached, "unexpected disk identity, owner or image")
    return path


def verify(client, host, batch, status, *, channel="mock", inventory=None):
    actual = (client.discover() if inventory is None else inventory)[host["id"]]
    require(actual == dict(host, status=status), "host or disks changed")
    path = f"compute/v1/projects/{client.project}/zones/{host['zone']}/instances/{name(host['name'])}"
    vm = client.gce(path, fields="id,selfLink,labels,status,serviceAccounts(email),networkInterfaces,"
                    "disks(source,autoDelete,deviceName),deletionProtection")
    [nic] = vm["networkInterfaces"]
    project = "projects/" + client.project
    require(vm["id"] == host["id"] and vm["status"] == status and not vm.get("deletionProtection")
            and vm["selfLink"].endswith("/" + path.removeprefix("compute/v1/"))
            and vm["labels"]["boxlite-channel"] == host["channel"] == channel and channel in {"mock", "release"}
            and host["labels"].items() <= vm["labels"].items()
            and vm["serviceAccounts"] == [{"email": f"ultra-runner@{client.project}.iam.gserviceaccount.com"}]
            and not nic.get("accessConfigs") and not nic.get("ipv6AccessConfigs")
            and nic["network"].endswith(f"/{project}/global/networks/ultra")
            and nic["subnetwork"].endswith(f"/{project}/regions/us-east5/subnetworks/ultra")
            and [d["source"] for d in vm["disks"]] == host["disks"]
            and [d["deviceName"] for d in vm["disks"]] == ["boot", "data"]
            and [d["autoDelete"] for d in vm["disks"]] == [True, False],
            "unverified empty machine")
    for index in (0, 1):
        disk(client, host, batch, index, [vm["selfLink"]])
    return path


def snapshot(client, batch, key, *, channel="mock"):
    host = client.discover()[key]
    require(client.env == "ultra" and client.project == isolation.PROJECT == host["project"]
            and client.region == "us-east5" and host["zone"] in {"us-east5-a", "us-east5-b", "us-east5-c"}
            and host["plan"] == batch["plan_id"] and host["id"] == key
            and re.fullmatch(r"ultra-next-" + re.escape(host["plan"]) + r"-[0-9]{4}", host["name"]),
            "unverified original VM")
    if channel == "release":
        require(host.get("native_sha256") == batch["native"]["runtime"]
                and host["zone"] == batch["candidate"]["zone"], "wrong runtime or placement")
    verify(client, host, batch, "RUNNING", channel=channel)
    return host


def operation(client, directory, step, path, target, fence):
    """A write has exactly one local claim. On timeout only read by request ID."""
    claim = directory / (step + ".request")
    method = "POST" if step == "stop" else "DELETE"
    uri = path + "/stop" if method == "POST" else path
    zone = path.rsplit("/", 2)[0]
    if not claim.exists():
        request = str(uuid.uuid4())
        fence()
        state.publish(claim, dict(request=request, path=uri, target=target))
        result = client.gce(uri, method=method, requestId=request)
    else:
        saved = state.read(claim)
        request = state.identifier(saved["request"])
        require(saved == dict(request=request, path=uri, target=target), "operation identity changed")
        listing = client.gce(zone + "/operations", filter=f'clientOperationId = "{request}"')
        require(not listing.get("nextPageToken") and not listing.get("warning"), "incomplete operation lookup")
        [result] = listing["items"]
    require(result["clientOperationId"] == request and str(result["targetId"]) == target
            and result["targetLink"].endswith("/" + path.removeprefix("compute/v1/"))
            and result["operationType"] == ("stop" if step == "stop" else "delete")
            and not result.get("error"), "operation target or outcome unconfirmed")
    if result["status"] != "DONE":
        return False
    state.publish(directory / (step + ".done"), dict(operation=name(result["name"]), target=target))
    return True


def cleanup(client, directory, fence):
    batch = state.read(directory / "batch.json")
    key = state.read(directory / "confirmed")["host"]
    host = state.read(directory / "machine")
    require(batch["project"] == client.project == isolation.PROJECT and client.env == "ultra"
            and client.region == batch["region"] == "us-east5" and batch["tag"].startswith("mock-")
            and batch["request_id"] == directory.name and host["plan"] == state.identifier(batch["plan_id"])
            and host["id"] == key and host["project"] == client.project and host["channel"] == "mock"
            and host["zone"] in {"us-east5-a", "us-east5-b", "us-east5-c"}
            and re.fullmatch("ultra-next-" + re.escape(host["plan"]) + "-[0-9]{4}", host["name"]),
            "only original mock deliveries can be removed")
    base = f"compute/v1/projects/{client.project}/zones/{host['zone']}"
    path = base + "/instances/" + host["name"]
    boot, data = [base + "/disks/" + name(link.split("/")[-1]) for link in host["disks"]]
    pending = dict(status="ACCEPTED")
    if not (directory / "stop.request").exists():
        verify(client, host, batch, "RUNNING")
        digest = candidate.match("sha256:" + candidate.HASH, batch["binary_digest"])
        admission = directory / "admission"
        if not admission.exists():
            identity = sample(client, host, digest, False)
            request = str(uuid.uuid4())
            fence()
            state.publish(admission, dict(identity=identity, request=request))
            reply = client.api("stop", hosts={key: identity}, request_id=request)
            require(reply["request_id"] == request and reply["reservations_closed"] is True
                    and reply["other_stops_cleared"] is True and reply.get("mock") is True
                    and reply["control_revs"][key] == int(identity["control_rev"]) + 1,
                    "unconfirmed mock dispatch fence")
            return pending
        initial = state.read(admission)["identity"]
        stopped = sample(client, host, digest, True)
        require(stopped == dict(initial, control_rev=str(int(initial["control_rev"]) + 1)),
                "mock process or stop owner changed")
        verify(client, host, batch, "RUNNING")
    if not (directory / "stop.done").exists() and not operation(client, directory, "stop", path, key, fence):
        return pending
    if not (directory / "remove.request").exists():
        # A successful stop plus TERMINATED is independent evidence that the
        # guest and its mock process have exited. Never resume this host.
        verify(client, host, batch, "TERMINATED")
    if not (directory / "remove.done").exists() and not operation(client, directory, "remove", path, key, fence):
        return pending
    require(client.gce(path, missing=True) is None and client.gce(boot, missing=True) is None,
            "VM or boot disk remains")
    if not (directory / "detach.request").exists():
        require(disk(client, host, batch, 1, []) == data, "unexpected retained disk")
    if not (directory / "detach.done").exists() and not operation(
            client, directory, "detach", data, host["disk_ids"][1], fence):
        return pending
    require(client.gce(data, missing=True) is None, "retained disk still present")
    if not (directory / "removed").exists():
        state.publish(directory / "removed", dict(host=key, disks=host["disk_ids"]))
    return dict(status="VERIFIED", phase="mock_cleanup")
