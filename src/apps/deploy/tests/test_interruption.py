"""Exercise only Mac mock plans with simulated Kubernetes, Valkey and SQL."""
from copy import deepcopy
import json
import os
import sys
from unittest import TestCase
from unittest.mock import patch
from uuid import uuid4

import test_lifecycle
import test_workstation as local
from jobs import components, k8s_ops, migrate, regions
from release import candidate, engine, interruption, region_transfer
from test_cpctrl import Pool
from test_ultra import artifact, stacks, EXAMPLE, BUCKET, PROJECT


class Interruption(TestCase):
    def setUp(self):
        fixture = test_lifecycle.Lifecycle()
        self.addCleanup(fixture.doCleanups)
        fixture.setUp()
        self.invoke, self.root = fixture.invoke, fixture.volume
        os.environ["CP_RELEASE_BUCKET"] = BUCKET
        fixture.run_env("create", "--rehearsal-release", str(uuid4()))
        self.active = self.root / "active.json"
        self.manifest, self.sha = artifact()
        self.stacks = stacks()
        self.pool = Pool()
        self.pool.env, self.pool.project, self.pool.region = "ultra", PROJECT, "us-east5"
        self.pool.data.update(config_version=3, stable_candidate_tag=self.manifest["tag"],
                              stable_manifest_sha256=self.sha)
        def client(_, rid):
            self.pool.release_id = rid
            return self.pool
        self.enterContext(patch.object(engine, "new_client", side_effect=client))
        self.enterContext(patch.object(candidate, "download", return_value=(None, self.manifest)))
        self.enterContext(patch.object(engine.infra, "outputs",
                                       side_effect=lambda _, keys: {k: self.stacks[k] for k in keys}))
        self.enterContext(patch.object(regions, "MSTAGE", EXAMPLE))
        self.enterContext(patch.object(components, "Cluster", return_value=self))
        self.enterContext(patch.object(k8s_ops, "_read", side_effect=lambda _, name: (
            dict(uid=name, generation=1, template_sha256=self.sha, ready=True, channel="mock"),)))
        self.old = regions.compile_pool("ultra", json.loads(EXAMPLE.read_bytes())["stages"]["ultra"]["deploy"],
                                        self.stacks, 3)
        self.directory = interruption._directory(self.old)
        self.maps = {}
        for name in ("ultra-pool", "ultra-pool-v3"):
            self.maps[name] = dict(immutable=name.endswith("-v3"), metadata=dict(
                name=name, namespace="ultra", uid=str(uuid4()), resourceVersion="1",
                labels={"boxlite-stage": "ultra", "boxlite-pool": "next"}),
                data={"pool.json": regions.canonical(self.old)})
        self.writes = []
        self.lost = False
        self.epoch = "a"

    def get(self, kind, name):
        self.assertEqual(kind, "ConfigMap")
        return self.maps.get(name)

    def version(self, version, components):
        self.assertEqual(components, ["api", "autoscaler"])
        current = json.loads(self.maps["ultra-pool"]["data"]["pool.json"])["pool"]["config_version"]
        self.assertEqual(version, current)
        return {self.epoch + str(n): str(current) for n in range(3)}

    def redis(self, op, *args):
        if op == "EVAL":
            _, count, key, old, meta, region, area, *before = args
            self.assertEqual((count, key, old, region), ("1", "bl:v1:ultra:regions", "3", "us-east5"))
            self.assertEqual(before, self.directory)
            self.writes.append("directory")
            self.directory = [meta, area]
            return 1
        return {"HLEN": 2, "HMGET": self.directory}[op]

    def check_images(self, *_):
        pass

    def kube(self, verb, *args, data):
        obj = json.loads(data)
        if verb == "create":
            name = obj["metadata"]["name"]
            self.assertNotIn(name, self.maps)
            obj["metadata"].update(uid=str(uuid4()), resourceVersion="2")
            self.maps[name] = obj
            self.writes.append("freeze")
            return
        self.assertEqual((verb, *args[:3]), ("patch", "configmap", "ultra-pool", "--type=json"))
        active = deepcopy(self.maps["ultra-pool"])
        for test in obj[:-1]:
            _, field, key = test["path"].split("/")
            self.assertEqual(test["op"], "test")
            self.assertEqual(test["value"], active[field][key])
        self.assertEqual(len(obj), 4)
        self.assertEqual((obj[-1]["op"], obj[-1]["path"]), ("replace", "/data/pool.json"))
        active["data"]["pool.json"] = obj[-1]["value"]
        if "--dry-run=server" not in args:
            self.writes.append("cutover")
            active["metadata"]["resourceVersion"] = "3"
            self.maps["ultra-pool"] = active
            if self.lost:
                raise TimeoutError()
        return json.dumps(active)

    def start(self, component="regions"):
        opts = {} if component == "migrate" else dict(config_version=4, expected_version=3)
        code, doc = self.invoke("plan", component, "deploy", "--tag", self.manifest["tag"],
                                "--sha256", self.sha, "--options", json.dumps(opts))
        self.assertEqual(code, 0, doc)
        req = doc["request"]
        self.args = (doc["plan_id"], "--digest", doc["digest"], "--reason", "local drill",
                     "--component", component, "--action", "deploy", "--release-id", req["release_id"],
                     "--request-id", req["request_id"])
        self.proof = self.root / req["release_id"] / (req["request_id"] + ".cutover.json")

    def execute(self, phase, expected, drill=True):
        extra = ["--rehearse-interruption" if phase == "apply" else "--finish-region-cutover"] if drill else []
        code, result = self.invoke(phase, *self.args, *extra)
        self.assertEqual(code, expected, result)
        return result

    def test_migration_commit_response_dropped_once(self):
        self.start("migrate")
        with patch.object(migrate, "apply", return_value=self.manifest["migrations"]) as db:
            self.assertEqual(self.execute("apply", 5)["evidence"]["error"], "LostMigrationResponse")
            self.assertTrue(self.active.exists())
            self.execute("apply", 5)
            self.execute("resume", 0, drill=False)
            checks, commit, verify = [c.args[0] for c in db.call_args_list]
            self.assertEqual(checks, verify)
            self.assertTrue(verify.startswith("BEGIN READ ONLY;"))
            self.assertIn("replay checksum mismatch", commit)
            self.assertTrue(commit.endswith("COMMIT;\n"))
            self.assertFalse(self.active.exists())

    def test_reject_missing_migrations_before_intent(self):
        self.start("migrate")
        with patch.object(migrate, "apply", return_value={}) as db:
            self.execute("apply", 3)
            db.assert_called_once()
        self.assertFalse(self.active.exists())

    def test_finish_half_write_once(self):
        self.start()
        self.assertEqual(self.execute("apply", 5)["evidence"]["error"], "RegionDirectoryPublished")
        self.execute("resume", 5, drill=False)
        self.assertTrue(self.active.exists())
        self.assertEqual(self.writes, ["freeze", "directory"])
        self.assertEqual(self.execute("resume", 0)["evidence"]["config_version"], 4)
        self.assertFalse(self.active.exists())
        self.assertEqual(self.writes, ["freeze", "directory", "cutover"])

    def test_transfer_only_the_interrupted_plan(self):
        self.start()
        self.execute("apply", 5)
        base = self.root.parent.parent
        tool = dict(local.TOOL, commit="c" * 40, sha256="d" * 64)
        with self.assertRaises(ValueError):
            region_transfer.pin(base, "other@example.invalid", tool, self.args[0])
        pin = region_transfer.pin(base, local.EMAIL, tool, self.args[0])
        (base / "operator.json").write_text(json.dumps(local.mac.binding(local.EMAIL, tool, "iam")))
        os.environ.update(CP_OPS_COMMIT=tool["commit"], CP_OPS_SHA256=tool["sha256"])
        self.execute("resume", 3)
        with patch.object(sys, "_cpctrl_region_transfer", dict(pin, digest="0" * 64), create=True):
            self.execute("resume", 3)
        with patch.object(sys, "_cpctrl_region_transfer", pin, create=True):
            self.execute("apply", 3)
            self.execute("resume", 3, drill=False)
            self.assertEqual(self.invoke("operation", "get", self.args[-1])[0], 5)
            result = self.execute("resume", 0)
            self.assertEqual(result["transfer"], dict(source=local.TOOL, destination=tool))
            self.execute("resume", 3)
            self.assertEqual(self.invoke("operation", "get", self.args[-1])[0], 0)
        self.assertEqual(self.writes, ["freeze", "directory", "cutover"])

    def test_reject_semantic_drift_and_missing_request_constraint(self):
        self.start()
        self.assertEqual(self.invoke("apply", *self.args[:-2], "--rehearse-interruption")[0], 3)
        self.old["reserve_ratio"] += 0.01
        for obj in self.maps.values():
            obj["data"]["pool.json"] = regions.canonical(self.old)
        self.execute("apply", 3)
        self.assertFalse(self.active.exists())
        self.assertEqual(self.writes, [])

    def test_refuse_drift_and_wrong_snapshot_owner(self):
        self.start()
        self.execute("apply", 5)
        original = deepcopy(self.maps)
        for key in ("ultra-pool", "ultra-pool-v3", "ultra-pool-v4"):
            self.maps[key]["metadata"]["resourceVersion"] = "8"
            self.execute("resume", 3)
            self.maps = deepcopy(original)
        self.maps["ultra-pool-v4"]["metadata"]["annotations"]["boxlite.io/release-request"] = str(uuid4())
        self.execute("resume", 3)
        self.maps = deepcopy(original)
        self.epoch = "b"
        self.execute("resume", 3)
        self.epoch = "a"
        self.directory[0] = "{}"
        self.execute("resume", 3)
        self.assertEqual(self.writes, ["freeze", "directory"])
        self.assertTrue(self.active.exists())

    def test_lost_patch_response_must_read_back_only(self):
        self.start()
        self.execute("apply", 5)
        self.lost = True
        self.execute("resume", 5)
        self.execute("resume", 3)
        self.execute("resume", 0, drill=False)
        self.assertEqual(self.writes, ["freeze", "directory", "cutover"])

    def test_default_request_cannot_opt_in_to_completion(self):
        self.start()
        with patch.object(self, "config", create=True, side_effect=TimeoutError()):
            self.execute("apply", 5, drill=False)
        self.execute("resume", 3)
        self.assertTrue(self.active.exists())
        self.assertEqual(self.writes, [])


class LiveCutover(TestCase):
    def setUp(self):
        from datetime import datetime, timezone
        from unittest.mock import Mock
        self.version = "3"
        self.cluster = Mock(env="ultra", ns="ultra")
        self.cluster.get.side_effect = self.get
        self.cluster.kube.side_effect = self.kube
        self.enterContext(patch.dict(os.environ, CP_RELEASE_BUCKET=BUCKET))
        self.holder = "s1:nonce"
        self.renew = datetime.now(timezone.utc).isoformat()
        self.born = "2020-01-01T00:00:00Z"
        self.reader = "s2"

    def get(self, kind, name):
        component = "api" if name.startswith("api") else "autoscaler"
        dep, n = ("api", 1) if component == "api" else ("autoscaler-next", 2)
        if kind == "ReplicaSet":
            return dict(metadata=dict(uid=name, ownerReferences=[
                dict(apiVersion="apps/v1", controller=True, uid=dep, kind="Deployment", name=dep)]))
        self.assertEqual(kind, "Deployment")
        return dict(metadata=self.meta(component, dep),
                    status=dict(observedGeneration=1, replicas=n, updatedReplicas=n,
                                readyReplicas=int(component == "api")),
                    spec=dict(replicas=n, template=dict(spec=dict(containers=[dict(name=component)]))))

    def meta(self, component, name):
        labels = {"app": component, "boxlite-stage": "ultra", "boxlite-pool": "next", "boxlite-channel": "mock"}
        rs = component + "-rs"
        return dict(namespace="ultra", uid=name, name=name, labels=labels, generation=1,
                    resourceVersion="1", creationTimestamp=self.born, ownerReferences=[
                        dict(apiVersion="apps/v1", controller=True, uid=rs, name=rs, kind="ReplicaSet")])

    def kube(self, verb, kind, *args, **kw):
        self.assertEqual(verb, "get")
        if kind == "lease":
            return json.dumps(dict(kind="Lease", apiVersion="coordination.k8s.io/v1",
                                   metadata=dict(name="autoscaler-next", namespace="ultra", uid="lease"),
                                   spec=dict(holderIdentity=self.holder, renewTime=self.renew, leaseDurationSeconds=60)))
        if kind == "pods":
            label = "api" if args[1].startswith("app=api,") else "autoscaler"
            names = ["api-pod"] if label == "api" else ["s1", self.reader]
            return json.dumps(dict(items=[dict(metadata=self.meta(label, n), status=dict(phase="Running"))
                                          for n in names]))
        self.assertEqual(kind, "--raw")
        self.assertTrue(args[0].endswith("/config-version" if "/api-pod:" in args[0] else "/live"))
        return self.version

    def test_original_digest_and_explicit_resume_only(self):
        from release import plan
        res = {}
        for c in ("api", "autoscaler"):
            name = "api" if c == "api" else "autoscaler-next"
            fixed = dict(template=dict(spec=dict(containers=[dict(name=c)])))
            res[c] = (name, 1, k8s_ops.manifests.digest(json.dumps(fixed, sort_keys=True).encode()))
        proof = plan.digest([res, dict.fromkeys(["api-pod", "s1", "s2"], "3")])
        def inspect(_, name):
            if name == "autoscaler":
                raise ValueError("Autoscaler leader is not a ready Pod")
            return (dict(ready=True, channel="mock", uid=name, generation=1, template_sha256=res[name][2]),)
        with patch.object(k8s_ops, "_read", side_effect=inspect):
            with self.assertRaises(ValueError):
                interruption._consumers(self.cluster, 3)
            self.assertEqual(interruption._consumers(self.cluster, 3, recovering=1700000000), proof)
            self.reader = "other"
            self.assertNotEqual(interruption._consumers(self.cluster, 3, recovering=1700000000), proof)

    def test_reject_lost_holder_expired_lease_recreated_pod_or_wrong_loaded_version(self):
        for field, value in (("holder", "unknown:nonce"), ("renew", self.born),
                             ("born", self.renew), ("version", "4")):
            with self.subTest(field=field), patch.object(self, field, value), self.assertRaises(ValueError):
                interruption._live_consumers(self.cluster, 3, 1700000000)
