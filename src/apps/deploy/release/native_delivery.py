"""The network owner submits one frozen Native insert. The managed host owns
the environment lock, reads the controller plan and records a one-shot claim.
Neither side writes scaling_plan or arranges for a VM to be retired.
"""
import json
import os
import select
import subprocess
import sys
import time

from cpctrl.workstation import REGION, private
from infra import isolation, run
from jobs import components
from release import candidate, delivery, empty_host, lifecycle, managed_network, state
from release.runner_clients import Clients


def check(batch, cloud):
    """Reject cross-channel data before returning a plan over IAP. The adapter
    also rebuilds the entire batch from GCE and the pinned release before POST.
    """
    bucket = cloud["bucket"]
    isolation.require_bucket(bucket)
    zone = candidate.match(r"us-east5-[abc]", batch["candidate"]["zone"])
    if (cloud["project"] != isolation.PROJECT or cloud["pool_id"] != "ultra-us-east5-next"
            or bucket != os.environ["CP_RELEASE_BUCKET"] or bucket.startswith("ultra-mock-")
            or candidate.match(candidate.TAG, batch["tag"]).startswith("mock-")
            or batch.get("fallback_zones") or batch["candidate"]["machine"] != "n4-standard-32"
            or "kvm" not in batch["candidate"]["capabilities"]
            or not 0 < batch["candidate"]["cost"] <= 3_750_000):
        raise ValueError("outside Native delivery scope")
    candidate.match(candidate.HASH, batch["manifest_sha256"])
    candidate.match("sha256:" + candidate.HASH, batch["binary_digest"])
    candidate.match(r"[1-9][0-9]*", batch["template_id"])
    native = batch["native"]
    metadata = {
        "enable-oslogin": "TRUE", "enable-osconfig": "TRUE", "block-project-ssh-keys": "TRUE",
        "startup-script": "#!/bin/sh\nexec systemctl start runner-next",
        "boxlite-native-sha256": candidate.match(candidate.HASH, native["runtime"]),
        "boxlite-image-digest": candidate.match("sha256:" + candidate.HASH, native["image"]),
        "boxlite-environment": "ultra",
        **{"boxlite-" + key: cloud["endpoints"][key] for key in ("api", "envoy", "otlp")},
    }
    program = native.get("program")
    candidate.check_source(batch["system_image"]["path"], program["source"] if program is not None else None)
    if "program" in native:
        if not program or set(program) != {"source", "uri", "sha256"} or program["source"] != candidate.PROGRAM_SOURCE:
            raise ValueError("unverified package metadata")
        tag = candidate.match(candidate.TAG, program["uri"].split("/")[-2])
        if (tag.startswith("mock-") or program["uri"] != f"gs://{bucket}/releases/{tag}/runner-next.tar.gz"
                or any(not part or len(part) > 63 or part.startswith("-") or part.endswith("-")
                       for part in tag.split("."))):
            raise ValueError("untrusted program location")
        metadata.update({
            "boxlite-native-package-uri": program["uri"],
            "boxlite-native-package-sha256": candidate.match(candidate.HASH, program["sha256"]),
            "boxlite-native-binary-digest": batch["binary_digest"],
        })
    body = batch["body"]
    props = body["instanceProperties"]
    items = props["metadata"]["items"]
    plan = batch["plan_id"]
    labels = {"boxlite-stage": "ultra", "boxlite-pool": "next", "boxlite-role": "runner",
              "boxlite-plan": plan, "boxlite-channel": "release"}
    path = "zones/" + zone
    location = dict(targetShape="ANY", zones=[dict(zone=path)], locations={path: dict(preference="ALLOW")})
    template = f"projects/{isolation.PROJECT}/global/instanceTemplates/{cloud['template']}"
    if (body != dict(count="1", minCount="1", namePattern=f"ultra-next-{plan}-####",
                     locationPolicy=location, sourceInstanceTemplate=template, instanceProperties=props)
            or props != dict(machineType="n4-standard-32", labels=labels, disks=props["disks"],
                             metadata=dict(items=items))
            or len(items) != len(metadata) or any(set(row) != {"key", "value"} for row in items)
            or {row["key"]: row["value"] for row in items} != metadata):
        raise ValueError("unexpected Native placement, overrides or metadata")
    boot, data = props["disks"]
    for disk, image, device, size, iops, throughput in (
            (boot, batch["system_image"], "boot", "100", "3000", "140"),
            (data, batch["data_image"], "data", "640", "3600", "290")):
        isolation.check_disk(bucket, image["path"])
        candidate.match(r"[1-9][0-9]*", image["id"])
        expected = dict(diskType="hyperdisk-balanced", diskSizeGb=size, sourceImage=image["path"],
                        provisionedIops=iops, provisionedThroughput=throughput)
        if (disk["deviceName"] != device or disk.get("boot", False) is not (device == "boot")
                or disk["autoDelete"] is not (device == "boot") or disk["interface"] != "NVME"
                or "source" in disk or "sourceSnapshot" in disk["initializeParams"]
                or not expected.items() <= disk["initializeParams"].items()):
            raise ValueError("unexpected Native disk or image")


def controller(cluster):
    deployment = cluster.get("Deployment", "autoscaler-next")
    spec, meta, status = deployment["spec"], deployment["metadata"], deployment["status"]
    pod = spec["template"]["spec"]
    [container] = pod["containers"]
    expected = {"CP_ULTRA_NATIVE_DELIVERY": "mac", "CP_RUNNER_ISSUER": "1",
                "CP_RELEASE_CHANNEL": "release", "CP_ULTRA_PROJECT": isolation.PROJECT}
    switches = [row for row in container["env"]
                if row["name"] in expected or row["name"] == "CP_ULTRA_MAC_DELIVERY"]
    if (meta.get("deletionTimestamp") or meta["labels"]["boxlite-channel"] != "release"
            or pod["serviceAccountName"] != "autoscaler-next" or container["name"] != "autoscaler"
            or len(switches) != len(expected) or {v["name"]: v.get("value") for v in switches} != expected
            or status["observedGeneration"] != meta["generation"] or spec["replicas"] != 2
            or any(status[k] != spec["replicas"] for k in ("replicas", "updatedReplicas", "readyReplicas"))):
        raise ValueError("Native controller delegation is not active")
    return meta["uid"], meta["generation"]


def binding(ctx, proof, plan, request):
    return run.digest([proof, ctx.tool["commit"], ctx.tool["sha256"], plan, request])


def read_frame(stream):
    # Never wait indefinitely with the environment lock held, even on a
    # truncated line. Only one request may be outstanding on this channel.
    end = time.monotonic() + 150
    raw = bytearray()
    while len(raw) <= 65536:
        if not select.select([stream], [], [], max(0, end - time.monotonic()))[0]:
            raise TimeoutError("management channel timeout")
        data = os.read(stream.fileno(), 8192)
        if not data:
            raise BrokenPipeError("management channel closed")
        raw.extend(data)
        if raw.endswith(b"\n") and len(raw) <= 65536:
            return json.loads(raw, object_pairs_hook=candidate.distinct)
    raise ValueError("oversized delivery frame")


def respond(command, observed, decision, path, operator):
    # Management state is shared across workstations. Losing the response
    # after this durable claim must never result in another insertion.
    proof = dict(plan=decision["batch"]["plan_id"], batch=run.digest(decision["batch"]), operator=operator)
    if path.exists():
        if state.read(path) != proof:
            raise ValueError("different delivery or operator")
        decision = dict(decision, fresh=False)
    if command == "observe":
        return dict(observed=observed, decision=decision)
    if (decision["phase"] != "submitting" or decision["fresh"] is not True
            or command != run.digest([observed, decision])):
        raise ValueError("stale or duplicate Native delivery")
    state.publish(path, proof)
    return dict(claimed=command)


def witness(ctx, plan, request):
    """Fixed managed launcher. The only input after two UUIDs is an observation
    request or a digest of a previously witnessed decision.
    """
    state.identifier(plan)
    state.identifier(request)
    if not isolation.managed() or not lifecycle.bound(ctx):
        raise ValueError("managed delivery witness required")
    with state.locked(ctx.directory) as fence:
        record = lifecycle.current(ctx)
        base = ctx.directory / record["id"]
        active = ctx.directory / "active.json"
        owner = state.read(active) if active.exists() else None
        if (record["phase"] != "ready" or not (base / "initialized").is_file()
                or set(record["stacks"]) != set(run.DEPENDENCIES)
                or any(v["phase"] != "ready" for v in record["stacks"].values())
                or owner is not None and not delivery.capacity_owner(ctx.directory, owner)):
            raise ValueError("incomplete environment or release in progress")
        ticket = binding(ctx, record["handoff"], plan, request)
        lifecycle.connect(ctx)
        cluster = components.Cluster(run.read("ultra", "gke"))
        runner = run.read("ultra", "runner-infra")
        database = run.read("ultra", "alloydb")
        claims = private(base / "native-claims")
        state.sync(base)
        for _ in range(10):
            frame = read_frame(sys.stdin)
            if set(frame) != {"ticket", "command"} or frame["ticket"] != ticket:
                raise ValueError("wrong management binding")
            if frame["command"] == "close":
                return dict(status="VERIFIED", phase="closed")
            observed = (*delivery.settings(cluster, runner, native=True), *controller(cluster))
            decision = delivery.intent(database, plan, request)
            delivery.check_batch(decision["batch"], observed[0], plan, request, native=True)
            fence()
            if lifecycle.current(ctx) != record or (state.read(active) if active.exists() else None) != owner:
                raise ValueError("release lock or generation changed")
            reply = respond(frame["command"], observed, decision, claims / request, ctx.operator_uid)
            print(json.dumps(dict(ticket=ticket, **reply), allow_nan=False), file=sys.stdout, flush=True)
        raise ValueError("excessive witness requests")


def ssh(zone, plan, request):
    candidate.match(r"us-east5-[abc]", zone)
    command = ("sudo -n -u cpctrl -H /usr/local/bin/cpctrl --output json env deliver ultra"
               f" --plan-id {state.identifier(plan)} --request-id {state.identifier(request)}")
    return ["gcloud", "compute", "ssh", "ultra-management", "--project=" + isolation.PROJECT,
            "--zone=" + zone, "--tunnel-through-iap", "--strict-host-key-checking=yes", "--quiet",
            "--command=" + command, "--", "-T", "-o", "BatchMode=yes", "-o", "ForwardAgent=no"]


def execute(ctx, record, plan, request, check_lock):
    active = ctx.directory / "active.json"
    if (not isolation.personal() or not lifecycle.bound(ctx) or active.exists() or "rehearsal" in record
            or record["phase"] != "ready" or set(record["stacks"]) != {"network"}
            or record["stacks"]["network"]["phase"] != "ready"):
        raise ValueError("original delegated network owner required")
    cloud = lifecycle.setup(ctx, record)
    cloud.check_network(record["id"], record["network"])
    zone = record["delegated"]["zone"]
    instance = managed_network.host(cloud, zone, record["id"])
    proof = managed_network.receipt(record["id"], record["network"], instance)
    if (proof != record["delegated"]["proof"]
            or lifecycle.inventory("network") != record["stacks"]["network"]["inventory"]):
        raise ValueError("management host or network changed")
    ticket = binding(ctx, proof, plan, request)
    root = private(ctx.directory / record["id"] / "native-deliveries")
    with subprocess.Popen(ssh(zone, plan, request), stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                          stderr=subprocess.DEVNULL) as proc:
        def fence():
            check_lock()
            if proc.poll() is not None or active.exists() or lifecycle.current(ctx) != record:
                raise ValueError("witness lost or lifecycle changed")

        def exchange(command):
            fence()
            proc.stdin.write((json.dumps(dict(ticket=ticket, command=command)) + "\n").encode())
            proc.stdin.flush()
            reply = read_frame(proc.stdout)
            if reply.pop("ticket") != ticket:
                raise ValueError("delivery witness changed")
            return reply

        def observe():
            reply = exchange("observe")
            return reply["observed"], reply["decision"]

        def claim(observed, decision):
            digest = run.digest([observed, decision])
            if exchange(digest) != dict(claimed=digest):
                raise ValueError("delivery not claimed")
            fence()

        try:
            result = delivery.dispatch(root, plan, request, observe, fence, claim_native=claim)
            if result["status"] == "VERIFIED":
                client = Clients("ultra", isolation.PROJECT, REGION, request)
                directory = root / request
                host = empty_host.snapshot(client, state.read(directory / "batch.json"),
                                           state.read(directory / "confirmed")["host"], channel="release")
                fence()
                machine = directory / "machine"
                if not machine.exists():
                    state.publish(machine, host)
                if state.read(machine) != host:
                    raise ValueError("original Native machine or disks changed")
            return result
        finally:
            try:
                proc.communicate((json.dumps(dict(ticket=ticket, command="close")) + "\n").encode(), timeout=5)
            except subprocess.TimeoutExpired:
                proc.kill()
