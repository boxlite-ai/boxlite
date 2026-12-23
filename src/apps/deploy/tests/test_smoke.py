"""Finite R5 rehearsal on an isolated mock. No API, scaler or real GCE calls."""
import json
import os
from pathlib import Path
from tempfile import TemporaryDirectory
import time
from unittest import TestCase
from unittest.mock import patch
import uuid

from release import entry, smoke
from release.discovery import Blocked
from release.runner_clients import Clients
from test_ultra import BUCKET, PROJECT, artifact, disk_page, node


class Platform(Clients):
    def __init__(self):
        super().__init__("ultra", PROJECT, "us-east5", str(uuid.uuid4()))
        self.old, old_hash = artifact()
        self.new, new_hash = artifact("mock-v2", "b")
        self.request = dict(environment=self.env, component="runner", action="mock-smoke",
                            tag=self.new["tag"], sha256=new_hash, release_id=self.release_id,
                            request_id=str(uuid.uuid4()), options=dict(bootstrap=True, instance_id="1",
                            zone="us-east5-a", disk_ids=["2", "3"], plan_id="p1",
                            previous_tag=self.old["tag"], previous_sha256=old_hash))
        self.now, self.fault = time.time(), ""
        self.vm = node()
        self.vm["serviceAccounts"] = [{"email": f"ultra-runner@{PROJECT}.iam.gserviceaccount.com"}]
        self.vm["networkInterfaces"] = [dict(network=f"/projects/{PROJECT}/global/networks/ultra",
            subnetwork=f"/projects/{PROJECT}/regions/us-east5/subnetworks/ultra")]
        self.assignments, self.writes = {}, []

    def time(self):
        return self.now

    def sleep(self, seconds):
        self.now += seconds

    def gce(self, path, **params):
        if "/disks/" in path:
            index = int(path[-1])
            image = self.old["runner_next"][("system_image", "data_image")[index]]
            return dict(id=str(2+index), sourceImageId=image["id"], sourceImage="/" + image["path"])
        if "/instances/" in path:
            return self.vm
        if path.endswith("/instances"):
            return dict(items=[self.vm])
        if path.endswith("/disks"):
            return disk_page([self.vm])
        return dict(zones=[self.vm["zone"]])

    def os_request(self, path, **kwargs):
        method = kwargs.get("method", "GET")
        if method != "GET":
            self.writes.append(method)
            if method == "POST":
                key = kwargs["osPolicyAssignmentId"]
                if self.assignments or key in self.assignments:
                    raise AssertionError("overlapping or duplicate assignment")
                self.assignments[key] = dict(kwargs["body"], rolloutState="SUCCEEDED", revisionId="rev")
            else:
                del self.assignments[path.split("/")[-1]]
            if self.fault == method:
                raise TimeoutError("response lost")
            return dict(name="test")
        if path.endswith("/report"):
            return dict(osPolicyAssignment=path.removesuffix("/report") + "@rev",
                        osPolicyCompliances=[dict(osPolicyId="runner-next", complianceState=(
                            "NON_COMPLIANT" if self.fault == "digest" else "COMPLIANT"))])
        return self.assignments.get(path.split("/")[-1])


class Smoke(TestCase):
    def setUp(self):
        env = patch.dict(os.environ, CP_ENVIRONMENT="ultra", CP_RELEASE_BUCKET=BUCKET,
                         CP_RELEASE_IDENTITY=f"ultra-release@{PROJECT}.iam.gserviceaccount.com")
        env.start()
        self.addCleanup(env.stop)
        tmp = TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.client = Platform()
        self.root = Path(tmp.name)
        self.directory = self.root / "ultra"
        self.directory.mkdir()
        self.ticket = self.directory / "mock-smoke.json"
        self.ticket.write_text(json.dumps(dict(request=self.client.request, isolated_empty_host=True,
                                              expires_at=self.client.now+3600)))

    def execute(self):
        c = self.client
        with entry.transaction(self.root, c.request, None, initializing=True) as work:
            return smoke.rehearse(c, work, c.request, c.old, c.new, c)

    def test_roundtrip_after_lost_create_response(self):
        c = self.client
        c.fault = "POST"
        with self.assertRaises(TimeoutError):
            self.execute()
        result = self.execute_recovery()
        self.assertEqual(c.writes, ["POST", "DELETE"] * 3)
        self.assertEqual([p["binary_digest"] for p in result], ["sha256:" + k*64 for k in "aba"])
        self.assertGreaterEqual(result[1]["done"] - result[1]["verified_at"], 300)
        self.assertEqual(result[0]["policy"]["osPolicies"][0]["mode"], "VALIDATION")
        self.assertFalse(c.assignments)

    def execute_recovery(self):
        self.client.fault = ""
        result = self.execute()
        return [result["phases"][step] for step in ("baseline", "upgrade", "rollback")]

    def test_lost_delete_response_never_replayed(self):
        self.client.fault = "DELETE"
        with self.assertRaises(TimeoutError):
            self.execute()
        self.execute_recovery()
        self.assertEqual(self.client.writes, ["POST", "DELETE"] * 3)

    def test_noncompliance_or_unknown_dispatch_never_advance(self):
        self.client.fault = "digest"
        with self.assertRaisesRegex(Blocked, "Noncompliant"):
            self.execute()
        self.client.assignments.clear()
        with self.assertRaises(TimeoutError):
            self.execute()
        self.assertEqual(self.client.writes, ["POST"])

    def test_wrong_target_or_approval_before_dispatch(self):
        c = self.client
        for field in (dict(environment="stage"), dict(tag="v2"), dict(component="api")):
            with self.assertRaises(ValueError):
                entry.validate(dict(c.request, **field))
        for obj, change in ((c.request["options"], {"instance_id": "3"}),
                            (c.vm, {"disk_generation": 1}),
                            (c.vm["labels"], {"boxlite-channel": "release"}),
                            (c.vm["networkInterfaces"][0], {"accessConfigs": [{"type": "ONE_TO_ONE_NAT"}]}),
                            (c.vm["networkInterfaces"][0], {"network": "stage"}),
                            (c.vm, {"serviceAccounts": [{"email": "other"}]})):
            with patch.dict(obj, change), self.assertRaises(Blocked):
                self.execute()
        (self.directory / "initialized").touch()
        with self.assertRaises(Blocked):
            self.execute()
        self.assertFalse(c.writes)
