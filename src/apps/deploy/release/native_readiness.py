"""Read-only Native Runner observations. Never grant rollout or retirement authority."""
import json
import os
import re
import runpy
import tempfile
import time
from urllib.error import HTTPError

from infra import inspection
from jobs import components, regions, runner_ops
from release import candidate, discovery, native_image, rollout


# One hash slot per Runner. Independent reads can straddle a heartbeat and
# combine the new snapshot with the old ledger. This script has no writes.
SAMPLE = """return {redis.call('HGETALL',KEYS[1]),redis.call('HGETALL',KEYS[2]),
                    redis.call('HGETALL',KEYS[3])}"""


def _scope(client):
    if client.env != "ultra" or not client.project or client.project != candidate.ULTRA_PROJECT:
        raise ValueError("wrong scope")
    gke = components.scope(client.env, {"gke": inspection.stack(client, "gke")})
    if gke["region"] != client.region or gke["envoy"] != "redis://envoy.ultra.internal:6379":
        raise ValueError("unexpected stack")
    cluster = components.Cluster(gke)
    config = cluster.get("ConfigMap", regions.config_name(client.env))
    doc = json.loads(config["data"]["pool.json"], object_pairs_hook=candidate.distinct)
    regions.validate_scope(doc)
    cloud = doc["gcp"]
    [region] = doc["pool"]["regions"]
    if (cloud["environment"] != client.env or cloud["region"] != client.region
            or region["region_id"] != client.region or cloud["endpoints"]["envoy"] != gke["envoy"]
            or cloud["bucket"] != os.environ["CP_RELEASE_BUCKET"] or cloud["bucket"].startswith("ultra-mock-")):
        raise ValueError("foreign live configuration")
    return cluster, cloud, region


def _native(manifest, cloud):
    runner = manifest["runner_next"]
    if (candidate.check_channel(manifest, "ultra", cloud["bucket"]) or runner["pool"] != "next"
            or runner["template_version"] != cloud["template_version"] or "native_sha256" not in runner):
        raise ValueError("not a native candidate for this pool")
    candidate.match("sha256:" + candidate.HASH, runner["binary_digest"])
    candidate.match(candidate.HASH, runner["package_sha256"])
    return runner


def _transition(stable, target):
    try:
        rollout.check_native_pair(stable, target)
    except discovery.Blocked:
        return "replace-host"
    if stable["package_sha256"] == target["package_sha256"]:
        if stable["binary_digest"] != target["binary_digest"]:
            raise ValueError("conflicting package digest")
        return "same-package"
    return "compatible"


def _directory(cluster, region):
    ids = cluster.redis("SMEMBERS", f"bl:v1:ultra:region:{region}:runners")
    if not isinstance(ids, list) or not all(discovery.valid_process(r) for r in ids) or len(set(ids)) != len(ids):
        raise ValueError("invalid registration directory")
    return sorted(ids)


def _sample(cluster, rid):
    keys = [f"bl:v1:ultra:runner:{{{rid}}}:{kind}" for kind in ("reg", "snapshot", "ledger")]
    records = cluster.redis("EVAL", SAMPLE, "3", *keys)
    return [candidate.distinct(list(zip(fields[::2], fields[1::2], strict=True))) for fields in records]


def _number(record, key, minimum=0):
    return regions.integer(int(candidate.match(r"0|[1-9][0-9]{0,15}", record[key])), minimum)


def _resources(record, prefix, *, compute=False):
    units = ("cpu_milli", "mem_mib") if compute else ("cpu_milli", "mem_mib", "disk_bytes")
    return {unit: _number(record, prefix + "_" + unit) for unit in units}


def _observe(records, rid, derive_id, cloud, region, stable, now):
    reg, snap, ledger = records
    reasons = []
    vm = candidate.match("[1-9][0-9]{0,19}", reg["vm_instance_id"])
    process = reg["runner_process_id"]
    wire = json.loads(reg["supported_wire_formats"])
    if (int(vm) >= 2**64 or not discovery.valid_process(process)
            or reg["project_id"] != cloud["project"] or reg["zone"] not in region["zones"]
            or not re.fullmatch(re.escape(cloud["region"]) + "-[a-z]", reg["zone"])
            or derive_id("ultra", cloud["project"], reg["zone"], vm) != rid
            or not reg["data_disk_ref"] or not reg["disk_identity"]
            or reg["rpc_version"] != "dispatch-v1" or not isinstance(wire, list) or "prost-v1" not in wire
            or any(r["runner_id"] != rid or r["region_id"] != cloud["region"]
                   or r["runner_process_id"] != process for r in records)):
        raise ValueError("registration mismatch")
    _number(reg, "boot_seq", 1)
    _number(ledger, "revision", 1)
    actual = candidate.match("sha256:" + candidate.HASH, reg["binary_digest"])
    if actual != stable["binary_digest"] or reg["image_digest"] != stable["image_digest"]:
        reasons.append("RUNNING_VERSION_MISMATCH")
    if (_number(reg, "stream_epoch", 1) != _number(snap, "stream_epoch", 1)
            or any(_number(snap, k, 1) != _number(ledger, k, 1) for k in ("ledger_epoch", "stream_epoch"))
            or _number(ledger, "policy_version", 1) != region["policy_version"]):
        reasons.append("EPOCH_OR_POLICY_MISMATCH")
    at, until = _number(snap, "snapshot_at_ms"), _number(snap, "snapshot_valid_until_ms")
    route = _number(reg, "route_until_ms")
    if now >= route:
        reasons.append("API_ROUTE_EXPIRED")
    if not at <= now < until <= at + 60_000:
        reasons.append("SAMPLE_STALE")
    if (not at <= now < until <= at + 60_000 or route != until
            or reg["last_heartbeat"] != snap["heartbeat_seq"]
            or any(snap["heartbeat_" + k] != snap["snapshot_" + k] for k in ("seq", "at_ms", "valid_until_ms"))
            or _number(snap, "snapshot_seq", 1) != _number(ledger, "applied_snapshot_seq", 1)):
        reasons.append("STALE_OR_UNAPPLIED_SAMPLE")
    if reg["draining"] == "1":
        reasons.append("STOPPED_BY_PLAN" if reg.get("drain_plan_id", "").strip() else "STOP_OWNER_UNKNOWN")
    if (_number(reg, "control_rev", 1) != _number(snap, "applied_control_rev", 1)
            or reg["draining"] != "0" or reg["retiring"] != "0" or snap["retiring"] != "0"
            or snap["retired"] != "0" or snap["health"] != "ready" or snap.get("draining_reason")
            or snap["accepting_create"] != "1" or snap["accepting_start"] != "1"):
        reasons.append("ADMISSION_NOT_CONFIRMED")
    physical = _resources(snap, "physical")
    if not all(physical.values()) or physical != _resources(reg, "physical"):
        reasons.append("PHYSICAL_CAPACITY_MISMATCH")
    if len({_number(snap, k) for k in ("event_seq", "acked_seq", "sampled_through")}
           | {_number(ledger, k) for k in ("applied_through", "sampled_through")}) != 1:
        reasons.append("EVENTS_NOT_RECONCILED")
    allocated, accounted = _resources(snap, "allocated"), _resources(ledger, "allocated")
    held, estimated = _resources(ledger, "held"), _resources(ledger, "held_estimate")
    uncovered = _resources(ledger, "uncovered", compute=True)
    if any(allocated.values()) or any(accounted.values()):
        reasons.append("ALLOCATED")
    if any(held.values()) or any(estimated.values()) or _number(ledger, "holds"):
        reasons.append("HELD")
    if (any(allocated[k] != accounted[k] or estimated[k] != held[k] + uncovered[k] for k in uncovered)
            or estimated["disk_bytes"]):
        reasons.append("LEDGER_MISMATCH")
    if (any(_resources(snap, "pending_start").values()) or _number(snap, "pending_write_bytes")
            or _number(snap, "pending_exec_events") or _number(ledger, "uncovered_count") or any(uncovered.values())
            or ("orphan_candidates" in snap and _number(snap, "orphan_candidates"))):
        reasons.append("PENDING")
    # Static reservation and host OS usage are expected even on an idle VM.
    return dict(binary_digest=actual, route_valid=route > now,
                heartbeat_valid=_number(snap, "heartbeat_at_ms") <= now < _number(snap, "heartbeat_valid_until_ms"),
                reserved=_resources(snap, "reserved", compute=True),
                host_overhead=_resources(snap, "host_overhead", compute=True),
                usage=_resources(snap, "usage"), reasons=reasons), until


def _inventory(client, registrations, stable):
    try:
        live = client.discover()
    except HTTPError as error:
        error.close()
        return "ACCESS_DENIED" if error.code in (401, 403) else "UNAVAILABLE"
    except discovery.Blocked:
        return "MISMATCH"
    except (OSError, ValueError, RuntimeError, KeyError):
        return "UNAVAILABLE"
    if live.keys() != registrations.keys():
        return "MISMATCH"
    for vm, reg in registrations.items():
        host = live[vm]
        if (host["id"] != vm or host["project"] != client.project or host["zone"] != reg["zone"]
                or host["channel"] != "release" or host["status"] != "RUNNING"
                or host["native_sha256"] != stable["native_sha256"]
                or host["disks"][1].rsplit("/", 1)[-1] != reg["data_disk_ref"]):
            return "MISMATCH"
    return "VERIFIED"


def inspect(client, target=None, *, now_ms=None):
    """Inspect a verified candidate against the stable pool. No raw identifiers leave this call."""
    reasons, hosts = [], []
    result = dict(status="UNKNOWN", reasons=reasons, hosts=hosts, transition="unknown",
                  stable_binary_digest=None, target_binary_digest=None, vm_inventory="NOT_CHECKED",
                  retirement_authorized=False, automatic_release_allowed=False)
    stage = "SCOPE_UNVERIFIED"
    try:
        cluster, cloud, region = _scope(client)
        stage = "POOL_UNVERIFIED"
        pool = runner_ops.pool(client)
        if pool["pause_state"] != "active" or pool["release_id"] is not None:
            reasons.append("POOL_PAUSED")
        if pool["unresolved"] is not False or pool.get("inflight", 0) != 0:
            reasons.append("POOL_INFLIGHT")
        if (pool["verified"] is not True or pool.get("config_version") != cloud["config_version"]
                or any(type(pool.get(k)) is not int for k in ("config_version", "instances", "ready", "inflight"))):
            reasons.append("POOL_UNVERIFIED")
        stage = "STABLE_UNVERIFIED"
        with tempfile.TemporaryDirectory() as folder:
            _, manifest = candidate.download(pool["stable_candidate_tag"], pool["stable_manifest_sha256"],
                                             folder, environment="ultra", bucket=cloud["bucket"])
        stable = _native(manifest, cloud)
        result.update(stable_binary_digest=stable["binary_digest"],
                      stable_source=stable.get("program_source", "embedded"), transition="stable-only")
        if target is not None:
            stage = "TARGET_UNVERIFIED"
            new = _native(target, cloud)
            result.update(target_binary_digest=new["binary_digest"], target_source=new.get("program_source", "embedded"),
                          transition=_transition(stable, new))
            if result["transition"] == "replace-host":
                reasons.append("HOST_REPLACEMENT_REQUIRED")
        stage = "DIRECTORY_UNVERIFIED"
        ids = _directory(cluster, client.region)
        if not ids or pool.get("instances") != len(ids) or pool.get("ready") != len(ids):
            reasons.append("POOL_COUNT_MISMATCH" if ids else "NO_REGISTERED_HOSTS")
        registrations, expiries = {}, []
        derive_id = runpy.run_path(str(native_image.SOURCE / "native_boot.py"))["runner_id"]
        for rid in ids:
            stage = "RUNNER_RECORDS_UNVERIFIED"
            records = _sample(cluster, rid)
            now = int(time.time() * 1000) if now_ms is None else now_ms
            host, until = _observe(records, rid, derive_id, cloud, region, stable, now)
            expiries.append(until)
            reg = records[0]
            if reg["vm_instance_id"] in registrations:
                reasons.append("DUPLICATE_VM")
            registrations[reg["vm_instance_id"]] = reg
            hosts.append(host)
            reasons.extend(reason for reason in host["reasons"] if reason not in reasons)
        stage = "VM_INVENTORY_UNAVAILABLE"
        inventory = result["vm_inventory"] = _inventory(client, registrations, stable)
        if inventory != "VERIFIED":
            reasons.append("VM_INVENTORY_" + inventory)
        stage = "RECHECK_FAILED"
        if ids != _directory(cluster, client.region) or runner_ops.pool(client) != pool:
            reasons.append("POOL_CHANGED")
        finished = int(time.time() * 1000) if now_ms is None else now_ms
        if expiries and finished >= min(expiries):
            reasons.append("SAMPLE_EXPIRED")
        if inventory not in ("ACCESS_DENIED", "UNAVAILABLE") or len(reasons) > 1:
            result["status"] = "BLOCKED" if reasons else "VERIFIED"
    except Exception:
        # Adapter errors can contain cloud URLs, IDs, bearer headers or raw records.
        reasons.append(stage)
    return result
