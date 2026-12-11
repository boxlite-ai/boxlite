"""Fault injection for the managed local E2E stack.

A fault is put into the running stack for the duration of a ``with`` block and
undone on exit. Each helper changes the environment a service runs in, never
the service's code path: a dependency container is stopped or paused, a row is
edited in PostgreSQL or made to fail, a host service is restarted with a
changed environment, a Box's shim process is frozen or killed, or a Box is
handed to a scripted Runner stub.

Faults need the managed local stack and run one at a time: they change services
every case shares.
"""

from __future__ import annotations

import contextlib
import http.server
import json
import os
import re
import secrets
import shutil
import signal
import socket
import sqlite3
import subprocess
import sys
import threading
import time
from dataclasses import dataclass, field
from pathlib import Path
from typing import Self
from urllib.parse import urlsplit

from e2e_auth import auth_context, request_full

STATE = Path(os.environ.get("BOXLITE_E2E_STATE_DIR") or "")
LAUNCHER = Path(__file__).resolve().parents[1] / "local.py"
SERVICES = ("api", "registry-proxy", "runner", "proxy")
DEPENDENCIES = ("postgres", "redis", "registry", "rauthy", "rustfs")
RUNNER_NAME = "boxlite-e2e"
_ENGINE_KEYS = ("DOCKER_HOST", "DOCKER_CONTEXT", "DOCKER_TLS_VERIFY", "DOCKER_CERT_PATH")
_IDENTIFIER = re.compile(r"^[A-Za-z_][A-Za-z0-9_]*$")
# The API caches the rows it looks up in Redis, and a validated exec admission per Box; a fault
# that edits a row drops both, or a stale snapshot still routes an exec to the former Runner.
# Row lookups carry the store's ``typeorm:`` prefix; the other caches are stored under their bare keys.
_LOOKUPS = {
    "box": ("typeorm:box:lookup:*", "box:exec-snapshot*:*"),
    "runner": ("typeorm:runner:lookup:*",),
    "organization": ("typeorm:organization*", "organization:*", "organization-access:*"),
    "api-key": ("api-key:validation:*",),
}
# A Runner row also sits in a process-local cache of the API for a few seconds, which no store
# command can drop: a fault on that table is read only once the entry has expired.
_RUNNER_LOCAL_CACHE_SECONDS = 3.5
# Set by every fault; the case support reads it to check the stack afterwards.
used = False


def require_local_stack() -> None:
    """Skip unless the managed local stack launched this suite.

    Only that stack exports the PostgreSQL settings and the state directory a
    fault is injected through.
    """
    import pytest

    if not STATE.is_dir() or not os.environ.get("PGHOST"):
        pytest.skip("injects faults; needs the managed local stack (make test:e2e:setup)")


def mark_used() -> None:
    global used
    used = True


def wait_until(ready, description: str, timeout: float, interval: float = 0.5):
    """Call ``ready`` until it returns a value, which is returned.

    ``AssertionError``, ``OSError`` and subprocess failures count as not ready
    yet; any other exception is the case's own mistake.
    """
    deadline = time.monotonic() + timeout
    while True:
        value = None
        try:
            value = ready()
        except (AssertionError, OSError, subprocess.SubprocessError):
            value = None
        if value:
            return value
        assert time.monotonic() < deadline, f"{description} did not happen within {timeout}s"
        time.sleep(interval)


# ─── PostgreSQL: read a row, change it, make it fail ──────────────────────────


def psql(sql: str) -> list[list[str]]:
    """Run statements against the stack's database and return the rows of the last one."""
    result = subprocess.run(
        ["psql", "-X", "-qAt", "-v", "ON_ERROR_STOP=1", "-F", "\t"],
        input=sql, env=os.environ, capture_output=True, text=True, timeout=60, check=False,
    )
    assert result.returncode == 0, f"psql failed: {result.stderr.strip()[-600:]}"
    return [line.split("\t") for line in result.stdout.splitlines()]


def _literal(value) -> str:
    if value is None:
        return "null"
    if isinstance(value, bool):
        return "true" if value else "false"
    if isinstance(value, int | float):
        return repr(value)
    if isinstance(value, dict | list):
        return "'" + json.dumps(value).replace("'", "''") + "'::jsonb"
    return "'" + str(value).replace("'", "''") + "'"


def column_types(table: str) -> dict[str, str]:
    rows = psql(
        "select column_name, udt_name from information_schema.columns "
        f"where table_schema = 'public' and table_name = '{table}'"
    )
    assert rows, f"table {table} does not exist"
    return dict(rows)


def primary_key(table: str) -> list[str]:
    key = psql(
        "select a.attname from pg_index i join pg_attribute a on a.attrelid = i.indrelid "
        "and a.attnum = any(i.indkey) "
        f"where i.indrelid = {_regclass(table)} and i.indisprimary "
        "order by array_position(i.indkey, a.attnum)"
    )
    assert key, f"{table} has no primary key to restore rows by"
    return [column[0] for column in key]


def drop_lookups(table: str) -> None:
    """Forget what the API cached about the rows of ``table``.

    For ``runner`` this also waits for the API's process-local copy to expire.
    """
    client = ["redis-cli", "-h", os.environ["REDIS_HOST"], "-p", os.environ["REDIS_PORT"]]
    for pattern in _LOOKUPS.get(table, ()):
        keys = subprocess.run([*client, "--scan", "--pattern", pattern],
                              capture_output=True, text=True, timeout=30, check=True).stdout.split()
        if keys:
            subprocess.run([*client, "unlink", *keys], capture_output=True, text=True, timeout=30, check=True)
    if table == "runner":
        time.sleep(_RUNNER_LOCAL_CACHE_SECONDS)


def redis(*args: str) -> str:
    """Run one command on the suite's Redis and return what it printed."""
    client = ["redis-cli", "-h", os.environ["REDIS_HOST"], "-p", os.environ["REDIS_PORT"]]
    return subprocess.run([*client, *args], capture_output=True, text=True, timeout=30,
                          check=True).stdout.strip()


@contextlib.contextmanager
def redis_denied(command: str):
    """Refuse one Redis command to every client until the block ends, as a revoked permission does."""
    mark_used()
    redis("acl", "setuser", "default", f"-{command}")
    try:
        yield
    finally:
        redis("acl", "setuser", "default", f"+{command}")


def forget_failed_auth() -> None:
    """Forget the failed-auth count of every address, so a case starts from zero.

    The counters live in the throttler's own Redis database.
    """
    for key in redis("-n", "1", "--scan", "--pattern", "*failed-auth*").split():
        redis("-n", "1", "unlink", key)


@contextlib.contextmanager
def rows_changed(table: str, where: str, **columns):
    """Change columns of the rows ``where`` selects and restore them on exit.

    Yields the values of ``columns`` each row had before, as text or ``None``,
    in the order the table's primary key sorts them. Rows are restored by
    primary key and cast back to their column types, so a row the application
    updates meanwhile, such as a Runner heartbeat, is still found and a value
    of any type comes back as it was. Identifiers are code.

    A change on ``organization`` restarts the API, which keeps one in its
    process for a minute.
    """
    mark_used()
    assert _IDENTIFIER.match(table) and columns, (table, columns)
    assert all(_IDENTIFIER.match(name) for name in columns), columns
    types = column_types(table)
    assert all(name in types for name in columns), columns
    key = primary_key(table)
    names = key + list(columns)
    quoted = [f'"{name}"' for name in names]
    saved = psql(
        "select coalesce(json_agg(t.v order by t.k), '[]') from (select json_build_array("
        + ", ".join(f"{name}::text" for name in quoted) + ") as v, " + quoted[0] + " as k "
        + f"from {table} where {where}) t"
    )[0][0]
    before = json.loads(saved)

    def write(assignments: str, condition: str) -> None:
        psql(f"update {table} set {assignments} where {condition}")
        drop_lookups(table)
        if table == "organization":
            _restart({"api": {}})

    try:
        write(", ".join(f'"{name}" = {_literal(value)}' for name, value in columns.items()), where)
        yield [row[len(key):] for row in before]
    finally:
        for row in before:
            saved = {name: "null" if value is None else "'" + value.replace("'", "''") + f"'::{types[name]}"
                     for name, value in zip(names, row)}
            write(", ".join(f'"{name}" = {saved[name]}' for name in columns),
                  " and ".join(f"{quoted[index]} = {saved[name]}" for index, name in enumerate(key)))


def _sql_name(name: str) -> str:
    """Quote a name as ``regclass`` prints it, such as ``box``, ``"user"`` or ``cloud_app.apps``."""
    return ".".join('"' + part.strip('"').replace('"', '""') + '"' for part in name.split("."))


def _regclass(name: str) -> str:
    """``regclass`` constant of a table, by the name ``_sql_name`` quotes."""
    return "to_regclass('" + _sql_name(name).replace("'", "''") + "')"


def _stage_name() -> str:
    """A fresh table of the ``e2e_fault`` schema, where a fault keeps rows until it ends."""
    return _sql_name("e2e_fault.s" + secrets.token_hex(8))


def _columns(names: str) -> str:
    """The column names ``_following_rows`` joins by commas, each quoted."""
    return ", ".join('"' + name + '"' for name in names.split(","))


def _following_rows(table: str) -> list[tuple[str, str, str, str]]:
    """The rows that leave with a deleted row of ``table``, breadth first from it.

    Each is (the table holding its parents, its table, its columns, the parents' columns) for
    every foreign key from ``table`` on down whose action is a cascade, a set-default or a
    set-null.
    """
    edges: dict[str, list[tuple[str, str, str]]] = {}
    for parent, child, columns, parent_columns in psql(
        "select c.confrelid::regclass::text, c.conrelid::regclass::text, cols.child, cols.parent "
        "from pg_constraint c cross join lateral ("
        "select string_agg(a.attname, ',' order by o.ord) as child, "
        "string_agg(p.attname, ',' order by o.ord) as parent "
        "from unnest(c.conkey, c.confkey) with ordinality as o(attnum, pattnum, ord) "
        "join pg_attribute a on a.attrelid = c.conrelid and a.attnum = o.attnum "
        "join pg_attribute p on p.attrelid = c.confrelid and p.attnum = o.pattnum) cols "
        "where c.contype = 'f' and c.confdeltype in ('c', 'd', 'u')"
    ):
        edges.setdefault(parent, []).append((child, columns, parent_columns))
    following: list[tuple[str, str, str, str]] = []
    seen, frontier = {table}, [table]
    while frontier:
        behind = []
        for parent in frontier:
            for child, columns, parent_columns in edges.get(parent, []):
                following.append((parent, child, columns, parent_columns))
                if child not in seen:
                    seen.add(child)
                    behind.append(child)
        frontier = behind
    return following


@contextlib.contextmanager
def rows_removed(table: str, where: str, *, cached: bool = True):
    """Delete the rows ``where`` selects and put them back on exit, with what went with them.

    A delete that cascades takes the rows referencing them along, and a set-null or set-default
    foreign key blanks its column: each such row is saved and restored too. A foreign key that
    refuses the delete fails the statement, and the case with it, before anything is gone.
    ``cached`` false leaves what the API cached about the rows in place until the block ends.
    """
    mark_used()
    assert _IDENTIFIER.match(table), table
    psql("create schema if not exists e2e_fault")
    root = _stage_name()
    psql(f"create table {root} as select * from {table} where {where}")
    staged = [(table, root)]
    stages = {table: [root]}
    try:
        for parent, child, columns, parent_columns in _following_rows(table):
            parents = " union ".join(
                f"select {_columns(parent_columns)} from {stage}" for stage in stages[parent])
            stage = _stage_name()
            psql(f"create table {stage} as select t.* from {_sql_name(child)} t "
                 f"where ({_columns(columns)}) in ({parents})")
            stages.setdefault(child, []).append(stage)
            staged.append((child, stage))
        psql(f"delete from {table} where {where}")
        if cached:
            drop_lookups(table)
        yield
    finally:
        try:
            for child, stage in staged:
                key = primary_key(child)
                columns = [column for column, in psql(
                    "select a.attname from pg_attribute a "
                    f"where a.attrelid = {_regclass(child)} and a.attnum > 0 "
                    "and not a.attisdropped and a.attgenerated = ''")]
                changes = ", ".join(f'"{column}" = excluded."{column}"' for column in columns if column not in key)
                conflict = f"on conflict ({', '.join(f'"{column}"' for column in key)})"
                psql(f"insert into {_sql_name(child)} select * from {stage} {conflict} "
                     + (f"do update set {changes}" if changes else "do nothing"))
        finally:
            for _, stage in staged:
                psql(f"drop table {stage}")
            drop_lookups(table)


@contextlib.contextmanager
def state_outside_enum(label: str = "e2e_unclassified"):
    """Let Box rows hold a state the application does not know, as a drift between database and code would.

    PostgreSQL cannot drop an enum label, so the fault adds none. It renames a label that no row
    holds and no index or constraint names to ``label``, and renames it back once the block ends:
    the type is then as it was. It wraps ``rows_changed``, never the other way round, so no row
    holds ``label`` when the label goes back.
    """
    mark_used()
    assert _IDENTIFIER.match(label), label
    labels = psql("select enum_range(null::box_state_enum)")[0][0].strip("{}").split(",")
    assert label not in labels, f"{label} is already a label of box_state_enum"
    columns = psql(
        "select table_name, column_name from information_schema.columns "
        "where table_schema = 'public' and udt_name = 'box_state_enum'")
    tables = sorted({table for table, _ in columns})
    held = {row[0] for table, column in columns
            for row in psql(f'select distinct "{column}"::text from "{table}"')}
    named = " ".join(
        row[0]
        for row in psql(
            "select indexdef from pg_indexes where schemaname = 'public' and tablename in ("
            + ", ".join(_literal(table) for table in tables)
            + ") union all select pg_get_constraintdef(oid) from pg_constraint where conrelid in ("
            + ", ".join(_literal(table) + "::regclass" for table in tables)
            + ")"))
    spare = next((name for name in reversed(labels) if name not in held and f"'{name}'" not in named), None)
    assert spare, "every state is held by a row or named by an index or constraint"
    psql(f"alter type box_state_enum rename value '{spare}' to '{label}'")
    try:
        yield
    finally:
        psql(f"alter type box_state_enum rename value '{label}' to '{spare}'")


@contextlib.contextmanager
def query_fails(table: str, event: str = "UPDATE", *, sqlstate: str = "08006", when: str | None = None):
    """Make every ``event`` statement on ``table`` fail until the block ends.

    A trigger raises with ``sqlstate`` for each affected row, as a failing
    dependency would. ``when`` is a SQL expression on ``OLD`` and ``NEW`` that
    limits which rows fail.
    """
    mark_used()
    assert _IDENTIFIER.match(table) and event in ("INSERT", "UPDATE", "DELETE"), (table, event)
    function = f"e2e_query_fails_{table}"
    psql(
        f"create or replace function {function}() returns trigger language plpgsql as $$ "
        f"begin raise exception 'injected fault' using errcode = '{sqlstate}'; end $$; "
        f"drop trigger if exists e2e_query_fails on {table}; "
        f"create trigger e2e_query_fails before {event} on {table} for each row "
        + (f"when ({when}) " if when else "") + f"execute function {function}();"
    )
    try:
        yield
    finally:
        psql(f"drop trigger if exists e2e_query_fails on {table}; drop function if exists {function}()")


# ─── Dependency containers ────────────────────────────────────────────────────


class Stack:
    """The Compose project the launcher started for this checkout."""

    def __init__(self) -> None:
        self.compose_env = {key: value for key, value in os.environ.items() if key not in _ENGINE_KEYS}
        selection = STATE / "compose-engine.json"
        if selection.exists():
            self.compose_env.update(json.loads(selection.read_text()))
        self.project = ""
        for line in (STATE / ".env").read_text().splitlines():
            if line.startswith("COMPOSE_PROJECT_NAME="):
                self.project = line.split("=", 1)[1]
        binary = shutil.which("docker-compose")
        self.compose = [binary] if binary else ["docker", "compose"]

    def compose_run(self, *args: str) -> str:
        command = [
            *self.compose, "-p", self.project, "--project-directory", str(LAUNCHER.parents[2]),
            "-f", str(LAUNCHER.parent / "compose.yaml"), "--env-file", str(STATE / ".env"), *args,
        ]
        result = subprocess.run(command, env=self.compose_env, capture_output=True, text=True,
                                timeout=240, check=False)
        assert result.returncode == 0, f"compose {' '.join(args)} failed: {result.stderr.strip()[-600:]}"
        return result.stdout

    def container(self, service: str) -> str:
        return f"{self.project}-{service}-1"


def dependency_ready(service: str) -> bool:
    """Whether a dependency answers, as the services need it to."""
    if service == "postgres":
        return psql("select 1") == [["1"]]
    if service == "redis":
        result = subprocess.run(
            ["redis-cli", "-h", os.environ["REDIS_HOST"], "-p", os.environ["REDIS_PORT"], "ping"],
            capture_output=True, text=True, timeout=10, check=False,
        )
        return result.stdout.strip() == "PONG"
    target = urlsplit({
        "rustfs": os.environ["S3_ENDPOINT"],
        "rauthy": os.environ["OIDC_ISSUER_BASE_URL"],
        "registry": os.environ["INTERNAL_REGISTRY_URL"],
    }[service])
    try:
        with socket.create_connection((target.hostname, target.port or 80), timeout=2):
            return True
    except OSError:
        return False


def _recover_dependency(stack: Stack, service: str) -> None:
    """Recreate a stopped container and wait until the stack uses it again.

    A started container does not do on a rootless Podman host: its published
    port is not forwarded again. Compose recreates the container with the same
    volume, which restores the port there and is a no-op elsewhere.
    """
    stack.compose_run("up", "-d", "--force-recreate", service)
    wait_until(lambda: dependency_ready(service), service, 120)
    wait_until(lambda: request_full("GET", auth_context().v1("boxes"), timeout=10).status == 200, "the API", 60)


@contextlib.contextmanager
def dependency_down(service: str):
    """Stop one dependency container until the block ends: connections are refused."""
    mark_used()
    assert service in DEPENDENCIES, service
    stack = Stack()
    stack.compose_run("stop", "--timeout", "5", service)
    try:
        yield
    finally:
        _recover_dependency(stack, service)


@contextlib.contextmanager
def dependency_paused(service: str):
    """Freeze one dependency container until the block ends: connections stay open and never answer."""
    mark_used()
    assert service in DEPENDENCIES, service
    stack = Stack()
    container = stack.container(service)
    assert container, f"the {service} container is not created"
    subprocess.run(["docker", "pause", container], env=stack.compose_env,
                   capture_output=True, timeout=60, check=True)
    try:
        yield
    finally:
        subprocess.run(["docker", "unpause", container], env=stack.compose_env,
                       capture_output=True, timeout=60, check=True)


# ─── Host service configuration ───────────────────────────────────────────────


def _restart(changes: dict[str, dict[str, str]]) -> None:
    """Restart host services through the launcher, which owns the stack."""
    command = [sys.executable, str(LAUNCHER), "restart"]
    for service, overrides in changes.items():
        command += ["--service", service]
        command += [item for name, value in overrides.items() for item in ("--set", f"{name}={value}")]
    inherited = os.environ.get("BOXLITE_E2E_LOCK_FD")
    result = subprocess.run(
        command, capture_output=True, text=True, timeout=900, check=False,
        pass_fds=(int(inherited),) if inherited else (),
    )
    assert result.returncode == 0, "the launcher could not restart services:\n" + "".join(
        part[-2000:] for part in (result.stdout, result.stderr))


@contextlib.contextmanager
def service_config(**changes: dict[str, str]):
    """Restart host services with a changed environment until the block ends.

    ``api={...}``, ``runner={...}``, ``proxy={...}`` or ``registry_proxy={...}``
    name the service and the environment changes it is started with. Each
    service only has to answer under the fault; on exit all are healthy again.
    """
    mark_used()
    assert changes and all(value for value in changes.values()), changes
    faulted = {name.replace("_", "-"): dict(value) for name, value in changes.items()}
    assert set(faulted) <= set(SERVICES), faulted
    _restart(faulted)
    try:
        yield
    finally:
        _restart({service: {} for service in faulted})


# ─── Runner scheduling ────────────────────────────────────────────────────────


def runner_row(name: str = RUNNER_NAME) -> dict[str, str]:
    rows = psql("select id, state, region, class, case when unschedulable then 'true' else 'false' end "
                "from runner where name = " + _literal(name))
    assert rows, f"Runner {name!r} is not registered"
    return dict(zip(("id", "state", "region", "class", "unschedulable"), rows[0]))


def _patch_scheduling(runner_id: str, changes: dict) -> None:
    reply = request_full("PATCH", f"admin/runners/{runner_id}/scheduling", body=changes, timeout=30)
    assert reply.status == 200, f"scheduling change failed: {reply}"
    drop_lookups("runner")


@contextlib.contextmanager
def runner_unschedulable():
    """Take the real Runner out of scheduling; no Runner is available to a new Box."""
    mark_used()
    runner_id = runner_row()["id"]
    _patch_scheduling(runner_id, {"unschedulable": True})
    try:
        yield
    finally:
        _patch_scheduling(runner_id, {"unschedulable": False})


# ─── Box shim processes ───────────────────────────────────────────────────────


def runner_home() -> Path:
    """The runtime home the Runner was started with, where its database and Box directories live."""
    return Path(os.environ["BOXLITE_HOME_DIR"])


def shim_pid(box_id: str) -> int:
    """The PID at the root of the Box's process tree, as the Runner recorded it.

    The Runner knows a Box by its API ID; its runtime keeps an ID of its own
    and records the root PID in its database.
    """
    database = runner_home() / "db" / "boxlite.db"
    with sqlite3.connect(f"file:{database}?mode=ro", uri=True) as db:
        row = db.execute(
            "SELECT s.pid FROM box_config c JOIN box_state s ON c.id = s.id WHERE c.name = ?", (box_id,)
        ).fetchone()
    assert row and row[0], f"Box {box_id} has no process the Runner knows"
    return row[0]


def _shims(box_id: str) -> list[int]:
    """The Box's shim processes: those running the Box under the root's sandbox."""
    found, stack = [], [shim_pid(box_id)]
    while stack:
        pid = stack.pop()
        try:
            argv = Path(f"/proc/{pid}/cmdline").read_bytes().split(b"\0")
            stack.extend(int(child) for child in Path(f"/proc/{pid}/task/{pid}/children").read_text().split())
        except OSError:
            continue
        if argv and Path(os.fsdecode(argv[0])).name == "boxlite-shim":
            found.append(pid)
    assert found, f"Box {box_id} has no shim process"
    return found


@contextlib.contextmanager
def shim_frozen(box_id: str):
    """SIGSTOP the Box's shim until the block ends: it stays alive and never answers."""
    mark_used()
    shims = _shims(box_id)
    for pid in shims:
        os.kill(pid, signal.SIGSTOP)
    try:
        yield
    finally:
        for pid in shims:
            with contextlib.suppress(ProcessLookupError):
                os.kill(pid, signal.SIGCONT)


@contextlib.contextmanager
def runner_frozen():
    """SIGSTOP the Runner until the block ends: it stays registered and sends no heartbeat.

    A heartbeat reports the Runner's own address, so a fault on its row would be undone within
    one heartbeat interval, before the API's process-local copy of the row has expired.
    """
    mark_used()
    pid = json.loads((STATE / "pids.json").read_text())["runner"]["pid"]
    os.kill(pid, signal.SIGSTOP)
    try:
        yield
    finally:
        with contextlib.suppress(ProcessLookupError):
            os.kill(pid, signal.SIGCONT)


def shim_killed(box_id: str) -> None:
    """SIGKILL the Box's shim: its runtime closes and the Box does not run."""
    mark_used()
    for pid in _shims(box_id):
        os.kill(pid, signal.SIGKILL)


def box_processes() -> list[int]:
    """PIDs of the bwrap and shim processes running Boxes out of the Runner's runtime home."""
    home = str(runner_home()).encode()
    pids = []
    for entry in Path("/proc").iterdir():
        if not entry.name.isdigit():
            continue
        try:
            argv = (entry / "cmdline").read_bytes().split(b"\0")
        except OSError:
            continue
        if argv and Path(os.fsdecode(argv[0])).name in ("bwrap", "boxlite-shim") and any(
                home + b"/boxes/" in arg or home + b"/shims/" in arg for arg in argv):
            pids.append(int(entry.name))
    return pids


# ─── A scripted Runner stub ───────────────────────────────────────────────────


@dataclass(frozen=True)
class Complete:
    """Report a job as completed."""

    metadata: dict | None = None


@dataclass(frozen=True)
class Fail:
    """Report a job as failed with the reason a real Runner would record."""

    reason: str
    recoverable: bool = False
    code: str | None = None


@dataclass(frozen=True)
class HttpRequest:
    method: str
    path: str
    headers: dict[str, str]
    body: bytes


@dataclass(frozen=True)
class Reply:
    """Answer an HTTP request with a status, headers and a body."""

    status: int
    body: bytes = b""
    headers: dict[str, str] = field(default_factory=dict)
    content_type: str = "application/json"

    def send(self, connection) -> None:
        head = f"HTTP/1.1 {self.status} X\r\nContent-Type: {self.content_type}\r\n"
        head += "".join(f"{name}: {value}\r\n" for name, value in self.headers.items())
        head += f"Content-Length: {len(self.body)}\r\nConnection: close\r\n\r\n"
        connection.sendall(head.encode() + self.body)


@dataclass(frozen=True)
class Raw:
    """Answer with bytes as they are, including an invalid HTTP response."""

    bytes: bytes

    def send(self, connection) -> None:
        connection.sendall(self.bytes)


@dataclass(frozen=True)
class Silent:
    """Read the request and never answer, until the stub stops."""


@dataclass(frozen=True)
class Closed:
    """Close the connection without answering."""


def error_body(message: str, code: str, type_: str = "ErrInternal") -> bytes:
    """The error envelope a real Runner answers with."""
    return json.dumps({"error": {"message": message, "type": type_, "code": code}}).encode()


class _Handler(http.server.BaseHTTPRequestHandler):
    def answer(self):
        self.server.stub.answer(self)

    do_GET = do_POST = do_PUT = do_PATCH = do_DELETE = do_HEAD = answer

    def log_message(self, format, *args):
        pass


class _Server(http.server.ThreadingHTTPServer):
    daemon_threads = True

    def __init__(self, stub):
        super().__init__(("127.0.0.1", 0), _Handler)
        self.stub = stub


HANDOFFS = STATE / "stub-hands.json"
_MISSING = object()


def _handed() -> dict[str, dict[str, str | None]]:
    return json.loads(HANDOFFS.read_text()) if HANDOFFS.exists() else {}


def _record_handed(stub_id: str, box_id: str, owner: str | None) -> None:
    hands = _handed()
    hands.setdefault(stub_id, {})[box_id] = owner
    HANDOFFS.write_text(json.dumps(hands))


def _forget_handed(stub_id: str, box_id: str) -> None:
    hands = _handed()
    if hands.get(stub_id, {}).pop(box_id, _MISSING) is not _MISSING:
        if hands[stub_id]:
            HANDOFFS.write_text(json.dumps(hands))
        else:
            hands.pop(stub_id)
            if hands:
                HANDOFFS.write_text(json.dumps(hands))
            else:
                HANDOFFS.unlink()


def remove_runner(runner_id: str) -> None:
    """Delete a Runner row; the API only lets one go that cannot be scheduled and has no Boxes."""
    reply = request_full("PATCH", f"admin/runners/{runner_id}/scheduling",
                         body={"unschedulable": True}, timeout=30)
    assert reply.status == 200, f"taking Runner {runner_id} out of scheduling failed: {reply}"
    reply = request_full("DELETE", f"admin/runners/{runner_id}", timeout=30)
    assert reply.status == 204, f"deleting Runner {runner_id} failed: {reply}"


def recover_handed_boxes() -> None:
    """Give back the Boxes a killed session left with a stub Runner.

    Their VMs belong to a real Runner, which cannot see a Box while the stub's
    row names it. A Box created on a stub never had a VM and is dropped.
    """
    if not HANDOFFS.exists():
        return
    for stub_id, boxes in _handed().items():
        for box_id, owner in boxes.items():
            if psql("select 1 from box where id = " + _literal(box_id)):
                psql("delete from box where id = " + _literal(box_id) if owner is None else
                     "update box set \"runnerId\" = " + _literal(owner) + " where id = " + _literal(box_id))
        psql("delete from job where \"runnerId\" = " + _literal(stub_id))
        drop_lookups("box")
    HANDOFFS.unlink()


class StubRunner:
    """A second Runner answering by script.

    The stub creates its own Runner row, appears ready by heartbeat, claims the
    jobs of the Boxes handed to it and reports each as ``on_job`` says. Its
    listener answers the API's exec and attach requests as ``on_http`` says.
    The real Runner keeps serving every other Box.

    ``on_job(job)`` returns ``Complete``, ``Fail`` or ``None`` to claim a job
    and never report it. ``on_http(request)`` returns ``Reply``, ``Raw``,
    ``Silent`` or ``Closed``. A job without a script is completed.

    A Box reaches the stub through ``assigned``, which hands it back before
    the block ends. Only the Runner that started a Box's VM can destroy it: the
    stub can only report a destroy job done, and the real Runner no longer sees
    a Box that is not its own.

    The API gives new Boxes only to a ``schedulable`` stub; otherwise a case
    hands it the Boxes it wants it to serve.
    """

    def __init__(self, on_job=None, on_http=None, *, name: str = "boxlite-e2e-stub", schedulable: bool = False):
        mark_used()
        self.on_job = on_job
        self.on_http = on_http
        self.name = name
        self.schedulable = schedulable
        self.key = "stub-" + secrets.token_hex(16)
        self.id = ""
        self.url = ""
        self.jobs: dict[str, dict] = {}
        self._hands: dict[str, str | None] = {}
        self._held: dict[str, list[str]] = {}
        self._server: _Server | None = None
        self._threads: list[threading.Thread] = []
        self._stopping = threading.Event()

    def __enter__(self) -> Self:
        recover_handed_boxes()
        self._remove_leftovers()
        real = runner_row()
        reply = request_full(
            "POST", "admin/runners",
            body={"name": self.name, "regionId": real["region"], "apiVersion": "2", "apiKey": self.key,
                  "cpu": 8, "memoryGiB": 8, "diskGiB": 16},
            timeout=30,
        )
        assert reply.status == 201, f"creating the stub Runner failed: {reply}"
        self.id = reply.body["runner"]["id"] if "runner" in reply.body else reply.body["id"]
        _patch_scheduling(self.id, {"unschedulable": not self.schedulable})
        self._server = _Server(self)
        self.url = f"http://127.0.0.1:{self._server.server_address[1]}"
        self._serve(self._server.serve_forever, poll_interval=0.2)
        self._serve(self._heartbeat)
        self._serve(self._poll)
        self._call("POST", "runners/healthcheck", self._pulse())
        wait_until(lambda: runner_row(self.name)["state"] == "ready" or None, "the stub registering as ready", 30)
        return self

    def __exit__(self, kind, value, traceback) -> None:
        for box_id in self.boxes():
            self._give_back(box_id)
            self._release(box_id)
        # The Boxes left never had a VM. Whatever the script did to lifecycle
        # jobs, cleanup now destroys them through the stub.
        self.on_job = None
        for box_id in self.boxes():
            request_full("DELETE", auth_context().v1(f"boxes/{box_id}") + "?force=true", timeout=60)
        try:
            wait_until(lambda: not self.boxes(), "the stub's Boxes being destroyed", 60, interval=1)
        except AssertionError:
            psql("delete from box where \"runnerId\" = " + _literal(self.id))
        self._stopping.set()
        if self._server:
            self._server.shutdown()
            self._server.server_close()
        for thread in self._threads:
            thread.join(timeout=30)
        self._remove_leftovers()

    def boxes(self) -> list[str]:
        if not self.id:
            return []
        return [row[0] for row in psql("select id from box where \"runnerId\" = " + _literal(self.id))]

    def _remove_leftovers(self) -> None:
        for runner_id, in psql("select id from runner where name = " + _literal(self.name)):
            psql("delete from job where \"runnerId\" = " + _literal(runner_id))
            psql("delete from box where \"runnerId\" = " + _literal(runner_id))
            remove_runner(runner_id)
        drop_lookups("runner")

    @contextlib.contextmanager
    def assigned(self, box_id: str):
        """Hand a Box to the stub until the block ends.

        The Box's next lifecycle job and its exec and attach requests reach the
        stub. The real Runner leaves the Box's VM alone meanwhile and has the
        Box back before the caller's cleanup can remove it.
        """
        owner = self._runner_of(box_id)
        assert owner != self.id, f"Box {box_id} is already the stub's"
        self._hands[box_id] = owner
        _record_handed(self.id, box_id, owner)
        self._point(box_id, self.id)
        try:
            yield
        finally:
            self._give_back(box_id)

    def _runner_of(self, box_id: str) -> str | None:
        runner_id = psql("select \"runnerId\"::text from box where id = " + _literal(box_id))
        assert runner_id, f"Box {box_id} does not exist"
        return runner_id[0][0] or None

    def _point(self, box_id: str, runner_id: str | None) -> None:
        psql("update box set \"runnerId\" = " + _literal(runner_id) + " where id = " + _literal(box_id))
        drop_lookups("box")

    def _give_back(self, box_id: str) -> None:
        owner = self._hands.pop(box_id, _MISSING)
        if owner is _MISSING:
            return
        _forget_handed(self.id, box_id)
        self._release(box_id)
        if psql("select 1 from box where id = " + _literal(box_id)):
            self._point(box_id, owner)

    def _release(self, box_id: str) -> None:
        """Fail the jobs held for ``box_id``: a Box that leaves the stub has no job in flight."""
        for job_id in self._held.pop(box_id, []):
            self._call("POST", f"jobs/{job_id}/status", {
                "status": "FAILED",
                "errorMessage": json.dumps({"errorReason": "The Runner stopped serving the Box",
                                            "recoverable": False, "code": "engine_unavailable"})})

    def _serve(self, target, **options) -> None:
        thread = threading.Thread(target=target, kwargs=options, daemon=True)
        thread.start()
        self._threads.append(thread)

    def _call(self, method: str, path: str, body: dict | None = None, *, timeout: float = 20):
        return request_full(method, path, body=body, token=self.key, timeout=timeout,
                            headers={"X-BoxLite-Source": "runner"})

    def _pulse(self) -> dict:
        return {
            "appVersion": "v0.0.0-stub", "apiUrl": self.url, "proxyUrl": self.url, "domain": "127.0.0.1",
            "capabilities": ["sync-exec"],
            "serviceHealth": [{"serviceName": "boxlite", "healthy": True}],
            "metrics": {
                "currentCpuLoadAverage": 0.1, "currentCpuUsagePercentage": 1, "currentMemoryUsagePercentage": 1,
                "currentDiskUsagePercentage": 1, "currentAllocatedCpu": 0, "currentAllocatedMemoryGiB": 0,
                "currentAllocatedDiskGiB": 0, "currentStartedBoxes": 0, "cpu": 8, "memoryGiB": 8, "diskGiB": 16,
            },
        }

    def _heartbeat(self) -> None:
        while not self._stopping.wait(10):
            self._call("POST", "runners/healthcheck", self._pulse())

    def _poll(self) -> None:
        while not self._stopping.is_set():
            try:
                reply = self._call("GET", "jobs/poll?timeout=5&limit=10", timeout=20)
            except (OSError, ValueError):
                self._stopping.wait(1)
                continue
            if reply.status == 200 and isinstance(reply.body, dict):
                for job in reply.body.get("jobs", []):
                    self.jobs[job["id"]] = job
                    threading.Thread(target=self._run_job, args=(job,), daemon=True).start()

    def _run_job(self, job: dict) -> None:
        outcome = self.on_job(job) if self.on_job else Complete()
        if isinstance(outcome, Complete):
            body = {"status": "COMPLETED",
                    "resultMetadata": json.dumps(outcome.metadata or {"daemonVersion": "v0.0.0-stub"})}
        elif isinstance(outcome, Fail):
            reason = {"errorReason": outcome.reason, "recoverable": outcome.recoverable}
            if outcome.code:
                reason["code"] = outcome.code
            body = {"status": "FAILED", "errorMessage": json.dumps(reason)}
        else:
            self._held.setdefault(job["resourceId"], []).append(job["id"])
            return
        self._call("POST", f"jobs/{job['id']}/status", body)

    def wait_job(self, job_type: str, resource: str | None = None, timeout: float = 60) -> dict:
        """Return the first claimed job of ``job_type``, for ``resource`` if given."""
        return wait_until(
            lambda: next((job for job in self.jobs.values()
                          if job["type"] == job_type and resource in (None, job["resourceId"])), None),
            f"a {job_type} job for {resource} reaching the stub", timeout)

    def answer(self, handler) -> None:
        length = int(handler.headers.get("Content-Length") or 0)
        request = HttpRequest(
            handler.command, handler.path, {name.lower(): value for name, value in handler.headers.items()},
            handler.rfile.read(length) if length else b"",
        )
        outcome = self.on_http(request) if self.on_http else None
        if isinstance(outcome, Silent):
            self._stopping.wait()
        elif not isinstance(outcome, Closed):
            (outcome or Reply(500, error_body("stub has no script", "internal"))).send(handler.connection)
        handler.close_connection = True
        handler.connection.close()

# ─── Health ───────────────────────────────────────────────────────────────────


def assert_stack_healthy() -> None:
    """Fail when a fault outlived its case.

    Every dependency answers, the API serves, the real Runner is ready and
    schedulable, and no service is left in a fault configuration.
    """
    for service in DEPENDENCIES:
        assert dependency_ready(service), f"{service} is down"
    reply = request_full("GET", auth_context().v1("boxes"), timeout=10)
    assert reply.status == 200, f"the API is not serving: {reply}"
    runner = runner_row()
    assert runner["state"] == "ready" and runner["unschedulable"] == "false", f"the Runner is not back: {runner}"
    assert not (STATE / "fault.json").exists(), "a host service is still in a fault configuration"
    assert not HANDOFFS.exists(), "a Box is still handed to a stub Runner"
