"""One-shot, single-host interruption behind the local ultra rehearsal gate."""
from copy import deepcopy
from pathlib import Path
from tempfile import TemporaryDirectory
import unittest
from unittest.mock import patch

from infra import rehearsal
from release import rollout
from test_rollout import Platform, image


class RunnerInterruptionTests(unittest.TestCase):
    def setUp(self):
        tmp = TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.journal = Path(tmp.name) / "rollout.json"
        self.client = Platform()
        self.client.nodes = self.client.nodes[:1]
        self.client.machines = {"100": self.client.machines["100"]}
        self.client.machines["100"]["rev"] = 3
        self.client.pool.update(instances=1, stable_candidate_tag="mock-previous")
        self.hosts = self.client.discover()
        self.client.env = "ultra"
        self.client.project = "example-ultra"
        self.client.pool.update(env="ultra", pool_id="ultra-us-east5-next")
        host = self.hosts["100"]
        host.update(channel="mock", project="example-ultra")
        host["labels"]["boxlite-stage"] = "ultra"
        self.client.discover = lambda: deepcopy(self.hosts)
        self.old, self.new = image("mock-previous", "a"), image("mock-candidate", "b")
        for item in (self.old, self.new):
            name = item["runner"]["package_uri"]
            item["runner"]["package_uri"] = name.replace("artifacts", "ultra-mock-offline")
        self.req = dict(environment="ultra", component="runner", action="deploy", tag=self.new["tag"],
                        options=dict(previous_tag=self.old["tag"]), request_id="synthetic-id")
        self.facts = dict(hosts=deepcopy(self.hosts), previous_digest=self.old["runner"]["binary_digest"],
                          binary_digest=self.new["runner"]["binary_digest"])
        self.enterContext(patch("infra.isolation.personal", return_value=True))
        self.enterContext(patch("infra.isolation.PROJECT", "example-ultra"))
        self.enterContext(patch.dict("os.environ", CP_RELEASE_BUCKET="ultra-mock-offline"))
        self.addCleanup(rehearsal.enabled.reset, rehearsal.enabled.set(True))
        real_request = self.client.os.request

        def send(path, **params):
            result = real_request(path, **params)
            if params.get("method") == "POST" and "mock-candidate" in str(params["body"]):
                self.client.machines["100"]["digest"] = self.new["runner"]["binary_digest"]
            return result

        self.client.os.request = send

    def job(self):
        return rollout.Rollout(self.client, self.journal, self.old, self.new,
                               dict(canaryWaitSeconds=60, minWaitSeconds=15), clock=self.client)

    def test_gates(self):
        check = rollout.validate_interruption
        check(self.req, self.facts)
        with patch("infra.isolation.personal", return_value=False), self.assertRaises(ValueError):
            check(self.req, self.facts)
        for field, bad in (("action", "rollback"), ("component", "api"), ("tag", "regular"),
                           ("environment", "other")):
            with self.assertRaises(ValueError):
                check(dict(self.req, **{field: bad}), self.facts)
        for field, bad in (("disk_ids", ["1", "1"]), ("channel", "release"), ("status", "STOPPED")):
            target = deepcopy(self.facts)
            target["hosts"]["100"][field] = bad
            with self.assertRaises(ValueError):
                check(self.req, target)
        with self.assertRaises(ValueError):
            check(self.req, dict(self.facts, hosts={"100": {}, "101": {}}))
        token = rehearsal.enabled.set(False)
        try:
            with self.assertRaises(ValueError):
                check(self.req, self.facts)
        finally:
            rehearsal.enabled.reset(token)

    def test_policy_gone_before_stop_and_original_release_rollback(self):
        with self.assertRaises(rollout.RehearsalInterrupted):
            self.job().run(interruption=(self.req["request_id"], self.hosts))
        job = self.job()
        batch, = job.state["batches"]
        self.assertEqual(batch["interrupted_request"], self.req["request_id"])
        self.assertTrue(batch["withdrawn"])
        self.assertEqual(batch["compliant"], {"100": batch["revision"]})
        self.assertNotIn("resume_id", batch)
        self.assertNotIn("outcome", job.state)
        self.assertFalse(self.client.assignments)
        self.assertTrue(self.client.machines["100"]["draining"])
        self.assertEqual(self.client.pool["stable_candidate_tag"], self.old["tag"])
        self.assertEqual(job.run("rollback"), "ROLLED_BACK")
        self.assertFalse(self.client.machines["100"]["draining"])
        self.assertEqual(self.client.machines["100"]["digest"], self.old["runner"]["binary_digest"])
        self.assertFalse(self.client.assignments)
        self.assertEqual(self.client.pool["pause_state"], "active")
        self.assertEqual(len(self.client.sent), 2)
        self.assertEqual(sum(event == "api-stop" for event, _ in self.client.events), 1)

    def test_resume_does_not_send_the_policy_twice(self):
        with self.assertRaises(rollout.RehearsalInterrupted):
            self.job().run(interruption=(self.req["request_id"], self.hosts))
        self.assertEqual(self.job().run(), "SUCCESS")
        self.assertEqual(len(self.client.sent), 1)
