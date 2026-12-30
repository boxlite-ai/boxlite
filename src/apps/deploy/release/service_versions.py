"""Generation-local records for independently verified service versions."""
from infra import isolation, run as infra
from jobs import components, service_recovery
from release import candidate, state
from release.rollout import write_record


def record(ctx, req, result):
    name = req["component"]
    if name not in ("api", "autoscaler") or req["action"] not in ("deploy", "rollback"):
        return
    generation = state.identifier(ctx.scope(req)["generation"])
    versions = ctx.directory / generation / "versions" / name
    configs, migrations = candidate.snapshots()
    pin = dict(tag=req["tag"], sha256=req["sha256"], component=name, generation=generation,
               release_id=req["release_id"], request_id=req["request_id"], digest=result["digest"],
               config=configs[name], migrations=migrations)
    write_record(versions / (candidate.match(candidate.HASH, req["sha256"]) + ".json"), pin)
    write_record(versions / "current.json", pin)


def require_compatible(req, manifest, client, status, work):
    """Permit only an explicit rollback to an observed release in this generation."""
    name = req["component"]
    rollback = req["action"] == "rollback" or (req["action"] == "preview" and req.get("rollback_preview"))
    if not (isolation.managed() and rollback and name in ("api", "autoscaler")
            and status.get("verified") is True and status.get("unresolved") is False
            and status.get("inflight") == 0):
        raise ValueError("component base differs from stable Runner release")
    root, generation = client.release_scope
    pin = state.read(root / generation / "versions" / name / (candidate.match(candidate.HASH, req["sha256"]) + ".json"))
    receipt = state.read(root / state.identifier(pin["release_id"]) / (state.identifier(pin["request_id"]) + ".json"))
    for key in ("tag", "component", "sha256"):
        if pin[key] != req[key]:
            raise ValueError("rollback provenance mismatch")
    if (pin["generation"] != generation or receipt["status"] != "VERIFIED"
            or receipt["manifest_sha256"] != pin["sha256"]
            or any(receipt[k] != pin[k] for k in ("digest", "release_id", "request_id", "component", "tag"))):
        raise ValueError("missing verified service version")
    _, live = candidate.download(status["stable_candidate_tag"], status["stable_manifest_sha256"],
                                 work / "stable-runner", environment="ultra")
    candidate.validate(live)
    configs, migrations = candidate.snapshots()
    check_compatibility(live, manifest, pin, name, configs, migrations)
    database = components.scope("ultra", infra.outputs("ultra", ["alloydb"]))
    if database["project"] != client.project or database["region"] != client.region:
        raise ValueError("database outside release scope")
    proof = service_recovery._migrations(client, dict(migrations=migrations), database)
    if proof != dict(status="VERIFIED", migrations=migrations):
        raise ValueError("unconfirmed schema compatibility")


def check_compatibility(live, manifest, pin, name, configs, migrations):
    # A changed Runner program is allowed, a different ABI or host is not.
    ignore = {"binary_digest", "package_sha256", "package_uri"}

    def host(data):
        return {k: v for k, v in data["runner_next"].items() if k not in ignore}

    if (live["evidence"].get("component_base", {}).get("component", "runner") != "runner"
            or "api_base" in live["evidence"] or host(live) != host(manifest)
            or any(live[k] != manifest[k] for k in ("compatibility", "runner", "dependencies"))
            or not pin["config"] == configs[name] == manifest["configs"][name]
            or pin["migrations"] != migrations or not manifest["migrations"].items() <= migrations.items()
            or not live["migrations"].items() <= migrations.items()):
        raise ValueError("incompatible service rollback")
