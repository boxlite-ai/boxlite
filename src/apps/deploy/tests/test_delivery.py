"""Mac delivery contract with a lost GCE response and controller handoff."""
import copy
import json
import os
from pathlib import Path
import subprocess
import tempfile
from unittest import TestCase
from unittest.mock import Mock, patch
import uuid

from infra import rehearsal
from jobs import regions
from kubernetes import manifests
from release import delivery, state
from test_ultra import BUCKET, EXAMPLE, PROJECT, artifact, stacks


class Delivery(TestCase):
    def setUp(self):
        self.root = Path(self.enterContext(tempfile.TemporaryDirectory())).resolve()
        self.plan, self.request = str(uuid.uuid4()), str(uuid.uuid4())
        self.cloud = dict(config_version=1, pool_id="ultra-us-east5-next", bucket=BUCKET)
        self.batch = dict(self.cloud, plan_id=self.plan, request_id=self.request, count=1,
                          tag="mock-v1", manifest_sha256="a"*64, region="us-east5", project=PROJECT)
        self.batch["binary_digest"] = "sha256:" + "b"*64
        metadata = {"startup-script": rehearsal.first_boot(PROJECT, BUCKET),
                    "boxlite-mock-tag": "mock-v1", "boxlite-mock-archive": "c"*64,
                    "boxlite-mock-binary": self.batch["binary_digest"]}
        self.batch["body"] = {"instanceProperties": {"metadata": {"items": [
            {"key": k, "value": v} for k, v in metadata.items()]}}}
        self.observe = Mock(return_value=((self.cloud, "pool", "1"),
                                         dict(batch=self.batch, term="leader", phase="submitting", fresh=True, revision=1)))
        self.ops = []
        self.receipt = dict(operation_id="op", operation_group_id="123")
        self.vm = dict(id="765", project=PROJECT, plan_id=self.plan, labels={}, status="RUNNING")
        self.report = dict(receipt=self.receipt, failed=0, unknown=0, delivered=[self.vm])
        self.lose = False
        self.enterContext(patch.object(delivery, "probe", side_effect=self.probe))

    def probe(self, path, command, *args, authorize=None):
        if command == "submit":
            authorize()
        self.ops.append(command)
        if command == "prepare":
            return self.batch
        if command == "submit":
            self.assertTrue((path / "claimed").exists())
            self.assertEqual(state.read(args[0]), self.batch)
            if self.lose:
                raise subprocess.TimeoutExpired("submit", 90)
            return self.receipt
        if command == "reconcile":
            return self.report
        self.assertEqual(command, "label")
        self.assertEqual(args[1], self.vm["id"])
        return dict(self.vm, labels={"boxlite-host": args[1]})

    def dispatch(self):
        return delivery.dispatch(self.root, self.plan, self.request, self.observe, Mock())["status"]

    def test_lost_reply_reconciles_original_even_after_handoff_and_expiry(self):
        self.lose = True
        self.assertEqual(self.dispatch(), "UNKNOWN")
        self.observe.return_value[1].update(fresh=False, term="successor")
        self.report.update(receipt=None, unknown=1)
        self.assertEqual(self.dispatch(), "UNKNOWN")
        self.report.update(receipt=self.receipt, unknown=0)
        self.assertEqual(self.dispatch(), "VERIFIED")
        self.assertEqual(self.ops, ["prepare", "submit", "reconcile", "reconcile", "label"])
        self.assertEqual(state.read(self.root / self.request / "confirmed")["host"], "765")

    def test_terminal_readback_after_lost_label_ack_never_writes(self):
        self.lose = True
        self.assertEqual(self.dispatch(), "UNKNOWN")
        self.observe.return_value[1].update(phase="delivered", fresh=False)
        self.assertEqual(self.dispatch(), "UNKNOWN")
        self.vm["labels"]["boxlite-host"] = self.vm["id"]
        self.assertEqual(self.dispatch(), "VERIFIED")
        self.request = self.batch["request_id"] = str(uuid.uuid4())
        with self.assertRaisesRegex(ValueError, "missing original"):
            self.dispatch()
        self.assertEqual(self.ops, ["prepare", "submit", "reconcile", "reconcile"])

    def test_failed_insert_needs_matching_controller_and_cloud_receipts(self):
        self.report.update(failed=1, delivered=[])
        self.assertEqual(self.dispatch(), "UNKNOWN")
        directory = self.root / self.request
        decision = self.observe.return_value[1]
        decision.update(phase="failed", fresh=False, failure=dict(self.receipt, operation_id="other"))
        self.assertEqual(self.dispatch(), "UNKNOWN")
        self.assertFalse(delivery.rejected(directory))
        decision.update(failure=self.receipt)
        self.report.update(unknown=1)
        self.assertEqual(self.dispatch(), "ACCEPTED")
        self.assertFalse(delivery.rejected(directory))
        self.report.update(unknown=0)
        self.assertEqual(self.dispatch(), "FAILED")
        self.assertEqual(self.dispatch(), "FAILED")
        self.assertTrue(delivery.rejected(directory))
        self.assertEqual(self.ops.count("submit"), 1)
        state.publish(directory / "machine", self.vm)
        self.assertFalse(delivery.rejected(directory))

    def test_stale_intent_and_changed_leader_do_not_submit(self):
        self.observe.return_value[1]["fresh"] = False
        with self.assertRaisesRegex(ValueError, "expired"):
            self.dispatch()
        self.observe.return_value[1]["fresh"] = True
        changed = copy.deepcopy(self.observe.return_value)
        changed[1]["term"] = "another"
        self.observe.side_effect = [self.observe.return_value, changed]
        with self.assertRaisesRegex(ValueError, "changed"):
            self.dispatch()
        self.assertEqual(self.ops, ["prepare"])

    def test_unrecognized_startup_script_is_not_executed(self):
        self.batch["body"]["instanceProperties"]["metadata"]["items"][0]["value"] += "# tamper"
        with self.assertRaisesRegex(ValueError, "unverified mock startup"):
            self.dispatch()
        self.assertFalse(self.ops)

    def test_authorization_rechecked_after_cloud_preflight(self):
        original = self.observe.return_value
        expired = copy.deepcopy(original)
        expired[1]["fresh"] = False
        self.observe.side_effect = [original, original, expired]
        with self.assertRaisesRegex(ValueError, "authorization changed"):
            self.dispatch()
        self.assertEqual(self.ops, ["prepare"])
        self.assertFalse((self.root / self.request / "claimed").exists())

    def test_unknown_blocks_new_delivery_and_foreign_host_is_never_labeled(self):
        self.vm["plan_id"] = "other"
        self.assertEqual(self.dispatch(), "UNKNOWN")
        self.plan = self.batch["plan_id"] = str(uuid.uuid4())
        self.request = self.batch["request_id"] = str(uuid.uuid4())
        with self.assertRaisesRegex(ValueError, "unresolved"):
            self.dispatch()
        self.assertEqual(self.ops, ["prepare", "submit", "reconcile"])

    def test_at_most_four_even_if_inventory_lags(self):
        for i in range(4):
            self.plan = self.vm["plan_id"] = self.batch["plan_id"] = str(uuid.uuid4())
            self.request = self.batch["request_id"] = str(uuid.uuid4())
            self.vm["id"] = str(i + 1)
            self.assertEqual(self.dispatch(), "VERIFIED")
            state.publish(self.root / self.request / "machine", self.vm)
        self.request = self.batch["request_id"] = str(uuid.uuid4())
        with self.assertRaisesRegex(ValueError, "limit"):
            self.dispatch()
        self.assertEqual(self.ops.count("submit"), 4)

    def test_metadata_is_private_and_backend_health_is_required_only_for_rehearsal(self):
        mock, _ = artifact()
        req = dict(component="hyperdx", environment="ultra", options={})

        def pod():
            return manifests.resources(req, mock, stacks())[-1]["spec"]["template"]["spec"]

        self.assertEqual(len(pod()["containers"]), 1)
        token = rehearsal.enabled.set(True)
        self.addCleanup(rehearsal.enabled.reset, token)
        image = "us-east5-docker.pkg.dev/example-ultra/ultra-mock-images/hyperdx-meta@sha256:" + "e"*64
        with patch.dict(os.environ, CP_HYPERDX_METADATA_IMAGE=image):
            spec = pod()
        app, meta = spec["containers"]
        self.assertFalse(spec["automountServiceAccountToken"])
        self.assertEqual(meta["image"], image)
        self.assertEqual(meta["command"][1:3], ["--bind_ip", "127.0.0.1"])
        self.assertNotIn("ports", meta)
        self.assertIn("ping:1", meta["readinessProbe"]["exec"]["command"][-1])
        self.assertIn("127.0.0.1:8000/health", app["readinessProbe"]["exec"]["command"][-1])
        self.assertEqual({v["name"] for v in spec["volumes"]}, {"config", "metadata", "metadata-tmp"})
        for bad in (image.replace("ultra-mock-", "other-"), image.split("@")[0] + ":latest"):
            with patch.dict(os.environ, CP_HYPERDX_METADATA_IMAGE=bad), self.assertRaises(ValueError):
                pod()

    def test_mac_only_enabled_for_rehearsal_and_active_pool(self):
        mock, _ = artifact()
        req = dict(component="autoscaler", environment="ultra", options={})
        def flags():
            resources = manifests.resources(req, mock, stacks())
            pod = resources[-1]["spec"]["template"]["spec"]
            return {v["name"]: v.get("value") for v in pod["containers"][0]["env"]}
        self.assertNotIn("CP_ULTRA_MAC_DELIVERY", flags())
        token = rehearsal.enabled.set(True)
        self.addCleanup(rehearsal.enabled.reset, token)
        self.assertEqual(flags()["CP_ULTRA_MAC_DELIVERY"], "1")
        image = "us-east5-docker.pkg.dev/example-ultra/ultra-mock-images/cache-probe@sha256:" + "f"*64
        with patch.dict(os.environ, CP_CACHE_PROBE_IMAGE=image):
            docs = manifests.resources(dict(req, component="envoy"), mock, stacks())
            pod = docs[-1]["spec"]["template"]["spec"]
            self.assertEqual(pod["containers"][1]["image"], image)
            self.assertFalse(pod["automountServiceAccountToken"])
            for process in (pod["containers"][0], pod["initContainers"][0]):
                self.assertEqual(process["command"], ["envoy"])
                self.assertEqual(process["securityContext"]["runAsUser"], 65532)
                self.assertTrue(process["securityContext"]["runAsNonRoot"])
                self.assertFalse(process["securityContext"]["allowPrivilegeEscalation"])
                self.assertEqual(process["securityContext"]["capabilities"]["drop"], ["ALL"])
        self.enterContext(patch.dict(os.environ, CP_RELEASE_BUCKET=BUCKET))
        deploy = json.loads(EXAMPLE.read_bytes())["stages"]["ultra"]["deploy"]
        cfg = regions.compile_pool("ultra", deploy, stacks(), 7)
        cluster = Mock()
        def check():
            cluster.get.return_value = dict(metadata=dict(uid="pool", resourceVersion="8"),
                                            data={"pool.json": json.dumps(cfg)})
            return delivery.settings(cluster, stacks()["runner-infra"])
        with self.assertRaises(ValueError):
            check()
        cfg.update(mode="scale_out")
        cfg["pool"]["regions"][0].update(allow_create=True, allow_scale_out=True)
        self.assertEqual(check(), (cfg["gcp"], "pool", "8"))
        cfg["gcp"]["template_version"] = "v2"
        with self.assertRaises(ValueError):
            check()
