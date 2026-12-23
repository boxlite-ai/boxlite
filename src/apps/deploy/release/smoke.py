"""One isolated, unregistered ultra mock VM. No production rollout gates are bypassed."""
import json
import os
import re
import time

from release import candidate
from release.discovery import exact_selection, require
from release.osconfig import assignment_id, policy
from release.rollout import write_record


def authorize(directory, request, now):
    # The operator writes this on the private volume, outside the dispatch path.
    ticket = json.loads((directory / "mock-smoke.json").read_bytes())
    require(request["environment"] == "ultra" and request["component"] == "runner"
            and request["action"] == "mock-smoke" and request["options"]["bootstrap"] is True
            and not (directory / "initialized").exists()
            and ticket["request"] == request and ticket["isolated_empty_host"] is True
            and now < ticket["expires_at"] <= now + 14400,
            "Missing or expired approval for this isolated mock host")


def inspect_host(client, options, original):
    live = client.discover()
    key = options["instance_id"]
    require(set(live) == {key}, "Expected exactly the approved ultra test host")
    host = live[key]
    project = f"projects/{client.project}"
    zone = f"{project}/zones/{host['zone']}"
    require(host["status"] == "RUNNING" and host["zone"] == options["zone"]
            and host["plan"] == options["plan_id"] and host["disk_ids"] == options["disk_ids"]
            and re.fullmatch(f"ultra-next-{re.escape(host['plan'])}-[0-9]{{4}}", host["name"]),
            "Test host or disks changed")
    vm = client.gce(f"compute/v1/{zone}/instances/{host['name']}",
                    fields="id,status,serviceAccounts(email),networkInterfaces,labels,disks(source)")
    nic, = vm["networkInterfaces"]
    require(vm["id"] == key and vm["status"] == "RUNNING"
            and vm["serviceAccounts"] == [{"email": f"ultra-runner@{client.project}.iam.gserviceaccount.com"}]
            and not nic.get("accessConfigs") and not nic.get("ipv6AccessConfigs")
            and nic["network"].endswith(f"/{project}/global/networks/ultra")
            and nic["subnetwork"].endswith(f"/{project}/regions/{client.region}/subnetworks/ultra")
            and host["channel"] == vm["labels"].get("boxlite-channel") == "mock"
            and host["labels"].items() <= vm["labels"].items()
            and [d["source"] for d in vm["disks"]] == host["disks"],
            "Conflicting host identity, network, label or disk")
    for link, disk_id, kind in zip(host["disks"], host["disk_ids"], ("system_image", "data_image"), strict=True):
        disk = client.gce(f"compute/v1/{zone}/disks/{link.split('/')[-1]}", fields="id,sourceImageId,sourceImage")
        require(disk["id"] == disk_id and disk["sourceImageId"] == original[kind]["id"]
                and disk["sourceImage"].endswith("/" + original[kind]["path"]), "Unexpected disk origin")
    return host, exact_selection(live, [host])


def rehearse(client, work, request, previous, target, clock=time):
    options = request["options"]
    require(client.env == "ultra" and client.project == candidate.ULTRA_PROJECT
            and client.release_id == request["release_id"], "Incorrect smoke environment")
    for manifest in (previous, target):
        require(candidate.check_channel(manifest, "ultra", os.environ["CP_RELEASE_BUCKET"]),
                "Expected mock artifacts only")
    old, new = previous["runner_next"], target["runner_next"]
    require(previous["tag"] == options["previous_tag"] != request["tag"] == target["tag"]
            and old["binary_digest"] != new["binary_digest"], "Distinct mock versions required")
    authorize(work.parent, request, clock.time())
    host, groups = inspect_host(client, options, old)
    path = work / "mock-smoke.json"
    state = dict(request=request, host=host, phases={})
    if path.exists():
        state = json.loads(path.read_bytes())
        require(state["request"] == request and state["host"] == host, "Rehearsal changed")

    def verify():
        authorize(work.parent, request, clock.time())
        require(inspect_host(client, options, old) == (host, groups), "Test VM replaced")

    for step, artifact in (("baseline", old), ("upgrade", new), ("rollback", old)):
        batch = state["phases"].setdefault(step, dict(
            ids=[host["id"]], zone=host["zone"], assignment=assignment_id(client.release_id, step, "ultra"),
            policy=policy(artifact, groups, 30), binary_digest=artifact["binary_digest"]))
        if step == "baseline":
            # An incorrect v1 must fail without repairing the initial process.
            spec = batch["policy"]["osPolicies"][0]
            spec["mode"] = "VALIDATION"
            spec["resourceGroups"][0]["resources"][0]["exec"].pop("enforce", None)
        if batch.get("done"):
            continue
        verify()
        if not batch.get("sent"):
            require(client.os.inspect(batch) is None, "Pre-existing assignment")
            batch["sent"] = True
            write_record(path, state)
            batch["operation"] = client.os.send(batch)
            write_record(path, state)
        # On a lost POST or DELETE response only read back the recorded assignment.
        deadline = clock.time() + 1800
        while clock.time() < deadline:
            if batch.get("retiring"):
                if client.os.inspect(batch) is None:
                    verify()
                    batch["done"] = clock.time()
                    write_record(path, state)
                    break
            else:
                revision = client.os.compliant(batch)
                if revision:
                    verify()
                    batch["revision"] = revision
                    batch.setdefault("verified_at", clock.time())
                    if step != "upgrade" or clock.time() >= batch["verified_at"] + 300:
                        batch["retiring"] = True
                        write_record(path, state)
                        batch["retire_operation"] = client.os.retire(batch)
                    write_record(path, state)
            clock.sleep(10)
        else:
            raise TimeoutError(f"Unconfirmed {step} assignment, inspect mock-smoke.json before recovery")
    return state
