"""Native readiness with simulated cloud reads and actual flattened hash shapes."""
from copy import deepcopy
import json
import os
import runpy
import unittest
from unittest.mock import Mock, patch
from urllib.error import HTTPError

from release import candidate, native_image, native_readiness as readiness


PROJECT = "example-ultra"
REGION = "us-east5"
ZONE = REGION + "-a"
BUCKET = "ultra-example"
VM = "1234567890123456789"
RID = runpy.run_path(str(native_image.SOURCE / "native_boot.py"))["runner_id"]("ultra", PROJECT, ZONE, VM)
NOW = 100_000


def manifest(embedded=False):
    path = f"projects/{PROJECT}/global/images/ultra-"
    name = "system" if embedded else "runner-next-pkg1-" + "a" * 20
    runner = dict(pool="next", template_version="v1", native_sha256="a" * 64, build_sha256="b" * 64,
                  image_digest="sha256:" + "c" * 64, binary_digest="sha256:" + "d" * 64,
                  package_uri=f"gs://{BUCKET}/releases/stable/runner-next.tar.gz", package_sha256="e" * 64,
                  system_image=dict(path=path + name, id="101"), data_image=dict(path=path + "data", id="102"))
    if not embedded:
        runner["program_source"] = "package-v1"
    return dict(tag="stable", runner_next=runner)


def shape(record, *prefixes, compute=False):
    for prefix in prefixes:
        record[prefix + "_cpu_milli"] = record[prefix + "_mem_mib"] = "0"
        if not compute:
            record[prefix + "_disk_bytes"] = "0"


def samples():
    shared = dict(region_id=REGION, runner_id=RID, runner_process_id="00112233-4455-6677-8899-aabbccddeeff",
                  stream_epoch="4")
    reg = dict(shared, vm_instance_id=VM, project_id=PROJECT, zone=ZONE, data_disk_ref="example-data",
               disk_identity="private-disk", rpc_version="dispatch-v1", supported_wire_formats='["prost-v1"]',
               control_rev="9", boot_seq="3", draining="0", retiring="0", route_until_ms="120000", last_heartbeat="41",
               binary_digest="sha256:" + "d" * 64, image_digest="sha256:" + "c" * 64,
               physical_cpu_milli="32000", physical_mem_mib="131072", physical_disk_bytes="640000000000")
    snap = dict(shared, ledger_epoch="8", health="ready", accepting_start="1", accepting_create="1",
                applied_control_rev="9", retiring="0", retired="0", pending_write_bytes="0",
                pending_exec_events="0", event_seq="5", acked_seq="5", sampled_through="5")
    for prefix in ("heartbeat", "snapshot"):
        snap[prefix + "_seq"] = "41"
        snap[prefix + "_at_ms"] = "90000"
        snap[prefix + "_valid_until_ms"] = "120000"
    snap.update({k: v for k, v in reg.items() if k.startswith("physical_")})
    shape(snap, "allocated", "usage", "pending_start")
    shape(snap, "host_overhead", "reserved", compute=True)
    snap.update(host_overhead_mem_mib="128", reserved_cpu_milli="500", usage_disk_bytes="3000000000")
    ledger = dict(shared, ledger_epoch="8", applied_through="5", applied_snapshot_seq="41", sampled_through="5",
                  revision="12", policy_version="1", holds="0", uncovered_count="0")
    shape(ledger, "allocated", "held", "held_estimate")
    shape(ledger, "uncovered", compute=True)
    return reg, snap, ledger


class NativeReadiness(unittest.TestCase):
    def setUp(self):
        self.enterContext(patch.dict(os.environ, CP_RELEASE_BUCKET=BUCKET, CP_VALKEY_URL="redis://foreign.invalid"))
        self.client = Mock(env="ultra", project=PROJECT, region=REGION)
        self.pool = dict(env="ultra", region=REGION, pool_id=f"ultra-{REGION}-next", revision=4,
                         config_version=7, pause_state="active", release_id=None, unresolved=False, verified=True,
                         instances=1, ready=1, inflight=0, stable_candidate_tag="stable", stable_manifest_sha256="f" * 64)
        self.client.scaler.return_value = self.pool
        self.vm = dict(id=VM, zone=ZONE, channel="release", project=PROJECT, status="RUNNING",
                       native_sha256="a" * 64, disks=["boot", "disks/example-data"])
        self.client.discover.return_value = {VM: self.vm}
        gke = dict(module="gke", environment="ultra", namespace="ultra", cluster="ultra", project=PROJECT,
                   region=REGION, envoy="redis://envoy.ultra.internal:6379")
        self.enterContext(patch.object(readiness.inspection, "stack", return_value=gke))
        self.cloud = dict(environment="ultra", project=PROJECT, region=REGION, pool_id=self.pool["pool_id"],
                          network="ultra", subnet="ultra", template="ultra-runner-v1", template_version="v1",
                          bucket=BUCKET, config_version=7, endpoints=dict(envoy=gke["envoy"],
                          api="https://api.ultra.internal:8443", otlp="http://otel.ultra.internal:4318"))
        region = dict(region_id=REGION, zones=[ZONE], policy_version=1)
        self.doc = dict(pool=dict(config_version=7, regions=[region]), gcp=self.cloud)
        self.enterContext(patch.object(readiness.components.Cluster, "get", side_effect=self.config))
        self.redis = self.enterContext(patch.object(readiness.components.Cluster, "redis", side_effect=self.read))
        self.stable = manifest()
        self.download = self.enterContext(patch.object(candidate, "download", return_value=(None, self.stable)))
        self.records = samples()

    def config(self, kind, name):
        self.assertEqual((kind, name), ("ConfigMap", "ultra-pool"))
        return {"data": {"pool.json": json.dumps(self.doc)}}

    def read(self, operation, *args):
        if operation == "SMEMBERS":
            self.assertEqual(args, (f"bl:v1:ultra:region:{REGION}:runners",))
            return [RID]
        self.assertEqual(operation, "EVAL")
        self.assertEqual(args[:2], (readiness.SAMPLE, "3"))
        self.assertEqual(args[2:], tuple(f"bl:v1:ultra:runner:{{{RID}}}:{kind}" for kind in ("reg", "snapshot", "ledger")))
        return [[v for pair in item.items() for v in pair] for item in self.records]

    def report(self, target=None):
        result = readiness.inspect(self.client, target, now_ms=NOW)
        self.assertFalse(result["retirement_authorized"])
        self.assertFalse(result["automatic_release_allowed"])
        for sensitive in (VM, PROJECT, BUCKET, RID, "example-data", "private-disk", "internal", "private-value"):
            self.assertNotIn(sensitive, json.dumps(result))
        return result

    def test_idle_usage_is_not_a_workload_or_retirement_permit(self):
        result = self.report()
        self.assertEqual(result["status"], "VERIFIED", result)
        self.assertEqual(result["transition"], "stable-only")
        self.assertIsNone(result["target_binary_digest"])
        self.assertEqual(result["hosts"][0]["usage"]["disk_bytes"], 3000000000)
        self.assertEqual(result["hosts"][0]["reserved"]["cpu_milli"], 500)
        self.assertEqual(self.download.call_args.args[:2], ("stable", "f" * 64))
        self.assertEqual([call.args for call in self.client.scaler.call_args_list], [("status",), ("status",)])
        self.client.api.assert_not_called()
        self.assertEqual(os.environ["CP_VALKEY_URL"], "redis://foreign.invalid")

    def test_transitions_and_binary_pins(self):
        target = manifest()
        self.assertEqual(self.report(target)["transition"], "same-package")
        target["runner_next"].update(binary_digest="sha256:" + "1" * 64)
        self.assertIn("TARGET_UNVERIFIED", self.report(target)["reasons"])
        target["runner_next"].update(package_sha256="2" * 64)
        result = self.report(target)
        self.assertEqual(result["transition"], "compatible")
        self.assertNotEqual(result["stable_binary_digest"], result["target_binary_digest"])
        target["runner_next"]["native_sha256"] = "3" * 64
        self.assertEqual(self.report(target)["transition"], "replace-host")
        self.stable.update(manifest(embedded=True))
        result = self.report(manifest())
        self.assertEqual((result["stable_source"], result["target_source"]), ("embedded", "package-v1"))
        self.assertIn("HOST_REPLACEMENT_REQUIRED", result["reasons"])

    def test_scope_mismatch_stops_before_reading_registrations(self):
        self.cloud["endpoints"]["envoy"] = "redis://envoy.ultra.internal:6380"
        self.assertEqual(self.report()["reasons"], ["SCOPE_UNVERIFIED"])
        self.client.scaler.assert_not_called()
        self.redis.assert_not_called()

    def test_foreign_and_legacy_artifacts_fail_closed(self):
        for changes in (dict(package_uri="gs://foreign/releases/test/runner-next.tar.gz"),
                        dict(template_version="v2"), dict(binary_digest="private-value")):
            target = manifest()
            target["runner_next"].update(changes)
            self.assertEqual(self.report(target)["status"], "UNKNOWN")
        target = manifest(embedded=True)
        for field in ("native_sha256", "build_sha256", "image_digest"):
            del target["runner_next"][field]
        self.assertIn("TARGET_UNVERIFIED", self.report(target)["reasons"])
        self.redis.assert_not_called()

    def test_permissions_never_mask_the_live_samples_or_prove_vm_identity(self):
        self.client.discover.side_effect = HTTPError("https://private-value", 403, "private-value", {}, None)
        result = self.report()
        self.assertEqual(result["status"], "UNKNOWN")
        self.assertEqual(result["vm_inventory"], "ACCESS_DENIED")
        self.assertEqual(len(result["hosts"]), 1)
        self.client.discover.side_effect = None
        self.vm["disks"][1] = "wrong"
        self.assertIn("VM_INVENTORY_MISMATCH", self.report()["reasons"])

    def test_heartbeat_does_not_extend_expired_api_route(self):
        self.records[0]["route_until_ms"] = str(NOW)
        report = self.report()
        self.assertIn("API_ROUTE_EXPIRED", report["reasons"])
        self.assertTrue(report["hosts"][0]["heartbeat_valid"])
        self.assertFalse(report["hosts"][0]["route_valid"])
        self.assertEqual(report["status"], "BLOCKED")

    def test_static_reservations_do_not_hide_real_work_or_accounting_lag(self):
        for index, key, reason in (
                (1, "allocated_cpu_milli", "ALLOCATED"), (2, "allocated_disk_bytes", "ALLOCATED"),
                (2, "held_mem_mib", "HELD"), (2, "held_estimate_cpu_milli", "HELD"), (2, "holds", "HELD"),
                (1, "pending_write_bytes", "PENDING"), (1, "pending_start_cpu_milli", "PENDING"),
                (1, "pending_exec_events", "PENDING"), (2, "uncovered_count", "PENDING"),
                (2, "applied_through", "EVENTS_NOT_RECONCILED"), (1, "acked_seq", "EVENTS_NOT_RECONCILED")):
            with self.subTest(field=key):
                self.records = samples()
                self.records[index][key] = "1"
                self.assertIn(reason, self.report()["reasons"])

    def test_bad_sample_cannot_pass(self):
        for index, key, value in (
                (0, "runner_process_id", "invalid"), (0, "vm_instance_id", "17"), (0, "route_until_ms", "1"),
                (0, "binary_digest", "sha256:" + "1" * 64), (0, "image_digest", "invalid"),
                (0, "last_heartbeat", "40"), (2, "uncovered_mem_mib", "1"),
                (1, "accepting_start", "0"), (1, "applied_control_rev", "1"), (1, "heartbeat_at_ms", "25"),
                (1, "retiring", "1"), (1, "retired", "1"), (1, "pending_exec_events", "-1"),
                (2, "runner_process_id", "private-value"), (2, "ledger_epoch", "7"), (2, "stream_epoch", "0"),
                (2, "applied_snapshot_seq", "40"), (2, "held_disk_bytes", "9007199254740992")):
            with self.subTest(field=key):
                self.records = samples()
                self.records[index][key] = value
                self.assertNotEqual(self.report()["status"], "VERIFIED")
        self.records = samples()
        del self.records[2]["held_estimate_cpu_milli"]
        self.assertEqual(self.report()["status"], "UNKNOWN")

    def test_stop_owner_never_licenses_resume(self):
        reg, snap, _ = self.records
        reg["draining"] = "1"
        snap.update(accepting_create="0", accepting_start="0")
        self.assertIn("STOP_OWNER_UNKNOWN", self.report()["reasons"])
        reg["drain_plan_id"] = "private-value"
        self.assertIn("STOPPED_BY_PLAN", self.report()["reasons"])

    def test_pool_recheck_detects_changes(self):
        changed = deepcopy(self.pool)
        changed["revision"] += 1
        self.client.scaler.side_effect = [self.pool, changed]
        self.assertIn("POOL_CHANGED", self.report()["reasons"])

    def test_expired_during_inventory_is_not_a_success(self):
        with patch.object(readiness, "time") as clock:
            clock.time.side_effect = [100, 120]
            result = readiness.inspect(self.client)
        self.assertIn("SAMPLE_EXPIRED", result["reasons"])
        self.assertEqual(result["status"], "BLOCKED")

    def test_absent_hosts_do_not_prove_readiness(self):
        self.pool.update(instances=0, ready=0)
        self.redis.side_effect = [[], []]
        self.client.discover.return_value = {}
        self.assertIn("NO_REGISTERED_HOSTS", self.report()["reasons"])
