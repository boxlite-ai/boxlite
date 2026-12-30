"""Runner controls use the Autoscaler and release API, never direct VM writes."""
import tempfile
import time

from release import candidate
from release.discovery import check_version

OPTIONS = {
    "reserve": {"count", "ttl"}, "scale": {"count", "ttl"}, "auto": set(),
    "pause-scale-in": {"ttl"}, "suspend-scale-in": {"ttl"}, "resume-scale-in": set(),
    "drain": {"runner"}, "isolate": {"runner"}, "recover": {"runner"},
}
ADMISSION = {"isolate", "recover"}


def pool(client):
    s = client.scaler("status")
    if (s["env"] != client.env or s["region"] != client.region
            or s["pool_id"] != f"{client.env}-{client.region}-next"
            or type(s["revision"]) is not int or s["revision"] < 0):
        raise ValueError("wrong pool or control revision")
    keys = ("env", "region", "pool_id", "revision", "config_version", "pause_state", "release_id",
            "scale_in_suspended", "suspend_until_ms", "unresolved", "verified", "mode",
            "stable_candidate_tag", "stable_manifest_sha256", "instances", "ready", "inflight",
            "compatible_inflight", "native_replacement", "min_instances", "max_instances", "floor", "takeover")
    return {k: s[k] for k in keys if k in s}


def _target(s, action, count):
    low, high = s["min_instances"], s["max_instances"]
    if (any(type(n) is not int or not 0 <= n < 2**32 for n in
            (count, low, high, s["ready"], s["instances"], s["inflight"]))
            or low > high or s["ready"] > s["instances"] or s["mode"] not in ("auto", "scale_out")
            or not s.get("stable_candidate_tag") or not s.get("stable_manifest_sha256")):
        raise ValueError("invalid count or inactive capacity policy")
    if action == "reserve" and s["takeover"] is not None:
        raise ValueError("release the existing takeover before reserving a floor")
    target = min(high, max(count, low))
    may_delete = action == "scale" and target < s["instances"]
    if may_delete and (s["mode"] != "auto" or s["scale_in_suspended"]):
        raise ValueError("scale-in is disabled")
    # Aggregate inflight also includes disk growth and drains. Do not give
    # these plans credit as new compatible hosts.
    pending = s.get("compatible_inflight", 0 if s["inflight"] == 0 else None)
    if pending is not None and (type(pending) is not int or not 0 <= pending <= s["inflight"]):
        raise ValueError("invalid compatible capacity")
    return dict(requested=count, target=target,
                limited_by=("minInstances" if count < low else "maxInstances" if count > high else None),
                additional=None if pending is None else max(0, target - s["ready"] - pending),
                compatible_inflight=pending, may_delete_vm=may_delete,
                authority="floor" if action == "reserve" else "takeover")


def _host(client, runner, stopped, digest):
    registrations = client.registry()
    ids = [i for i, records in registrations.items() if records[0]["runner_id"] == runner]
    if len(ids) != 1:
        raise ValueError("expected one registered runner")
    key = ids[0]
    machine = client.discover()[key]
    if machine["id"] != key or machine["project"] != client.project:
        raise ValueError("runner machine identity mismatch")
    plan = client.api("inventory")["instances"][key]
    record = check_version(machine, registrations[key], plan, int(time.time()*1000),
                           digest=digest, stopped=stopped)
    hosts = {key: record}
    reply = client.api("probe", hosts=hosts, stopped=stopped)
    if (reply["hosts"] != hosts or reply["reconciled"] is not True
            or reply["operations_settled"] is not True or reply["other_stops_cleared"] is not True
            or reply["release_owns_stop"] is not stopped or reply["accepting"] is not (not stopped)):
        raise ValueError("unverified stop, pending attempts, or unknown admission state")
    return dict(host=record, disks=machine["disk_ids"], plan=machine["plan"])


def preview(request, client):
    action, opts = request["action"], request["options"]
    if set(opts) - OPTIONS[action]:
        raise ValueError("unexpected Runner option")
    if action == "pause-scale-in":
        action = "suspend-scale-in"
    s = pool(client)
    if s["pause_state"] != "active" or s["release_id"] is not None:
        raise ValueError("operation blocked by release pause")
    if action in {"reserve", "scale", "drain"} and s["verified"] is not True:
        raise ValueError("unverified pool inventory")
    if "ttl" in opts or action == "suspend-scale-in":
        ttl = candidate.match(r"[1-9][0-9]{0,15}[smh]", opts.get("ttl"))
        if int(ttl[:-1]) * {"s": 1, "m": 60, "h": 3600}[ttl[-1]] > (2**63 - 1) // 1000:
            raise ValueError("TTL exceeds supported duration")
    facts = dict(action=action, pool=s)
    if action in {"reserve", "scale"}:
        facts.update(_target(s, action, opts.get("count")))
    elif action in ADMISSION or action == "drain":
        runner = candidate.match(r"[a-zA-Z0-9_.-]{1,128}", opts.get("runner"))
        if action == "drain" and (s["mode"] != "auto" or s["unresolved"]
                                   or s["ready"] <= max(s["min_instances"], s["floor"] or 0)):
            raise ValueError("insufficient healthy capacity to drain")
        with tempfile.TemporaryDirectory() as tmp:
            _, manifest = candidate.download(s["stable_candidate_tag"], s["stable_manifest_sha256"],
                                             tmp, environment=client.env)
        facts.update(_host(client, runner, action == "recover", manifest["runner_next"]["binary_digest"]))
        facts["may_delete_vm"] = action == "drain"
    return facts


def execute(request, client, facts):
    if facts != preview(request, client):
        raise ValueError("runner or pool changed since approval")
    action = facts["action"]
    rid = request["request_id"]
    if action in ADMISSION:
        host = facts["host"]
        key = host["vm_instance_id"]
        stop = action == "isolate"
        result = client.api("stop" if stop else "resume", request_id=rid, hosts={key: host})
        if (result["request_id"] != rid or result["other_stops_cleared"] is not True
                or result["reservations_closed"] is not stop
                or result["control_revs"][key] != int(host["control_rev"]) + 1):
            raise RuntimeError("unconfirmed stop or resume revision")
    else:
        client.scaler(action, request_id=rid, expected_revision=facts["pool"]["revision"],
                      reason=request.get("reason", ""), release_id=client.release_id, **request["options"])
    return reconcile(request, client, facts)


def _admission(client, facts):
    old = facts["host"]
    observed = _host(client, old["runner_id"], facts["action"] == "isolate", old["binary_digest"])
    expected = dict(old, control_rev=str(int(old["control_rev"]) + 1))
    if (observed["host"] != expected or observed["disks"] != facts["disks"]
            or observed["plan"] != facts["plan"]):
        return {"status": "UNKNOWN"}
    return dict(status="VERIFIED", **observed)


def reconcile(request, client, facts):
    action = facts["action"]
    if action in ADMISSION:
        return _admission(client, facts)
    rid = request["request_id"]
    result = client.scaler("status", request_id=rid)
    if (result.get("request_id") != rid or result.get("action") != action
            or result.get("release_id") != client.release_id
            or result.get("revision") != facts["pool"]["revision"] + 1):
        return {"status": "UNKNOWN"}
    if action == "drain" and result["status"] == "failed" and result.get("phase") in {"cancelled", "failed"}:
        return dict(status="FAILED", receipt=result)
    if result["status"] == "in_progress":
        return dict(status="ACCEPTED", receipt=result)
    if result["status"] != "completed":
        return {"status": "UNKNOWN"}
    after = pool(client)
    proof = dict(receipt=result, pool=after)
    if after["revision"] < result["revision"]:
        return dict(status="UNKNOWN", **proof)
    if action in {"reserve", "scale"}:
        goal = facts["target"]
        if (result.get("target") != goal or result.get("requested") != facts["requested"]
                or after[facts["authority"]] != goal or after["verified"] is not True):
            return dict(status="UNKNOWN", **proof)
        if (after["ready"] < goal or (action == "scale" and
                (after["instances"] != goal or after["inflight"] or after["unresolved"]))):
            return dict(status="ACCEPTED", **proof)
    elif action == "drain" and result.get("phase") != "deleted":
        return dict(status="UNKNOWN", **proof)
    elif action == "auto" and after["takeover"] is not None:
        return dict(status="UNKNOWN", **proof)
    elif action in {"suspend-scale-in", "resume-scale-in"}:
        suspend = action == "suspend-scale-in"
        if (after["scale_in_suspended"] is not suspend
                or (suspend and (after["suspend_until_ms"] or 0) <= int(time.time()*1000))
                or (not suspend and after["suspend_until_ms"] is not None)):
            return dict(status="UNKNOWN", **proof)
    return dict(status="VERIFIED", **proof)
