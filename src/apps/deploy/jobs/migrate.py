"""One server-side transaction and one database-local migration lock."""
import hashlib
import os
from pathlib import Path
import re
import subprocess
from urllib.parse import urlsplit, unquote, parse_qs

MIGRATIONS = Path(__file__).resolve().parents[2] / "migrations"


def script(manifest, env, region, *, replay_only=False):
    if env not in {"dev", "stage", "prod", "ultra"} or not re.fullmatch(r"[a-z]+-[a-z]+[0-9]+", region):
        raise ValueError("invalid migration scope")
    expected = manifest["migrations"]
    paths = sorted(MIGRATIONS.glob("*.sql"))
    if not paths or set(expected) != {p.name for p in paths}:
        raise ValueError("unexpected migration file set")
    sql = ["""BEGIN;
SET LOCAL lock_timeout = '20s';
SET LOCAL statement_timeout = '300s';
SELECT pg_advisory_xact_lock(hashtextextended(current_database() || ':cp-migrations',0));
CREATE TABLE IF NOT EXISTS cp_migrations (
    name text PRIMARY KEY, sha256 text NOT NULL, applied_at timestamptz NOT NULL DEFAULT now()
);
"""]
    if replay_only:
        # Check once more under the migration lock. A rehearsal cannot install
        # a missing migration or initialize a missing pool.
        sql.append(f"""LOCK TABLE cp_migrations IN SHARE MODE;
DO $replay$
BEGIN
    IF (SELECT count(*) FROM cp_migrations) <> {len(paths)}
        OR NOT EXISTS (SELECT FROM pool_control WHERE env='{env}'
            AND region_id='{region}' AND pool_id='{env}-{region}-next' FOR KEY SHARE) THEN
        RAISE EXCEPTION 'replay requires installed pool and migration set';
    END IF;
END $replay$;""")
    for path in paths:
        raw = path.read_bytes()
        checksum = hashlib.sha256(raw).hexdigest()
        if not re.fullmatch(r"[0-9]+_[a-z0-9_]+\.sql", path.name) or expected[path.name] != checksum:
            raise ValueError("migration digest mismatch")
        if replay_only:
            sql.append(f"""DO $replay$
BEGIN
    IF NOT EXISTS(SELECT FROM cp_migrations WHERE name='{path.name}' AND sha256='{checksum}') THEN
        RAISE EXCEPTION 'replay checksum mismatch';
    END IF;
END $replay$;""")
        if path.name == "0001_control_plane.sql":
            # Pre-ledger installations must already have the shared schema.
            # Check the columns and constraints used by both readers before
            # marking the baseline. A partial installation aborts the transaction.
            sql.append(f"""
DO $baseline$
BEGIN
    IF to_regclass('scaling_plan') IS NOT NULL AND NOT EXISTS(
        SELECT 1 FROM cp_migrations WHERE name='{path.name}') THEN
        PERFORM plan_id, request_id, region_id, target_count, status, revision
          FROM scaling_plan WHERE false;
        PERFORM box_id, operation_id, runner_id, org_id, creation_response, owner_version,
                box_version, run_epoch, state, delete_requested FROM box_lifecycle WHERE false;
        PERFORM box_id, operation_id, creation_operation_id, target_version
          FROM box_lifecycle_intent WHERE false;
        IF NOT EXISTS(SELECT FROM pg_index WHERE indexrelid=to_regclass('box_creation_once')
            AND indrelid='box_lifecycle'::regclass AND indisunique AND indisvalid)
          OR NOT EXISTS(SELECT FROM pg_constraint WHERE conrelid='scaling_plan'::regclass
            AND contype='u' AND pg_get_constraintdef(oid)='UNIQUE (request_id)') THEN
            RAISE EXCEPTION 'incomplete control-plane schema';
        END IF;
        INSERT INTO cp_migrations(name,sha256) VALUES ('{path.name}','{checksum}');
    END IF;
END $baseline$;
""")
        # psql conditionals run the file as SQL, including CREATE FUNCTION
        # bodies, without interpolating the migration into a dynamic statement.
        sql.append(f"""
DO $check$
BEGIN
    IF EXISTS(SELECT 1 FROM cp_migrations WHERE name='{path.name}' AND sha256<>'{checksum}') THEN
        RAISE EXCEPTION 'applied migration changed';
    END IF;
END $check$;
SELECT NOT EXISTS(SELECT 1 FROM cp_migrations WHERE name='{path.name}') AS pending \\gset
\\if :pending
{raw.decode()}
INSERT INTO cp_migrations(name,sha256) VALUES ('{path.name}','{checksum}');
\\endif""")
    sql.append(f"""SELECT cp_init_next_pool('{env}', '{region}');
SELECT name,sha256 FROM cp_migrations ORDER BY name;
COMMIT;
""")
    return "\n".join(sql)


def apply(sql, database, checksums):
    url = os.environ["CP_DATABASE_URL"]
    u = urlsplit(url)
    if (u.scheme not in ("postgres", "postgresql") or u.hostname != database["database_ip"]
            or (u.port or 5432) != database["database_port"] or not u.path.strip("/")
            or not u.username or not u.password or u.fragment):
        raise ValueError("database outside selected Stack or unsupported connection overrides")
    params = parse_qs(u.query, strict_parsing=True)
    if set(params) - {"sslmode"} or params.get("sslmode", ["require"]) not in (
            ["require"], ["verify-ca"], ["verify-full"]):
        raise ValueError("invalid migration connection parameters")
    env = {k: v for k, v in os.environ.items() if not k.startswith("PG")}
    env.update(PGHOST=u.hostname, PGPORT=str(u.port or 5432), PGUSER=unquote(u.username),
               PGPASSWORD=unquote(u.password), PGDATABASE=unquote(u.path[1:]),
               PGSSLMODE=params.get("sslmode", ["require"])[0])
    from release import private_link
    with private_link.database(database, env) as connection:
        result = subprocess.run(
            ["psql", "-X", "-w", "-qAt", "-v", "ON_ERROR_STOP=1"],
            input=sql, text=True, check=True, capture_output=True, timeout=360,
            env=connection)
    results = dict(line.split("|", 1) for line in result.stdout.splitlines() if "|" in line)
    if results != checksums:
        raise RuntimeError("migration readback mismatch")
    return results
