"""Exercise the controller, host and Mac boundaries without making cloud calls."""
from contextlib import redirect_stdout
import io
import json
import os
from pathlib import Path
from tempfile import TemporaryDirectory
import threading
import unittest
from unittest.mock import Mock, patch
import uuid

from infra import isolation
from release import candidate_delivery as delivery, discovery, state
from test_native_delivery import frozen
from test_native_readiness import BUCKET, PROJECT, REGION, ZONE, manifest


def uid():
    return str(uuid.uuid4())


class CandidateDelivery(unittest.TestCase):
    def setUp(self):
        self.root = Path(self.enterContext(TemporaryDirectory())).resolve()
        self.enterContext(patch.dict(os.environ, CP_RELEASE_BUCKET=BUCKET, CP_ULTRA_RELEASE_BUCKET=BUCKET))
        self.enterContext(patch.object(isolation, "managed", return_value=True))
        self.cloud = dict(project=PROJECT, template="ultra-runner-v1", template_version="v1", region=REGION,
                          environment="ultra", network="ultra", subnet="ultra",
                          bucket=BUCKET, pool_id="ultra-us-east5-next", config_version=7,
                          endpoints=dict(api="https://api.ultra.internal:8443", envoy="redis://envoy.ultra.internal:6379",
                                         otlp="http://otel.ultra.internal:4318"),
                          machines=[dict(machine="n4-standard-32", zone=ZONE, capabilities=["kvm"], cost=100)])
        self.members = {rid: dict(kind="old", vm_instance_id=str(n), plan_id=uid(), disk_ids=[str(n*10), str(n*10+1)])
                        for n, rid in enumerate(["alpha", "beta"], 1)}
        self.facts = dict(executable=True, delegated=True, config_version=7, members=self.members,
                          retiring=sorted(self.members), revision=8)
        self.manifest = manifest()
        self.manifest.update(sha="b" * 40, runner=dict(archive="sha256:" + "a"*64, manifest="sha256:" + "b"*64))
        target = self.root / "candidate" / "receipt" / "release-candidate.json"
        target.parent.mkdir(parents=True)
        state.publish(target, self.manifest)
        self.req = dict(environment="ultra", component="runner", action="deploy", request_id=uid(), release_id=uid(),
                        tag=self.manifest["tag"], sha256=delivery.candidate.digest(target),
                        options=dict(previous_tag="base", previous_sha256="f"*64))
        self.record = dict(self.req, dispatched=True, target=self.facts, operator="user",
                           scope=dict(base=dict(tag="base", sha256="f"*64)))
        self.work = self.root / self.req["release_id"]
        self.work.mkdir()
        state.publish(self.root / "active.json", dict(self.req, replacement=True))
        self.client = Mock(env="ultra", release_id=self.req["release_id"])
        self.rows = [dict(batch=self.batch(), phase="submitting", fresh=True, issuer_targets=None) for _ in self.members]
        self.ids = [dict(plan_id=r["batch"]["plan_id"], request_id=r["batch"]["request_id"]) for r in self.rows]
        self.answer = dict(action="candidates", request_id=self.req["request_id"], release_id=self.req["release_id"],
                           retiring={k: v["vm_instance_id"] for k,v in self.members.items()}, revision=9,
                           deliveries=self.rows, plans=self.ids)
        self.client.scaler.return_value = self.answer
        self.enterContext(patch.object(delivery.native_readiness, "_scope", return_value=(Mock(), self.cloud, {})))
        self.enterContext(patch.object(delivery.native_delivery, "controller"))
        self.gce = Mock(project=PROJECT, env="ultra", region=REGION)
        self.enterContext(patch.object(delivery, "_Mac", return_value=self.gce))
        self.gce.discover.return_value = {m["vm_instance_id"]: dict(plan=m["plan_id"], channel="release",
            disk_ids=m["disk_ids"], status="RUNNING") for m in self.members.values()}
        self.stdout = self.enterContext(redirect_stdout(io.StringIO()))
        self.frames = []
        self.enterContext(patch.object(delivery.native_delivery, "read_frame", side_effect=self.exchange))
        self.writes = []
        self.barrier = threading.Barrier(2, timeout=3)
        self.gce.gce.side_effect = self.mock_gce

    def batch(self):
        b = frozen(self.cloud, uid(), uid())
        runner = self.manifest["runner_next"]
        b.update(tag=self.req["tag"], manifest_sha256=self.req["sha256"], binary_digest=runner["binary_digest"])
        b["native"].update(runtime=runner["native_sha256"], image=runner["image_digest"],
                           program=dict(source="package-v1", uri=runner["package_uri"], sha256=runner["package_sha256"]))
        props = b["body"]["instanceProperties"]
        for index, key in enumerate(["system_image", "data_image"]):
            b[key] = runner[key]
            props["disks"][index]["initializeParams"]["sourceImage"] = b[key]["path"]
        items = props["metadata"]["items"]
        for row in items:
            if row["key"] == "boxlite-image-digest":
                row["value"] = runner["image_digest"]
        for suffix, field in [("package-uri", "package_uri"), ("package-sha256", "package_sha256"),
                              ("binary-digest", "binary_digest")]:
            items.append(dict(key="boxlite-native-" + suffix, value=runner[field]))
        return b

    def mock_gce(self, path, **kwargs):
        for kind in ["system_image", "data_image"]:
            image = self.manifest["runner_next"][kind]
            if path == "compute/v1/" + image["path"]:
                return dict(id=image["id"],status="READY")
        if path.endswith("instanceTemplates/ultra-runner-v1"):
            return dict(name="ultra-runner-v1", id="123",
                        properties=dict(networkInterfaces=[dict(network=f"/projects/{PROJECT}/global/networks/ultra",
                            subnetwork=f"/projects/{PROJECT}/regions/{REGION}/subnetworks/ultra")],
                            serviceAccounts=[dict(email=f"ultra-runner@{PROJECT}.iam.gserviceaccount.com")],
                            advancedMachineFeatures=dict(enableNestedVirtualization=True),
                            disks=self.rows[0]["batch"]["body"]["instanceProperties"]["disks"]))
        self.assertTrue(path.endswith("/instances/bulkInsert"))
        self.writes.append(kwargs["requestId"])
        self.barrier.wait()
        return dict(name="op", operationGroupId="group", clientOperationId=kwargs["requestId"], operationType="bulkInsert")

    def exchange(self, stream):
        frame = json.loads(self.stdout.getvalue().splitlines()[-1])["candidate_delivery"]
        self.frames.append(frame)
        return delivery.handle(frame, self.root, self.record)

    def submit(self, recovering=False):
        return delivery.submit(self.req, self.facts, self.work, self.client, recovering)

    def test_parallel_two_then_ready_and_no_replay_after_lost_reply(self):
        def dropped(stream):
            self.exchange(stream)
            raise BrokenPipeError()
        with patch.object(delivery.native_delivery, "read_frame", side_effect=dropped), self.assertRaises(BrokenPipeError):
            self.submit()
        self.assertCountEqual(self.writes, [item["request_id"] for item in self.ids])
        with self.assertRaises(FileExistsError):
            delivery.handle(self.frames[0], self.root, self.record)
        self.assertEqual(self.submit(True)[0], "ACCEPTED")
        self.rows[0].update(phase="delivered")
        self.assertEqual(self.submit(True)[0], "ACCEPTED")
        self.rows[1].update(phase="delivered")
        self.assertEqual(self.submit(True), ("VERIFIED", dict(revision=9, plans=self.ids)))
        self.assertEqual(len(self.writes), 2)
        self.assertEqual(len([c for c in self.client.scaler.call_args_list if c.kwargs.get("action") == "candidates"]), 1)

    def test_partial_delivery_does_not_trigger_compensating_writes(self):
        self.assertEqual(self.submit()[0], "ACCEPTED")
        self.rows[0].update(phase="failed")
        self.rows[1].update(phase="delivered")
        self.assertEqual(self.submit(True)[0], "UNKNOWN")
        self.assertEqual(len(self.writes), 2)
        self.assertEqual([r["verb"] for r in self.frames], ["insert"])

    def test_foreign_batch_and_late_claim_rejected(self):
        self.rows[0]["batch"]["tag"] = "foreign"
        with self.assertRaises(discovery.Blocked):
            self.submit()
        self.rows[0]["batch"]["tag"] = self.req["tag"]
        with self.assertRaises(discovery.Blocked):
            self.submit(True)
        self.assertFalse(self.writes)

    def test_unapproved_overrides_prevent_the_entire_cohort(self):
        self.rows[1]["batch"]["body"]["instanceProperties"]["disks"][0]["extra"] = "drift"
        with self.assertRaises(discovery.Blocked):
            self.submit()
        self.assertFalse(self.writes)

    def test_only_controller_confirmed_hosts_can_be_labeled(self):
        self.submit()
        row = self.rows[0]
        batch = row["batch"]
        name = "ultra-next-" + batch["plan_id"] + "-0001"
        row.update(issuer_targets={"3": [name, ZONE, "system", "data"]})
        calls = []
        def gce(path, **kw):
            if path.endswith("/setLabels"):
                calls.append(kw)
                return dict(operationType="setLabels", targetId="3")
            return dict(id="3", status="RUNNING", labels=batch["body"]["instanceProperties"]["labels"],
                        disks=[dict(source="system"), dict(source="data")], labelFingerprint="opaque")
        self.gce.gce.side_effect = gce
        self.assertEqual(self.submit(True)[0], "ACCEPTED")
        self.assertEqual(self.submit(True)[0], "ACCEPTED")
        self.assertEqual(len(calls), 1)
        self.assertEqual(calls[0]["body"]["labels"]["boxlite-host"], "3")

    def test_delete_delegation_requires_retirement_and_honors_original_delete_id_once(self):
        member = self.members["alpha"]
        command = dict(action="release-drain", request_id=uid(), release_id=self.req["release_id"], runner="alpha",
                       candidate_request_id=self.req["request_id"], expected_revision=9)
        host = self.gce.discover.return_value["1"]
        host.update(zone=ZONE, name="ultra-next-" + member["plan_id"] + "-0001", disks=["boot", "data"])
        target = dict(plan_id=command["request_id"], runner_id="alpha", vm_instance_id="1", name=host["name"],
                      zone=ZONE, project_id=PROJECT, data_disk_ref="data", stage="draining", delete_request_id=uid())
        self.client.scaler.return_value = dict(command, revision=10, origin=member["plan_id"], target=target)
        def send():
            delivery.poll_delete(self.req, self.facts, self.work, self.client, command)
        with self.assertRaises(discovery.Blocked):
            send()
        self.gce.gce.assert_not_called()
        target["stage"] = "deleting"
        self.gce.gce.side_effect = TimeoutError("lost response")
        with patch.object(delivery.candidate, "download", return_value=(None, self.manifest)), \
                patch.object(delivery.empty_host, "verify", return_value="approved"), self.assertRaises(TimeoutError):
            send()
        send()
        self.gce.gce.assert_called_once_with("approved", method="DELETE", requestId=target["delete_request_id"])
