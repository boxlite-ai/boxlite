"""Apply the release engine's operations to isolated in-memory API servers."""
from copy import deepcopy
from datetime import datetime, timezone
import json
import os
from unittest import TestCase
from unittest.mock import Mock, patch
from uuid import uuid4

from jobs import k8s_ops, operations, runner_ops
from kubernetes import manifests
from release.discovery import Blocked
from test_components import candidate, stacks, request
from test_rollout import OLD, Platform


class Cluster:
    ns = "cp-dev"
    env = "dev"

    def __init__(self, component, **options):
        docs = manifests.resources(request(component, **options), candidate(), stacks(self.env))
        self.dep = docs[-1]
        self.hpas = [obj for obj in docs if obj["kind"] == "HorizontalPodAutoscaler"]
        self.writes = []
        self.lose_reply = False
        self.lease = dict(kind="Lease", apiVersion="coordination.k8s.io/v1",
                          metadata=dict(name="autoscaler-next", namespace=self.ns, uid="u"),
                          spec=dict(holderIdentity="pod:nonce", leaseDurationSeconds=15,
                                    renewTime=datetime.now(timezone.utc).isoformat(), leaseTransitions=2))
        for obj in [self.dep, *self.hpas]:
            obj["metadata"].update(uid=str(uuid4()), generation=3, resourceVersion="9")
        self.dep["spec"].setdefault("replicas", 2)
        self.complete()

    def complete(self):
        count = self.dep["spec"]["replicas"]
        self.dep["status"] = dict(observedGeneration=self.dep["metadata"]["generation"],
                                  replicas=count, availableReplicas=count,
                                  readyReplicas=count, updatedReplicas=count)
        for hpa in self.hpas:
            hpa["status"] = dict(observedGeneration=hpa["metadata"]["generation"],
                                 conditions=[dict(type="ScalingActive", status="True")])

    def get(self, kind, name):
        assert kind == "Deployment" and self.dep["metadata"]["name"] == name
        return deepcopy(self.dep)

    def kube(self, verb, kind, *args, data=None):
        if verb == "get":
            if kind == "hpa":
                return json.dumps(dict(items=self.hpas))
            if kind == "lease":
                return json.dumps(self.lease)
            if kind == "pods":
                return json.dumps(dict(items=[dict(metadata=dict(namespace=self.ns, uid="pod", name="a"),
                                                   status=dict(conditions=[dict(type="Ready", status="True")]))]))
            raise AssertionError(kind)
        assert verb == "patch" and "--type=json" in args and "--patch-file=/dev/stdin" in args
        mutations = json.loads(data)
        obj = self.dep if kind == "deployment" else self.hpas[0]
        assert args[0] == obj["metadata"]["name"]
        assert mutations[:2] == [dict(op="test", path="/metadata/" + k, value=obj["metadata"][k])
                                 for k in ("uid", "resourceVersion")]
        self.writes.append((kind, mutations))
        for change in mutations[2:]:
            keys = change["path"].split("/")[1:]
            current = obj
            for key in keys[:-1]:
                current = current[int(key) if isinstance(current, list) else key]
            current[keys[-1].replace("~1", "/")] = change["value"]
        obj["metadata"]["generation"] += 1
        if self.lose_reply:
            raise TimeoutError("lost kubectl reply")


class Workloads(TestCase):
    def test_configure_only_changes_native_api_runtime_and_recovers_lost_reply(self):
        from cpctrl import cli
        from release import targets
        spec = manifests.FILES["api"].with_name("ultra-api-runtime.json")
        args = cli.parser().parse_args(["--env", "ultra", "plan", "api", "configure", "--spec", str(spec)])
        req = cli.request(args)
        targets.validate(req)
        opts = req["options"]
        self.assertEqual(opts["api_runtime"], dict(TOKIO_WORKER_THREADS=4, CP_API_PG_MIN_CONNECTIONS=8,
                         CP_API_PG_MAX_CONNECTIONS=16, CP_API_VALKEY_CONNECTIONS=4,
                         CP_API_VALKEY_PIPELINES_PER_CONNECTION=32))
        self.start("api", "configure", hpa=dict(min=1, max=4))
        with self.assertRaises(ValueError):
            self.preview(**opts)
        self.enterContext(patch.object(k8s_ops, "_cluster", return_value=self.cluster))
        self.enterContext(patch.dict(os.environ, CP_RELEASE_BUCKET="ultra-fixture"))
        self.client.env = self.cluster.ns = self.cluster.env = "ultra"
        self.op["environment"] = "ultra"
        for item in [self.cluster.dep, *self.cluster.hpas]:
            item["metadata"]["namespace"] = "ultra"
            item["metadata"]["labels"].update({"boxlite-stage": "ultra", "boxlite-channel": "release"})
        template = self.cluster.dep["spec"]["template"]
        template["metadata"]["labels"] = deepcopy(self.cluster.dep["metadata"]["labels"])
        template["spec"]["containers"].append(dict(name="sidecar", image="unchanged"))
        original = deepcopy(template)
        plan = self.preview(**opts)
        self.assertEqual(plan["change"]["previous_runtime"], {})
        self.assertFalse(self.cluster.writes)
        self.cluster.lose_reply = True
        with self.assertRaises(TimeoutError):
            operations.execute(self.op, self.client, plan)
        self.assertEqual(operations.reconcile(self.op, self.client, plan)["status"], "ACCEPTED")
        self.cluster.complete()
        self.assertEqual(operations.reconcile(self.op, self.client, plan)["status"], "VERIFIED")
        self.assertEqual(len(self.cluster.writes), 1)
        with self.assertRaises(ValueError):
            self.preview(**opts)
        template["spec"]["containers"][1]["image"] = "changed"
        self.assertEqual(operations.reconcile(self.op, self.client, plan)["status"], "UNKNOWN")
        template["spec"]["containers"][1]["image"] = "unchanged"
        self.cluster.lose_reply = False
        self.op["request_id"] = str(uuid4())
        undo = self.preview(api_runtime={})
        self.assertEqual(undo["change"]["previous_runtime"], opts["api_runtime"])
        operations.execute(self.op, self.client, undo)
        self.cluster.complete()
        self.assertEqual(operations.reconcile(self.op, self.client, undo)["status"], "VERIFIED")
        self.assertEqual(template, original)

    def start(self, component, action, **opts):
        self.cluster = Cluster(component, **opts)
        self.client = Mock(env="dev", region="us-east5", project="example-next", release_id="r")
        self.enterContext(patch.object(k8s_ops.infra, "outputs", return_value=stacks("dev")))
        self.enterContext(patch.object(k8s_ops.components, "Cluster", return_value=self.cluster))
        self.op = dict(request(component, action), request_id=str(uuid4()), release_id="r")

    def preview(self, **options):
        self.op["options"] = options
        return operations.preview(self.op, self.client)

    def test_hpa_excludes_fixed_count_and_waits_for_observed_generation(self):
        self.start("api", "scale", hpa=dict(min=1, max=5))
        for opts in (dict(replicas=3), dict(hpa_min=5, hpa_max=2), dict(hpa_min=2, hpa_max=4, replicas=2)):
            with self.assertRaises(ValueError):
                self.preview(**opts)
        plan = self.preview(hpa_min=2, hpa_max=3)
        self.assertEqual(self.cluster.writes, [])
        result = operations.execute(self.op, self.client, plan)
        self.assertEqual(result["status"], "ACCEPTED")
        self.cluster.complete()
        result = operations.reconcile(self.op, self.client, plan)
        self.assertEqual(result["status"], "VERIFIED")
        self.assertEqual(result["workload"]["hpa"]["max"], 3)
        self.assertEqual([k for k, _ in self.cluster.writes], ["hpa"])
        self.cluster.hpas.append(deepcopy(self.cluster.hpas[0]))
        with self.assertRaisesRegex(ValueError, "conflicting"):
            self.preview(hpa_min=2, hpa_max=3)

    def test_fixed_replicas_timeout_then_reconcile_without_resubmission(self):
        self.start("envoy", "scale")
        for n in (False, True, 0, 10001):
            with self.assertRaises(ValueError):
                self.preview(replicas=n)
        plan = self.preview(replicas=3)
        self.cluster.lose_reply = True
        with self.assertRaises(TimeoutError):
            operations.execute(self.op, self.client, plan)
        self.cluster.complete()
        self.assertEqual(operations.reconcile(self.op, self.client, plan)["status"], "VERIFIED")
        self.assertEqual(len(self.cluster.writes), 1)
        self.cluster.dep["metadata"]["annotations"][k8s_ops.MARKER] = "foreign"
        self.assertEqual(operations.reconcile(self.op, self.client, plan)["status"], "UNKNOWN")

    def test_resize_keeps_limits_separate_and_checks_readback(self):
        self.start("otel-collector", "resize")
        for invalid in (dict(cpu="0m"), dict(cpu="1", cpu_limit="900m"),
                        dict(memory_limit="64Mi"), dict(memory="1GB"), dict(cpu="1", replicas=2)):
            with self.assertRaises(ValueError):
                self.preview(**invalid)
        plan = self.preview(cpu="750m", memory="1Gi", cpu_limit="1000m", memory_limit="2Gi")
        operations.execute(self.op, self.client, plan)
        self.cluster.complete()
        resources = self.cluster.dep["spec"]["template"]["spec"]["containers"][0]["resources"]
        self.assertEqual(resources["requests"], dict(cpu="750m", memory="1Gi"))
        resources["limits"]["cpu"] = "1"
        self.assertEqual(operations.reconcile(self.op, self.client, plan)["status"], "VERIFIED")
        resources["limits"]["cpu"] = "2"
        self.assertEqual(operations.reconcile(self.op, self.client, plan)["status"], "UNKNOWN")

    def test_changed_uid_scope_or_pod_blocks_dispatch(self):
        self.start("hyperdx", "scale")
        plan = self.preview(replicas=2)
        self.cluster.dep["metadata"]["uid"] = "different"
        with self.assertRaisesRegex(ValueError, "changed"):
            operations.execute(self.op, self.client, plan)
        self.cluster.dep["spec"]["template"]["metadata"]["labels"] = {"app": "other"}
        with self.assertRaisesRegex(ValueError, "identity"):
            self.preview(replicas=2)
        self.client.project = "wrong"
        with self.assertRaisesRegex(ValueError, "cluster"):
            self.preview(replicas=2)
        self.assertEqual(self.cluster.writes, [])

    def test_autoscaler_retains_two_peers_and_checks_leader(self):
        self.start("autoscaler", "resize")
        self.assertEqual(operations.health("autoscaler", self.client)["leader"]["pod"], "a")
        plan = self.preview(memory="2Gi")
        self.cluster.lease["spec"]["holderIdentity"] = "another:nonce"
        with self.assertRaisesRegex(ValueError, "ready Pod"):
            operations.execute(self.op, self.client, plan)
        self.cluster.lease["spec"]["renewTime"] = "2020-01-01T00:00:00Z"
        with self.assertRaisesRegex(ValueError, "expired"):
            self.preview(memory="2Gi")
        self.op["action"] = "scale"
        with self.assertRaises(ValueError):
            self.preview(replicas=1)
        self.assertEqual(self.cluster.writes, [])

    def test_rollout_respects_unrelated_sidecar_or_configuration_changes(self):
        self.start("api", "scale")
        plan = self.preview(replicas=3)
        self.assertEqual(operations.execute(self.op, self.client, plan)["status"], "ACCEPTED")
        self.cluster.complete()
        template = self.cluster.dep["spec"]["template"]
        template["metadata"]["annotations"]["boxlite/config"] = "0"*64
        self.assertEqual(operations.reconcile(self.op, self.client, plan)["status"], "UNKNOWN")


class AdmissionPlatform(Platform):
    def api(self, action, **args):
        answer = super().api(action, **args)
        # tests/mocks/controls.rs returns the post-command reservation fence.
        if action == "resume":
            answer["reservations_closed"] = False
        return answer


class Pool(TestCase):
    def setUp(self):
        self.client = AdmissionPlatform()
        self.client.pool.update(min_instances=1, max_instances=4, ready=2, mode="auto",
                                floor=None, takeover=None, scale_in_suspended=False, suspend_until_ms=None)
        self.control = self.client.scaler
        self.client.scaler = self.scaler
        self.enterContext(patch.object(runner_ops.time, "time", self.client.time))
        self.enterContext(patch.object(runner_ops.candidate, "download",
                                       return_value=(None, dict(runner_next=OLD["runner"]))))

    def scaler(self, action, **fields):
        if action == "status":
            return self.control(action, **fields)
        self.client.events.append((action, fields))
        s = self.client.pool
        self.assertEqual(s["revision"], fields["expected_revision"])
        self.assertEqual(fields["reason"], "maintenance")
        s["revision"] += 1
        rid = fields["request_id"]
        rec = dict(request_id=rid, action=action, revision=s["revision"],
                   release_id=self.client.release_id, status="completed")
        if action in ("reserve", "scale"):
            value = min(4, max(1, fields["count"]))
            s["floor" if action == "reserve" else "takeover"] = value
            rec.update(requested=fields["count"], target=value)
        elif action == "auto":
            s["takeover"] = None
        elif action == "drain":
            rec.update(status="in_progress")
        else:
            suspend = action == "suspend-scale-in"
            s.update(scale_in_suspended=suspend, suspend_until_ms=2000000 if suspend else None)
        self.client.receipts[rid] = rec
        return rec

    def preview(self, action, **options):
        self.op = dict(request("runner", action, **options), release_id=self.client.release_id,
                       request_id=str(uuid4()), reason="maintenance")
        return operations.preview(self.op, self.client)

    def apply(self, facts):
        return operations.execute(self.op, self.client, facts)

    def test_capacity_request_waits_for_actual_admission_and_reconciles_without_replay(self):
        self.client.pool["inflight"] = 1
        self.assertIsNone(self.preview("reserve", count=3, ttl="1h")["additional"])
        self.client.pool["compatible_inflight"] = 1
        plan = self.preview("reserve", count=3, ttl="30m")
        self.assertEqual(plan["additional"], 0)
        self.assertEqual(self.apply(plan)["status"], "ACCEPTED")
        self.client.pool.update(ready=3, inflight=0, compatible_inflight=0)
        self.assertEqual(operations.reconcile(self.op, self.client, plan)["status"], "VERIFIED")
        self.assertEqual(len(self.client.events), 1)
        self.client.receipts[self.op["request_id"]]["revision"] = 2
        self.assertEqual(operations.reconcile(self.op, self.client, plan)["status"], "UNKNOWN")

    def test_floor_takeover_auto_and_suspension_are_independent(self):
        self.apply(self.preview("reserve", count=2))
        plan = self.preview("scale", count=8)
        self.assertEqual((plan["limited_by"], plan["target"]), ("maxInstances", 4))
        self.assertEqual(self.apply(plan)["status"], "ACCEPTED")
        with self.assertRaises(ValueError):
            self.preview("reserve", count=3)
        self.apply(self.preview("pause-scale-in", ttl="1h"))
        self.apply(self.preview("auto"))
        self.assertTrue(self.client.pool["scale_in_suspended"])
        self.assertIsNone(self.client.pool["takeover"])
        self.assertEqual(self.client.pool["floor"], 2)
        self.apply(self.preview("resume-scale-in"))
        self.assertFalse(self.client.pool["scale_in_suspended"])

    def test_stale_revision_pause_and_invalid_inputs_are_blocking(self):
        for opts in (dict(count=True), dict(count=-1), dict(count=1, ttl="0m"), dict(count=1, ttl=4),
                     dict(count=1, bootstrap=True)):
            with self.assertRaises(ValueError):
                self.preview("reserve", **opts)
        with self.assertRaises(ValueError):
            self.preview("suspend-scale-in")
        plan = self.preview("reserve", count=1)
        self.client.pool["revision"] += 1
        with self.assertRaisesRegex(ValueError, "changed"):
            self.apply(plan)
        self.client.pool["pause_state"] = "paused"
        with self.assertRaisesRegex(ValueError, "pause"):
            self.preview("auto")
        self.assertEqual(self.client.events, [])

    def test_drain_has_delete_risk_and_waits_for_authoritative_confirmation(self):
        plan = self.preview("drain", runner="runner-11")
        self.assertTrue(plan["may_delete_vm"])
        self.assertEqual(self.apply(plan)["status"], "ACCEPTED")
        receipt = self.client.receipts[self.op["request_id"]]
        receipt.update(status="completed")
        self.assertEqual(operations.reconcile(self.op, self.client, plan)["status"], "UNKNOWN")
        receipt.update(phase="deleted")
        self.assertEqual(operations.reconcile(self.op, self.client, plan)["status"], "VERIFIED")

    def test_potential_scale_in_discloses_delete_risk_and_respects_suspension(self):
        plan = self.preview("scale", count=2)
        self.assertTrue(plan["may_delete_vm"])
        self.client.pool["scale_in_suspended"] = True
        with self.assertRaisesRegex(ValueError, "disabled"):
            self.apply(plan)
        self.client.pool.update(scale_in_suspended=False, mode="scale_out")
        with self.assertRaisesRegex(ValueError, "disabled"):
            self.preview("scale", count=1)
        self.client.pool["mode"] = "unknown"
        with self.assertRaisesRegex(ValueError, "policy"):
            self.preview("reserve", count=2)
        self.assertEqual(self.client.events, [])

    def test_lost_stop_response_can_only_be_observed(self):
        plan = self.preview("isolate", runner="runner-11")
        api = self.client.api

        def lost(action, **kwargs):
            response = api(action, **kwargs)
            if action == "stop":
                raise TimeoutError
            return response

        self.client.api = lost
        with self.assertRaises(TimeoutError):
            self.apply(plan)
        self.assertEqual(operations.reconcile(self.op, self.client, plan)["status"], "VERIFIED")
        self.client.machines["11"]["rev"] += 1
        self.assertEqual(operations.reconcile(self.op, self.client, plan)["status"], "UNKNOWN")
        self.assertEqual([k for k, _ in self.client.events], ["api-stop"])

    def test_foreign_stop_binary_or_epoch_drift_never_resumes(self):
        plan = self.preview("isolate", runner="runner-11")
        self.assertFalse(plan["may_delete_vm"])
        self.assertEqual(self.apply(plan)["status"], "VERIFIED")
        self.client.fault = "foreign-stop"
        with self.assertRaisesRegex(ValueError, "unverified stop"):
            self.preview("recover", runner="runner-11")
        self.client.fault = ""
        recovery = self.preview("recover", runner="runner-11")
        self.client.machines["11"]["digest"] = "sha256:" + "c"*64
        with self.assertRaises(Blocked):
            self.apply(recovery)
        self.client.machines["11"].update(epoch=2, digest=OLD["runner"]["binary_digest"])
        with self.assertRaisesRegex(ValueError, "changed"):
            self.apply(recovery)
        self.assertEqual([k for k, _ in self.client.events], ["api-stop"])
        self.client.machines["11"].update(epoch=1)
        self.assertEqual(self.apply(recovery)["status"], "VERIFIED")
        self.assertEqual([k for k, _ in self.client.events], ["api-stop", "api-resume"])
