"""Adopt controller-delivered Native candidates and retire only the frozen old hosts.

The caller holds the release engine's environment lock. The controller owns both
scaling_plan and the GCE deletion barrier. Never infer authority from an empty VM.
"""
from concurrent.futures import ThreadPoolExecutor
from contextvars import copy_context
from pathlib import Path
import runpy
import tempfile
import time
import uuid

from infra import isolation
from jobs import runner_ops
from release import candidate, discovery, dispatch, empty_host, native_images, native_readiness
from release import native_image, plan, rollout, state
from release.discovery import require


def _load(req, client):
    opts = req["options"]
    require(isolation.managed() and client.env == req["environment"] == "ultra"
            and client.region == "us-east5" and client.project == candidate.ULTRA_PROJECT
            and req["component"] == "runner" and req["action"] == "deploy"
            and opts.get("replacement") is True and req["release_id"] == client.release_id,
            "wrong replacement scope")
    state.validate(req)
    with tempfile.TemporaryDirectory() as tmp:
        folder = Path(tmp)
        _, previous = candidate.download(opts["previous_tag"], opts["previous_sha256"],
                                         folder / "previous", environment="ultra")
        _, target = candidate.download(req["tag"], req["sha256"], folder / "target", environment="ultra")
        for manifest in (previous, target):
            require("api_base" not in manifest["evidence"]
                    and manifest["evidence"].get("component_base", {}).get("component", "runner") == "runner",
                    "wrong release component")
        dispatch.check_component(req, target, folder, client)
    old, new = previous["runner_next"], target["runner_next"]
    require(previous["tag"] != target["tag"] and old != new
            and new.get("program_source") == candidate.PROGRAM_SOURCE, "package candidate required")
    return previous, target


def _api(client, action, **values):
    result = client.api(action, **values)
    require(result.get("mock", False) is False and result["verified"] is True
            and result["release_id"] == client.release_id, "unverified release API")
    return result


def _boot(client, host, binary, old, new, inventory):
    """An installer may have replaced the executable without updating the boot program."""
    path = (f"compute/v1/projects/{client.project}/zones/{discovery.name(host['zone'])}/instances/"
            + discovery.name(host["name"]))
    info = client.gce(path, fields="id,metadata(items(key,value))")
    keys = {"boxlite-native-package-uri": "package_uri", "boxlite-native-package-sha256": "package_sha256",
            "boxlite-native-binary-digest": "binary_digest"}
    items = candidate.distinct([(row["key"], row["value"]) for row in info["metadata"]["items"]
                                if row["key"] in keys or row["key"] == "boxlite-image-digest"])
    candidates = []
    for kind, runner in (("old", old), ("new", new)):
        expected = {"boxlite-image-digest": runner["image_digest"]}
        if "program_source" in runner:
            expected.update({key: runner[field] for key, field in keys.items()})
        if items == expected and binary == runner["binary_digest"] and host["native_sha256"] == runner["native_sha256"]:
            candidates.append((kind, runner))
    require(info["id"] == host["id"] and len(candidates) == 1, "ambiguous boot program")
    kind, runner = candidates[0]
    empty_host.verify(client, host, runner, "RUNNING", channel="release", inventory=inventory)
    return kind


def _fleet(client, previous, target, pool):
    cluster, cloud, region = native_readiness._scope(client)
    old = native_readiness._native(previous, cloud)
    new = native_readiness._native(target, cloud)
    require(pool["config_version"] == cloud["config_version"], "unexpected pool config")
    live = client.discover()
    api = _api(client, "inventory")["instances"]
    ids = native_readiness._directory(cluster, client.region)
    require(len(live) == len(ids) == pool["instances"] and live.keys() == api.keys(),
            "incomplete inventory")
    derive_id = runpy.run_path(str(native_image.SOURCE / "native_boot.py"))["runner_id"]
    # Probe disks and metadata first so slow GCE reads don't consume the short sample TTL.
    def inspect(key):
        host = live[key]
        require(host["channel"] == "release" and host["project"] == client.project
                and api[key]["plan_id"] == host["plan"] and api[key]["vm_instance_id"] == key
                and api[key]["verified"] is True and api[key]["retiring"] is False,
                "ambiguous host or create plan")
        return _boot(client, host, api[key]["binary_digest"], old, new, live)

    with ThreadPoolExecutor(max_workers=4) as workers:
        checks = {key: workers.submit(copy_context().run, inspect, key) for key in live}
        kinds = {key: task.result() for key, task in checks.items()}
        require(client.discover() == live, "host inventory changed")
        samples = {rid: workers.submit(copy_context().run, native_readiness._sample, cluster, rid) for rid in ids}
    # Freeze identities, not fluctuating utilization or heartbeat sequence numbers.
    members, records, expires = {}, {}, []
    for rid in ids:
        rows = samples[rid].result()
        reg = rows[0]
        key = reg["vm_instance_id"]
        host = live[key]
        require(key not in records and host["disks"][1].rsplit("/", 1)[-1] == reg["data_disk_ref"],
                "wrong VM or data disk")
        kind = kinds[key]
        runner = old if kind == "old" else new
        now = int(time.time() * 1000)
        sample, until = native_readiness._observe(rows, rid, derive_id, cloud, region, runner, now)
        # Allocated work must drain under the controller. Holds, pending work,
        # ledger drift and unknown stop ownership remain hard blockers.
        allowed = {"ALLOCATED"} if pool.get("native_replacement") is True and kind == "old" else set()
        require(not set(sample["reasons"]) - allowed, "unsettled admission")
        record = discovery.check_version(host, rows, api[key], now)
        records[key] = record
        expires.append(until)
        members[rid] = dict(kind=kind, identity=plan.digest([host, record, reg["disk_identity"]]),
                            vm_instance_id=key, plan_id=host["plan"], disk_ids=host["disk_ids"])
    require(records.keys() == live.keys(), "ambiguous host registration")
    report = _api(client, "probe", hosts=records, stopped=False)
    require(report["hosts"] == records and report["reconciled"] is True and report["operations_settled"] is True
            and report["release_owns_stop"] is False and report["other_stops_cleared"] is True
            and report["accepting"] is True, "unconfirmed serving capacity")
    old_ids = [key for key, record in records.items() if members[record["runner_id"]]["kind"] == "old"]
    if old_ids and len(old_ids) < len(members):
        require(_api(client, "capacity", ids=old_ids, config=rollout.options({}))["sufficient"] is True,
                "not enough remaining capacity")
    require(ids == native_readiness._directory(cluster, client.region)
            and runner_ops.pool(client) == pool and min(expires) > int(time.time() * 1000),
            "host inventory changed or expired")
    return members


def _snapshot(req, client, *, phase="active", switched=False, planning=False):
    stage = "REPLACEMENT_ARTIFACT_UNVERIFIED"
    try:
        previous, target = _load(req, client)
        stage = "REPLACEMENT_POOL_UNVERIFIED"
        pool = runner_ops.pool(client)
        reasons = []
        delegated = pool.get("native_replacement") is True and pool["mode"] in ("observe", "scale_out")
        if pool["mode"] != "auto" and not delegated:
            reasons.append("DRAIN_REQUIRES_AUTO")
        if pool.get("scale_in_suspended") is not False:
            reasons.append("SCALE_IN_NOT_CONFIRMED")
        if (pool["verified"] is not True or pool["unresolved"] is not False or pool["inflight"] != 0
                or pool["ready"] != pool["instances"] or pool["takeover"] is not None
                or pool["pause_state"] != phase
                or pool["release_id"] != (None if phase == "active" else client.release_id)):
            reasons.append("REPLACEMENT_POOL_BUSY")
        if (any(type(pool[key]) is not int or pool[key] < 0
                for key in ("instances", "ready", "inflight", "min_instances", "max_instances"))
                or not 0 < pool["instances"] <= min(pool["max_instances"], 4)
                or pool["floor"] is not None and (type(pool["floor"]) is not int or pool["floor"] < 0)):
            reasons.append("REPLACEMENT_COUNT_INVALID")
        expected = rollout.pair(req) if switched else dict(tag=previous["tag"], sha256=req["options"]["previous_sha256"])
        if rollout.pointer(pool) != expected:
            reasons.append("STABLE_BASE_CHANGED")
        images = native_images.check(client, target["runner_next"], previous["runner_next"])
        if images["status"] != "VERIFIED":
            reasons.extend(images["reasons"] or ["REPLACEMENT_IMAGES_UNVERIFIED"])
        stage = "RELEASE_API_UNVERIFIED"
        artifact = rollout.rollout_target(target, req["sha256"])
        try:
            qualification = _api(client, "verify-image", artifact=artifact)
            require(qualification["artifact"] == artifact and qualification["qualified"] is True,
                    "target image unqualified")
        except Exception:
            reasons.append(stage)
        if reasons:
            return dict(executable=False, reasons=reasons)
        stage = "REPLACEMENT_HOSTS_UNVERIFIED"
        members = _fleet(client, previous, target, pool)
        retiring = sorted(rid for rid, host in members.items() if host["kind"] == "old")
        retained = len(members) - len(retiring)
        floor = max(1, pool["min_instances"], pool["floor"] or 0)
        if planning and delegated:
            if retained or not retiring or len(retiring) < floor or len(retiring) * 2 > min(4, pool["max_instances"]):
                reasons.append("DELEGATED_CAPACITY_UNCONFIRMED")
        elif retained < floor:
            reasons.append("CANDIDATE_CAPACITY_INSUFFICIENT")
        return dict(executable=not reasons, reasons=reasons, members=members, retiring=retiring,
                    delegated=delegated, create_count=len(retiring) if planning and delegated else 0,
                    retained=retained, revision=pool["revision"], config_version=pool["config_version"],
                    may_delete_vm=bool(retiring))
    except Exception:
        return dict(executable=False, reasons=[stage])


def preview(req, client):
    """An existing pool is never valid as its own replacement."""
    result = _snapshot(req, client, planning=True)
    if result["executable"] and not result["delegated"] and (
            not result["retiring"] or result["retained"] != len(result["retiring"])):
        result.update(executable=False, reasons=["MATCHING_DELIVERED_CANDIDATES_REQUIRED"])
    return result


def _steps(req, facts):
    for rid in facts["retiring"]:
        if facts.get("delegated"):
            yield "release-drain", dict(runner=rid, candidate_request_id=req["request_id"])
        else:
            yield "drain", dict(runner=rid)
    yield "pause", dict(ttl="15m")
    yield "set-stable", dict(expected_tag=req["options"]["previous_tag"],
                             expected_sha256=req["options"]["previous_sha256"], **rollout.pair(req))
    yield "resume", dict(outcome="SUCCESS", **rollout.pair(req))


def _confirmed(command, receipt):
    action = command["action"]
    require(all(receipt[k] == command[k] for k in ("request_id", "release_id", "action")),
            "operation receipt mismatch")
    if receipt["status"] == "in_progress" and action in ("pause", "drain", "release-drain"):
        return False
    require(receipt["status"] == "completed"
            and receipt["revision"] == command["expected_revision"] + (2 if action == "pause" else 1)
            and (action not in ("drain", "release-drain") or receipt["phase"] == "deleted"), "operation not confirmed")
    return True


def _check_state(req, facts, client, completed, revision):
    paused = "pause" in completed and "resume" not in completed
    live = _snapshot(req, client, phase="paused" if paused else "active", switched="set-stable" in completed)
    require(live["executable"] and live["config_version"] == facts["config_version"]
            and live["delegated"] == facts["delegated"]
            and live["revision"] == revision, "pool or admission changed")
    retired = facts["retiring"][:completed.count("drain") + completed.count("release-drain")]
    remaining = {rid: item for rid, item in facts["members"].items() if rid not in retired}
    require(live["members"] == remaining, "frozen host identities changed")


def _renew(client, journal, path, step, revision):
    """A reconnection may occur after the pause lease elapsed. Only the same owner may renew."""
    records = journal.setdefault("renewals", {}).setdefault(step, [])
    for entry in records:
        cmd = entry["command"]
        require(cmd == dict(action="renew", request_id=state.identifier(cmd["request_id"]),
                            release_id=client.release_id, reason="Native Runner replacement",
                            expected_revision=revision, ttl="15m"), "renewal request mismatch")
        if "receipt" not in entry:
            entry["receipt"] = client.scaler("status", request_id=cmd["request_id"])
            require(_confirmed(cmd, entry["receipt"]), "unknown renewal")
            rollout.write_record(path, journal)
        require(_confirmed(cmd, entry["receipt"]), "incomplete renewal")
        revision = entry["receipt"]["revision"]
    return revision


def _pause_fresh(client, revision):
    pool = client.scaler("status")
    require(pool["pause_state"] == "paused" and pool["release_id"] == client.release_id
            and pool["revision"] == revision, "foreign release pause")
    return pool["renewal_expired"] is False and pool["renew_until_ms"] > int(time.time() * 1000) + 300_000


def _deliver(req, facts, work, client, journal, path, recovering):
    from release import candidate_delivery
    if "delivered" in journal:
        return "VERIFIED", journal["delivered"]
    deadline = time.monotonic() + 300
    while True:
        status, proof = candidate_delivery.submit(req, facts, work, client, recovering=recovering)
        if status != "ACCEPTED" or time.monotonic() >= deadline:
            break
        time.sleep(3)
        recovering = True
    if status != "VERIFIED":
        return status, proof
    live = _snapshot(req, client)
    require(live["executable"] and live["delegated"] and live["revision"] == proof["revision"]
            and live["revision"] == facts["revision"] + 1 and live["config_version"] == facts["config_version"]
            and live["retiring"] == facts["retiring"] and live["retained"] == facts["create_count"]
            and all(live["members"][rid] == row for rid, row in facts["members"].items()),
            "changed replacement cohort")
    planned = {state.identifier(row["plan_id"]) for row in proof["plans"]}
    actual = {row["plan_id"] for row in live["members"].values() if row["kind"] == "new"}
    require(planned == actual and len(actual) == live["retained"], "unrelated replacement capacity")
    journal["delivered"] = live
    rollout.write_record(path, journal)
    return "VERIFIED", live


def _wait(req, facts, work, client, command):
    deadline = time.monotonic() + 45
    while True:
        receipt = client.scaler("status", request_id=command["request_id"])
        if _confirmed(command, receipt):
            return receipt
        if command["action"] == "release-drain" and receipt.get("phase") == "deleting":
            from release import candidate_delivery
            candidate_delivery.poll_delete(req, facts, work, client, command)
        remaining = deadline - time.monotonic()
        if remaining <= 0:
            return None
        time.sleep(min(2, remaining))


def execute(req, facts, work, client, recovering=False):
    """Run only through engine.apply. A lost reply is reconciled by the original operation UUID."""
    stage = "replacement"
    completed = []
    try:
        require(facts["executable"] is True and client.release_id == req["release_id"]
                and work.name == client.release_id and isolation.managed(), "unbound replacement")
        path = work / "replacement.json"
        identity = plan.digest(dict(request=req, facts=facts))
        if not recovering:
            state.publish(path, dict(identity=identity, commands=[]))
        journal = state.read(path)
        require(journal["identity"] == identity, "replacement plan changed")
        if facts.get("delegated"):
            stage = "candidate-delivery"
            status, evidence = _deliver(req, facts, work, client, journal, path, recovering)
            if status != "VERIFIED":
                return status, evidence
            facts = evidence
        commands = journal["commands"]
        revision = facts["revision"]
        for index, (stage, args) in enumerate(_steps(req, facts)):
            if stage in ("set-stable", "resume"):
                previous_revision = revision
                revision = _renew(client, journal, path, stage, revision)
                if index == len(commands) and not _pause_fresh(client, revision):
                    command = dict(action="renew", request_id=str(uuid.uuid4()), release_id=client.release_id,
                                   reason="Native Runner replacement", expected_revision=revision, ttl="15m")
                    journal["renewals"][stage].append(dict(command=command))
                    rollout.write_record(path, journal)
                    client.scaler(**command)
                    revision = _renew(client, journal, path, stage, previous_revision)
                    require(_pause_fresh(client, revision), "renewal did not take effect")
            fields = dict(action=stage, release_id=client.release_id, expected_revision=revision,
                          reason="Native Runner replacement", **args)
            if index == len(commands):
                _check_state(req, facts, client, completed, revision)
                command = dict(fields, request_id=str(uuid.uuid4()))
                commands.append(dict(command=command))
                rollout.write_record(path, journal)
                client.scaler(**command)
            entry = commands[index]
            command = entry["command"]
            require(command == dict(fields, request_id=state.identifier(command["request_id"])),
                    "persisted command changed")
            if "receipt" not in entry:
                receipt = _wait(req, facts, work, client, command)
                if receipt is None:
                    return "ACCEPTED", dict(stage=stage, completed=completed, resume_required=True)
                entry["receipt"] = receipt
                rollout.write_record(path, journal)
            require(_confirmed(command, entry["receipt"]), "incomplete saved receipt")
            revision = entry["receipt"]["revision"]
            completed.append(stage)
        stage = "final_readback"
        require(len(commands) == len(completed), "unexpected commands")
        _check_state(req, facts, client, completed, revision)
        return "VERIFIED", dict(stage=stage, completed=completed, retired=len(facts["retiring"]),
                                ready=facts["retained"], stable=rollout.pair(req))
    except Exception:
        return "UNKNOWN", dict(stage=stage, completed=completed, reason="RECONCILE_ORIGINAL_REPLACEMENT")
