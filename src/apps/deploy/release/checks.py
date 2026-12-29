"""Bounded, read-only ultra probes. No create, mutation or teardown callbacks."""
import json
import subprocess
import uuid

from infra import inspection, isolation, rehearsal
from jobs import infra_ops, k8s_ops, regions, runner_ops
from release import batch, dispatch, engine, lifecycle, state

# Declare the stacks required to obtain evidence for each probe.
CHECKS = {
    "network": {"network"}, "gke": {"gke"}, "runner-infra": {"runner-infra"},
    "alloydb": {"alloydb"}, "alloydb-reader": {"alloydb"}, "migrate": {"alloydb"},
    "valkey": {"valkey"}, "clickhouse": {"observability", "gke"},
    "regions": {"gke", "valkey"}, "runner": {"gke", "runner-infra"},
    **{name: {"gke"} for name in k8s_ops.ACTIONS},
}


def directory(client):
    cluster = inspection.cluster(client)
    name = regions.config_name(client.env)
    settings = json.loads(cluster.get("ConfigMap", name)["data"]["pool.json"])
    regions.validate_scope(settings)
    cloud = settings["gcp"]
    if (cloud["environment"], cloud["region"], cloud["project"]) != (client.env, client.region, client.project):
        return False
    pool = settings["pool"].copy()
    [area] = pool.pop("regions")
    if area["region_id"] != client.region:
        return False
    meta = regions.canonical(dict(pool, region_order=[client.region]))
    return cluster.redis("HMGET", "bl:v1:ultra:regions", "meta", client.region) == [meta, regions.canonical(area)]


def probe(name, client):
    if name == "regions":
        return directory(client)
    if name == "migrate":
        offset, checksum = infra_ops._database(inspection.stack(client, "alloydb"))
        return offset > 0 and bool(checksum)
    if name == "runner":
        status = runner_ops.pool(client)
        return (status["verified"] is True and status["unresolved"] is False
                and status["pause_state"] == "active" and status["inflight"] == 0
                and type(status["ready"]) is int and 0 < status["ready"] == status["instances"])
    if name in k8s_ops.ACTIONS:
        return k8s_ops.health(name, client)["ready"] is True
    reader = name == "alloydb-reader"
    if inspection.health("alloydb" if reader else name, client, reader=reader)["healthy"] is not True:
        return False
    if name == "valkey":
        return bool(inspection.slots(inspection.stack(client, name)))
    if name == "clickhouse":
        return bool(infra_ops._history(client))
    return True


SIZING = {
    "gke": ("resize", {"node_limit": rehearsal.SHAPES["gke"]["nodeLimit"]}),
    "clickhouse": ("resize", {"cpu": ("1", "1100m"), "memory": ("2Gi", "2Gi")}),
    "alloydb": ("scale", {"read_nodes": (1, 2)}),
    "valkey": ("scale", {"replicas": (1, 2)}),
}


def plan_size(ctx, name, direction, source):
    action, fields = SIZING[name]
    options = {key: pair[1 if direction == "step" else 0] for key, pair in fields.items()}
    req = dict(environment="ultra", component=name, action=action, options=options,
               tag=source[0], sha256=source[1], request_id=str(uuid.uuid4()), release_id=str(uuid.uuid4()))
    plan = engine.preview(ctx, req)
    return {key: plan[key] for key in ("status", "plan_id", "digest", "expires")}


def execute(ctx, selected, workers, sizing=None):
    with state.locked(ctx.directory) as fence:
        managed = isolation.managed()
        if not (isolation.personal() or managed) or (ctx.directory / "active.json").exists():
            raise ValueError("release in progress or missing identity")
        lifecycle.connect(ctx)
        record = lifecycle.current(ctx)
        if "rehearsal" in record:
            lifecycle.check_channel(record)
        stacks = {k for k, v in record["stacks"].items() if v["phase"] == "ready"}
        if sizing:
            if (sizing not in ("step", "restore") or selected or (not managed and "rehearsal" not in record)
                    or not (ctx.directory / record["id"] / "initialized").is_file()):
                raise ValueError("sizing requires an initialized generation")
            selected = SIZING
            source = dispatch.source()

        def check(name):
            needed = {"gke", "runner-infra"} if name == "scaler-iam" else CHECKS[name]
            if not needed <= stacks:
                return dict(status="BLOCKED", reason="MISSING_STACK")
            try:
                if sizing:
                    return plan_size(ctx, name, sizing, source)
                client = engine.new_client(ctx, str(uuid.uuid4()))
                if name == "scaler-iam":
                    from release import scaler_iam
                    return scaler_iam.inspect(client)
                return dict(status="VERIFIED" if probe(name, client) else "FAILED")
            except (ValueError, RuntimeError, OSError, LookupError, TypeError, AttributeError,
                    subprocess.SubprocessError) as exc:
                return dict(status="BLOCKED", error=type(exc).__name__)

        token = rehearsal.enabled.set("rehearsal" in record)
        try:
            results = batch.run(dict.fromkeys(selected or CHECKS, ()), check, workers)
        finally:
            rehearsal.enabled.reset(token)
        fence()
        ctx.check_mount()
        if sizing:
            planned = all(r["status"] == "PLANNED" for r in results.values())
            return dict(status="PLANNED" if planned else "BLOCKED", plans=results)
        return dict(batch.summary(results), checks=results)
