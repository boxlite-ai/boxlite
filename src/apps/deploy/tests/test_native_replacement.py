"""Replacement replay against a fake scaler, API, GCE roster and flattened Native records."""
from copy import deepcopy
import json
import os
from pathlib import Path
import runpy
import tempfile
import unittest
from unittest.mock import Mock, patch
from urllib.error import HTTPError
import uuid

from infra import isolation
from release import candidate, engine, native_images, native_image, native_readiness, native_replacement as replace
from release import state, targets
import test_native_readiness as fixture


class ImagePermissions(unittest.TestCase):
    def setUp(self):
        self.enterContext(patch.object(isolation, "managed", return_value=True))
        self.enterContext(patch.dict(os.environ,
            CLOUDSDK_AUTH_IMPERSONATE_SERVICE_ACCOUNT="ultra-release" + isolation.DOMAIN))
        self.client = Mock(project=fixture.PROJECT, env="ultra", region=fixture.REGION)
        self.runner = fixture.manifest()["runner_next"]
        self.previous = fixture.manifest(True)["runner_next"]
        self.previous["system_image"]["id"] = "103"
        self.cloud = {i["path"]: i["id"] for r in (self.runner, self.previous)
                      for i in (r["system_image"], r["data_image"])}
        self.client.gce.side_effect = lambda path, **kw: dict(status="READY", id=self.cloud[path[11:]])
        self.cluster = self.enterContext(patch.object(native_images.inspection, "cluster")).return_value
        self.replicas = self.enterContext(patch.object(native_images.scaler_iam, "replicas"))
        self.replicas.return_value = ("uid", {"a": "one", "b": "two"})
        self.deny = None

        def kube(operation, flag, pod, *args, **kw):
            self.assertEqual(operation, "exec")
            checks = json.loads(args[-1])
            self.assertEqual(len(checks), 3)
            result = {}
            for name, (url, permissions) in checks.items():
                self.assertEqual(permissions, ["compute.images.get"])
                self.assertTrue(url.endswith("/testIamPermissions"))
                result[name] = [] if pod == self.deny and name == "image_0" else permissions
            return json.dumps(result)

        self.cluster.kube.side_effect = kube

    def check(self):
        return native_images.check(self.client, self.runner, self.previous)

    def test_both_identities_and_distinct_live_replicas(self):
        self.assertEqual(self.check(), dict(status="VERIFIED", reasons=[], images_checked=3, replicas_checked=2))
        self.assertEqual(self.client.gce.call_count, 6)
        self.deny = "b"
        self.assertIn("SCALER_SYSTEM_IMAGE_DENIED", self.check()["reasons"])
        self.replicas.side_effect = [self.replicas.return_value, ("new", {"a": "one", "b": "two"})]
        self.assertIn("SCALER_IDENTITY_CHANGED", self.check()["reasons"])

    def test_project_mismatch_and_replaced_image_fail_closed(self):
        self.runner["system_image"]["path"] = "projects/wrong/global/images/ultra-system"
        self.assertEqual(self.check()["status"], "UNKNOWN")
        self.client.gce.assert_not_called()
        self.runner = fixture.manifest()["runner_next"]
        self.client.gce.side_effect = HTTPError("https://private.invalid", 403, "private", {}, None)
        self.assertEqual(self.check()["reasons"], ["RELEASE_IMAGE_DENIED"])
        self.client.gce.side_effect = None
        self.client.gce.return_value = dict(id="900", status="READY")
        self.assertNotEqual(self.check()["status"], "VERIFIED")
        self.cluster.kube.assert_not_called()


class Replacement(unittest.TestCase):
    def setUp(self):
        self.enterContext(patch.dict(os.environ, CP_RELEASE_BUCKET=fixture.BUCKET))
        self.enterContext(patch.object(isolation, "managed", return_value=True))
        self.enterContext(patch.object(replace.time, "time", return_value=fixture.NOW / 1000))
        self.client = Mock(env="ultra", region=fixture.REGION, project=fixture.PROJECT, release_id=self.uid())
        self.work = Path(self.enterContext(tempfile.TemporaryDirectory())) / self.client.release_id
        self.work.mkdir()
        self.req = dict(environment="ultra", component="runner", action="deploy", request_id=self.uid(),
                        release_id=self.client.release_id, tag="next", sha256="7" * 64, options=dict(
                            previous_tag="stable", previous_sha256="8" * 64, replacement=True))
        self.pool = dict(env="ultra", region=fixture.REGION, pool_id="ultra-us-east5-next", revision=2,
                         config_version=4, pause_state="active", release_id=None, unresolved=False,
                         min_instances=1, max_instances=4, mode="auto", scale_in_suspended=False, verified=True,
                         floor=None, takeover=None,
                         instances=4, ready=4, inflight=0, stable_candidate_tag="stable", stable_manifest_sha256="8"*64)
        self.old = dict(fixture.manifest(), evidence={})
        self.new = deepcopy(self.old)
        self.new.update(tag="next")
        self.new["runner_next"].update(binary_digest="sha256:" + "6"*64, package_sha256="4"*64,
                                       package_uri=f"gs://{fixture.BUCKET}/releases/next/runner-next.tar.gz")
        self.enterContext(patch.object(candidate, "download", side_effect=lambda tag, *args, **kw:
                                      (None, self.old if tag == "stable" else self.new)))
        self.images = self.enterContext(patch.object(native_images, "check", return_value=dict(status="VERIFIED")))
        self.cloud = dict(project=fixture.PROJECT, region=fixture.REGION, template_version="v1",
                          config_version=4, bucket=fixture.BUCKET)
        self.enterContext(patch.object(native_readiness, "_scope", return_value=(
            Mock(), self.cloud, dict(zones=[fixture.ZONE], policy_version=1))))
        self.hosts, self.rows, self.plans, self.metadata = {}, {}, {}, {}
        derive = runpy.run_path(str(native_image.SOURCE / "native_boot.py"))["runner_id"]
        for index in range(4):
            runner = (self.old if index < 2 else self.new)["runner_next"]
            vm = str(101 + index)
            rid = derive("ultra", fixture.PROJECT, fixture.ZONE, vm)
            rows = fixture.samples()
            for row in rows:
                row.update(runner_id=rid)
            rows[0].update(vm_instance_id=vm, binary_digest=runner["binary_digest"],
                           data_disk_ref="data-" + vm)
            self.rows[rid] = rows
            self.hosts[vm] = dict(id=vm, name="ultra-next-" + vm, project=fixture.PROJECT,
                                  zone=fixture.ZONE, channel="release",
                                  status="RUNNING", plan=self.uid(), native_sha256=runner["native_sha256"],
                                  disks=["boot-" + vm, "disks/data-" + vm], disk_ids=["1"+vm, "2"+vm])
            self.plans[vm] = dict(vm_instance_id=vm, verified=True, plan_id=self.hosts[vm]["plan"],
                                  retiring=False, binary_digest=runner["binary_digest"])
            self.metadata[vm] = dict(id=vm, metadata=dict(items=[
                dict(key="boxlite-native-package-uri", value=runner["package_uri"]),
                dict(key="boxlite-native-package-sha256", value=runner["package_sha256"]),
                dict(key="boxlite-native-binary-digest", value=runner["binary_digest"]),
                dict(key="boxlite-image-digest", value=runner["image_digest"])]))
        self.enterContext(patch.object(native_readiness, "_directory", side_effect=lambda *_: sorted(self.rows)))
        self.enterContext(patch.object(native_readiness, "_sample", side_effect=lambda _, rid: self.rows[rid]))
        self.enterContext(patch.object(replace.empty_host, "verify",
                                      side_effect=lambda client, host, *args, **kw: host["id"]))
        self.client.discover.side_effect = lambda: deepcopy(self.hosts)
        self.client.gce.side_effect = lambda vm, **_: self.metadata[vm.rsplit("-", 1)[1]]
        self.client.scaler.side_effect = self.scaler
        self.client.api.side_effect = self.api
        self.permitted = True
        self.receipts, self.writes = {}, []
        self.lost, self.pending, self.expire = None, None, False

    @staticmethod
    def uid():
        return str(uuid.uuid4())

    def api(self, action, **fields):
        response = dict(release_id=self.client.release_id, verified=True)
        if action == "verify-image":
            if not self.permitted:
                raise PermissionError("private-value")
            return dict(response, artifact=fields["artifact"], qualified=True)
        if action == "inventory":
            return dict(response, instances=self.plans)
        if action == "capacity":
            return dict(response, sufficient=True)
        self.assertEqual(action, "probe")
        return dict(response, hosts=fields["hosts"], reconciled=True, operations_settled=True,
                    release_owns_stop=False, other_stops_cleared=True, accepting=True)

    def scaler(self, action, **fields):
        rid = fields.get("request_id")
        if action == "status":
            return deepcopy(self.receipts[rid] if rid else self.pool)
        self.assertNotIn(rid, self.receipts)
        self.assertEqual(fields["expected_revision"], self.pool["revision"])
        self.writes.append(action)
        self.pool["revision"] += 1
        if action == "drain":
            self.assertGreater(len(self.hosts), 2)
            vm = self.rows.pop(fields["runner"])[0]["vm_instance_id"]
            self.assertIn(vm, {"101", "102"})
            del self.plans[vm], self.hosts[vm]
            self.pool.update(instances=len(self.hosts), ready=len(self.hosts))
        if action == "pause":
            self.pool.update(pause_state="paused", release_id=self.client.release_id,
                             renewal_expired=self.expire, renew_until_ms=fixture.NOW + 900_000)
            self.pool["revision"] += 1
        if action == "renew":
            self.pool.update(renewal_expired=False, renew_until_ms=fixture.NOW + 900_000)
        if action == "set-stable":
            self.assertEqual(self.pool["pause_state"], "paused")
            self.pool.update(stable_candidate_tag=fields["tag"], stable_manifest_sha256=fields["sha256"])
        if action == "resume":
            self.pool.update(pause_state="active", release_id=None)
        result = self.receipts[rid] = dict(action=action, request_id=rid, release_id=fields["release_id"],
                                           revision=self.pool["revision"], status="completed")
        if action == "drain":
            result["phase"] = "deleted"
        if self.pending == action:
            result["status"] = "in_progress"
        if self.lost == action:
            self.lost = None
            raise TimeoutError
        return result

    def admitted(self):
        targets.validate(self.req)
        facts = replace.preview(self.req, self.client)
        self.assertTrue(facts["executable"], facts)
        self.assertEqual(len(facts["retiring"]), 2)
        self.assertEqual(facts["retained"], 2)
        self.assertEqual(facts, replace.preview(self.req, self.client))
        self.assertFalse(self.writes)
        return facts

    def route(self, facts, resume=False):
        return engine._route(self.req, facts, self.work, self.client, resume)

    def test_two_candidates_then_two_retirements_and_pointer(self):
        status, result = self.route(self.admitted())
        self.assertEqual(status, "VERIFIED", result)
        self.assertEqual(self.writes, ["drain", "drain", "pause", "set-stable", "resume"])
        self.assertEqual(self.hosts.keys(), {"103", "104"})

    def test_missing_authority_observe_and_unreadable_image(self):
        self.permitted = False
        self.pool["mode"] = "observe"
        self.images.return_value = dict(status="BLOCKED", reasons=["SCALER_SYSTEM_IMAGE_DENIED"])
        result = replace.preview(self.req, self.client)
        self.assertEqual(set(result["reasons"]), {"RELEASE_API_UNVERIFIED", "DRAIN_REQUIRES_AUTO",
                                                "SCALER_SYSTEM_IMAGE_DENIED"})
        self.assertNotIn("private-value", json.dumps(result))
        self.assertFalse(result["executable"])
        self.assertFalse(self.writes)

    def test_wrong_release_scope_or_reused_old_program(self):
        self.req["environment"] = "stage"
        self.assertFalse(replace.preview(self.req, self.client)["executable"])
        self.req["environment"] = "ultra"
        self.new["runner_next"] = self.old["runner_next"]
        self.assertFalse(replace.preview(self.req, self.client)["executable"])
        self.assertFalse(self.writes)

    def test_scale_in_suspension_and_ambiguous_counts_block_drain(self):
        facts = self.admitted()
        for state in (True, None):
            self.pool["scale_in_suspended"] = state
            self.assertIn("SCALE_IN_NOT_CONFIRMED", replace.preview(self.req, self.client)["reasons"])
        self.pool.update(scale_in_suspended=False, inflight=False)
        self.assertIn("REPLACEMENT_COUNT_INVALID", replace.preview(self.req, self.client)["reasons"])
        self.assertEqual(self.route(facts)[0], "UNKNOWN")
        self.assertFalse(self.writes)

    def test_unproved_boot_program_or_inflight_stops_execution(self):
        facts = self.admitted()
        self.pool["inflight"] = 1
        self.assertFalse(replace.preview(self.req, self.client)["executable"])
        self.pool["inflight"] = 0
        self.metadata["103"]["metadata"]["items"][0]["value"] = "bad"
        self.assertFalse(replace.preview(self.req, self.client)["executable"])
        self.assertEqual(self.route(facts)[0], "UNKNOWN")
        self.assertFalse(self.writes)

    def test_unresolved_drain_receipt_never_submits_again(self):
        self.pending = "drain"
        # Elapse the polling budget without waiting for a real controller.
        self.enterContext(patch.object(replace.time, "monotonic", side_effect=iter(range(0, 10000, 46))))
        facts = self.admitted()
        self.assertEqual(self.route(facts)[0], "ACCEPTED")
        self.assertEqual(self.route(facts, True)[0], "ACCEPTED")
        self.assertEqual(self.writes, ["drain"])
        record, = self.receipts.values()
        record.update(status="completed", phase="deleting")
        self.assertEqual(self.route(facts, True)[0], "UNKNOWN")
        record["phase"] = "deleted"
        self.hosts["104"]["disk_ids"][1] = "888"
        self.assertEqual(self.route(facts, True)[0], "UNKNOWN")
        self.assertEqual(self.writes, ["drain"])

    def test_changed_request_or_owner_is_not_a_resume(self):
        facts = self.admitted()
        self.lost = "pause"
        self.assertEqual(self.route(facts)[0], "UNKNOWN")
        self.req["request_id"] = self.uid()
        self.assertEqual(self.route(facts, True)[0], "UNKNOWN")
        self.assertEqual(self.writes, ["drain", "drain", "pause"])

    def test_lost_pointer_ack_uses_original_receipt(self):
        self.lost = "set-stable"
        facts = self.admitted()
        self.assertEqual(self.route(facts)[0], "UNKNOWN")
        self.assertEqual(self.route(facts, True)[0], "VERIFIED")
        self.assertEqual(self.writes, ["drain", "drain", "pause", "set-stable", "resume"])
        self.assertEqual(self.route(facts, True)[0], "VERIFIED")
        self.assertEqual(len(self.writes), 5)

    def test_expired_pause_renewal_is_reconciled_under_same_owner(self):
        self.expire = True
        self.lost = "renew"
        facts = self.admitted()
        self.assertEqual(self.route(facts)[0], "UNKNOWN")
        self.assertEqual(self.route(facts, True)[0], "VERIFIED")
        self.assertEqual(self.writes, ["drain", "drain", "pause", "renew", "set-stable", "resume"])

    def test_missing_candidates_does_not_authorize_emptying_pool(self):
        for vm in ("103", "104"):
            rid, = [rid for rid, rows in self.rows.items() if rows[0]["vm_instance_id"] == vm]
            del self.rows[rid], self.hosts[vm], self.plans[vm]
        self.pool.update(instances=2, ready=2)
        result = replace.preview(self.req, self.client)
        self.assertFalse(result["executable"])
        self.assertIn("CANDIDATE_CAPACITY_INSUFFICIENT", result["reasons"])
        self.assertFalse(self.writes)

    def test_lost_unknown_result_and_foreign_operation(self):
        self.lost = "drain"
        facts = self.admitted()
        self.assertEqual(self.route(facts)[0], "UNKNOWN")
        request, = self.receipts
        record = self.receipts.pop(request)
        self.assertEqual(self.route(facts, True)[0], "UNKNOWN")
        self.receipts[request] = dict(record, release_id=self.uid())
        self.assertEqual(self.route(facts, True)[0], "UNKNOWN")
        self.assertEqual(self.writes, ["drain"])

    def delegated(self):
        # Hide the two candidates until the controller has issued the real
        # plan identities. No old capacity may be drained during this phase.
        self.pool.update(mode="observe", native_replacement=True, instances=2, ready=2)
        self.future = {}
        for vm in ("103", "104"):
            rid, = [rid for rid, rows in self.rows.items() if rows[0]["vm_instance_id"] == vm]
            self.future[vm] = self.hosts.pop(vm), self.plans.pop(vm), rid, self.rows.pop(rid)
        facts = replace.preview(self.req, self.client)
        self.assertTrue(facts["executable"], facts)
        self.assertEqual((facts["create_count"], facts["retained"]), (2, 0))
        return facts

    def deliver(self, *args, recovering):
        self.assertFalse(self.writes)
        for vm, (host, assignment, rid, rows) in self.future.items():
            self.hosts[vm], self.plans[vm], self.rows[rid] = host, assignment, rows
        self.pool.update(instances=4, ready=4, revision=3)
        return "VERIFIED", dict(plans=[dict(plan_id=self.hosts[vm]["plan"], request_id=self.uid())
                                       for vm in self.future], revision=3)

    def delegated_scaler(self, action, **fields):
        if action != "release-drain":
            return self.scaler(action, **fields)
        self.assertEqual(fields["candidate_request_id"], self.req["request_id"])
        result = self.scaler("drain", **fields)
        result["action"] = action
        self.writes[-1] = action
        return result

    def test_mac_replacement_2_4_2_rechecks_claim_and_recovers_pointer(self):
        from release import candidate_delivery
        facts = self.delegated()
        self.client.scaler.side_effect = self.delegated_scaler
        self.lost = "set-stable"
        with patch.object(candidate_delivery, "submit", side_effect=self.deliver) as submit:
            self.assertEqual(self.route(facts)[0], "UNKNOWN")
            self.assertEqual(self.route(facts, True)[0], "VERIFIED")
            submit.assert_called_once()
        self.assertEqual(self.writes, ["release-drain", "release-drain", "pause", "set-stable", "resume"])
        self.assertEqual(set(self.hosts), {"103", "104"})

    def test_incomplete_or_unrelated_candidate_never_drains(self):
        from release import candidate_delivery
        facts = self.delegated()
        self.pool["max_instances"] = 3
        self.assertFalse(replace.preview(self.req, self.client)["executable"])
        self.pool["max_instances"] = 4
        with patch.object(candidate_delivery, "submit", return_value=("UNKNOWN", {})):
            self.assertEqual(self.route(facts)[0], "UNKNOWN")
        def wrong(*args, **kwargs):
            status, proof = self.deliver(*args, **kwargs)
            proof["plans"][0]["plan_id"] = self.uid()
            return status, proof
        with patch.object(candidate_delivery, "submit", side_effect=wrong):
            self.assertEqual(self.route(facts, True)[0], "UNKNOWN")
        self.assertFalse(self.writes)

    def test_wait_advances_original_drain_without_second_command(self):
        self.pending = "drain"
        def finish(_):
            self.pending = None
            receipt, = self.receipts.values()
            receipt.update(status="completed", phase="deleted")
        with patch.object(replace.time, "sleep", side_effect=finish) as sleep:
            self.assertEqual(self.route(self.admitted())[0], "VERIFIED")
            sleep.assert_called_once()
        self.assertEqual(self.writes, ["drain", "drain", "pause", "set-stable", "resume"])

    def test_parallel_metadata_and_registration_reads_keep_identity_and_deadline(self):
        from threading import Barrier
        boot, sample = replace._boot, native_readiness._sample
        def synchronized(fn):
            barrier = Barrier(4, timeout=2)
            def read(*args):
                barrier.wait()
                return fn(*args)
            return read
        with patch.object(replace, "_boot", synchronized(boot)), patch.object(
                native_readiness, "_sample", synchronized(sample)):
            facts = self.admitted()
        with patch.object(native_readiness, "_sample", side_effect=TimeoutError()):
            self.assertEqual(self.route(facts)[0], "UNKNOWN")
        self.assertFalse(self.writes)
