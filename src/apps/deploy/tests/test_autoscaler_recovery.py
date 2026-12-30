"""A rollback may repair the controller but must not become an alternate release path."""
from copy import deepcopy
from datetime import datetime, timedelta, timezone
import json
import os
from pathlib import Path
import tempfile
from unittest import TestCase
from unittest.mock import Mock, patch
from uuid import uuid4

from jobs import k8s_ops, regions
from kubernetes import manifests
from release import autoscaler_recovery as recovery, candidate, plan, state, targets
from test_ultra import EXAMPLE, PROJECT, artifact, stacks


def identifier():
    return str(uuid4())


class ControllerRecovery(TestCase):
    def setUp(self):
        self.directory = Path(self.enterContext(tempfile.TemporaryDirectory()))
        self.generation = identifier()
        self.client = Mock(env="ultra", region="us-east5", project=PROJECT, release_id=identifier())
        self.cluster = Mock(env="ultra", ns="ultra")
        self.enterContext(patch.object(recovery.isolation, "managed", return_value=True))
        self.bucket = "ultra-verified"
        self.enterContext(patch.dict(os.environ, CP_LOCAL_RUN=self.generation, CP_RELEASE_BUCKET=self.bucket))
        services = stacks()
        self.enterContext(patch.object(recovery.infra, "outputs", return_value={
            k: services[k] for k in ("gke", "alloydb")}))
        self.enterContext(patch.object(recovery.components, "Cluster", return_value=self.cluster))
        self.manifest, _ = artifact()
        self.manifest.pop("mock_environment")
        self.manifest["evidence"] = {"source": "cpctrl"}
        self.image = self.manifest["images"]["autoscaler"]
        self.enterContext(patch.object(candidate, "download", return_value=(None, self.manifest)))
        self.req = dict(component="autoscaler", environment="ultra", action="rollback", request_id=identifier(),
                        release_id=self.client.release_id, tag="manual-v1.0.0", sha256="a"*64,
                        options=dict(controller_recovery=True))
        config = json.loads(EXAMPLE.read_bytes())["stages"]["ultra"]["deploy"]
        self.settings = regions.compile_pool("ultra", config, services, 1)
        self.settings["gcp"]["bucket"] = self.bucket
        self.settings["test_scale_in"] = False
        self.settings["mode"] = "observe"
        self.before = self.record(1, self.image, None)
        bad = "example/controller@sha256:" + "b"*64
        active = self.record(2, bad, dict(uid="deployment", image=self.image, request_id=self.before))
        self.dep = manifests.resources(self.req, self.manifest, services)[-1]
        self.dep["metadata"].update(uid="deployment", resourceVersion="3", generation=2,
                                    annotations={recovery.MARKER: active})
        self.dep["spec"]["template"]["spec"]["containers"][0]["image"] = bad
        self.dep["status"] = dict(observedGeneration=2, availableReplicas=0, readyReplicas=0)
        self.cluster.get.side_effect = self.get
        self.cluster.kube.side_effect = self.kube
        self.cluster.version.return_value = dict(a="1", b="1")
        self.pool = dict(revision=4, tag="manual-v1.0.0", sha256="a"*64, migrations=self.manifest["migrations"])
        self.query = self.enterContext(patch.object(recovery.delivery, "query", side_effect=lambda *a: json.dumps(self.pool)))
        self.work = self.directory / self.client.release_id
        self.work.mkdir()
        state.publish(self.directory / "active.json", self.req)
        self.writes = []
        self.renewing = True
        self.holder = "a:nonce"
        self.renewed = datetime.now(timezone.utc)-timedelta(seconds=5)
        self.clock = 0
        self.enterContext(patch.object(k8s_ops, "time", Mock(monotonic=lambda: self.clock, sleep=self.tick)))

    def tick(self, count):
        self.clock += count

    def record(self, seq, image, previous):
        req = dict(self.req, request_id=identifier(), release_id=identifier(), action="deploy", options={})
        if previous:
            req.update(tag="manual-v1.0.1", sha256="b"*64)
        pid = identifier()
        scope = dict(environment="ultra", project=PROJECT, region="us-east5", generation=self.generation)
        config = self.get("ConfigMap", "ultra-pool")
        before = {"Deployment/autoscaler-next": previous,
                  "ConfigMap/ultra-pool": {"uid": "ultra-pool", "digest": plan.digest(config["data"])}}
        doc = dict(plan_id=pid, scope=scope, request=req, created=seq,
                   facts={"target": {"image": image, "before": before}})
        intent = dict(request_id=req["request_id"], release_id=req["release_id"], plan_id=pid, started=seq,
                      component="autoscaler", action="deploy", request=req, digest=plan.digest(doc),
                      tag=req["tag"], manifest_sha256=req["sha256"])
        state.publish(self.directory / f"plan-{pid}.json", doc)
        state.publish(self.directory / ("intent-" + req["request_id"] + ".json"), intent)
        folder = self.directory / req["release_id"]
        folder.mkdir()
        state.publish(folder / (req["request_id"] + ".json"), dict(intent, entry="managed-iam", status="VERIFIED"))
        return req["request_id"]

    def get(self, kind, name):
        if kind == "ConfigMap":
            return dict(metadata=dict(uid=name), data={"pool.json": json.dumps(self.settings)},
                        immutable=name.endswith("-v1"))
        self.assertEqual((kind, name), ("Deployment", "autoscaler-next"))
        return deepcopy(self.dep)

    def kube(self, command, kind, *args, data=None, **kw):
        if command == "patch":
            ops = json.loads(data)
            self.assertEqual([item["value"] for item in ops[:2]], ["deployment", "3"])
            self.assertEqual(len(ops), 5)
            self.writes.append(ops)
            for op in ops[2:]:
                path = op["path"].split("/")[1:]
                obj = self.dep
                for key in path[:-1]:
                    obj = obj[int(key)] if isinstance(obj, list) else obj[key]
                obj[path[-1].replace("~1", "/")] = op["value"]
            self.dep["metadata"]["generation"] += 1
            self.dep["status"] = dict(observedGeneration=3, replicas=2, availableReplicas=2, readyReplicas=2,
                                      updatedReplicas=2)
            return ""
        if command == "rollout":
            return ""
        self.assertEqual(command, "get")
        if kind == "lease":
            if self.renewing:
                self.renewed += timedelta(milliseconds=1)
            return json.dumps(dict(kind="Lease", apiVersion="coordination.k8s.io/v1",
                                   metadata=dict(name="autoscaler-next", namespace="ultra", uid="lease"),
                                   spec=dict(holderIdentity=self.holder, leaseDurationSeconds=15,
                                             renewTime=self.renewed.isoformat(), leaseTransitions=2)))
        self.assertEqual(kind, "pods")
        items = []
        for uid in ("a", "b"):
            pod = deepcopy(self.dep["spec"]["template"])
            pod["metadata"].update(name=uid, uid=uid, namespace="ultra")
            pod["status"] = dict(conditions=[dict(type="Ready", status="True")])
            items.append(pod)
        return json.dumps(dict(items=items))

    def preview(self):
        targets.validate(self.req)
        return targets.inspect(self.req, self.client, self.directory)["target"]

    def test_restore_verified_previous_with_new_renewing_leader_and_recover_read_only(self):
        facts = self.preview()
        self.assertIn("BEGIN READ ONLY", self.query.call_args.args[-1])
        self.assertIn("NOT pg_is_in_recovery()", self.query.call_args.args[-1])
        self.assertIn("NOT EXISTS (SELECT FROM scaling_plan", self.query.call_args.args[-1])
        result = recovery.execute(self.req, facts, self.work, self.client)
        self.assertEqual(result[0], "VERIFIED")
        self.assertEqual(result[1]["leader"]["holder"], "a:nonce")
        self.client.scaler.assert_not_called()
        self.assertEqual(recovery.execute(self.req, facts, self.work, self.client, recovering=True), result)
        self.assertEqual(len(self.writes), 1)

    def test_forbid_new_candidate_and_changed_configuration_or_unsettled_pool(self):
        for data, values in ((self.req, dict(tag="manual-v1.1.1")), (self.settings, dict(mode="scale_out")),
                             (self.settings, dict(reserve_ratio=0.39)), (self.pool, dict(migrations={})),
                             (os.environ, dict(CP_LOCAL_RUN=identifier()))):
            with self.subTest(change=list(values)), patch.dict(data, values), self.assertRaises(ValueError):
                self.preview()
        with patch.object(recovery.delivery, "query", return_value=""), self.assertRaises(ValueError):
            self.preview()
        facts = self.preview()
        self.pool["revision"] += 1
        with self.assertRaises(ValueError):
            recovery.execute(self.req, facts, self.work, self.client)
        self.assertFalse(self.writes)

    def test_unknown_patch_never_replayed(self):
        self.assertEqual(recovery.execute(self.req, self.preview(), self.work, self.client, recovering=True),
                         ("UNKNOWN", {}))
        self.assertFalse(self.writes)

    def test_reject_unrenewed_expired_and_foreign_lease(self):
        self.renewing = False
        facts = self.preview()
        with self.assertRaises(TimeoutError):
            recovery.execute(self.req, facts, self.work, self.client)
        self.renewed -= timedelta(hours=1)
        with self.assertRaises(TimeoutError):
            recovery.execute(self.req, facts, self.work, self.client, recovering=True)
        self.renewed = datetime.now(timezone.utc)
        self.holder = "old:nonce"
        with self.assertRaises(TimeoutError):
            recovery.execute(self.req, facts, self.work, self.client, recovering=True)
        self.assertEqual(len(self.writes), 1)

    def test_recovery_cannot_target_other_components_or_carry_options(self):
        for patchset in (dict(action="deploy"), dict(component="api"), dict(options=dict(controller_recovery=1)),
                         dict(options=dict(controller_recovery=True, memory="256Mi"))):
            with self.subTest(patchset), patch.dict(self.req, patchset), self.assertRaises(ValueError):
                self.preview()
