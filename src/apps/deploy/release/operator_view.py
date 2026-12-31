"""Read-only operator diagnostics and exact-request lookup on the management host."""
import subprocess
import tempfile
import uuid
from pathlib import Path

from infra import isolation
from jobs import k8s_ops, runner_ops
from kubernetes import workload_tuning
from release import candidate, engine, lifecycle, plan, state


def receipt(ctx, request_id):
    """Read the recorded result only. Never acquire a write lease or reconcile."""
    rid = state.identifier(request_id)
    path = ctx.directory / f"intent-{rid}.json"
    claimed = not path.exists()
    if claimed:
        path = engine.claim_path(ctx, rid)
        if not path.exists():
            return dict(status="UNKNOWN", request_id=rid, intent=False)
    intent = state.read(path)
    req = intent["request"]
    pid = state.identifier(intent["plan_id"])
    document = state.read(ctx.path(pid))
    if (req["request_id"] != rid or req["environment"] != "ultra" or req != document["request"]
            or document["scope"] != ctx.scope(req) or document["plan_id"] != pid
            or plan.digest(document) != intent["digest"]):
        raise ValueError("unconfirmed intent")
    _, _, path = engine._paths(ctx, req)
    keys = ("status", "elapsed_us", "lock_us", "recheck_us", "finished", "operator_uid")
    result = dict(status="UNKNOWN", intent=True, request_id=rid, release_id=req["release_id"],
                  component=req["component"], action=req["action"], tag=req["tag"], plan_id=pid,
                  digest=intent["digest"], planned_by_uid=document["created_by"]["operator_uid"])
    active = ctx.directory / "active.json"
    owner = state.read(active) if active.exists() else None
    owns = owner is not None and owner == engine._owner(req, intent["digest"])
    if claimed:
        if not owns or path.exists() or intent["operator_uid"] != ctx.operator_uid:
            return dict(status="UNKNOWN", request_id=rid, intent=False)
        result.update(intent=False, claim=True, reconcile=True)
    if path.exists():
        saved = state.read(path)
        if any(saved[k] != result[k] for k in ("digest", "plan_id", "request_id", "release_id")):
            raise ValueError("unconfirmed receipt")
        result.update({k: saved[k] for k in keys if k in saved})
        if owns and saved["status"] in ("VERIFIED", "FAILED"):
            result.update(status="ACCEPTED", reconcile=True, terminal=saved["status"])
    return result


def options(component, current, deployment, index):
    opts = {}
    if component in ("api", "envoy"):
        if current["hpa"]:
            if component != "api" or not current["hpa"]["active"]:
                raise ValueError("unconfirmed scaling policy")
            opts["hpa"] = {k: current["hpa"][k] for k in ("min", "max")}
        else:
            opts["replicas"] = current["replicas"]
    if component == "api":
        settings = workload_tuning.observed(deployment["spec"]["template"]["spec"]["containers"][index])
        if settings:
            opts["api_runtime"] = settings
    if component == "autoscaler":
        env = deployment["spec"]["template"]["spec"]["containers"][index].get("env", [])
        delivery = [r.get("value") for r in env if r["name"] == "CP_ULTRA_NATIVE_DELIVERY"]
        if delivery:
            if delivery != ["mac"]:
                raise ValueError("unknown delivery setting")
            opts["native_delivery"] = "mac"
    limits = current["resources"].get("requests", {})
    for key in ("cpu", "memory"):
        if key in limits:
            opts[key] = limits[key]
    return opts


def images(client, pool, tag, digest):
    from release import native_images
    with tempfile.TemporaryDirectory() as tmp:
        _, stable = candidate.download(pool["stable_candidate_tag"], pool["stable_manifest_sha256"],
                                       Path(tmp) / "old", environment="ultra")
        old = stable["runner_next"]
        if tag is None:
            return native_images.check(client, old), None
        _, target = candidate.download(tag, digest, Path(tmp) / "new", environment="ultra")
        return native_images.check(client, target["runner_next"], old), target


def snapshot(ctx, args):
    if not isolation.managed():
        raise ValueError("expected a dedicated management identity")
    ctx.check_mount()
    if args.request_id:
        return receipt(ctx, args.request_id)
    if (args.target_tag is None) != (args.target_sha256 is None):
        raise ValueError("both target pins required")
    client = engine.new_client(ctx, str(uuid.uuid4()))
    record = lifecycle.current(ctx)
    recovery = getattr(args, "controller_recovery", False)
    if recovery and (args.component != "autoscaler" or args.target_tag or args.doctor):
        raise ValueError("only Autoscaler recovery supports a detached inspection")
    pool = {} if recovery else runner_ops.pool(client)
    active = ctx.directory / "active.json"
    owner = state.read(active) if active.exists() else None
    result = dict(status="VERIFIED", generation=record["id"], management=ctx.tool["package"],
                  tool=ctx.tool["sha256"], uid=ctx.operator_uid, observed=pool,
                  busy=owner is not None, components={}, reasons=[])
    reasons = result["reasons"]
    if owner:
        result["owner"] = {k: owner[k] for k in ("component", "release_id", "request_id")}
        reasons.append("ENVIRONMENT_BUSY")
    if recovery:
        lifecycle.authorize(ctx, "autoscaler")
        return dict(result, status="BLOCKED" if reasons else "VERIFIED", recovery=True)
    if (pool.get("verified") is not True or pool.get("unresolved") is not False
            or pool.get("pause_state") != "active" or pool.get("release_id") is not None
            or not pool.get("stable_candidate_tag") or not pool.get("stable_manifest_sha256")):
        reasons.append("POOL_NOT_VERIFIED")
    if args.doctor or args.component:
        try:
            lifecycle.authorize(ctx, args.component or "api")
        except (ValueError, OSError, RuntimeError, LookupError, subprocess.SubprocessError):
            reasons.append("RELEASE_IAM_UNCONFIRMED")
    components = [args.component] if args.component else sorted(candidate.CONFIG)
    for name in components:
        if name not in candidate.CONFIG:
            continue
        try:
            current, dep, index, _ = k8s_ops._read(k8s_ops._cluster(client), name)
            result["components"][name] = dict(image_digest=current["image"].rsplit("@", 1)[-1],
                                               ready=current["ready"], uid=current["uid"],
                                               replicas=current["replicas"],
                                               options=options(name, current, dep, index))
            if not current["ready"]:
                reasons.append(name + "_NOT_READY")
        except (ValueError, OSError, RuntimeError, LookupError, subprocess.SubprocessError):
            reasons.append(name + "_UNCONFIRMED")
    if args.doctor and (args.component in (None, "runner") or args.target_tag):
        from release import native_readiness
        target = None
        try:
            check, target = images(client, pool, args.target_tag, args.target_sha256)
            result["images"] = check
            if check["status"] != "VERIFIED":
                reasons.extend(check["reasons"] or ["IMAGE_READ_UNCONFIRMED"])
        except (ValueError, OSError, RuntimeError, LookupError, subprocess.SubprocessError):
            reasons.append("IMAGE_READ_UNCONFIRMED")
        result["runner"] = native_readiness.inspect(client, target)
        if result["runner"]["status"] != "VERIFIED":
            issues = result["runner"]["reasons"] or ["RUNNER_UNCONFIRMED"]
            if (pool.get("native_replacement") is True and args.component == "runner"
                    and not args.target_tag and set(issues) == {"ALLOCATED"}):
                result["drain_required"] = True
            else:
                reasons.extend(issues)
    if reasons:
        result["status"] = "BLOCKED"
    return result
