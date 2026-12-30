"""Execute one durable ultra decision on its owning Mac, never retry POST."""
import json
import os
import select
import subprocess

from cpctrl.workstation import REGION, ReadOnly, private
from infra import isolation, run
from jobs import components, infra_ops, regions
from release import candidate, lifecycle, state

# Read on the primary in one snapshot. Never take write ownership from the
# controller. A lost response can still be reconciled after the plan expires.
INTENT = """
BEGIN READ ONLY;
SELECT json_build_object('batch', p.request_spec, 'term', c.writer_term,
    'revision', c.revision, 'phase', p.status,
    'failure', CASE WHEN p.status='failed' AND p.summary @> '{"failed":1,"unknown":0,"delivered":0}'
        THEN json_build_object('operation_id',p.summary->>'operation_id',
                               'operation_group_id',p.summary->>'operation_group_id') END,
    'fresh',
    p.status='submitting' AND p.expires_at > clock_timestamp() + interval '30 seconds'
    AND p.operation_id IS NULL AND p.operation_group_id IS NULL
    AND NOT p.summary ? 'operation_id'
    AND coalesce((p.summary->>'delivered')::int,0) = 0
    AND coalesce((p.summary->>'failed')::int,0) = 0)
FROM scaling_plan p JOIN pool_control c USING (env,pool_id,region_id)
WHERE NOT pg_is_in_recovery() AND env='ultra' AND region_id='us-east5'
  AND pool_id='ultra-us-east5-next' AND p.plan_id=:'plan' AND p.request_id=:'request'
  AND p.status IN ('submitting','delivered','failed') AND p.action='create' AND p.target_count=1
  AND p.summary->>'executor'='mac' AND c.writer_term <> ''
  AND c.pause_state='active' AND c.release_id IS NULL
  AND p.request_spec->>'tag'=c.stable_candidate_tag
  AND p.request_spec->>'manifest_sha256'=c.stable_manifest_sha256
  AND p.request_spec->>'config_version'=p.config_version::text
  AND (p.status IN ('delivered','failed') OR NOT EXISTS (SELECT FROM scaling_plan s WHERE s.env=p.env AND s.pool_id=p.pool_id
    AND (NOT (p.request_spec ? 'native') OR s.action NOT IN ('floor','takeover'))
    AND s.plan_id<>p.plan_id AND s.status NOT IN ('delivered','deleted','failed','cancelled','expired')));
COMMIT;
"""


EMPTY = """
BEGIN READ ONLY;
SELECT NOT pg_is_in_recovery()
    AND NOT EXISTS (SELECT FROM box_lifecycle)
    AND NOT EXISTS (SELECT FROM box_lifecycle_intent)
    AND EXISTS (SELECT FROM scaling_plan p JOIN pool_control c USING (env,pool_id,region_id)
        WHERE env='ultra' AND region_id='us-east5' AND pool_id='ultra-us-east5-next'
        AND p.plan_id=:'plan' AND p.request_id=:'request' AND p.target_count=1
        AND p.action='create' AND p.status='delivered' AND p.summary->>'executor'='mac'
        AND c.pause_state='active' AND c.release_id IS NULL AND c.writer_term <> '');
COMMIT;
"""


def query(database, plan, request, sql):
    env = infra_ops._connection(database)
    from release import private_link
    with private_link.database(database, env) as connection:
        result = subprocess.run(["psql", "-X", "-w", "-qAt", "-v", "ON_ERROR_STOP=1",
                                 "-v", "plan=" + plan, "-v", "request=" + request],
                                input=sql, env=connection, text=True, capture_output=True, check=True, timeout=20)
    return result.stdout.strip()


def intent(database, plan, request):
    raw = query(database, plan, request, INTENT)
    if not raw:
        raise ValueError("no authorized scaling decision")
    return json.loads(raw, object_pairs_hook=candidate.distinct)


def settings(cluster, runner, *, native=False):
    resource = cluster.get("ConfigMap", regions.config_name("ultra"))
    doc = json.loads(resource["data"]["pool.json"], object_pairs_hook=candidate.distinct)
    regions.validate_scope(doc)
    cloud, pool = doc["gcp"], doc["pool"]
    [area] = pool["regions"]
    if (cloud["environment"] != "ultra" or cloud["region"] != REGION or area["region_id"] != REGION
            or any(cloud[k] != runner[k] for k in ("bucket", "template", "template_version"))
            or cloud["bucket"] != os.environ["CP_RELEASE_BUCKET"]
            or cloud["config_version"] != pool["config_version"]
            or cloud["bucket"].startswith("ultra-mock-") == native
            or doc["mode"] not in (("scale_out",) if native else ("scale_out", "auto"))
            or area["allow_scale_out"] is not True
            or area["allow_create"] is not True or area["machine_types"] != ["n4-standard-32"]
            or max(pool["max_instances"], area["max_instances"]) > 4):
        raise ValueError("inactive or foreign pool")
    return cloud, resource["metadata"]["uid"], resource["metadata"]["resourceVersion"]


def probe(directory, command, *args, authorize=None):
    binary = os.environ["CP_LOCAL_PROBE"]
    if candidate.digest(binary) != os.environ["CP_LOCAL_PROBE_HASH"]:
        raise ValueError("unverified ultra adapter")
    env = dict(CP_ULTRA_PROJECT=isolation.PROJECT, CP_ULTRA_ACCESS_TOKEN=ReadOnly.token())
    native = not state.read(directory / "config.json")["bucket"].startswith("ultra-mock-")
    if native:
        env["CP_ULTRA_NATIVE_DELIVERY"] = "mac"
    if command in {"submit", "label"}:
        env["CP_ULTRA_WRITE_REQUEST_ID"] = state.identifier(directory.name)
    argv = [binary, directory / "config.json", command, *args]
    if command != "submit" and not (native and command == "label"):
        result = subprocess.run(argv, text=True, capture_output=True, check=True, timeout=90, env=env)
        return json.loads(result.stdout, object_pairs_hook=candidate.distinct)
    if authorize is None:
        raise ValueError("final controller authorization required")
    env["CP_ULTRA_FENCE"] = "1"
    with subprocess.Popen(argv, env=env, stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                          stderr=subprocess.DEVNULL, text=True) as child:
        try:
            ready, _, _ = select.select([child.stdout], [], [], 90)
            line = child.stdout.readline() if ready else ""
            if native and command == "submit":
                prefix = f"ready {directory.name} "
                if not line.startswith(prefix):
                    raise ValueError("missing native adapter fingerprint")
                marker = candidate.match(candidate.HASH, line[len(prefix):].removesuffix("\n"))
                (directory / "fingerprint").write_text(marker)
            elif line != f"ready {directory.name}\n":
                raise ValueError("adapter not ready")
            authorize()
            raw, _ = child.communicate(f"{command} {directory.name}\n", timeout=90)
            if child.returncode:
                raise RuntimeError("unconfirmed submission")
            return json.loads(raw, object_pairs_hook=candidate.distinct)
        finally:
            if child.poll() is None:
                child.kill()


def check_batch(batch, cloud, plan, request, *, native=False):
    expected = dict(project=isolation.PROJECT, pool_id=cloud["pool_id"], region=REGION,
                    plan_id=plan, request_id=request, count=1, config_version=cloud["config_version"])
    if any(batch[key] != value for key, value in expected.items()):
        raise ValueError("foreign batch")
    if native:
        from release import native_delivery
        native_delivery.check(batch, cloud)
        return
    if not cloud["bucket"].startswith("ultra-mock-") or "native" in batch:
        raise ValueError("mock delivery only")
    candidate.match(r"mock-[a-z0-9.-]+", batch["tag"])
    candidate.match(candidate.HASH, batch["manifest_sha256"])
    from infra import rehearsal
    items = batch["body"]["instanceProperties"]["metadata"]["items"]
    metadata = {row["key"]: row["value"] for row in items}
    if (len(metadata) != len(items) or "startup-script-url" in metadata
            or metadata["startup-script"] != rehearsal.first_boot(isolation.PROJECT, cloud["bucket"])
            or metadata["boxlite-mock-tag"] != batch["tag"]
            or metadata["boxlite-mock-binary"] != batch["binary_digest"]):
        raise ValueError("unverified mock startup or binary")
    candidate.match(candidate.HASH, metadata["boxlite-mock-archive"])


def rejected(directory):
    proof = directory / "rejected"
    if not proof.exists() or (directory / "confirmed").exists() or (directory / "machine").exists():
        return False
    batch = state.read(directory / "batch.json")
    return (batch["request_id"] == directory.name
            and state.read(directory / "claimed") == {"batch": run.digest(batch)}
            and state.read(proof)["batch"] == run.digest(batch))


def dispatch(root, plan, request, observe, fence, *, claim_native=None):
    observed, decision = observe()
    cloud = observed[0]
    batch = decision["batch"]
    native = claim_native is not None
    check_batch(batch, cloud, plan, request, native=native)
    directory = root / request
    path = directory / "batch.json"
    receipt = directory / "receipt.json"
    # The controller may finish after labeling but before the Mac persists
    # disk identities. A terminal plan can only read back an existing claim.
    if decision["phase"] != "submitting" and not (directory / "claimed").is_file():
        raise ValueError("missing original submission claim")
    if not directory.exists():
        previous = list(root.iterdir())
        live = [p for p in previous if not rejected(p)]
        if (len(live) >= 4 or any(state.read(p / "batch.json")["plan_id"] == plan for p in previous)
                or any(not (p / "confirmed").is_file() or not (p / "machine").is_file() for p in live)):
            raise ValueError("delivery limit, duplicate plan or unresolved submission")
        if decision["phase"] != "submitting" or decision["fresh"] is not True:
            raise ValueError("expired or previously submitted plan")
        private(directory)
        state.sync(root)
        state.publish(directory / "config.json", cloud)
        state.publish(path, batch)
    else:
        private(directory)
        if state.read(path) != batch or state.read(directory / "config.json") != cloud:
            raise ValueError("changed delivery intent")
    claim = directory / "claimed"
    if not claim.exists():
        if decision["phase"] != "submitting" or decision["fresh"] is not True:
            raise ValueError("no fresh submission authorization")
        zones = [batch["candidate"]["zone"]] if native else []
        prepared = probe(directory, "prepare", batch["tag"], batch["manifest_sha256"], plan, request, *zones)
        if run.digest(prepared) != run.digest(batch) or observe() != (observed, decision):
            raise ValueError("cloud, pool or decision changed")
        fence()
        def authorize():
            if observe() != (observed, decision):
                raise ValueError("controller authorization changed during preflight")
            fence()
            if native:
                claim_native(observed, decision)
            state.publish(claim, {"batch": run.digest(batch)})

        try:
            state.publish(receipt, probe(directory, "submit", path, authorize=authorize))
        except (ValueError, RuntimeError, OSError, subprocess.SubprocessError):
            if not claim.exists():
                raise
            return dict(status="UNKNOWN")
    if state.read(claim) != {"batch": run.digest(batch)}:
        raise ValueError("invalid delivery claim")
    try:
        report = probe(directory, "reconcile", path, *([receipt] if receipt.exists() else []))
        if not report["receipt"] or report["unknown"]:
            return dict(status="ACCEPTED" if report["receipt"] else "UNKNOWN")
        if report["failed"]:
            # Failure can release a reservation only if both the elected
            # controller and a fresh GCE lookup confirm the same failed insert.
            if (decision["phase"] != "failed" or report["failed"] != 1 or report["delivered"]
                    or decision["failure"] != report["receipt"]
                    or not all(report["receipt"][k] for k in ("operation_id", "operation_group_id"))
                    or (directory / "confirmed").exists() or (directory / "machine").exists()):
                return dict(status="UNKNOWN")
            proof = dict(batch=run.digest(batch), operation=report["receipt"])
            path = directory / "rejected"
            if not path.exists():
                fence()
                state.publish(path, proof)
            return dict(status="FAILED" if state.read(path) == proof else "UNKNOWN")
        if decision["phase"] == "failed" or (directory / "rejected").exists():
            return dict(status="UNKNOWN")
        [vm] = report["delivered"]
        host = candidate.match(r"[1-9][0-9]*", vm["id"])
        if vm["plan_id"] != plan or vm["project"] != isolation.PROJECT or vm["status"] != "RUNNING":
            return dict(status="UNKNOWN")
        if native and (vm["zone"] != batch["candidate"]["zone"]
                       or vm["machine"] != batch["candidate"]["machine"]
                       or vm["labels"].get("boxlite-channel") != "release"
                       or vm["labels"].get("boxlite-host", host) != host):
            return dict(status="UNKNOWN")
        if vm["labels"].get("boxlite-host") != host:
            current, decision_now = observe()
            if (decision["phase"] != "submitting" or decision_now["phase"] != "submitting"
                    or current != observed or decision_now["batch"] != batch):
                return dict(status="UNKNOWN")
            fence()
            def authorize_label():
                if observe() != (current, decision_now):
                    raise ValueError("delivery changed before labeling")
                fence()

            updated = probe(directory, "label", path, host, authorize=authorize_label if native else None)
            if updated["id"] != host or updated["labels"].get("boxlite-host") != host:
                return dict(status="UNKNOWN")
        evidence = dict(host=host, operation=report["receipt"])
        confirmed = directory / "confirmed"
        if not confirmed.exists():
            state.publish(confirmed, evidence)
        if state.read(confirmed) != evidence:
            return dict(status="UNKNOWN")
        # Delivery only. The controller verifies registration and binary digest.
        return dict(status="VERIFIED", phase="labeled")
    except (ValueError, OSError, KeyError, TypeError, subprocess.SubprocessError):
        return dict(status="UNKNOWN")


def capacity_owner(directory, owner):
    if not owner or (owner.get("environment"), owner.get("component")) != ("ultra", "runner"):
        return False
    if owner["action"] not in ("reserve", "scale"):
        return False
    receipt = state.read(directory / state.identifier(owner["release_id"]) /
                         (state.identifier(owner["request_id"]) + ".json"))
    return (receipt["status"] == "ACCEPTED" and receipt["digest"] == owner["digest"]
            and receipt["request_id"] == owner["request_id"] and receipt["release_id"] == owner["release_id"])


def execute(ctx, plan, request, *, retire=False, generation=None, zone=None):
    from jobs import runner_ops
    from release import engine, empty_host
    state.identifier(plan)
    state.identifier(request)
    with state.locked(ctx.directory) as check_lock:
        if generation is not None or zone is not None:
            from release import native_delivery
            if retire or not generation or not zone:
                raise ValueError("both management coordinates required for Native delivery")
            return native_delivery.publish(ctx, generation, zone, plan, request, check_lock)
        record = lifecycle.current(ctx)
        base = ctx.directory / record["id"]
        if "delegated" in record and not retire and "rehearsal" not in record:
            from release import native_delivery
            return native_delivery.execute(ctx, record, plan, request, check_lock)
        if (not isolation.personal() or "rehearsal" not in record or not (base / "initialized").is_file()
                or set(record["stacks"]) != set(run.DEPENDENCIES)
                or any(v["phase"] != "ready" for v in record["stacks"].values())):
            raise ValueError("active rehearsal required")

        active = ctx.directory / "active.json"
        owner = state.read(active) if active.exists() else None
        if owner is not None and (retire or not capacity_owner(ctx.directory, owner)):
            raise ValueError("release in progress")

        def fence():
            check_lock()
            lifecycle.check_channel(record)
            if (state.read(active) if active.exists() else None) != owner or lifecycle.current(ctx) != record:
                raise ValueError("release in progress or generation changed")

        fence()
        lifecycle.connect(ctx)
        cluster = components.Cluster(run.read("ultra", "gke"))
        runner = run.read("ultra", "runner-infra")
        database = run.read("ultra", "alloydb")

        def observe():
            return settings(cluster, runner), intent(database, plan, request)

        from infra import rehearsal
        token = rehearsal.enabled.set(True)
        try:
            root = private(base / "deliveries")
            directory = root / request
            client = engine.new_client(ctx, record["rehearsal"]["release_id"])
            if retire:
                if not directory.is_dir():
                    raise ValueError("no original delivery")
                private(directory)
                batch = state.read(directory / "batch.json")
                check_batch(batch, state.read(directory / "config.json"), plan, request)
                if state.read(directory / "claimed") != {"batch": run.digest(batch)}:
                    raise ValueError("invalid delivery claim")

                def cleanup_fence():
                    fence()
                    if query(database, plan, request, EMPTY) != "t":
                        raise ValueError("missing delivered plan or database is not empty")
                    pool = runner_ops.pool(client)
                    if (pool["mode"] != "observe" or pool["pause_state"] != "active"
                            or pool["release_id"] is not None or pool["inflight"] or pool["unresolved"]):
                        raise ValueError("switch to idle observe mode before empty-host cleanup")

                cleanup_fence()
                return empty_host.cleanup(client, directory, cleanup_fence)
            if any((p / "admission").exists() for p in root.iterdir()):
                raise ValueError("generation is being cleaned up")
            result = dispatch(root, plan, request, observe, fence)
            if result["status"] == "VERIFIED":
                host = empty_host.snapshot(client, state.read(directory / "batch.json"),
                                           state.read(directory / "confirmed")["host"])
                machine = directory / "machine"
                if not machine.exists():
                    state.publish(machine, host)
                if state.read(machine) != host:
                    raise ValueError("original machine or disks changed")
            return result
        finally:
            rehearsal.enabled.reset(token)
