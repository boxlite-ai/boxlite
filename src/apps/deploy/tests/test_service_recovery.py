"""A lost result can be recovered only from exact read-only evidence."""
from copy import deepcopy
import json
import os
from pathlib import Path
import tempfile
from unittest import TestCase
from unittest.mock import Mock, patch
from uuid import uuid4

from jobs import components, regions, service_recovery
from release import plan, targets
from test_ultra import BUCKET, EXAMPLE, PROJECT, artifact, stacks


class Recovery(TestCase):
    def setUp(self):
        self.client = Mock(env="ultra", project=PROJECT, region="us-east5", release_id=str(uuid4()))
        self.data, checksum = artifact()
        self.stacks = stacks()
        self.temp = Path(self.enterContext(tempfile.TemporaryDirectory()))
        self.req = dict(environment="ultra", component="envoy", action="deploy", options={},
                        tag=self.data["tag"], sha256=checksum, request_id=str(uuid4()),
                        release_id=self.client.release_id, evidence_dir=self.temp)
        self.cluster = Mock(env="ultra", ns="ultra")
        self.cluster.kube.return_value = '{"items":[]}'
        self.cluster.version.return_value = {"pod": "1"}
        self.objects = {}
        self.cluster.get.side_effect = lambda kind, name: self.objects.get((kind, name))
        self.cluster.apply.side_effect = self.apply
        self.enterContext(patch.dict(os.environ, CP_RELEASE_BUCKET=BUCKET))
        self.enterContext(patch.object(components, "Cluster", return_value=self.cluster))
        self.enterContext(patch.object(service_recovery.infra, "outputs",
                                      side_effect=lambda _, keys: {k: self.stacks[k] for k in keys}))
        self.enterContext(patch.object(service_recovery.candidate, "download", return_value=(None, self.data)))
        config = json.loads(EXAMPLE.read_bytes())["stages"]["ultra"]["deploy"]
        self.settings = regions.compile_pool("ultra", config, self.stacks, 1)
        self.objects["ConfigMap", "ultra-pool"] = dict(metadata=dict(uid="fixed"),
                                                      data={"pool.json": regions.canonical(self.settings)})

    def apply(self, obj):
        actual = deepcopy(obj)
        actual["metadata"].update(generation=2, resourceVersion="9", uid=str(uuid4()))
        self.objects[obj["kind"], obj["metadata"]["name"]] = actual
        if obj["kind"] == "Deployment":
            n = actual["spec"]["replicas"]
            actual["status"] = dict(observedGeneration=2, replicas=n, availableReplicas=n,
                                    updatedReplicas=n, readyReplicas=n)

    def deploy(self):
        facts = targets._service(self.req, self.client, self.temp)
        components.deploy(self.req, self.data, self.stacks, self.cluster)
        self.cluster.apply.reset_mock()
        self.cluster.probe_cache.reset_mock()
        self.cluster.kube.reset_mock()
        return facts

    def recover(self, facts):
        result = service_recovery.reconcile(self.req, self.client, facts)
        self.cluster.apply.assert_not_called()
        self.cluster.probe_cache.assert_not_called()
        for call in self.cluster.kube.call_args_list:
            self.assertEqual(call.args[0], "get")
        return result

    def test_envoy_requires_post_probe_fingerprint_and_matching_request(self):
        facts = self.deploy()
        self.assertTrue(self.recover(facts)["dual_entry"])
        dep = self.objects["Deployment", "envoy"]
        dep["metadata"]["generation"] += 1
        dep["status"]["observedGeneration"] += 1
        self.assertEqual(self.recover(facts)["status"], "UNKNOWN")
        dep["metadata"]["generation"] -= 1
        dep["status"]["observedGeneration"] -= 1
        dep["metadata"]["annotations"].clear()
        self.assertEqual(self.recover(facts)["status"], "UNKNOWN")

    def test_telemetry_never_repeats_writes_when_receipt_missing(self):
        self.req["component"] = "otel-collector"
        evidence = dict(trace_id="c"*32, accepted=["logs", "traces", "metrics"])
        with patch.object(components.telemetry, "probe", return_value=evidence) as probe:
            facts = self.deploy()
            self.assertEqual(self.recover(facts)["otlp_probe"], evidence)
            self.req.pop("evidence_dir")
            self.assertEqual(self.recover(facts)["status"], "UNKNOWN")
            probe.assert_called_once()

    def test_api_ready_and_loaded_and_scope_unchanged(self):
        self.req.update(component="api", options={"replicas": 1})
        facts = self.deploy()
        self.assertEqual(self.recover(facts)["loaded"], {"pod": "1"})
        dep = self.objects["Deployment", "api"]
        dep["status"]["readyReplicas"] = 0
        self.assertEqual(self.recover(facts)["status"], "ACCEPTED")
        dep["status"]["readyReplicas"] = 1
        self.objects["ConfigMap", "ultra-pool"]["metadata"]["uid"] = "replacement"
        self.assertEqual(self.recover(facts)["status"], "UNKNOWN")
        dep["spec"]["template"]["metadata"]["annotations"]["boxlite/config"] = "0" * 64
        self.assertEqual(self.recover(facts)["status"], "UNKNOWN")

    def test_regions_compare_both_maps_and_redis_directory(self):
        self.req.update(component="regions", options=dict(config_version=1, expected_version=0))
        facts = dict(config_version=1, snapshot_sha256=plan.digest(self.settings))
        self.assertEqual(self.recover(facts)["status"], "UNKNOWN")
        immutable = deepcopy(self.objects["ConfigMap", "ultra-pool"])
        immutable["immutable"] = True
        self.objects["ConfigMap", "ultra-pool-v1"] = immutable
        directory = self.settings["pool"].copy()
        [area] = directory.pop("regions")
        meta = dict(directory, region_order=[self.client.region])
        self.cluster.redis.side_effect = [2, [regions.canonical(meta), regions.canonical(area)], 3]
        self.assertEqual(self.recover(facts)["status"], "VERIFIED")
        self.assertEqual(self.recover(facts)["status"], "UNKNOWN")
        self.assertEqual([call.args[0] for call in self.cluster.redis.call_args_list], ["HLEN", "HMGET", "HLEN"])

    def test_migration_reads_complete_ledger_and_pool_in_read_only_transaction(self):
        self.req["component"] = "migrate"
        facts = dict(migrations=self.data["migrations"])
        ledger = "\n".join(k + "|" + v for k, v in facts["migrations"].items())
        with patch.dict(os.environ, CP_DATABASE_URL="postgresql://user:pass@10.2.0.5:5432/local"), \
                patch.object(service_recovery.migrate.subprocess, "run", return_value=Mock(stdout=ledger)) as run:
            self.assertEqual(self.recover(facts)["status"], "VERIFIED")
            query = run.call_args.kwargs["input"]
            self.assertTrue(query.startswith("BEGIN READ ONLY;"))
            self.assertIn("ultra-us-east5-next", query)
            self.assertNotIn("cp_init_next_pool", query)
            run.return_value.stdout = ""
            with self.assertRaisesRegex(RuntimeError, "migration readback mismatch"):
                self.recover(facts)

    def test_regions_stale_plan_or_apply_cannot_freeze_another_version(self):
        self.req.update(component="regions", options=dict(config_version=3, expected_version=1))
        pool = self.settings["pool"].copy()
        [area] = pool.pop("regions")
        current = [regions.canonical(dict(pool, region_order=[self.client.region])), regions.canonical(area)]
        with patch.object(regions, "MSTAGE", EXAMPLE):
            self.cluster.redis.side_effect = [2, current]
            facts = targets._service(self.req, self.client, self.temp)
            self.assertEqual(facts["config_version"], 3)
            self.cluster.redis.side_effect = [2, [current[0], "{}"]]
            with self.assertRaisesRegex(ValueError, "directory"):
                components.run(self.req, self.data, self.stacks)
            self.req["options"]["expected_version"] = 2
            with self.assertRaisesRegex(ValueError, "directory"):
                targets._service(self.req, self.client, self.temp)
            with self.assertRaisesRegex(ValueError, "directory"):
                components.run(self.req, self.data, self.stacks)
        self.cluster.config.assert_not_called()
        self.assertEqual([c.args[0] for c in self.cluster.redis.call_args_list],
                         ["HLEN", "HMGET", "HLEN", "HMGET"])

    def test_regions_empty_bootstrap_and_offline_preview(self):
        self.req.update(component="regions", options=dict(config_version=1, expected_version=0, bootstrap=True))
        with patch.object(regions, "MSTAGE", EXAMPLE):
            components.run(dict(self.req, action="preview"), self.data, self.stacks)
            self.cluster.get.assert_not_called()
            self.cluster.redis.assert_not_called()
            with self.assertRaisesRegex(ValueError, "directory"):
                targets._service(self.req, self.client, self.temp)
            self.objects.clear()
            self.cluster.redis.return_value = 1
            with self.assertRaisesRegex(ValueError, "directory"):
                targets._service(self.req, self.client, self.temp)
            self.cluster.redis.return_value = 0
            self.assertEqual(targets._service(self.req, self.client, self.temp)["config_version"], 1)
        self.cluster.config.assert_not_called()
