"""Exercise the exact loopback protocol used by cp-commerce."""
from datetime import datetime
from hashlib import sha256
from http.client import HTTPConnection
import json
import secrets
from threading import Thread
from unittest import TestCase
from uuid import uuid4

from commerce import server, workload
from kubernetes import manifests
from test_components import candidate, request, stacks


def identity():
    return dict(CP_COMMERCE_TOKEN=secrets.token_urlsafe(32), CP_ENV="ultra",
                CP_COMMERCE_ORGANIZATION_ID=str(uuid4()))


class CommerceProtocol(TestCase):
    def setUp(self):
        self.env = identity()
        self.start_server(self.env)

    def start_server(self, env):
        self.logs = []
        self.service = server.Commerce(env, self.logs.append)
        listener = self.enterContext(server.Server(self.service, 0))
        self.address = listener.server_address
        thread = Thread(target=listener.serve_forever, args=(.02,), daemon=True)
        thread.start()
        self.addCleanup(thread.join)
        self.addCleanup(listener.shutdown)
        self.header = {"Authorization": "Bearer " + env["CP_COMMERCE_TOKEN"]}
        self.row = dict(organizationId=self.service.org, boxId="test00000001", region="us-east5",
                        startAt="2026-08-01T00:00:00.000Z", cpu="2", gpu="0", mem="4", disk="10")
        self.end = "2026-08-01T01:00:00.000Z"
        self.event = dict(self.row, endAt=self.end, schemaVersion=1, eventKey=secrets.token_hex(32))

    def send(self, path, body=None, headers=None, want=200):
        client = HTTPConnection(*self.address, timeout=8)
        try:
            req = dict(self.header if headers is None else headers)
            req["Content-Type"] = "application/json"
            client.request("GET" if body is None else "POST", path,
                           None if body is None else json.dumps(body), req)
            response = client.getresponse()
            self.assertEqual(response.status, want)
            raw = response.read()
            return json.loads(raw) if raw else None
        finally:
            client.close()

    def test_static_grant_and_authentication(self):
        self.assertEqual(self.address[0], "127.0.0.1")
        for bad in ({"CP_ENV": "stage"}, {"CP_COMMERCE_TOKEN": ""}, {"CP_MOCK_BOX_CPU": "0"},
                    {"CP_COMMERCE_ORGANIZATION_ID": "invalid"}):
            with self.assertRaises(ValueError):
                server.Commerce(dict(self.env, **bad))
        self.send("/plan", headers={}, want=401)
        self.send(server.USAGE, {"events": [self.event]}, headers={"Authorization": "Bearer wrong"}, want=401)
        self.assertEqual(self.logs, [])
        self.assertEqual(self.send("/plan"), [{"id": "ultra-test", "concurrencyLimit": 100000}])
        plan = self.send(f"/organization/{self.service.org}/plan")["plan"]
        self.assertEqual(plan["planId"], "ultra-test")
        self.assertEqual(plan["entitlements"], "active")
        self.assertEqual(plan["perBoxLimits"], dict(maxCpuPerBox=8, maxMemoryPerBox=32, maxDiskPerBox=100))
        self.send(f"/organization/{uuid4()}/plan", want=404)
        [balance] = self.send("/internal/billing-states")
        self.assertEqual(balance["organizationId"], self.service.org)
        self.assertEqual(balance["billingState"], "POSITIVE")
        self.assertIsNotNone(datetime.fromisoformat(balance["evaluatedAt"]).tzinfo)

    def test_event_replay_conflicting_content_and_batch_atomicity(self):
        self.send(server.USAGE, {"events": [self.event] * 2}, want=204)
        self.send(server.USAGE, {"events": [self.event]}, want=204)
        self.assertEqual([json.loads(line)["accepted"] for line in self.logs], [1, 0])
        for change in ({"organizationId": str(uuid4())}, {"region": "other"}, {"cpu": "1"},
                       {"endAt": "2025-01-01T00:00:00.000Z"}, {"schemaVersion": True}):
            rows = [dict(self.event, eventKey=secrets.token_hex(32)), dict(self.event, **change)]
            self.send(server.USAGE, {"events": rows}, want=400)
        self.assertEqual(len(self.logs), 2)
        self.assertEqual(len(self.service.seen), 1)
        for field in (self.service.org, self.row["boxId"], self.env["CP_COMMERCE_TOKEN"]):
            self.assertNotIn(field, "".join(self.logs))

    def test_stable_organization_slots(self):
        primary = self.service.org
        ids = server.organization_ids(primary, 100)
        self.assertEqual(len(set(ids)), 100)
        self.assertEqual(ids[0], primary)
        self.assertEqual(server.organization_ids(primary, 10), ids[:10])
        self.assertTrue(set(ids).isdisjoint(server.organization_ids(str(uuid4()), 100)))
        rotated = dict(self.env, CP_MOCK_ORGANIZATION_COUNT="100", CP_COMMERCE_TOKEN=secrets.token_urlsafe(32))
        self.assertEqual(server.Commerce(rotated).orgs, ids)
        for count in ("0", "-1", "101", "", "1.5"):
            with self.assertRaises(ValueError):
                server.Commerce(dict(self.env, CP_MOCK_ORGANIZATION_COUNT=count))
        self.send(f"/organization/{ids[1]}/plan", want=404)

    def test_multi_organization_protocol(self):
        self.start_server(dict(self.env, CP_MOCK_ORGANIZATION_COUNT="100"))
        orgs = self.service.orgs
        states = self.send("/internal/billing-states")
        self.assertEqual([r["organizationId"] for r in states], list(orgs))
        self.assertTrue(all(r["billingState"] == "POSITIVE" for r in states))
        for org in orgs:
            self.assertEqual(self.send(f"/organization/{org}/plan"), self.service.plan)
        self.send(f"/organization/{orgs[-1]}/plan", headers={}, want=401)
        other = str(uuid4())
        self.send(f"/organization/{other}/plan", want=404)
        rows = [dict(self.row, organizationId=org, boxId=f"box{i:09}") for i, org in enumerate(orgs)]
        events = [dict(r, endAt=self.end, schemaVersion=1, eventKey=secrets.token_hex(32)) for r in rows]
        for invalid in (other, None, [orgs[0]]):
            self.send(server.USAGE, dict(events=[*events, dict(events[0], organizationId=invalid)]), want=400)
            self.send(server.SNAPSHOT, dict(asOf=self.end, allocations=[*rows, dict(rows[0], organizationId=invalid)]),
                      want=400)
        self.assertFalse(self.service.seen)
        self.assertIsNone(self.service.last_snapshot)
        self.send(server.USAGE, dict(events=events), want=204)
        self.send(server.USAGE, dict(events=events), want=204)
        self.assertEqual([json.loads(line)["accepted"] for line in self.logs], [100, 0])
        self.send(server.USAGE, dict(events=[dict(events[0], organizationId=orgs[1])]), want=400)
        self.send(server.SNAPSHOT, dict(asOf=self.end, allocations=rows), want=204)
        self.assertEqual(json.loads(self.logs[-1])["open"], 100)
        self.assertFalse(any(org in "".join(self.logs) for org in orgs))

    def test_complete_snapshot_empty_clear_and_stale_rejection(self):
        snapshot = {"asOf": self.end, "allocations": [self.row]}
        self.send(server.SNAPSHOT, dict(snapshot, allocations=[dict(self.row, organizationId=str(uuid4()))]), want=400)
        self.send(server.SNAPSHOT, snapshot, want=204)
        self.send(server.SNAPSHOT, dict(snapshot, asOf="2026-08-01T01:00:01.000Z", allocations=[]), want=204)
        self.send(server.SNAPSHOT, snapshot, want=400)
        self.assertEqual([json.loads(line)["open"] for line in self.logs], [1, 0])

    def test_full_snapshot_and_outbox_batch_bounds(self):
        rows = [dict(self.row, boxId=f"box{i:09}") for i in range(100_000)]
        self.send(server.SNAPSHOT, dict(asOf=self.end, allocations=rows), want=204)
        self.assertEqual(json.loads(self.logs[-1])["open"], 100_000)
        with self.assertRaisesRegex(ValueError, "invalid snapshot"):
            self.service.snapshot(dict(asOf=self.end, allocations=[*rows, self.row]))
        batch = [dict(self.event, eventKey=secrets.token_hex(32)) for _ in range(512)]
        self.send(server.USAGE, dict(events=batch), want=204)
        self.send(server.USAGE, dict(events=[*batch, self.event]), want=400)
        self.assertEqual(json.loads(self.logs[-1])["accepted"], 512)


class CommerceDeployment(TestCase):
    def render(self, enabled=True, env="ultra", port=50052):
        resources = stacks(env)
        if env == "ultra":
            resources["gke"].update(project="example-ultra", native_dispatch_port=port)
        resources["gke"]["mock_commerce"] = enabled
        return manifests.resources(dict(request("api"), environment=env), candidate(), resources)

    def test_isolation_and_secret_projection(self):
        docs = self.render()
        [config] = [r for r in docs if r["kind"] == "ConfigMap"]
        code = config["data"]["server.py"]
        self.assertTrue(config["immutable"])
        self.assertEqual(config["metadata"]["namespace"], "ultra")
        self.assertEqual(config["metadata"]["name"], "mock-commerce-" + sha256(code.encode()).hexdigest()[:20])
        self.assertNotIn("replicas", docs[-1]["spec"])
        api, mock = docs[-1]["spec"]["template"]["spec"]["containers"]
        self.assertEqual(mock["image"], api["image"])
        self.assertNotIn("ports", mock)
        self.assertEqual(mock["resources"]["requests"], {"cpu": "125m", "memory": "128Mi"})
        self.assertEqual(mock["resources"]["limits"], {"cpu": "500m", "memory": "512Mi"})
        self.assertEqual(mock["volumeMounts"], [{"name": "mock-commerce", "mountPath": "/mock", "readOnly": True}])
        secrets_used = {e["name"]: e["valueFrom"]["secretKeyRef"] for e in mock["env"] if "valueFrom" in e}
        self.assertEqual(secrets_used, {key: dict(name="ultra-api", key=key)
                                       for key in ("CP_COMMERCE_TOKEN", "CP_COMMERCE_ORGANIZATION_ID")})
        values = {e["name"]: e for e in api["env"]}
        self.assertNotIn("CP_MOCK_ORGANIZATION_COUNT", values)
        self.assertIn({"name": "CP_MOCK_ORGANIZATION_COUNT", "value": "100"}, mock["env"])
        self.assertEqual(values["CP_COMMERCE_TOKEN"]["valueFrom"]["secretKeyRef"], secrets_used["CP_COMMERCE_TOKEN"])
        for key in ("CP_COMMERCE_PUBLIC_URL", "CP_COMMERCE_INTERNAL_URL"):
            self.assertEqual(values[key], dict(name=key, value=workload.BASE))

    def test_no_implicit_enrollment_or_dispatch_collision(self):
        [api] = self.render(False)[-1]["spec"]["template"]["spec"]["containers"]
        self.assertTrue(any(e.get("name") == "CP_COMMERCE_PUBLIC_URL" and "valueFrom" in e for e in api["env"]))
        with self.assertRaisesRegex(ValueError, "loopback port"):
            self.render(port=server.PORT)
        for stage in ("dev", "stage", "prod"):
            with self.assertRaises(ValueError):
                self.render(env=stage)
