"""A publisher submits one frozen Native insert. The managed host owns
the environment lock, reads the controller plan and records a one-shot claim.
Neither side writes scaling_plan or arranges for a VM to be retired.
"""
import json
import os
import select
import subprocess
import sys
import tempfile
import time
import uuid
from pathlib import Path

from cpctrl.workstation import REGION, private
from infra import isolation, run
from jobs import components
from release import candidate, delivery, empty_host, lifecycle, managed_network, state
from release.runner_clients import Clients


def check(batch, cloud, *, expected_bucket=None):
    """Reject cross-channel data before returning a plan over IAP. The adapter
    also rebuilds the entire batch from GCE and the pinned release before POST.
    """
    bucket = cloud["bucket"]
    isolation.require_bucket(bucket)
    zone = candidate.match(r"us-east5-[abc]", batch["candidate"]["zone"])
    if (cloud["project"] != isolation.PROJECT or cloud["pool_id"] != "ultra-us-east5-next"
            or bucket != (expected_bucket or os.environ["CP_RELEASE_BUCKET"]) or bucket.startswith("ultra-mock-")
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
        saved = state.read(path)
        if "fingerprint" in saved:
            if (saved["plan"] != proof["plan"] or saved["batch"] != proof["batch"]
                    or saved["config"] != run.digest(observed[0]) or command != "observe"):
                raise ValueError("different delivery or duplicate Native claim")
            return dict(observed=observed, decision=dict(decision, fresh=False), claim=saved)
        if saved != proof:
            raise ValueError("different delivery or operator")
        decision = dict(decision, fresh=False)
    if command == "observe":
        return dict(observed=observed, decision=decision)
    if isinstance(command, dict) and set(command) == {"claim", "fingerprint"}:
        proof.update(fingerprint=candidate.match(candidate.HASH, command["fingerprint"]),
                     config=run.digest(observed[0]))
        command = command["claim"]
    if (decision["phase"] != "submitting" or decision["fresh"] is not True
            or command != run.digest([observed, decision])):
        raise ValueError("stale or duplicate Native delivery")
    for previous in path.parent.iterdir():
        if not previous.is_file():
            continue
        old = state.read(previous)
        if old["plan"] == proof["plan"]:
            raise ValueError("duplicate Native plan")
        if "fingerprint" in old and not (path.parent.parent / "native-confirmed" / previous.name).is_file():
            raise ValueError("unresolved Native claim")
    state.publish(path, proof)
    return dict(claimed=command)


def confirm(ctx, base, request, decision, command, fence):
    batch = decision["batch"]
    claim = state.read(base / "native-claims" / request)
    if claim["batch"] != run.digest(batch):
        raise ValueError("wrong delivery confirmation")
    path = private(base / "native-confirmed") / request
    state.sync(base)
    if decision["phase"] == "failed":
        failure = decision["failure"]
        if (not failure or command != dict(failure=failure)
                or not all(failure[k] for k in ("operation_id", "operation_group_id"))):
            raise ValueError("unconfirmed Native failure")
        if not path.exists():
            fence()
            state.publish(path, dict(failure=failure, operator=ctx.operator_uid))
        if state.read(path)["failure"] != failure:
            raise ValueError("different Native failure")
        return command
    if set(command) != {"host", "machine"}:
        raise ValueError("missing machine confirmation")
    host = candidate.match("[1-9][0-9]*", command["host"])
    client = Clients("ultra", isolation.PROJECT, REGION, request)
    machine = empty_host.snapshot(client, batch, host, channel="release")
    if command["machine"] != run.digest(machine):
        raise ValueError("delivery inventory mismatch")
    fence()
    if not path.exists():
        state.publish(path, dict(machine=machine, operator=ctx.operator_uid))
    if state.read(path)["machine"] != machine:
        raise ValueError("original Native machine or disks changed")
    return dict(confirmed=command["machine"])


def witness(ctx, plan, request):
    """Hold the shared lock through observation, one claim and live verification."""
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
        attempts = private(base / "native-attempts")
        state.sync(base)
        for step in range(10):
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
            if step == 0:
                state.publish(attempts / str(uuid.uuid4()), dict(plan=plan, request=request,
                              operator=ctx.operator_uid, time_ns=time.time_ns(), tool=ctx.tool))
            command = frame["command"]
            if isinstance(command, dict) and ("host" in command or "failure" in command):
                reply = confirm(ctx, base, request, decision, command, fence)
            else:
                if command != "observe" and not isinstance(command, dict):
                    raise ValueError("missing Native claim fingerprint")
                reply = respond(command, observed, decision, claims / request, ctx.operator_uid)
            print(json.dumps(dict(ticket=ticket, **reply), allow_nan=False), file=sys.stdout, flush=True)
        raise ValueError("excessive witness requests")


def ssh(zone, plan, request):
    candidate.match(r"us-east5-[abc]", zone)
    command = ("sudo -n -u cpctrl -H /usr/local/bin/cpctrl --output json env deliver ultra"
               f" --plan-id {state.identifier(plan)} --request-id {state.identifier(request)}")
    return ["gcloud", "compute", "ssh", "ultra-management", "--project=" + isolation.PROJECT,
            "--zone=" + zone, "--tunnel-through-iap", "--strict-host-key-checking=yes", "--quiet",
            "--command=" + command, "--", "-T", "-o", "BatchMode=yes", "-o", "ForwardAgent=no",
            "-o", "HostKeyAlgorithms=ssh-ed25519"]


def publish(ctx, generation, zone, plan, request, check_lock):
    """Use live evidence without importing another operator's network backend."""
    state.identifier(generation)
    if not isolation.personal() or not lifecycle.bound(ctx) or (ctx.directory / "active.json").exists():
        raise ValueError("idle personal IAM launcher required")
    cloud = lifecycle.Cloud(lifecycle.token())
    network = cloud.check_network(generation)
    instance = managed_network.host(cloud, zone, generation)
    proof = managed_network.receipt(generation, network, instance)
    with tempfile.TemporaryDirectory(dir=ctx.directory) as tmp:
        return deliver(ctx, Path(tmp), zone, proof, plan, request, check_lock)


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
    root = private(ctx.directory / record["id"] / "native-deliveries")
    return deliver(ctx, root, zone, proof, plan, request, check_lock, record)


def restore(directory, cloud, batch, claim):
    if (claim["plan"] != batch["plan_id"] or claim["batch"] != run.digest(batch)
            or claim["config"] != run.digest(cloud)):
        raise ValueError("mismatched management claim")
    private(directory)
    for name, value in (("config.json", cloud), ("batch.json", batch), ("claimed", {"batch": claim["batch"]})):
        path = directory / name
        if not path.exists():
            state.publish(path, value)
        if state.read(path) != value:
            raise ValueError("conflicting local delivery")
    marker = directory / f".{directory.name}.submitted"
    fingerprint = bytes.fromhex(candidate.match(candidate.HASH, claim["fingerprint"]))
    if not marker.exists():
        with marker.open("xb") as stream:
            stream.write(fingerprint)
    if marker.is_symlink() or marker.read_bytes() != fingerprint:
        raise ValueError("conflicting submission marker")


def deliver(ctx, root, zone, proof, plan, request, check_lock, record=None):
    ticket = binding(ctx, proof, plan, request)
    directory = root / request
    with subprocess.Popen(ssh(zone, plan, request), stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                          stderr=subprocess.DEVNULL) as proc:
        def fence():
            check_lock()
            if (proc.poll() is not None or (ctx.directory / "active.json").exists()
                    or record is not None and lifecycle.current(ctx) != record):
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
            if "claim" in reply:
                restore(directory, reply["observed"][0], reply["decision"]["batch"], reply["claim"])
            return reply["observed"], reply["decision"]

        def claim(observed, decision):
            digest = run.digest([observed, decision])
            command = dict(claim=digest, fingerprint=(directory / "fingerprint").read_text())
            if exchange(command) != dict(claimed=digest):
                raise ValueError("delivery not claimed")
            fence()

        try:
            result = delivery.dispatch(root, plan, request, observe, fence, claim_native=claim)
            if result["status"] == "FAILED":
                command = dict(failure=state.read(directory / "rejected")["operation"])
                if exchange(command) != command:
                    raise ValueError("unconfirmed failed insertion")
            if result["status"] == "VERIFIED":
                client = Clients("ultra", isolation.PROJECT, REGION, request)
                host = empty_host.snapshot(client, state.read(directory / "batch.json"),
                                           state.read(directory / "confirmed")["host"], channel="release")
                fence()
                machine = directory / "machine"
                if not machine.exists():
                    state.publish(machine, host)
                if state.read(machine) != host:
                    raise ValueError("original Native machine or disks changed")
                digest = run.digest(host)
                if exchange(dict(host=host["id"], machine=digest)) != dict(confirmed=digest):
                    raise ValueError("unconfirmed management inventory")
            return result
        finally:
            try:
                proc.communicate((json.dumps(dict(ticket=ticket, command="close")) + "\n").encode(), timeout=5)
            except subprocess.TimeoutExpired:
                proc.kill()
