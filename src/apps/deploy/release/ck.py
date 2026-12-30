"""One bounded HTTPS request under a dedicated ClickHouse reader per OS Login query."""
import hashlib
import http.client
import json
import os
from pathlib import Path
import re
import socket
import ssl
import stat
import time
import uuid

from release import candidate, plan
from release.ck_discovery import private_ip

CONFIG = Path("/etc/boxlite-ck.json")
AUDIT = Path("/var/lib/boxlite-management/home/ck-audit.jsonl")
HOST = "clickhouse.ultra.svc.cluster.local"
USER = "cpctrl_reader"
MAX_SQL = 64 * 1024
MAX_RESULT = 2 * 1024 * 1024
MAX_ROWS = 5000


def validate_sql(sql):
    # Parsing and authorization belong to the server, including for nested
    # subqueries, table functions and per-query settings.
    if (not isinstance(sql, str) or not sql.strip() or "\0" in sql
            or len(sql.encode()) > MAX_SQL):
        raise ValueError("expected one UTF-8 statement up to 64 KiB")
    return sql


def config(uid, instance):
    with os.fdopen(os.open(CONFIG, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK), "rb") as f:
        info = os.fstat(f.fileno())
        if (not stat.S_ISREG(info.st_mode) or info.st_uid or info.st_gid != os.getegid()
                or stat.S_IMODE(info.st_mode) != 0o640 or info.st_size > 16384):
            raise ValueError("unsafe reader configuration")
        doc = json.load(f, object_pairs_hook=candidate.distinct)
    if (set(doc) - {"auto"} != {"instance", "ip", "ca", "password", "uids"} or doc["instance"] != instance
            or type(doc.get("auto", False)) is not bool
            or not re.fullmatch(r"[1-9][0-9]{0,19}", instance)
            or not re.fullmatch("[a-f0-9]{64}", doc["password"])
            or not isinstance(doc["uids"], list) or uid not in doc["uids"]
            or any(type(v) is not int or not 0 < v < 2**32-1 for v in doc["uids"])):
        raise PermissionError("operator not authorized")
    private_ip(doc["ip"])
    return doc


class Connection(http.client.HTTPSConnection):
    """Dial only the configured private IP. Bind SNI and validation to the ultra service."""
    def __init__(self, settings):
        ctx = ssl.SSLContext(ssl.PROTOCOL_TLS_CLIENT)
        ctx.load_verify_locations(cadata=settings["ca"])
        super().__init__(HOST, port=8443, timeout=15, context=ctx)
        self.address = private_ip(settings["ip"])

    def connect(self):
        raw = socket.create_connection((self.address, self.port), timeout=self.timeout)
        try:
            self.sock = self._context.wrap_socket(raw, server_hostname=HOST)
        except BaseException:
            raw.close()
            raise


def query(settings, sql, qid):
    conn = Connection(settings)
    try:
        headers = {"X-ClickHouse-User": USER, "X-ClickHouse-Key": settings["password"],
                   "X-ClickHouse-Query-Id": qid, "Content-Type": "text/plain; charset=utf-8"}
        path = "/?database=otel&default_format=JSONCompact&wait_end_of_query=1"
        conn.request("POST", path, body=validate_sql(sql).encode(), headers=headers)
        response = conn.getresponse()
        code = response.getheader("X-ClickHouse-Exception-Code")
        if response.status != 200 or code:
            # The response body may echo arbitrary SQL, database values or paths.
            number = int(code) if code and re.fullmatch("[0-9]{1,6}", code) else None
            errors = {47: "UNKNOWN_COLUMN", 60: "UNKNOWN_TABLE", 62: "SYNTAX_ERROR",
                      159: "QUERY_TIMEOUT", 164: "READ_ONLY", 241: "MEMORY_LIMIT",
                      396: "RESULT_LIMIT", 497: "ACCESS_DENIED", 516: "AUTHENTICATION_FAILED"}
            return dict(status="BLOCKED", reason=errors.get(number, "CLICKHOUSE_REJECTED"), code=number)
        if response.getheader("X-ClickHouse-Query-Id") != qid:
            raise ValueError("unverified query response")
        raw = response.read(MAX_RESULT + 1)
        if len(raw) > MAX_RESULT:
            return dict(status="BLOCKED", reason="RESULT_TOO_LARGE")
        try:
            data = json.loads(raw, object_pairs_hook=candidate.distinct)
            rows = data["data"]
            columns = [item["name"] for item in data["meta"]]
            if ("exception" in data or not all(isinstance(c, str) for c in columns)
                    or not isinstance(rows, list) or data["rows"] != len(rows) or len(rows) > MAX_ROWS
                    or any(not isinstance(row, list) or len(row) != len(columns) for row in rows)):
                raise ValueError("invalid result")
            result = dict(status="VERIFIED", columns=columns, rows=rows)
            plan.canonical(result)
            return result
        except (ValueError, KeyError, TypeError, RecursionError):
            return dict(status="BLOCKED", reason="INVALID_RESULT_USE_DEFAULT_FORMAT")
    finally:
        conn.close()


def audit(**fields):
    flags = os.O_WRONLY | os.O_APPEND | os.O_CREAT | os.O_NOFOLLOW | os.O_NONBLOCK
    fd = os.open(AUDIT, flags, 0o600)
    try:
        info = os.fstat(fd)
        if not stat.S_ISREG(info.st_mode) or info.st_uid != os.getuid() or info.st_mode & 0o077:
            raise ValueError("unsafe query audit")
        raw = plan.canonical(dict(fields, time_ns=time.time_ns())) + b"\n"
        if os.write(fd, raw) != len(raw):
            raise OSError("short audit write")
        os.fsync(fd)
    finally:
        os.close(fd)


def serve(source):
    from cpctrl import management
    host = management.verify_host()
    uid = management.login_uid()
    qid = str(uuid.uuid4())
    start = time.monotonic_ns()
    event = dict(operator_uid=uid, query_id=qid)
    stage = "READER_NOT_CONFIGURED"
    result = dict(status="BLOCKED", reason=stage)
    try:
        settings = config(uid, host)
        stage = "INVALID_QUERY_REQUEST"
        raw = source.read(2 * MAX_SQL + 1024)
        if len(raw) >= 2 * MAX_SQL + 1024:
            raise ValueError("oversized request")
        request = json.loads(raw, object_pairs_hook=candidate.distinct)
        if set(request) != {"manifest", "sql"} or request["manifest"] != os.environ["CP_MANAGEMENT_SHA256"]:
            raise ValueError("management tool changed")
        sql = validate_sql(request["sql"])
        event.update(sql_sha256=hashlib.sha256(sql.encode()).hexdigest())
        if settings.get("auto"):
            from release import ck_discovery
            stage = "READER_DISCOVERY_FAILED"
            settings = dict(settings, ip=ck_discovery.managed(os.environ["CP_ULTRA_PROJECT"]))
        stage = "AUDIT_UNAVAILABLE"
        audit(**event, outcome="STARTED")
        stage = "READER_CONNECTION_FAILED"
        result = query(settings, sql, qid)
    except PermissionError:
        result = dict(status="BLOCKED", reason="READER_ACCESS_DENIED")
    except (OSError, http.client.HTTPException, ValueError, LookupError, TypeError, RecursionError):
        result = dict(status="BLOCKED", reason=stage)
    elapsed = (time.monotonic_ns() - start) // 1000
    audit(**event, outcome=result.get("reason", result["status"]), rows=len(result.get("rows", [])), elapsed_us=elapsed)
    return dict(result, query_id=qid, elapsed_us=elapsed)
