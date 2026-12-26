"""Scheme B operations on existing infrastructure. Caller holds the environment lock."""
import json
import os
from pathlib import Path
import re
import secrets
import subprocess
import time
from urllib.parse import parse_qs, unquote, urlsplit

from infra import capacity, inspection, isolation, rehearsal, run
from release import runner_clients, state

ACTIONS = {
    "gke": {"resize"},
    "alloydb": {"resize", "scale", "failover"},
    "valkey": {"scale", "simulate-maintenance"},
    "observability": {"resize", "recover"},
    "clickhouse": {"resize", "recover"},
}


def health(component, client):
    return inspection.health(component, client)


def _scope(request, client):
    component, action = request["component"], request["action"]
    module = "observability" if component == "clickhouse" else component
    if (client.env != isolation.ENV or request["environment"] != client.env or request["release_id"] != client.release_id
            or action not in ACTIONS.get(component, set())):
        raise ValueError("unexpected infrastructure action or owner")
    run.scope(client.env, module)
    isolation.require_infra_identity()
    if action in {"resize", "scale"}:
        capacity.validate(module, action, request["options"])
    elif request["options"]:
        raise ValueError("unexpected recovery options")
    return module, action


def _connection(data):
    # Only a fixed, read-only query with a dedicated probe identity. Check
    # committed migration fingerprints, not just whether PostgreSQL accepts TCP.
    u = urlsplit(os.environ["CP_DATABASE_URL"])
    params = parse_qs(u.query, strict_parsing=True)
    if (u.scheme not in {"postgresql", "postgres"} or u.hostname != data["database_ip"]
            or (u.port or 5432) != data["database_port"] or u.fragment
            or not u.password or not u.username or not re.fullmatch(r"/[\w-]+", u.path)
            or set(params) - {"sslmode"}
            or params.get("sslmode", ["require"]) not in (["require"], ["verify-ca"], ["verify-full"])):
        raise ValueError("invalid AlloyDB probe endpoint")
    env = {k: v for k, v in os.environ.items() if not k.startswith("PG")}
    env.update(PGHOST=u.hostname, PGPORT=str(u.port or 5432), PGUSER=unquote(u.username),
               PGPASSWORD=unquote(u.password), PGDATABASE=u.path[1:], PGCONNECT_TIMEOUT="10",
               PGSSLMODE=params.get("sslmode", ["require"])[0])
    return env


def _database(data):
    env = _connection(data)
    sql = """SELECT NOT pg_is_in_recovery() AND current_setting('transaction_read_only')='off',
        pg_current_wal_flush_lsn() - '0/0'::pg_lsn,
        (SELECT string_agg(name || ':' || sha256, ',' ORDER BY name) FROM cp_migrations);"""
    from release import private_link
    with private_link.database(data, env) as connection:
        result = subprocess.run(["psql", "-X", "-w", "-qAt", "-v", "ON_ERROR_STOP=1"],
                                input=sql, text=True, capture_output=True, env=connection, check=True, timeout=20)
    capable, offset, migration_set = result.stdout.strip().split("|")
    if capable != "t" or not migration_set:
        raise ValueError("primary or committed migration set unverified")
    return int(offset), run.digest(migration_set)


def _history(client):
    query = ("SELECT database,name,toString(uuid) FROM system.tables "
             "WHERE database NOT IN ('system','INFORMATION_SCHEMA','information_schema') "
             "AND is_temporary=0 ORDER BY database,name FORMAT TSV")
    tables = inspection.cluster(client).kube("exec", "clickhouse-0", "-c", "clickhouse", "--",
                                           "clickhouse-client", "--query", query)
    if not tables.strip():
        raise ValueError("no persistent ClickHouse table evidence")
    return run.digest(tables)


def preview(request, client):
    module, action = _scope(request, client)
    before = inspection.health(module, client, reader="read_nodes" in request["options"])
    facts = dict(module=module, action=action, stack=run.scope(client.env, module), before=before)
    if not before["healthy"]:
        raise ValueError("unhealthy resource")
    if action in {"resize", "scale"}:
        if "storage_gib" in request["options"] and not before.get("expandable"):
            raise ValueError("VOLUME_EXPANSION_UNSUPPORTED")
        with rehearsal.preview_config(module, request["options"]):
            facts["pulumi"] = capacity.plan(client.env, module, action, request["options"])
    elif action == "failover":
        if not before["ha"] or (len(before["standby"]) != 1 and not before.get("hot_standby_zone")):
            raise ValueError("NO_STANDBY")
        facts["migrations"] = _database(inspection.stack(client, module))[1]
    elif action == "simulate-maintenance":
        if before["replicas"] < 1:
            raise ValueError("NO_STANDBY")
        facts["slots"] = inspection.slots(inspection.stack(client, module))
        inspection.cluster(client)
    else:
        facts["tables"] = _history(client)
    return facts


def _record(request):
    if isolation.personal():
        root = Path.home().resolve() / ".boxlite-cpctrl/ultra"
        scope = "iam"
    else:
        root = Path(os.environ["CP_STATE_ROOT"])
        scope = request["environment"]
    if not root.is_absolute() or not root.is_dir():
        raise ValueError("missing shared state volume")
    directory = root / scope / state.identifier(request["release_id"])
    if directory.is_symlink():
        raise ValueError("invalid release directory")
    if not directory.is_dir():
        raise ValueError("missing release directory")
    return directory / (state.identifier(request["request_id"]) + ".cloud.json")


def _url(module, path):
    service = "alloydb" if module == "alloydb" else "memorystore"
    return f"https://{service}.googleapis.com/v1/{path}"


def _operation(client, response):
    name = response["name"]
    root = f"projects/{client.project}/locations/{client.region}/operations/"
    if not name.startswith(root) or not re.fullmatch(r"[A-Za-z0-9_-]+", name[len(root):]):
        raise RuntimeError("unexpected operation scope")
    return name


def _dispatch(request, client, facts):
    path = _record(request)
    if path.exists():
        raise RuntimeError("operation already dispatched, inspect its original result")
    target = facts["before"]["resource"]
    rid = request["request_id"]
    module = facts["module"]
    record = dict(target=target, request_id=rid, uid=facts["before"]["uid"])
    if module == "alloydb":
        record["offset"], checksum = _database(inspection.stack(client, module))
        if checksum != facts["migrations"]:
            raise ValueError("migration set changed")
        result = runner_clients.request(_url(module, target + ":failover"), client.token(),
                                        method="POST", body={"requestId": rid})
    else:
        # Exercise one expiring diagnostic key via Envoy. Neither the
        # business ledger nor its TTLs are ever modified by the probe.
        proxy = inspection.cluster(client)
        key = f"bl:v1:{client.env}:release:{{{rid}}}"
        value = secrets.token_hex(16)
        expires = int(time.time()) + 7200
        if (proxy.redis("SET", key, value, "NX", "EX", "7200") != "OK"
                or proxy.redis("GET", key) != value):
            raise RuntimeError("unconfirmed Valkey maintenance marker")
        record.update(marker=key, digest=run.digest(value), expires=expires)
        result = runner_clients.request(_url(module, target), client.token(), method="PATCH",
                                        body={"name": target, "simulateMaintenanceEvent": True},
                                        updateMask="simulateMaintenanceEvent", requestId=rid)
    state.publish(path, dict(record, operation=_operation(client, result)))


def execute(request, client, facts):
    if facts != preview(request, client):
        raise ValueError("infrastructure changed since approval")
    module, action = facts["module"], facts["action"]
    if action in {"resize", "scale"}:
        with rehearsal.preview_config(module, request["options"]):
            capacity.plan(client.env, module, action, request["options"], approved=facts["pulumi"],
                          request_id=request["request_id"])
    elif action == "recover":
        k = inspection.cluster(client)
        # PDB admission, UID preconditions and StatefulSet termination ordering
        # fence the original pod. Never force-delete or manually reattach a disk.
        eviction = dict(apiVersion="policy/v1", kind="Eviction",
                        metadata=dict(name="clickhouse-0", namespace=k.ns),
                        deleteOptions=dict(preconditions=dict(uid=facts["before"]["pod"])))
        k.kube("create", "--raw", f"/api/v1/namespaces/{k.ns}/pods/clickhouse-0/eviction",
               "-f", "-", data=json.dumps(eviction))
    else:
        _dispatch(request, client, facts)
    return reconcile(request, client, facts)


def reconcile(request, client, facts):
    """Only read an existing operation and the resulting resource, never resubmit."""
    module, action = _scope(request, client)
    before, opts = facts["before"], request["options"]
    if (module != facts["module"] or action != facts["action"]
            or facts["stack"] != run.scope(client.env, module)):
        raise ValueError("operation changed")
    proof = {}
    if action in {"failover", "simulate-maintenance"}:
        path = _record(request)
        if not path.exists():
            return {"status": "UNKNOWN"}
        record = state.read(path)
        if (record["request_id"] != request["request_id"] or record["target"] != before["resource"]
                or record["uid"] != before["uid"]):
            return {"status": "UNKNOWN"}
        operation = _operation(client, {"name": record["operation"]})
        result = runner_clients.request(_url(module, operation), client.token())
        proof["operation"] = operation
        if result.get("name") != operation or result.get("metadata", {}).get("target") != before["resource"]:
            return dict(status="UNKNOWN", **proof)
        if result.get("done") is not True:
            return dict(status="ACCEPTED", **proof)
        if "error" in result or "response" not in result:
            return dict(status="UNKNOWN", **proof)
    after = inspection.health(module, client, reader="read_nodes" in opts)
    if before["resource"] != after["resource"] or before.get("uid") != after.get("uid"):
        return dict(status="UNKNOWN", **proof)
    if not after["healthy"]:
        return dict(status="ACCEPTED", **proof)
    if action in {"resize", "scale"}:
        if any(after.get(k) != v for k, v in opts.items()):
            return {"status": "UNKNOWN"}
        # A cloud update alone doesn't prove Pulumi committed its checkpoint.
        with rehearsal.preview_config(module, opts):
            if not run.confirm(client.env, module, request["request_id"]):
                return {"status": "UNKNOWN"}
    elif action == "failover":
        offset, checksum = _database(inspection.stack(client, module))
        if before.get("hot_standby_zone"):
            switched = (after.get("hot_standby_zone") == before["writer_zone"]
                        and after["writer_zone"] == before["hot_standby_zone"])
            proof["verification"] = "writer_and_hot_standby_zones"
        else:
            switched = after["writer"] in before["standby"] and before["writer"] in after["standby"]
        if not after["ha"] or not switched or checksum != facts["migrations"] or offset < record["offset"]:
            return dict(status="UNKNOWN", **proof)
        proof.update(wal_advanced_bytes=offset - record["offset"], migrations=checksum)
    elif action == "simulate-maintenance":
        slots = inspection.slots(inspection.stack(client, module))
        proxy = inspection.cluster(client)
        marker = f"bl:v1:{client.env}:release:{{{request['request_id']}}}"
        ttl = proxy.redis("TTL", marker)
        if (after["version"] != before["version"] or after["replicas"] != before["replicas"]
                or after["shards"] != before["shards"] or ttl <= 0
                or abs(record["expires"] - time.time() - ttl) > 10
                or run.digest(proxy.redis("GET", marker)) != record["digest"]):
            return dict(status="UNKNOWN", **proof)
        proof.update(maintenance=True, marker_ttl=ttl, primary_mapping_changed=slots != facts["slots"],
                     slot_map_digest=run.digest(slots))
    else:
        if after["pod"] == before["pod"]:
            return {"status": "ACCEPTED"}
        if (before["image"] != after["image"] or before["generation"] != after["generation"]
                or _history(client) != facts["tables"]):
            return {"status": "UNKNOWN"}
        proof["tables"] = facts["tables"]
    return dict(status="VERIFIED", observed=after, **proof)
