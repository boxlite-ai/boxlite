"""Single writer for the trusted management host and private Actions runners."""
import json
import math
from urllib.error import HTTPError
import os
import subprocess
import time
import uuid

from infra import isolation, rehearsal, run as infra
from jobs import runner_ops
from release import candidate, dispatch, plan, region_transfer, smoke, state, targets
from release.rollout import write_record
from release.runner_clients import Clients


def certificates(env, verb, directory, *, pin=None, offline=None, passphrase_file=None, ctx=None):
    """Offline PKI or an authenticated deployment. No CLI state or secret values in the result."""
    from certificates import command, material
    if env != "ultra" or verb not in {"init", "status", "verify", "install"}:
        raise ValueError("invalid certificate scope")
    if verb == "init":
        if ctx is not None or offline is None or passphrase_file is None or os.getenv("GITHUB_ACTIONS"):
            raise ValueError("initialize roots offline")
        return material.initialize(directory, offline, passphrase_file)
    if ctx is None:
        if verb == "install":
            raise ValueError("managed ultra required")
        return dict(material.inspect(directory, pin), scope="offline", live_https=False)
    return command.deploy(ctx, verb, directory, pin)


def legacy(request):
    """Keep the previous request/receipt format for environments not yet migrated."""
    state.validate(request)
    env = request["environment"]
    if env != os.environ["CP_ENVIRONMENT"]:
        raise ValueError("deployment identity does not match environment")
    project = candidate.match("[a-z0-9-]+", os.environ["CP_GCP_PROJECT"])
    region = candidate.match("[a-z0-9-]+", os.environ["CP_REGION"])
    if env == "ultra":
        raise ValueError("ultra requires cpctrl")
    client = Clients(env, project, region, request["release_id"])

    def status():
        value = client.scaler("status")
        if value["region"] != region:
            raise RuntimeError("wrong scaler region")
        return value

    with state.transaction(os.environ["CP_STATE_ROOT"], request, status,
                           initializing=request["options"].get("bootstrap") is True) as work:
        receipt = work / (request["request_id"] + ".json")
        if receipt.exists():
            result = json.loads(receipt.read_bytes())
            if result["request"] != request:
                raise RuntimeError("different request with the same ID")
        else:
            try:
                output = dispatch.perform(request, work, client)
            except RuntimeError as exc:
                if request["component"] in state.INFRA:
                    try:
                        failure = json.loads(str(exc))
                    except ValueError:
                        raise exc
                    write_record(work / (request["request_id"] + ".failure.json"), failure)
                raise
            result = dict(request=request, run=os.getenv("GITHUB_RUN_ID"), result=output)
            write_record(receipt, result)
    output = {"preview": result["result"]} if request["action"] == "preview" else {"receipt": str(receipt)}
    return dict(status="verified", request_id=request["request_id"], release_id=request["release_id"], **output)


def new_client(ctx, release_id):
    if ctx.audit()["entry"] == "local-ultra":
        from cpctrl.workstation import ReadOnly
        return ReadOnly()
    client = Clients("ultra", candidate.ULTRA_PROJECT, ctx.region, release_id)
    # Infrastructure preflight is also used before a generation is attached.
    if isolation.managed() and os.getenv("CP_LOCAL_RUN"):
        from release import lifecycle
        client.release_scope = ctx.directory, state.identifier(lifecycle.current(ctx)["id"])
    return client


def preflight(ctx):
    """Read GCP prerequisites independently of any running API or Autoscaler."""
    from release.runner_clients import request
    client = new_client(ctx, str(uuid.uuid4()))
    root = f"projects/{client.project}"
    region = f"regions/{client.region}"
    compute = f"https://compute.googleapis.com/compute/v1/{root}"
    token = client.token()
    timings, denied = {}, []

    def read(name, url, fields, **kwargs):
        start = time.monotonic_ns()
        try:
            data = request(url, token, missing=True, fields=fields, **kwargs)
        except HTTPError as error:
            error.close()
            if error.code != 403 or name == "project":
                raise
            denied.append(name)
            data = None
        timings[name] = (time.monotonic_ns() - start) // 1000
        return data

    project = read("project", f"https://cloudresourcemanager.googleapis.com/v1/{root}",
                   "projectId,lifecycleState")
    if not project or project.get("projectId") != client.project or project.get("lifecycleState") != "ACTIVE":
        raise ValueError("unverified project")
    checks = {}
    for name, path in (("network", "global/networks/ultra"), ("subnet", region + "/subnetworks/ultra")):
        item = read(name, f"{compute}/{path}", "name,id,network" if name == "subnet" else "name,id")
        if item is not None and (item["name"] != "ultra" or not item["id"] or
                (name == "subnet" and not item["network"].endswith(f"/{root}/global/networks/ultra"))):
            raise ValueError("foreign network")
        checks[name] = item is not None
    cluster = read("gke", f"https://container.googleapis.com/v1/{root}/locations/{client.region}/clusters/ultra",
                   "name,status,network")
    checks["gke"] = bool(cluster and cluster["status"] == "RUNNING" and cluster["name"] == "ultra"
                         and cluster["network"] in {"ultra", f"{root}/global/networks/ultra"})
    quotas = read("region", f"{compute}/{region}", "name,quotas")
    if not quotas or quotas["name"] != client.region:
        raise ValueError("missing region")
    matches = [row for row in quotas["quotas"] if row["metric"] == "INSTANCES"]
    instances = matches[0] if len(matches) == 1 else {}
    # This is the caller's project-level permission probe. Resource conditions
    # and Pulumi's impersonated providers still require their own checks.
    permissions = sorted(f"compute.{kind}.{verb}" for kind in (
        "networks", "subnetworks", "instances", "disks") for verb in ("get", "create", "delete"))
    personal = ctx.audit()["entry"] == "mac-iam"
    managed = ctx.audit()["entry"] == "managed-iam"
    if managed:
        # Cloud writes are scoped per stack. The management host does not
        # need the Autoscaler's project-level permission to create VMs.
        permissions = ["compute.regions.get", "compute.networks.get", "compute.subnetworks.get"]
    if personal and not checks["network"]:
        from release.mac_cloud import PEERING
        permissions.append(PEERING)
    access = read("permissions", f"https://cloudresourcemanager.googleapis.com/v1/{root}:testIamPermissions",
                  "permissions", method="POST", body={"permissions": permissions})
    absent = sorted(set(permissions) - set((access or {}).get("permissions", [])))
    checks["permissions"] = not absent
    checks["quota"] = (type(instances.get("usage")) in (float, int)
                       and type(instances.get("limit")) in (float, int)
                       and math.isfinite(instances["usage"]) and math.isfinite(instances["limit"])
                       and 0 <= instances["usage"] <= instances["limit"] - 4)
    for module in (["nodes", "runner"] if personal or managed else sorted(infra.DEPENDENCIES)):
        identity = f"ultra-{module}@{client.project}.iam.gserviceaccount.com"
        row = read("provider-" + module, f"https://iam.googleapis.com/v1/{root}/serviceAccounts/{identity}",
                   "email,disabled")
        checks[("workload-" if personal or managed else "provider-") + module] = bool(
            row and row.get("email") == identity and not row.get("disabled"))
    missing = [k for k, ok in checks.items() if not ok]
    return dict(status="BLOCKED" if missing else "VERIFIED", project=client.project, region=client.region,
                environment=client.env, checks=checks, missing=missing, denied=denied, instances=instances if checks["quota"] else None,
                project_permissions=dict(checked=permissions, not_confirmed=absent),
                reason="missing or unready: " + ", ".join(missing) if missing else None, read_us=timings)


def preview(ctx, req):
    targets.validate(req)
    scope = ctx.scope(req)
    client = new_client(ctx, req["release_id"])
    if ctx.audit()["entry"] == "local-ultra":
        from cpctrl.workstation import preview_network
        return preview_network(ctx, client, req)
    if rehearsal.enabled.get() or isolation.managed():
        _ticket(ctx, req)
    before = targets.inspect(req, client, ctx.directory)
    now = int(time.time())
    document = dict(version=1, plan_id=str(uuid.uuid4()), scope=scope, request=req,
                    facts=before, created=now, expires=now + 1800, created_by=ctx.audit())
    ctx.check_mount()
    state.publish(ctx.path(document["plan_id"]), document)
    return dict(status="PLANNED", digest=plan.digest(document), **document)


def _paths(ctx, req):
    work = ctx.directory / req["release_id"]
    if work.is_symlink():
        raise ValueError("invalid release directory")
    rid = req["request_id"]
    return work, ctx.directory / f"intent-{rid}.json", work / f"{rid}.json"


def _ticket(ctx, req, *, reserve=False):
    if isolation.managed():
        from release import lifecycle
        if req["options"].get("bootstrap") or (req["component"], req["action"]) == ("runner", "bind"):
            lifecycle.managed_ticket(ctx, req, reserve=reserve)
        elif not (ctx.directory / lifecycle.current(ctx)["id"] / "initialized").is_file():
            raise ValueError("bind the verified initial release before online changes")
        return
    if not req["options"].get("bootstrap"):
        return
    if rehearsal.enabled.get():
        from release.lifecycle import rehearsal_ticket
        rehearsal_ticket(ctx, req, reserve=reserve)
        return
    if req["action"] == "mock-smoke":
        smoke.authorize(ctx.directory, req, time.time())
        return
    if (req["component"] == "runner" or (ctx.directory / "initialized").exists()
            or not (ctx.directory / "initializing.json").is_file()
            or state.read(ctx.directory / "initializing.json") !=
            dict(environment="ultra", release_id=req["release_id"])):
        raise ValueError("explicit empty environment authorization required")


def _route(req, facts, work, client, recovering):
    component, action = req["component"], req["action"]
    if req["options"].get("controller_recovery"):
        from release import autoscaler_recovery
        return autoscaler_recovery.execute(req, facts, work, client, recovering=recovering)
    if component == "runner" and req["options"].get("replacement"):
        from release import native_replacement
        return native_replacement.execute(req, facts, work, client, recovering=recovering)
    adapter = targets.adapter(component)
    if component in targets.INFRA and dispatch.source() != (req["tag"], req["sha256"]):
        raise ValueError("source mismatch")
    if action in adapter.ACTIONS.get(component, ()):
        perform = adapter.reconcile if recovering else adapter.execute
        evidence = perform(req, client, facts)
        return evidence["status"], evidence
    if recovering:
        if component == "runner":
            if action == "bind":
                current = runner_ops.pool(client)
                same = (current["stable_candidate_tag"], current["stable_manifest_sha256"]) == (
                    req["tag"], req["sha256"])
                return ("VERIFIED" if same else "UNKNOWN"), current
            # Only the existing rollout machine can continue an interrupted batch.
            journal = "mock-smoke.json" if action == "mock-smoke" else "rollout.json"
            if not (work / journal).is_file():
                return "UNKNOWN", {}
        elif component in state.INFRA:
            failure = work / (req["request_id"] + ".failure.json")
            if not failure.exists():
                evidence = infra.reconcile(req, facts)
                return evidence["status"], evidence
        else:
            from jobs import service_recovery
            evidence = service_recovery.reconcile(dict(req, evidence_dir=work), client, facts)
            return evidence["status"], evidence
    if component in state.INFRA:
        req = dict(req, approved_preview=facts)
    try:
        return "VERIFIED", dispatch.perform(req, work, client)
    except RuntimeError as error:
        if component in state.INFRA:
            failure = json.loads(str(error))
            if failure.get("request_id") == req["request_id"] and failure.get("status") == "failed":
                write_record(work / (req["request_id"] + ".failure.json"), plan.sanitize(failure))
        raise


def _owner(req, checksum):
    owner = {**{k: req[k] for k in ("environment", "component", "release_id", "request_id", "action",
                                   "tag", "sha256")}, "digest": checksum}
    if req["component"] == "runner" and req.get("options", {}).get("replacement"):
        owner["replacement"] = True
    return owner


def _reverse(owner, req):
    # A failed Runner rollout may be explicitly reversed under the original ID.
    return (not owner.get("replacement") and req["component"] == "runner" and req["action"] in ("rollback", "abort")
            and owner.get("action") == "deploy"
            and all(owner.get(k) == req[k] for k in ("component", "environment", "release_id", "tag", "sha256"))
            and owner.get("request_id") != req["request_id"])


def claim_path(ctx, request_id):
    return ctx.directory / ("claim-" + state.identifier(request_id) + ".json")


def _cancel_before_dispatch(ctx, doc, checksum, reason, owner, receipt, intent, fence):
    """Only a durable claim without dispatch intent can be cancelled this way."""
    req = doc["request"]
    claim = state.read(claim_path(ctx, req["request_id"]))
    if (claim["request"] != req or claim["digest"] != checksum or claim["plan_id"] != doc["plan_id"]
            or claim["reason"] != reason or claim["operator_uid"] != ctx.operator_uid
            or doc["created_by"]["operator_uid"] != ctx.operator_uid or claim["phase"] != "apply"):
        raise ValueError("unconfirmed pre-dispatch claim")
    ctx.approve(doc, checksum, "resume", reason)
    fence()
    cancelled = dict(claim, cancelled_before_dispatch=True)
    if not intent.exists():
        state.publish(intent, cancelled)
    elif state.read(intent) != cancelled:
        raise ValueError("unexpected dispatch intent")
    result = dict(cancelled, status="FAILED", evidence={"dispatched": False}, finished=int(time.time()))
    del result["request"]
    return _finish(ctx, receipt, result, owner, fence)


def _finish(ctx, receipt, result, owner, fence):
    active = ctx.directory / "active.json"
    ctx.check_mount()
    fence()
    if state.read(active) != owner:
        raise RuntimeError("release ownership lost")
    if rehearsal.enabled.get() and result["status"] == "VERIFIED":
        from release.lifecycle import finish_rehearsal
        req = state.read(ctx.directory / ("intent-" + owner["request_id"] + ".json"))["request"]
        finish_rehearsal(ctx, req)
    if isolation.managed() and result["status"] == "VERIFIED":
        from release.lifecycle import finish_managed
        req = state.read(ctx.directory / ("intent-" + owner["request_id"] + ".json"))["request"]
        finish_managed(ctx, req)
        from release import service_versions
        service_versions.record(ctx, req, result)
    write_record(receipt, result)
    if result["status"] in ("VERIFIED", "FAILED"):
        active.unlink()
        state.sync(ctx.directory)
    return result


def apply(ctx, plan_id, expected, reason, *, resume=False, constraints=None, drill=False):
    """Hold the same lock for drift checks, durable intent, dispatch and readback."""
    if ctx.audit()["entry"] == "local-ultra":
        raise ValueError("read-only local binding")
    started = time.monotonic_ns()
    with state.locked(ctx.directory) as fence:
        acquired = time.monotonic_ns()
        if resume:
            doc, checksum = region_transfer.load(ctx, plan_id, expected, finish=drill)
        else:
            doc, checksum = ctx.load_plan(plan_id, expected)
        req = doc["request"]
        targets.validate(req)
        if req["component"] == "runner" and req["options"].get("replacement"):
            if (not isolation.managed() or doc["facts"]["target"].get("executable") is not True
                    or doc["facts"]["target"].get("reasons") != []):
                raise ValueError("replacement not admitted")
        if any(plan.canonical(req[k]) != plan.canonical(v) for k, v in (constraints or {}).items()):
            raise ValueError("workflow inputs differ from plan")
        work, intent, receipt = _paths(ctx, req)
        active = ctx.directory / "active.json"
        owner = _owner(req, checksum)
        pending = state.read(active) if active.exists() else None
        prior = state.read(intent) if intent.exists() else None
        if prior is not None and (prior.get("digest") != checksum or prior["request"] != req or prior["reason"] != reason):
            raise ValueError("request ID already used with different parameters")
        if receipt.exists():
            saved = state.read(receipt)
            if not prior or saved["digest"] != checksum:
                raise ValueError("receipt identity mismatch")
            if saved["status"] in ("VERIFIED", "FAILED") or not resume:
                if pending == owner and saved["status"] in ("VERIFIED", "FAILED"):
                    if isolation.managed():
                        if (any(saved[k] != prior[k] for k in ("request_id", "release_id", "plan_id"))
                                or saved["plan_id"] != plan_id or saved["operator_uid"] != ctx.operator_uid):
                            raise ValueError("unconfirmed release owner")
                        ctx.approve(doc, checksum, "resume", reason)
                    return _finish(ctx, receipt, saved, owner, fence)
                return saved
        if pending is not None and pending != owner and not _reverse(pending, req):
            raise ValueError("unfinished release owns this environment")
        if isolation.managed() and pending == owner and (
                prior is None or prior.get("cancelled_before_dispatch")):
            if not resume:
                raise ValueError("reconcile the original claim before continuing")
            return _cancel_before_dispatch(ctx, doc, checksum, reason, owner, receipt, intent, fence)
        if (prior is not None) != resume:
            raise ValueError("check the original intent and use explicit resume")
        if resume and pending != owner:
            raise ValueError("missing recovery ownership")
        client = new_client(ctx, req["release_id"])
        _ticket(ctx, req)
        if not resume:
            if plan.digest(targets.inspect(req, client, ctx.directory)) != plan.digest(doc["facts"]):
                raise ValueError("target changed, create a new plan")
        elif not req["options"].get("bootstrap") and not req["options"].get("controller_recovery"):
            state.check_pause(req, runner_ops.pool(client))
        phase = "resume" if resume else "apply"
        claims = ctx.approve(doc, checksum, phase, reason)
        if drill:
            from release import interruption
            trial = interruption.prepare(ctx, doc, client, work, resume, constraints, prior)
        fence()
        work.mkdir(mode=0o700, exist_ok=True)
        event = dict(plan_id=plan_id, digest=checksum, request_id=req["request_id"],
                     release_id=req["release_id"], reason=reason, account=doc["scope"]["account"],
                     approver=claims["approver"], phase=phase, started=int(time.time()), **ctx.audit())
        if event["entry"] == "managed-iam":
            event.update(planned_by_uid=doc["created_by"].get("operator_uid"),
                         component=req["component"], action=req["action"],
                         tag=req.get("tag"), manifest_sha256=req.get("sha256"))
        if doc["scope"].get("tool") != ctx.tool and ctx.audit()["entry"] == "mac-iam":
            event["transfer"] = dict(source=doc["scope"]["tool"], destination=ctx.tool)
        if drill:
            event["drill"] = "finish-region-cutover" if resume else "rehearse-interruption"
        state.publish(work / f"audit-{uuid.uuid4()}.json", event)
        if isolation.managed() and not prior:
            state.publish(claim_path(ctx, req["request_id"]), dict(event, request=req))
        write_record(active, owner)
        if not prior:
            state.publish(intent, dict(event, request=req))
        event.update(lock_us=(acquired - started) // 1000, recheck_us=(time.monotonic_ns() - acquired) // 1000)
        try:
            ctx.check_mount()
            fence()
            if rehearsal.enabled.get() or isolation.managed():
                _ticket(ctx, req, reserve=True)
            operation = dict(req, reason=reason) if req["action"] in targets.adapter(
                req["component"]).ACTIONS.get(req["component"], ()) else req
            if drill:
                if state.read(active) != owner:
                    raise RuntimeError("release ownership lost")
                if resume:
                    trial.finish()
                elif req["component"] == "regions":
                    operation = dict(operation, region_trial=trial)
                elif req["component"] == "runner":
                    operation = dict(operation, interrupt_after_withdrawal=doc["facts"]["target"]["hosts"])
                else:
                    operation = dict(operation, replay_only=True)
            status, evidence = _route(operation, doc["facts"]["target"], work, client, resume)
            if drill and not resume and req["component"] == "migrate":
                # The psql session completed COMMIT. Drop its result before recording success.
                raise interruption.LostMigrationResponse()
            if status == "VERIFIED" and not req["options"].get("bootstrap"):
                after = runner_ops.pool(client)
                state.check_pause(req, after)
                if after["pause_state"] != "active":
                    raise RuntimeError("release remains paused")
                if not rehearsal.enabled.get() and not isolation.managed():
                    write_record(ctx.directory / "initialized", {"release_id": req["release_id"]})
        except (RuntimeError, ValueError, OSError, KeyError, TypeError, subprocess.SubprocessError) as exc:
            status, evidence = "UNKNOWN", {"error": type(exc).__name__}
        result = dict(event, status=status, evidence=plan.sanitize(evidence), finished=int(time.time()),
                      elapsed_us=(time.monotonic_ns() - started) // 1000)
        return _finish(ctx, receipt, result, owner, fence)


def operation(ctx, request_id):
    """Observe without replay. A dead process with only an intent is indeterminate."""
    rid = state.identifier(request_id)
    intent = state.read(ctx.directory / f"intent-{rid}.json")
    req = intent["request"]
    plan.check_request(req)
    if req["request_id"] != rid:
        raise ValueError("request mismatch")
    work, _, path = _paths(ctx, req)
    doc, checksum = region_transfer.load(ctx, intent["plan_id"], intent["digest"], observe=True)
    if doc["request"] != req:
        raise ValueError("plan does not match intent")
    if path.exists():
        result = state.read(path)
        if result["digest"] != checksum:
            raise ValueError("receipt mismatch")
        if result["status"] != "ACCEPTED":
            return result
    else:
        result = dict(status="UNKNOWN", request_id=rid, release_id=req["release_id"])
    try:
        with state.locked(ctx.directory) as fence:
            owner = _owner(req, checksum)
            active = ctx.directory / "active.json"
            if path.exists():
                result = state.read(path)
            if (result["status"] != "ACCEPTED" or not active.exists() or state.read(active) != owner):
                return result
            # Accepted jobs have already dispatched. Only read-only adapters can finish them.
            client = new_client(ctx, req["release_id"])
            module = targets.adapter(req["component"])
            facts = doc["facts"]["target"]
            if req["action"] in module.ACTIONS.get(req["component"], ()):
                evidence = module.reconcile(req, client, facts)
            elif req["component"] in candidate.CONFIG:
                from jobs import service_recovery
                evidence = service_recovery.reconcile(dict(req, evidence_dir=work), client, facts)
            else:
                return result
            if evidence["status"] == "VERIFIED" and not req["options"].get("bootstrap"):
                after = runner_ops.pool(client)
                state.check_pause(req, after)
                if after["pause_state"] != "active":
                    return dict(result, status="UNKNOWN")
                if not rehearsal.enabled.get() and not isolation.managed():
                    write_record(ctx.directory / "initialized", {"release_id": req["release_id"]})
            final = dict(result, status=evidence["status"], evidence=plan.sanitize(evidence),
                         checked=int(time.time()))
            return _finish(ctx, path, final, owner, fence)
    except BlockingIOError:
        return dict(result, status="ACCEPTED", observing=True)
