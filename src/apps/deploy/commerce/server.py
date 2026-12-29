"""Single-organisation Commerce test double. Only the API's network namespace can reach it."""
from collections import OrderedDict
from datetime import datetime, timezone
import hashlib
import hmac
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import os
import re
from threading import Lock
from uuid import UUID

PORT = 17880
USAGE = "/internal/usage-events"
SNAPSHOT = "/internal/allocation-snapshot"
MAX_BYTES = {USAGE: 1024 * 1024, SNAPSHOT: 64 * 1024 * 1024}
PLAN = "ultra-test"
MAX_ROWS = 100_000


def timestamp(value):
    if not isinstance(value, str) or not re.fullmatch(r"[0-9-]{10}T[0-9:]{8}\.[0-9]{3}Z", value):
        raise ValueError("invalid UTC time")
    return datetime.fromisoformat(value[:-1])


def validate(row, org):
    if not isinstance(row, dict) or row.get("organizationId") != org or row.get("region") != "us-east5":
        raise ValueError("unexpected owner")
    if not isinstance(row.get("boxId"), str) or not 0 < len(row["boxId"].strip()) <= 200:
        raise ValueError("invalid Box")
    for field in ("cpu", "gpu", "mem", "disk"):
        if not isinstance(row[field], str) or not re.fullmatch(r"[0-9]{1,16}(\.[0-9]{1,12})?", row[field]):
            raise ValueError("invalid meter quantity")
    return timestamp(row["startAt"])


class Commerce:
    def __init__(self, env, record=print):
        self.org = env["CP_COMMERCE_ORGANIZATION_ID"]
        token = env["CP_COMMERCE_TOKEN"]
        if (env["CP_ENV"] != "ultra" or str(UUID(self.org)) != self.org or not UUID(self.org).int
                or not re.fullmatch(r"[A-Za-z0-9_-]{32,128}", token)):
            raise ValueError("invalid ultra Commerce identity")
        self.auth = ("Bearer " + token).encode("ascii")

        def limit(key, default):
            n = int(env.get("CP_MOCK_" + key, default))
            if not 0 < n <= 2**53 - 1:
                raise ValueError("invalid test grant")
            return n

        self.catalog = [{"id": PLAN, "concurrencyLimit": limit("BOX_COUNT", MAX_ROWS)}]
        self.plan = {"plan": {"planId": PLAN, "entitlements": "active", "perBoxLimits": {
            "maxCpuPerBox": limit("BOX_CPU", 8), "maxMemoryPerBox": limit("BOX_MEMORY_GIB", 32),
            "maxDiskPerBox": limit("BOX_DISK_GIB", 100)}}}
        self._record = record
        self._record_lock = Lock()
        self.seen = OrderedDict()
        self.last_snapshot = None
        self.writes = {USAGE: Lock(), SNAPSHOT: Lock()}

    def record(self, **fields):
        # A snapshot and an event batch can finish on different threads.
        with self._record_lock:
            self._record(json.dumps(fields))

    def read(self, path):
        if path == "/plan":
            return self.catalog
        if path == f"/organization/{self.org}/plan":
            return self.plan
        if path == "/internal/billing-states":
            return [{"organizationId": self.org, "billingState": "POSITIVE",
                     "evaluatedAt": datetime.now(timezone.utc).isoformat()}]
        return None

    def usage(self, body):
        events = body["events"]
        if not isinstance(events, list) or not 1 <= len(events) <= 512:
            raise ValueError("invalid batch")
        new = {}
        for row in events:
            if (validate(row, self.org) > timestamp(row["endAt"]) or type(row["schemaVersion"]) is not int
                    or row["schemaVersion"] != 1 or not re.fullmatch("[a-f0-9]{64}", row["eventKey"])):
                raise ValueError("invalid interval")
            # The API computes eventKey before rounding memory. Identify a replay
            # by the supplied key and check the delivered payload separately.
            key = row["eventKey"]
            digest = hashlib.sha256(json.dumps(row, sort_keys=True).encode()).digest()
            known = self.seen.get(key, new.get(key))
            if known and known != digest:
                raise ValueError("conflicting event")
            if not known:
                new[key] = digest
        self.record(kind="mock-usage", received=len(events), accepted=len(new),
                    duplicates=len(events) - len(new), eventKeys=list(new))
        self.seen.update(new)
        while len(self.seen) > MAX_ROWS:
            self.seen.popitem(last=False)

    def snapshot(self, body):
        at, rows = timestamp(body["asOf"]), body["allocations"]
        if not isinstance(rows, list) or len(rows) > MAX_ROWS:
            raise ValueError("invalid snapshot")
        for row in rows:
            if validate(row, self.org) > at:
                raise ValueError("future allocation")
        if self.last_snapshot is not None and at <= self.last_snapshot:
            raise ValueError("stale snapshot")
        self.record(kind="mock-allocation", asOf=body["asOf"], open=len(rows))
        self.last_snapshot = at


class Handler(BaseHTTPRequestHandler):
    def log_message(self, *args):
        # Default request logs include organization IDs and arbitrary paths.
        return

    def reply(self, code, value=None):
        raw = json.dumps(value).encode() if value is not None else b""
        self.send_response(code)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(raw)))
        self.end_headers()
        self.wfile.write(raw)

    def handle_request(self):
        service = self.server.service
        auth = self.headers.get_all("Authorization", [])
        if len(auth) != 1 or not hmac.compare_digest(auth[0].encode("latin1"), service.auth):
            return self.reply(401)
        if self.command == "GET":
            value = service.read(self.path)
            return self.reply(200 if value else 404, value)
        if self.path not in MAX_BYTES:
            return self.reply(404)
        lengths = self.headers.get_all("Content-Length", [])
        if (self.headers.get("Transfer-Encoding") or len(lengths) != 1
                or not re.fullmatch(r"[0-9]{1,9}", lengths[0])
                or self.headers.get_content_type() != "application/json"):
            return self.reply(400)
        size = int(lengths[0])
        if size > MAX_BYTES[self.path]:
            return self.reply(413)
        # Bound the memory used by snapshots without serializing plan checks.
        lock = service.writes[self.path]
        if not lock.acquire(blocking=False):
            return self.reply(503)
        try:
            raw = self.rfile.read(size)
            if len(raw) != size:
                return self.reply(400)
            body = json.loads(raw)
            if self.path == USAGE:
                service.usage(body)
            else:
                service.snapshot(body)
        except (ValueError, TypeError, KeyError, RecursionError):
            return self.reply(400)
        finally:
            lock.release()
        return self.reply(204)

    do_GET = do_POST = handle_request


class Server(ThreadingHTTPServer):
    def __init__(self, service, port=PORT):
        self.service = service
        super().__init__(("127.0.0.1", port), Handler)

    def get_request(self):
        sock, address = super().get_request()
        sock.settimeout(10)
        return sock, address


if __name__ == "__main__":
    with Server(Commerce(os.environ)) as server:
        server.serve_forever()
