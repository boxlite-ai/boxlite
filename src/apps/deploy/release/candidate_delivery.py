"""A management release owns durable claims. The Mac only sends the exact
authorized cloud operations. Lost replies can only be reconciled by the scaler.
"""
from concurrent.futures import ThreadPoolExecutor
import json
import os
import re
import sys
import tempfile
import time
from pathlib import Path

from cpctrl import workstation
from infra import isolation
from jobs import regions
from release import candidate, discovery, empty_host, native_delivery, native_readiness, plan, runner_clients, state
from release.discovery import require

REGION = "us-east5"


def _summary(req, data, action, rid, revision):
    require(data["request_id"] == rid and data["release_id"] == req["release_id"]
            and data["action"] == action and data["revision"] == revision,
            "delegation receipt differs from release")


def _send(req, work, verb, key, data):
    """Call once under engine.apply's lock. Even an interrupted write consumes the claim."""
    record = dict(request_id=req["request_id"], release_id=req["release_id"], tag=req["tag"],
                  sha256=req["sha256"], verb=verb, key=state.identifier(key), data=data)
    digest = plan.digest(record)
    claim = work / (verb + "-" + key + ".claim")
    if claim.exists():
        require(state.read(claim) == digest, "delivery command changed")
        return
    owner = state.read(work.parent / "active.json")
    require(work.name == req["release_id"] and owner.get("replacement") is True and
            all(owner[k] == req[k] for k in ("environment", "component", "action", "request_id",
                                             "release_id", "tag", "sha256")), "release no longer owns delivery")
    state.publish(claim, digest)
    print(json.dumps(dict(candidate_delivery=record), allow_nan=False), flush=True)
    require(native_delivery.read_frame(sys.stdin) == dict(accepted=digest), "delivery outcome unconfirmed")


def _checked_rows(req, facts, response, cloud):
    _summary(req, response, "candidates", req["request_id"], facts["revision"] + 1)
    rows = response["deliveries"]
    plans = response["plans"]
    old = {k: facts["members"][k]["vm_instance_id"] for k in facts["retiring"]}
    require(response["retiring"] == old and 0 < len(old) == len(rows) == len(plans) <= 2
            and len({p["plan_id"] for p in plans}) == len(plans)
            and len({p["request_id"] for p in plans}) == len(plans), "wrong delivery count or owner")
    for row, item in zip(rows, plans):
        batch = row["batch"]
        require(item == dict(plan_id=state.identifier(batch["plan_id"]),
                             request_id=state.identifier(batch["request_id"]))
                and batch["count"] == 1 and batch["region"] == REGION and batch["tag"] == req["tag"]
                and batch["config_version"] == facts["config_version"] == cloud["config_version"]
                and batch["manifest_sha256"] == req["sha256"], "wrong candidate batch")
        native_delivery.check(batch, cloud)
    return rows


def submit(req, facts, work, client, recovering=False):
    """Do not accept capacity from a partial cohort. A resume may only read
    existing controller requests and finish independently authorized labeling.
    """
    require(isolation.managed() and client.env == req["environment"] == "ultra"
            and client.release_id == req["release_id"] and work.name == req["release_id"]
            and facts["delegated"] is True and facts["executable"] is True
            and 1 <= len(facts["retiring"]) <= 2, "unexpected replacement authority")
    cluster, cloud, _ = native_readiness._scope(client)
    native_delivery.controller(cluster)
    command = dict(action="candidates", request_id=state.identifier(req["request_id"]),
                   release_id=state.identifier(req["release_id"]), reason="Native Runner replacement",
                   tag=req["tag"], sha256=req["sha256"], expected_tag=req["options"]["previous_tag"],
                   expected_sha256=req["options"]["previous_sha256"], count=len(facts["retiring"]),
                   expected_revision=facts["revision"])
    marker = work / "candidates.json"
    if not recovering:
        state.publish(marker, command)
        client.scaler(**command)
    require(state.read(marker) == command, "missing original candidate authorization")
    status = client.scaler("delivery", request_id=req["request_id"])
    rows = _checked_rows(req, facts, status, cloud)
    proof = dict(plans=status["plans"], revision=status["revision"])
    if all(r["phase"] == "delivered" for r in rows):
        return "VERIFIED", proof
    if any(r["phase"] not in ("submitting", "delivered") for r in rows):
        # Preserve the lock and the successful half. Never compensate by
        # deleting, retrying the insert, or moving the stable pointer.
        return "UNKNOWN", dict(proof, reason="CANDIDATE_DELIVERY_FAILED")
    claim = work / ("insert-" + req["request_id"] + ".claim")
    if not claim.exists():
        require(not recovering and all(r["fresh"] is True for r in rows),
                "unconfirmed original candidate claim")
        _send(req, work, "insert", req["request_id"], dict(cloud=cloud, batches=[r["batch"] for r in rows]))
    for row in rows:
        if row["phase"] == "submitting" and row.get("issuer_targets"):
            [(vm_id, target)] = row["issuer_targets"].items()
            batch = row["batch"]
            _send(req, work, "label", batch["request_id"],
                  dict(cloud=cloud, batch=batch, host=vm_id, target=target))
    return "ACCEPTED", dict(proof, stage="candidate-delivery", resume_required=True)


def poll_delete(req, facts, work, client, command):
    """The controller only exposes this envelope after API retirement,
    Runner confirmation, empty ledger, and the durable deleting barrier.
    """
    rid = state.identifier(command["request_id"])
    if (work / ("delete-" + rid + ".claim")).exists():
        return
    require(isolation.managed() and facts["delegated"] is True
            and command["action"] == "release-drain" and command["runner"] in facts["retiring"],
            "not an authorized release drain")
    response = client.scaler("delivery", request_id=rid)
    _summary(req, response, "release-drain", rid, command["expected_revision"] + 1)
    target = response["target"]
    member = facts["members"][command["runner"]]
    require(response["candidate_request_id"] == req["request_id"] == command["candidate_request_id"]
            and response["origin"] == member["plan_id"] and target["plan_id"] == rid
            and target["runner_id"] == command["runner"] and target["stage"] == "deleting"
            and target["vm_instance_id"] == member["vm_instance_id"], "wrong retired host")
    _send(req, work, "delete", rid, dict(target=target, origin=response["origin"]))


class _Mac:
    """No endpoint or arbitrary command is accepted from a frame."""

    def __init__(self, operator):
        self.deadline = time.monotonic() + 90
        email = workstation.account()
        require(workstation.operator(email) == operator, "personal account changed")
        self.project = candidate.ULTRA_PROJECT
        self.region, self.env = REGION, "ultra"
        self.token = runner_clients.access_token()
        require(workstation.account() == email, "personal account changed during authorization")

    def gce(self, path, **kwargs):
        require(time.monotonic() < self.deadline, "delivery window elapsed")
        return runner_clients.request("https://compute.googleapis.com/" + path, self.token, **kwargs)

    def discover(self, fixed=True):
        return discovery.discover(self.gce, self.project, self.region, self.env, fixed=fixed)


def _batch(batch, cloud, request, runner):
    bucket = os.environ["CP_ULTRA_RELEASE_BUCKET"]
    native_delivery.check(batch, cloud, expected_bucket=bucket)
    require(cloud["environment"] == "ultra" and cloud["region"] == REGION
            and cloud["template"] == "ultra-runner-" + runner["template_version"]
            and cloud["network"] == cloud["subnet"] == "ultra", "wrong delivery configuration")
    for field, role, protocol in (("api", "api", "https"), ("envoy", "envoy", "redis"), ("otlp", "otel", "http")):
        regions.endpoint(cloud["endpoints"][field], role, "ultra", protocol)
    state.identifier(batch["plan_id"])
    state.identifier(batch["request_id"])
    pkg = batch["native"]["program"]
    require(batch["region"] == REGION and batch["count"] == 1 and batch["tag"] == request["tag"]
            and batch["manifest_sha256"] == request["sha256"]
            and batch["config_version"] == request["target"]["config_version"] == cloud["config_version"]
            and all(batch[k] == runner[k] for k in ("binary_digest", "system_image", "data_image"))
            and batch["native"]["runtime"] == runner["native_sha256"]
            and batch["native"]["image"] == runner["image_digest"]
            and pkg == dict(source=candidate.PROGRAM_SOURCE, uri=runner["package_uri"], sha256=runner["package_sha256"])
            and cloud["template_version"] == runner["template_version"], "unverified candidate or package")


def _template(client, cloud, batch):
    name = candidate.match(r"ultra-[a-z0-9-]+", cloud["template"])
    resource = client.gce(f"compute/v1/projects/{client.project}/global/instanceTemplates/{name}")
    props = resource["properties"]
    [nic] = props["networkInterfaces"]
    [account] = props["serviceAccounts"]
    require(resource["id"] == batch["template_id"] and resource["name"] == name
            and props["advancedMachineFeatures"]["enableNestedVirtualization"] is True
            and nic["network"].endswith(f"/projects/{client.project}/global/networks/ultra")
            and nic["subnetwork"].endswith(f"/projects/{client.project}/regions/{REGION}/subnetworks/ultra")
            and not nic.get("accessConfigs") and not nic.get("ipv6AccessConfigs")
            and account["email"] == f"ultra-runner@{client.project}.iam.gserviceaccount.com",
            "changed private template")
    disks = props["disks"]
    require(len(disks) == 2, "unconfirmed template disks")
    for source, disk in zip(disks, batch["body"]["instanceProperties"]["disks"]):
        params = dict(source["initializeParams"])
        for key in ("diskType", "diskSizeGb", "sourceImage", "provisionedIops", "provisionedThroughput"):
            params[key] = disk["initializeParams"][key]
        require(disk == dict(source, initializeParams=params, autoDelete=source.get("autoDelete", False)),
                "unapproved disk override")


def _insert(client, batches, cloud, request, runner):
    target = request["target"]
    count = len(target["retiring"])
    require(1 <= count == len(batches) <= 2
            and len({b["plan_id"] for b in batches}) == count
            and len({b["request_id"] for b in batches}) == count, "duplicate or excess capacity")
    for batch in batches:
        _batch(batch, cloud, request, runner)
    candidate.match("[1-9][0-9]*", batches[0]["template_id"])
    require(len({b["template_id"] for b in batches}) == 1, "conflicting template IDs")
    for key in ("system_image", "data_image"):
        image = runner[key]
        current = client.gce("compute/v1/" + image["path"], fields="id,status")
        require(current["status"] == "READY" and current["id"] == image["id"], "changed candidate image")
    for batch in batches:
        _template(client, cloud, batch)
    live = client.discover()
    require(len(live) == count and {b["plan_id"] for b in batches}.isdisjoint(h["plan"] for h in live.values()),
            "wrong original pool or duplicate insert")
    for rid in target["retiring"]:
        member = target["members"][rid]
        host = live[member["vm_instance_id"]]
        require(host["plan"] == member["plan_id"] and host["channel"] == "release"
                and host["status"] == "RUNNING" and host["disk_ids"] == member["disk_ids"], "changed original VM")

    def send(batch):
        path = f"compute/v1/projects/{client.project}/regions/{REGION}/instances/bulkInsert"
        reply = client.gce(path, method="POST", body=batch["body"], requestId=batch["request_id"])
        require(reply["operationType"] == "bulkInsert" and reply["clientOperationId"] == batch["request_id"]
                and reply["name"] and reply["operationGroupId"] and not reply.get("error"),
                "unconfirmed candidate submission")

    with ThreadPoolExecutor(max_workers=count) as workers:
        list(workers.map(send, batches))


def _label(client, data, request, runner, key):
    b = data["batch"]
    _batch(b, data["cloud"], request, runner)
    require(b["request_id"] == key, "wrong label request")
    vm_id = candidate.match("[1-9][0-9]*", data["host"])
    name, zone, boot, disk = data["target"]
    require(zone == b["candidate"]["zone"] and re.fullmatch("ultra-next-" + b["plan_id"] + "-[0-9]{4}", name),
            "unexpected label destination")
    path = f"compute/v1/projects/{client.project}/zones/{zone}/instances/{name}"
    vm = client.gce(path)
    labels = b["body"]["instanceProperties"]["labels"]
    require(vm["id"] == vm_id and vm["status"] == "RUNNING" and vm["labels"] == labels
            and [d["source"].rsplit("/", 1)[-1] for d in vm["disks"]] == [boot, disk],
            "candidate identity changed before labeling")
    reply = client.gce(path + "/setLabels", method="POST",
                       body=dict(labels={**labels, "boxlite-host": vm_id}, labelFingerprint=vm["labelFingerprint"]))
    require(reply["operationType"] == "setLabels" and str(reply["targetId"]) == vm_id
            and not reply.get("error"), "unconfirmed labeling")


def _delete(client, data, request, key):
    target = data["target"]
    facts = request["target"]
    member = facts["members"][target["runner_id"]]
    require(target["runner_id"] in facts["retiring"] and member["kind"] == "old"
            and target["stage"] == "deleting" and target["plan_id"] == key
            and member["plan_id"] == data["origin"]
            and member["vm_instance_id"] == target["vm_instance_id"]
            and target["project_id"] == client.project, "not a retired original VM")
    host = client.discover()[member["vm_instance_id"]]
    require(re.fullmatch("ultra-next-" + re.escape(member["plan_id"]) + "-[0-9]{4}", host["name"])
            and host["channel"] == "release" and host["plan"] == member["plan_id"]
            and host["disk_ids"] == member["disk_ids"] and host["zone"] == target["zone"]
            and host["name"] == target["name"] and host["disks"][1].split("/")[-1] == target["data_disk_ref"],
            "changed retirement target")
    base = request["scope"]["base"]
    with tempfile.TemporaryDirectory() as tmp:
        _, manifest = candidate.download(base["tag"], base["sha256"], tmp, environment="ultra",
                                         bucket=os.environ["CP_ULTRA_RELEASE_BUCKET"])
    path = empty_host.verify(client, host, manifest["runner_next"], "RUNNING", channel="release")
    delete_id = state.identifier(target["delete_request_id"])
    reply = client.gce(path, method="DELETE", requestId=delete_id)
    require(reply["clientOperationId"] == delete_id and reply["operationType"] == "delete"
            and str(reply["targetId"]) == target["vm_instance_id"] and not reply.get("error"),
            "unconfirmed delete response")


def handle(frame, path, request):
    """Personal gcloud authorization stays on the local machine."""
    require(request["action"] == "deploy" and request["component"] == "runner"
            and request["target"]["delegated"] is True and request["dispatched"] is True
            and all(frame[k] == request[k] for k in ("request_id", "release_id", "tag", "sha256")),
            "unexpected candidate release")
    verb, data, key = frame["verb"], frame["data"], state.identifier(frame["key"])
    require(verb in ("insert", "label", "delete") and (verb != "insert" or key == request["request_id"]),
            "unsupported candidate command")
    digest = plan.digest(frame)
    directory = workstation.private(Path(path) / "delivery")
    state.publish(directory / (verb + "-" + key), digest)
    client = _Mac(request["operator"])
    if verb == "delete":
        _delete(client, data, request, key)
    else:
        receipt = Path(path) / "candidate" / "receipt" / "release-candidate.json"
        manifest = candidate.parse(receipt.read_bytes(), request["tag"], request["sha256"])
        require(not candidate.check_channel(manifest, "ultra", os.environ["CP_ULTRA_RELEASE_BUCKET"]),
                "only release candidates are authorized")
        runner = manifest["runner_next"]
        if verb == "insert":
            _insert(client, data["batches"], data["cloud"], request, runner)
        else:
            _label(client, data, request, runner, key)
    return dict(accepted=digest)
