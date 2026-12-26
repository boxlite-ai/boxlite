"""Faults at every irreversible transition of disposable mock cleanup."""
from pathlib import Path
from tempfile import TemporaryDirectory
from unittest import TestCase
from unittest.mock import patch
import uuid

from release import empty_host, state
from release.discovery import Blocked
from test_rollout import Platform
from test_ultra import PROJECT, node


class Guest(Platform):
    project, env = PROJECT, "ultra"

    def __init__(self, batch):
        super().__init__()
        self.batch = batch
        self.plan = batch["plan_id"]
        self.vm = node()
        self.nodes = [self.vm]
        self.vm["name"] = self.vm["name"].replace("p1", self.plan)
        self.vm["selfLink"] = self.vm["selfLink"].replace("p1", self.plan)
        self.vm["labels"]["boxlite-plan"] = self.plan
        self.vm.update(networkInterfaces=[dict(network=f"https://compute.googleapis.com/compute/v1/projects/{PROJECT}/global/networks/ultra",
                       subnetwork=f"https://compute.googleapis.com/compute/v1/projects/{PROJECT}/regions/us-east5/subnetworks/ultra")],
                       serviceAccounts=[dict(email=f"ultra-runner@{PROJECT}.iam.gserviceaccount.com")])
        self.disks, self.operations, self.writes = {}, {}, []
        for i, kind in enumerate(("system_image", "data_image")):
            link = self.vm["disks"][i]["source"]
            self.disks[link.split("/")[-1]] = dict(id=str(i+2), selfLink=link,
                sourceImageId=batch[kind]["id"], sourceImage="https://example.invalid/" + batch[kind]["path"],
                users=[self.vm["selfLink"]])

    def registry(self):
        records = super().registry()
        reg, snap, ledger = records["1"]
        reg["runner_id"] = snap["runner_id"] = ledger["runner_id"] = "mock-1"
        snap.update(event_seq="4", pending_exec_events="0", pending_write_bytes="0")
        for record, prefixes in ((snap, ("usage", "pending_start", "allocated", "reserved")),
                                 (ledger, ("allocated", "held", "held_estimate"))):
            for prefix in prefixes:
                for field in ("cpu_milli", "mem_mib", "disk_bytes"):
                    record[prefix + "_" + field] = "0"
        del snap["reserved_disk_bytes"]
        if self.fault == "wrong-process":
            ledger["runner_process_id"] = str(uuid.uuid4())
        if self.fault == "inflight":
            ledger["held_cpu_milli"] = "1"
        return records

    def api(self, action, **kwargs):
        reply = super().api(action, **kwargs)
        reply["mock"] = True
        if action == "inventory":
            reply["instances"]["1"]["plan_id"] = self.plan
        return reply

    def gce(self, path, method="GET", **kwargs):
        key = path.split("/")[-1]
        if method == "GET":
            if key == "operations":
                request = kwargs["filter"].split('"')[1]
                return dict(items=[self.operations[request]])
            return self.disks.get(key) if "/disks/" in path else self.vm if self.nodes else None
        request = kwargs["requestId"]
        if request in self.operations:
            raise AssertionError("write repeated")
        self.writes.append((method, key))
        if method == "POST":
            if key != "stop" or not self.machines["1"]["draining"]:
                raise AssertionError("missing dispatch fence")
            self.vm["status"] = "TERMINATED"
            target = self.vm
        elif "/instances/" in path:
            if self.vm["status"] != "TERMINATED":
                raise AssertionError("guest still running")
            self.nodes.clear()
            self.disks.pop(self.vm["disks"][0]["source"].split("/")[-1])
            for disk in self.disks.values():
                disk["users"] = []
            target = self.vm
        else:
            target = self.disks.pop(key)
        op = dict(clientOperationId=request, name="op-1", targetLink=target["selfLink"], targetId=target["id"],
                  operationType="stop" if method == "POST" else "delete", status="DONE")
        self.operations[request] = op
        if self.fault == "lost":
            raise TimeoutError
        return op


class Cleanup(TestCase):
    def setUp(self):
        self.enterContext(patch.object(empty_host.time, "time", return_value=1000))
        request = str(uuid.uuid4())
        self.folder = Path(self.enterContext(TemporaryDirectory())) / request
        self.folder.mkdir()
        batch = dict(tag="mock-v1", plan_id=str(uuid.uuid4()), request_id=request,
                     region="us-east5", project=PROJECT, binary_digest="sha256:"+"a"*64,
                     system_image=dict(id="123", path="projects/example-ultra/global/images/ultra-mock-os"),
                     data_image=dict(id="456", path="projects/example-ultra/global/images/ultra-mock-empty"))
        self.guest = Guest(batch)
        state.publish(self.folder / "batch.json", batch)
        state.publish(self.folder / "confirmed", dict(host="1"))
        state.publish(self.folder / "machine", empty_host.snapshot(self.guest, batch, "1"))

    def cleanup(self):
        return empty_host.cleanup(self.guest, self.folder, lambda: None)["status"]

    def test_lost_reply_at_each_cloud_transition_only_reconciles(self):
        self.assertEqual(self.cleanup(), "ACCEPTED")
        self.guest.fault = "lost"
        for i in range(1, 4):
            with self.assertRaises(TimeoutError):
                self.cleanup()
            self.assertEqual(len(self.guest.writes), i)
        self.assertEqual(self.cleanup(), "VERIFIED")
        self.assertEqual(self.cleanup(), "VERIFIED")
        self.assertEqual(len(self.guest.writes), 3)
        self.assertFalse(self.guest.nodes or self.guest.disks)

    def test_wrong_owner_changed_process_or_pending_capacity_blocks_stop(self):
        self.assertEqual(self.cleanup(), "ACCEPTED")
        for fault in ("foreign-stop", "inflight", "wrong-process"):
            self.guest.fault = fault
            with self.assertRaises(Blocked):
                self.cleanup()
        self.guest.fault = ""
        self.guest.machines["1"]["epoch"] += 1
        with self.assertRaises(Blocked):
            self.cleanup()
        self.assertFalse(self.guest.writes)

    def test_swapped_disk_blocks_delete_after_confirmed_stop(self):
        self.assertEqual(self.cleanup(), "ACCEPTED")
        self.guest.fault = "lost"
        with self.assertRaises(TimeoutError):
            self.cleanup()
        next(iter(self.guest.disks.values()))["id"] = "999"
        with self.assertRaises(Blocked):
            self.cleanup()
        self.assertEqual(self.guest.writes, [("POST", "stop")])
