"""A real Native decision must survive handoff without duplicate GCE writes."""
import copy
from concurrent.futures import ThreadPoolExecutor
from contextlib import contextmanager
import json
import os
from pathlib import Path
import subprocess
from tempfile import TemporaryDirectory
from types import SimpleNamespace
from unittest import TestCase
from unittest.mock import Mock, patch
import uuid

from infra import run
from jobs import components, regions
from release import delivery, empty_host, native_delivery as native, state
from release.discovery import Blocked
from test_empty_host import Guest
from test_ultra import EXAMPLE, PROJECT, stacks


def frozen(cloud, plan, request):
    machine = cloud["machines"][0]
    zone = "zones/" + machine["zone"]
    channels = dict(runtime="a"*64, image="sha256:" + "b"*64)
    metadata = {
        "enable-osconfig": "TRUE", "enable-oslogin": "TRUE", "block-project-ssh-keys": "TRUE",
        "startup-script": "#!/bin/sh\nexec systemctl start runner-next",
        "boxlite-native-sha256": channels["runtime"], "boxlite-environment": "ultra",
        "boxlite-image-digest": channels["image"],
        **{"boxlite-" + role: url for role, url in cloud["endpoints"].items()},
    }
    labels = {"boxlite-plan": plan, "boxlite-role": "runner", "boxlite-pool": "next",
              "boxlite-stage": "ultra", "boxlite-channel": "release"}
    disks, images = [], {}
    for kind, index, device, size, iops, speed in (("system_image", "1", "boot", 100, 3000, 140),
                                                  ("data_image", "2", "data", 640, 3600, 290)):
        path = f"projects/{PROJECT}/global/images/ultra-{device}"
        images[kind] = dict(path=path, id=index)
        disks.append(dict(deviceName=device, boot=device == "boot", autoDelete=device == "boot", interface="NVME",
                          initializeParams=dict(sourceImage=path, diskSizeGb=str(size),
                                                diskType="hyperdisk-balanced", provisionedIops=str(iops),
                                                provisionedThroughput=str(speed))))
    props = dict(machineType=machine["machine"], labels=labels, disks=disks,
                 metadata=dict(items=[dict(key=k, value=v) for k, v in metadata.items()]))
    body = dict(count="1", minCount="1", namePattern=f"ultra-next-{plan}-####", instanceProperties=props,
                sourceInstanceTemplate=f"projects/{PROJECT}/global/instanceTemplates/{cloud['template']}",
                locationPolicy=dict(targetShape="ANY", zones=[dict(zone=zone)],
                                    locations={zone: dict(preference="ALLOW")}))
    return dict(project=PROJECT, region=cloud["region"], pool_id=cloud["pool_id"], template_id="123",
                candidate=machine, body=body, native=channels, tag="v1", count=1,
                binary_digest="sha256:" + "c"*64, manifest_sha256="d"*64, config_version=cloud["config_version"],
                plan_id=plan, request_id=request, **images)


class Native(TestCase):
    def setUp(self):
        self.root = Path(self.enterContext(TemporaryDirectory())).resolve()
        self.request, self.plan = str(uuid.uuid4()), str(uuid.uuid4())
        self.runner = stacks()
        bucket = "ultra-releases"
        self.enterContext(patch.dict(os.environ, CP_RELEASE_BUCKET=bucket))
        self.runner["runner-infra"]["bucket"] = bucket
        deploy = json.loads(EXAMPLE.read_bytes())["stages"]["ultra"]["deploy"]
        pool = deploy["autoscaler"]["pools"]["next"]
        pool.update(enabled=True, mode="scale_out", testScaleIn=False)
        pool["regions"][0].update(allowCreate=True, allowScaleOut=True)
        pool["regions"][0]["qualifications"][0]["evidence"] = "qualified"
        self.settings = regions.compile_pool("ultra", deploy, self.runner, 7)
        self.cloud = self.settings["gcp"]
        self.batch = frozen(self.cloud, self.plan, self.request)
        self.observed = (self.cloud, "pool-uid", "20", "controller-uid", 1)
        self.decision = dict(batch=self.batch, phase="submitting", term="leader", revision=1, fresh=True)
        self.claim = self.root / "claim"
        self.local = self.root / "local"
        self.local.mkdir()
        self.ops = []

    def test_program_is_bound_to_frozen_attempt_and_package_image(self):
        b = self.batch
        path = f"projects/{PROJECT}/global/images/ultra-runner-next-pkg1-" + "a"*20
        b["system_image"]["path"] = path
        props = b["body"]["instanceProperties"]
        props["disks"][0]["initializeParams"]["sourceImage"] = path
        with self.assertRaises(ValueError):
            native.check(b, self.cloud)
        program = dict(source="package-v1", sha256="a"*64,
                       uri=f"gs://{self.cloud['bucket']}/releases/manual-v1.2.3/runner-next.tar.gz")
        b["native"]["program"] = program
        items = props["metadata"]["items"]
        for key, value in (("package-uri", program["uri"]), ("package-sha256", program["sha256"]),
                           ("binary-digest", b["binary_digest"])):
            items.append(dict(key="boxlite-native-" + key, value=value))
        native.check(b, self.cloud)
        with patch.dict(b, binary_digest="sha256:" + "e"*64), self.assertRaises(ValueError):
            native.check(b, self.cloud)
        for change in (dict(source="other"), dict(sha256="b"*64), dict(uri=program["uri"].replace("manual-", "mock-"))):
            with patch.dict(program, change), self.assertRaises(ValueError):
                native.check(b, self.cloud)

    def test_release_cannot_drop_delegation_or_exceed_approved_shape(self):
        options = dict(native_delivery="mac")
        container = dict(env=[dict(name="CP_ULTRA_NATIVE_DELIVERY", value="mac")])
        previous = dict(spec=dict(template=dict(spec=dict(containers=[container]))))
        components.check_delivery(self.settings, previous, options)
        with self.assertRaises(ValueError):
            components.check_delivery(self.settings, previous, {})
        for obj, key, value in [(self.settings, "mode", "auto"),
                                (self.settings["pool"], "max_instances", 5),
                                (self.cloud["storage"], "data_gib", 641),
                                (self.cloud["machines"][0], "cost", 3_750_001)]:
            with patch.dict(obj, {key: value}), self.assertRaises(ValueError):
                components.check_delivery(self.settings, previous, options)

    def test_no_overrides_foreign_channel_extra_metadata_or_disks(self):
        def check(batch):
            delivery.check_batch(batch, self.cloud, self.plan, self.request, native=True)
        check(self.batch)
        with self.assertRaises(ValueError):
            delivery.check_batch(self.batch, self.cloud, self.plan, self.request)
        for mutate in (
                lambda b: b.update(tag="mock-a"),
                lambda b: b.update(fallback_zones=["us-east5-b"]),
                lambda b: b["body"].update(count="2"),
                lambda b: b["candidate"].update(zone="us-east5-b"),
                lambda b: b["body"]["instanceProperties"].update(serviceAccounts=[]),
                lambda b: b["body"]["instanceProperties"]["labels"].update({"boxlite-channel": "mock"}),
                lambda b: b["body"]["instanceProperties"]["metadata"]["items"].append(dict(key="k", value="v")),
                lambda b: b["body"]["instanceProperties"]["metadata"]["items"][3].update(value="exit 0"),
                lambda b: b["body"]["instanceProperties"]["disks"][1].update(autoDelete=True),
                lambda b: b["body"]["instanceProperties"]["disks"][1]["initializeParams"].update(diskSizeGb="641"),
                lambda b: b["data_image"].update(path=f"projects/{PROJECT}/global/images/ultra-mock-data")):
            batch = copy.deepcopy(self.batch)
            mutate(batch)
            with self.assertRaises(ValueError):
                check(batch)

    def test_fully_rolled_out_controller_and_enabled_native_config_required(self):
        cluster = Mock()
        cluster.get.return_value = dict(metadata=dict(uid="pool-uid", resourceVersion="20"),
                                        data={"pool.json": json.dumps(self.settings)})
        self.assertEqual(delivery.settings(cluster, self.runner["runner-infra"], native=True), self.observed[:3])
        for mode in ("auto", "observe"):
            cluster.get.return_value["data"]["pool.json"] = json.dumps(dict(self.settings, mode=mode))
            with self.assertRaises(ValueError):
                delivery.settings(cluster, self.runner["runner-infra"], native=True)
        container = dict(name="autoscaler", env=[
            dict(name="CP_ULTRA_NATIVE_DELIVERY", value="mac"), dict(name="CP_RUNNER_ISSUER", value="1"),
            dict(name="CP_RELEASE_CHANNEL", value="release"), dict(name="CP_ULTRA_PROJECT", value=PROJECT)])
        pod = dict(serviceAccountName="autoscaler-next", containers=[container])
        cluster.get.return_value = dict(
            metadata=dict(uid="controller-uid", generation=1, labels={"boxlite-channel": "release"}),
            spec=dict(replicas=2, template=dict(spec=pod)),
            status=dict(replicas=2, updatedReplicas=2, readyReplicas=2, observedGeneration=1))
        self.assertEqual(native.controller(cluster), self.observed[3:])
        cluster.get.return_value["status"]["updatedReplicas"] = 1
        with self.assertRaises(ValueError):
            native.controller(cluster)
        cluster.get.return_value["status"]["updatedReplicas"] = 2
        container["env"].pop(1)
        with self.assertRaises(ValueError):
            native.controller(cluster)

    def observe(self):
        reply = native.respond("observe", self.observed, self.decision, self.claim, 10)
        return reply["observed"], reply["decision"]

    def grant(self, observed, decision):
        digest = run.digest([observed, decision])
        self.assertEqual(native.respond(digest, self.observed, self.decision, self.claim, 10), dict(claimed=digest))

    def probe(self, directory, command, *args, authorize=None):
        if command == "prepare":
            self.assertEqual(args[-1], self.batch["candidate"]["zone"])
            return self.batch
        if command == "submit":
            (directory / "fingerprint").write_text("ab"*32)
            authorize()
            self.assertTrue(self.claim.exists())
            self.ops.append(command)
            raise subprocess.TimeoutExpired(command, 90)
        vm = dict(project=PROJECT, plan_id=self.plan, status="RUNNING", id="1", zone="us-east5-a",
                  machine="n4-standard-32", labels={"boxlite-channel": "release"})
        if command == "reconcile":
            return dict(delivered=[vm], unknown=0, failed=0, receipt=dict(operation_id="op", operation_group_id="1"))
        self.assertEqual(command, "label")
        authorize()
        self.ops.append(command)
        vm["labels"]["boxlite-host"] = "1"
        return vm

    def dispatch(self, claim):
        with patch.object(delivery, "probe", side_effect=self.probe):
            return delivery.dispatch(self.local, self.plan, self.request, self.observe, Mock(), claim_native=claim)

    def test_lost_response_only_reconciles_and_labels(self):
        self.assertEqual(self.dispatch(self.grant)["status"], "UNKNOWN")
        self.decision.update(term="successor", fresh=False)
        self.assertEqual(self.dispatch(self.grant)["status"], "VERIFIED")
        self.assertEqual(self.ops, ["submit", "label"])
        self.assertEqual(state.read(self.local / self.request / "confirmed")["host"], "1")

    def test_shared_claim_blocks_replay_conflicts_and_other_unresolved_plans(self):
        path = self.root / "native-claims" / self.request
        path.parent.mkdir()
        command = dict(claim=run.digest([self.observed, self.decision]), fingerprint="ab"*32)
        native.respond(command, self.observed, self.decision, path, 10)
        with self.assertRaises(ValueError):
            native.respond(command, self.observed, self.decision, path, 11)
        observed = native.respond("observe", self.observed, self.decision, path, 11)
        self.assertFalse(observed["decision"]["fresh"])
        self.assertEqual(observed["claim"]["operator"], 10)
        directory = self.local / self.request
        native.restore(directory, self.cloud, self.batch, observed["claim"])
        marker = directory / f".{self.request}.submitted"
        self.assertEqual(marker.read_bytes(), bytes.fromhex(command["fingerprint"]))
        marker.write_bytes(b"wrong")
        with self.assertRaises(ValueError):
            native.restore(directory, self.cloud, self.batch, observed["claim"])
        other = dict(self.batch, request_id=str(uuid.uuid4()))
        for pattern in ("duplicate", "unresolved"):
            decision = dict(self.decision, batch=other)
            command["claim"] = run.digest([self.observed, decision])
            with self.assertRaisesRegex(ValueError, pattern):
                native.respond(command, self.observed, decision, path.parent / other["request_id"], 11)
            other["plan_id"] = str(uuid.uuid4())

    def test_stale_grant_and_lost_management_ack_never_submit(self):
        def stale(observed, decision):
            self.decision = dict(self.decision, term="successor")
            self.grant(observed, decision)
        with self.assertRaises(ValueError):
            self.dispatch(stale)
        self.assertFalse(self.claim.exists())

        def drop(observed, decision):
            self.grant(observed, decision)
            raise BrokenPipeError
        with self.assertRaises(BrokenPipeError):
            self.dispatch(drop)
        self.assertTrue(self.claim.exists())
        with self.assertRaisesRegex(ValueError, "fresh"):
            self.dispatch(self.grant)
        with self.assertRaisesRegex(ValueError, "operator"):
            native.respond("observe", self.observed, self.decision, self.claim, 11)
        self.assertEqual(self.ops, [])

    def test_iap_commands_only_accept_canonical_ids_and_same_binding(self):
        args = native.ssh("us-east5-b", self.plan, self.request)
        self.assertIn("--tunnel-through-iap", args)
        self.assertIn("--strict-host-key-checking=yes", args)
        for wrong in ("--", self.plan + " extra", self.plan + "\n", self.plan.replace("-", "")):
            with self.assertRaises(ValueError):
                native.ssh("us-east5-b", wrong, self.request)
        ctx = SimpleNamespace(tool=dict(commit="a"*40, sha256="b"*64))
        key = native.binding(ctx, "proof", self.plan, self.request)
        self.assertNotEqual(key, native.binding(ctx, "foreign", self.plan, self.request))
        ctx.tool["sha256"] = "e"*64
        self.assertNotEqual(key, native.binding(ctx, "proof", self.plan, self.request))
        reader, writer = os.pipe()
        with os.fdopen(reader, "rb") as channel:
            with os.fdopen(writer, "wb") as peer:
                peer.write(b'{"command":"observe"}\n')
            self.assertEqual(native.read_frame(channel), {"command": "observe"})
            with self.assertRaises(BrokenPipeError):
                native.read_frame(channel)

    def test_native_snapshot_rejects_replaced_runtime_disk_or_mock_cleanup(self):
        guest = Guest(self.batch)
        guest.vm["labels"]["boxlite-channel"] = "release"
        guest.vm["metadata"] = self.batch["body"]["instanceProperties"]["metadata"]
        host = empty_host.snapshot(guest, self.batch, "1", channel="release")
        self.assertEqual(host["native_sha256"], self.batch["native"]["runtime"])
        with self.assertRaises(Blocked):
            empty_host.snapshot(guest, self.batch, "1")
        guest.disks[host["disks"][1].split("/")[-1]]["id"] = "100"
        with self.assertRaises(Blocked):
            empty_host.snapshot(guest, self.batch, "1", channel="release")
        guest.vm["metadata"] = dict(items=[])
        with self.assertRaisesRegex(Blocked, "runtime"):
            empty_host.snapshot(guest, self.batch, "1", channel="release")
        self.assertEqual(guest.writes, [])

    def test_original_mac_and_management_host_share_one_claim_over_duplex_channel(self):
        self.duplex(shared=False)

    def test_fresh_workstations_reconcile_one_insert_across_login_uids(self):
        self.duplex(shared=True)

    def duplex(self, *, shared):
        generation = str(uuid.uuid4())
        tool = dict(commit="a"*40, sha256="b"*64)
        mac = SimpleNamespace(directory=self.local, tool=tool)
        manager = SimpleNamespace(directory=self.root, tool=tool, operator_uid=12)
        for ctx in (mac, manager):
            (ctx.directory / generation).mkdir(mode=0o700)
        state.publish(manager.directory / generation / "initialized", {})
        network = {"generation": generation}
        proof = native.managed_network.receipt(generation, network, "123")
        stack = dict(phase="ready", inventory={})
        local = dict(id=generation, phase="ready", network=network, stacks={"network": stack},
                     delegated=dict(zone="us-east5-b", proof=proof))
        remote = dict(id=generation, phase="ready", network=network, handoff=proof,
                      stacks={k: stack for k in run.DEPENDENCIES})
        guest = Guest(self.batch)
        guest.vm["labels"]["boxlite-channel"] = "release"
        guest.vm["metadata"] = self.batch["body"]["instanceProperties"]["metadata"]

        @contextmanager
        def channel(argv, **kwargs):
            self.assertEqual(argv, native.ssh("us-east5-b", self.plan, self.request))
            rx, tx = os.pipe()
            read, write = os.pipe()
            with (os.fdopen(rx, "rb") as incoming, os.fdopen(tx, "wb") as sender,
                  os.fdopen(read, "rb") as receiver, os.fdopen(write, "w") as outgoing,
                  patch.object(native, "sys", SimpleNamespace(stdin=incoming, stdout=outgoing)),
                  ThreadPoolExecutor(max_workers=1) as executor):
                task = executor.submit(native.witness, manager, self.plan, self.request)
                task.add_done_callback(lambda _: outgoing.close())

                def close(data, timeout):
                    sender.write(data)
                    sender.flush()
                    self.assertEqual(task.result(timeout)["phase"], "closed")

                yield SimpleNamespace(stdin=sender, stdout=receiver, poll=lambda: None, communicate=close)

        for module, name, value in (
                (native.isolation, "personal", True), (native.isolation, "managed", True),
                (native.lifecycle, "bound", True), (native.lifecycle, "connect", None),
                (native.lifecycle, "setup", Mock()), (native.lifecycle, "inventory", {}),
                (native.managed_network, "host", "123"), (native.components, "Cluster", Mock()),
                (native, "Clients", guest), (native, "controller", self.observed[3:]),
                (delivery, "settings", self.observed[:3]), (delivery, "intent", self.decision)):
            self.enterContext(patch.object(module, name, return_value=value))
        self.enterContext(patch.object(run, "read", side_effect=lambda _, key: self.runner[key]))
        self.enterContext(patch.object(native.lifecycle, "current", side_effect=lambda ctx: local if ctx is mac else remote))
        self.enterContext(patch.object(delivery, "probe", side_effect=self.probe))
        self.enterContext(patch.object(native.subprocess, "Popen", side_effect=channel))
        self.claim = manager.directory / generation / "native-claims" / self.request
        kwargs = {}
        if shared:
            kwargs = dict(generation=generation, zone="us-east5-b")
            cloud = Mock()
            cloud.check_network.return_value = network
            self.enterContext(patch.object(native.lifecycle, "Cloud", return_value=cloud))
            self.enterContext(patch.object(native.lifecycle, "token", return_value="test"))
            (mac.directory / generation).rmdir()
            with state.locked(mac.directory), self.assertRaises(BlockingIOError):
                delivery.execute(mac, self.plan, self.request, **kwargs)
            with self.assertRaises(ValueError):
                delivery.execute(mac, self.plan, self.request, generation=generation)
        self.assertEqual(delivery.execute(mac, self.plan, self.request, **kwargs)["status"], "UNKNOWN")
        self.assertEqual(state.read(self.claim)["operator"], manager.operator_uid)
        if shared:
            manager.operator_uid = 13
            mac.directory = self.root / "other"
            mac.directory.mkdir()
        self.assertEqual(delivery.execute(mac, self.plan, self.request, **kwargs)["status"], "VERIFIED")
        if shared:
            self.assertEqual(state.read(self.claim)["operator"], 12)
            proof = state.read(manager.directory / generation / "native-confirmed" / self.request)
            self.assertEqual(proof["operator"], 13)
            attempts = manager.directory / generation / "native-attempts"
            self.assertEqual(sorted(state.read(p)["operator"] for p in attempts.iterdir()), [12, 13])
            self.assertEqual(proof["machine"]["native_sha256"], self.batch["native"]["runtime"])
            self.assertFalse((mac.directory / "environment.json").exists())
            self.assertEqual(self.ops, ["submit", "label"])
            return
        machine = mac.directory / generation / "native-deliveries" / self.request / "machine"
        self.assertEqual(state.read(machine)["native_sha256"], self.batch["native"]["runtime"])
        self.assertEqual(self.ops, ["submit", "label"])
        with self.assertRaisesRegex(ValueError, "rehearsal"):
            delivery.execute(mac, self.plan, self.request, retire=True)
