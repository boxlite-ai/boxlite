"""Release rehearsals with a virtual clock and no cloud credentials."""
from copy import deepcopy
from pathlib import Path
from tempfile import TemporaryDirectory
import unittest
from unittest.mock import patch

from release import dispatch
from release.discovery import Blocked, discover, exact_selection, pages
from release.osconfig import OSConfig
from release.rollout import Rollout, batches, options, ready, rollout_options, verify_batch

REGION = "us-east5"


def image(tag, char):
    return dict(tag=tag, sha256=char * 64, runner=dict(
        binary_digest="sha256:" + char * 64, package_sha256="e" * 64,
        package_uri=f"gs://artifacts/releases/{tag}/runner-next.tar.gz"))


OLD = image("previous", "a")
NEW = image("candidate", "b")


def vm(key, zone="a"):
    path = f"https://compute.googleapis.com/compute/v1/projects/p/zones/{REGION}-{zone}"
    name = f"next-p1-{key:04}"
    labels = {"boxlite-host": str(key), "boxlite-stage": "dev", "boxlite-role": "runner",
              "boxlite-plan": "p1", "boxlite-pool": "next"}
    return dict(id=str(key), zone=path, name=name, labels=labels, selfLink=f"{path}/instances/{name}",
                status="RUNNING", disks=[dict(source=f"{path}/disks/{name}-{i}", deviceName=device,
                                              autoDelete=device == "boot")
                                         for i, device in enumerate(("boot", "data"))])


def disk_page(nodes):
    return dict(items=[dict(selfLink=d["source"], id=str(node.get("disk_generation", 0)*10000
                                                       + int(node["name"][-4:])*2 + n))
                       for node in nodes for n, d in enumerate(node["disks"])])


class Platform:
    env, project, region, release_id = "dev", "p", REGION, "release-1"

    def __init__(self):
        self.now = 1000
        self.nodes = [vm(100), vm(11), vm(1, "b")]
        self.pool = dict(env=self.env, region=self.region, pool_id="dev-us-east5-next", pause_state="active",
                         revision=4, instances=3, config_version=1, mode="apply", verified=True, inflight=0,
                         stable_candidate_tag=OLD["tag"], stable_manifest_sha256=OLD["sha256"],
                         unresolved=False, renewal_expired=False, release_id=None)
        self.os = OSConfig(self.project, self.request)
        self.machines = {node["id"]: dict(epoch=1, rev=1, draining=False, digest=OLD["runner"]["binary_digest"])
                         for node in self.nodes}
        self.receipts, self.assignments = {}, {}
        self.events, self.sent, self.lookup = [], [], []
        self.fault = ""

    def time(self):
        return self.now

    def sleep(self, seconds):
        self.now += seconds

    def scaler(self, action, **fields):
        if action == "status":
            if "request_id" in fields:
                self.lookup.append(fields["request_id"])
                return self.receipts[fields["request_id"]]
            return self.pool.copy()
        self.events.append((action, fields))
        if action == "pause":
            self.pool.update(pause_state="pausing" if self.fault == "pausing" else "paused",
                             release_id=self.release_id, renew_until_ms=(self.now + 900)*1000)
        elif action == "renew":
            if self.fault != "renew":
                self.pool.update(renew_until_ms=(self.now+900)*1000)
        elif action == "set-stable":
            if (fields["expected_revision"] != self.pool["revision"]
                    or fields["expected_tag"] != self.pool["stable_candidate_tag"]
                    or fields["expected_sha256"] != self.pool["stable_manifest_sha256"]):
                raise AssertionError("Stale stable pointer")
            self.pool.update(stable_candidate_tag=fields["tag"], stable_manifest_sha256=fields["sha256"])
        elif action == "resume":
            if self.fault != "resume":
                self.pool.update(pause_state="active", release_id=None)
        else:
            raise AssertionError(action)
        self.pool["revision"] += 1
        rid = fields["request_id"]
        self.receipts[rid] = dict(action=action, release_id=self.release_id, request_id=rid, status="completed")
        if self.fault == "lost-" + action:
            raise TimeoutError
        return self.receipts[rid]

    def discover(self, fixed=True):
        def list_pages(path, **params):
            if "/regions/" in path:
                return dict(zones=sorted({node["zone"] for node in self.nodes}))
            if path.endswith("/disks"):
                return disk_page(self.nodes)
            return dict(items=[n for n in self.nodes if path.endswith(n["zone"].split("/")[-1]+"/instances")])
        return discover(list_pages, self.project, self.region, self.env, fixed=fixed)

    def registry(self):
        out = {}
        for node in self.nodes:
            key = node["id"]
            m = self.machines[key]
            allow = str(int(not m["draining"]))
            pid = 1 if self.fault == "old-process" else m["epoch"]
            base = dict(runner_id=f"runner-{key}", region_id=self.region,
                        runner_process_id=f"00000000-0000-4000-8000-{pid:012x}")
            reg = dict(base, vm_instance_id=key, boot_seq=str(m["epoch"]), project_id=self.project,
                       zone=node["zone"].split("/")[-1], data_disk_ref=f"disk-{key}", control_rev=str(m["rev"]),
                       binary_digest=m["digest"], draining=str(int(m["draining"])), route_until_ms="99999999")
            shared = dict(base, stream_epoch="1", ledger_epoch="1", sampled_through="4")
            snap = dict(shared, health="ready", accepting_create=allow, accepting_start=allow, event_seq="4",
                        retiring="0", retired="0",
                        acked_seq="4", applied_control_rev=str(m["rev"]))
            for kind in ("heartbeat", "snapshot"):
                snap.update({kind + "_seq": str(self.now), kind + "_at_ms": str(self.now*1000),
                             kind + "_valid_until_ms": str(self.now*1000 + 10000)})
            ledger = dict(shared, applied_snapshot_seq=snap["snapshot_seq"], applied_through="4")
            for unit in ("cpu_milli", "mem_mib", "disk_bytes"):
                reg["physical_" + unit] = snap["physical_" + unit] = "1000"
                snap["allocated_" + unit] = ledger["allocated_" + unit] = "100"
            out[key] = [reg, snap, ledger]
        return out

    def api(self, action, **args):
        if action == "inventory":
            return dict(instances={i: dict(verified=True, plan_id="p1", vm_instance_id=i, retiring=False,
                                           binary_digest=OLD["runner"]["binary_digest"])
                                   for i in self.machines})
        if action == "capacity":
            return dict(sufficient=self.fault != "full")
        if action == "probe":
            return dict(hosts=args["hosts"], accepting=not args["stopped"], reconciled=True,
                        operations_settled=True, release_owns_stop=args["stopped"],
                        other_stops_cleared=self.fault != "foreign-stop")
        if action == "verify-image":
            return dict(artifact=args["artifact"], qualified=self.fault != "image")
        if action in ("stop", "resume"):
            self.events.append(("api-"+action, args))
            revisions = {}
            for i in args["hosts"]:
                record = self.machines[i]
                record["draining"] = action == "stop"
                record["rev"] += 1
                revisions[i] = record["rev"]
            return dict(request_id=args["request_id"], reservations_closed=True,
                        control_revs=revisions, other_stops_cleared=True)
        raise AssertionError(action)

    def request(self, path, method="GET", body=None, **params):
        if method == "POST":
            key = params["osPolicyAssignmentId"]
            if key in self.assignments:
                raise AssertionError("Dispatched twice")
            self.assignments[key] = dict(body, revisionId="rev-1", rolloutState="SUCCEEDED")
            ids = [g["labels"]["boxlite-host"] for g in body["instanceFilter"]["inclusionLabels"]]
            self.sent.append((self.now, ids, body))
            command = body["osPolicies"][0]["resourceGroups"][0]["resources"][0]["exec"]["enforce"]["script"]
            target = NEW if "/candidate/" in command else OLD
            for i in ids:
                m = self.machines[i]
                if not m["draining"] or self.pool["pause_state"] != "paused":
                    raise AssertionError("Unsafe restart")
                m.update(epoch=m["epoch"]+1, digest="sha256:"+"c"*64 if self.fault == "digest"
                         else target["runner"]["binary_digest"])
            if self.fault == "dispatch":
                raise TimeoutError
            return {"name": "apply-" + key}
        if method == "DELETE":
            del self.assignments[path.split("/")[-1]]
            return {"name": "delete"}
        if path.endswith("/report"):
            assignment = path.split("/")[-2]
            rev = "old" if self.fault == "rev" else "rev-1"
            return dict(osPolicyAssignment=f"projects/p/osPolicyAssignments/{assignment}@{rev}",
                        osPolicyCompliances=[dict(osPolicyId="runner-next", complianceState="COMPLIANT")])
        return self.assignments.get(path.split("/")[-1])


class ReleaseTests(unittest.TestCase):
    def setUp(self):
        directory = TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.path = Path(directory.name) / "journal"
        self.c = Platform()

    def job(self):
        return Rollout(self.c, self.path, OLD, NEW, {}, self.c)

    @patch.dict("os.environ", CP_RELEASE_BUCKET="ultra-mock-test")
    def test_short_wait_binds_both_artifacts_and_resume_to_mock_channel(self):
        fast = dict(canaryWaitSeconds=60, minWaitSeconds=15)
        old, new = image("mock-old", "a"), image("mock-new", "b")
        for item in old, new:
            item["runner"]["package_uri"] = item["runner"]["package_uri"].replace("artifacts", "ultra-mock-test")
        with self.assertRaises(Blocked):
            Rollout(self.c, self.path, old, new, fast)
        self.c.env = "ultra"
        for before, after in [(OLD, new), (old, NEW)]:
            with self.assertRaises(Blocked):
                Rollout(self.c, self.path, before, after, fast)
        for invalid in (dict(canaryWaitSeconds=59), dict(minWaitSeconds=14)):
            with self.assertRaises(Blocked):
                Rollout(self.c, self.path, old, new, invalid)
        job = Rollout(self.c, self.path, old, new, fast)
        self.assertEqual([wait for _, wait in batches(self.c.nodes, job.cfg)], [60, 15, 15])
        job.state["hosts"] = {node["id"]: node for node in self.c.nodes}
        job.schedule("deploy", list(job.state["hosts"]))
        self.assertEqual([b["wait_budget"] for b in job.state["batches"]], [300, 30, 30])
        self.assertEqual(Rollout(self.c, self.path, old, new, {}).cfg, job.cfg)
        with patch.dict("os.environ", CP_RELEASE_BUCKET="ultra-mock-other"):
            with self.assertRaises(Blocked):
                Rollout(self.c, self.path, old, new, {})

    def test_adapter_does_not_change_when_the_checkout_rebuilds(self):
        from ci.install_local import pin_binary
        from release.candidate import digest
        binary = self.path.parent.resolve() / "helper"
        binary.write_bytes(b"original")
        binary.chmod(0o700)
        original, checksum = pin_binary(binary, binary.parent)
        binary.write_bytes(b"rebuilt")
        replacement, _ = pin_binary(binary, binary.parent)
        self.assertNotEqual(original, replacement)
        self.assertEqual(Path(original).read_bytes(), b"original")
        self.assertEqual(digest(original), checksum)
        self.assertEqual(Path(original).stat().st_mode & 0o777, 0o700)

    def test_personal_dispatch_uses_verified_manifest_digests_and_next_pool(self):
        def manifest(target):
            return dict(tag=target["tag"], runner={"binary_digest": "legacy"}, runner_next=target["runner"])

        work = self.path.parent
        settings = work / "settings.json"
        settings.write_text("{}")
        request = dict(action="deploy", sha256=NEW["sha256"],
                       options=dict(previous_tag=OLD["tag"], previous_sha256=OLD["sha256"]))
        with (patch("infra.isolation.personal", return_value=True),
              patch.object(dispatch, "MSTAGE", settings),
              patch.object(dispatch.candidate, "download", return_value=(None, manifest(OLD))),
              patch("release.rollout.Rollout", side_effect=lambda *args: Rollout(*args, clock=self.c))):
            result = dispatch.runner(request, work, None, self.c, manifest(NEW))
        self.assertEqual(result["after"]["stable_manifest_sha256"], NEW["sha256"])
        self.assertEqual(result["after"]["pause_state"], "active")
        self.assertTrue(self.c.sent)
        self.assertTrue(all(m["digest"] == NEW["runner"]["binary_digest"] for m in self.c.machines.values()))

    def test_canary_and_zone_order_unknown_switch_reply(self):
        self.c.fault = "lost-set-stable"
        self.assertEqual(self.job().run(), "SUCCESS")
        self.assertEqual([(t, ids) for t, ids, _ in self.c.sent], [(1000, ["11"]), (1300, ["100"]), (1330, ["1"])])
        self.assertEqual([p["rollout"]["minWaitDuration"] for _, _, p in self.c.sent], ["300s", "30s", "30s"])
        self.assertEqual(self.c.time(), 1360)
        self.assertFalse(self.c.assignments)
        switches = [cmd for action, cmd in self.c.events if action == "set-stable"]
        self.assertEqual(len(switches), 1)
        self.assertEqual(self.c.lookup, [switches[0]["request_id"]])
        self.assertEqual(self.job().state["after"]["tag"], NEW["tag"])
        self.assertEqual(self.job().run(), "SUCCESS")
        self.assertEqual(len(self.c.sent), 3)

    def test_compliance_bound_to_actual_process_and_exact_revision(self):
        self.assertEqual(self.job().run(), "SUCCESS")
        result = verify_batch(self.c, self.path, NEW, ["11"], clock=self.c)
        self.assertEqual(result["11"]["boot_seq"], "2")
        with self.assertRaises(Blocked):
            verify_batch(self.c, self.path, NEW, ["11", "100"], clock=self.c)
        self.c.machines["11"]["epoch"] += 1
        with self.assertRaises(Blocked):
            verify_batch(self.c, self.path, NEW, ["11"], clock=self.c)
        self.c.machines["11"]["epoch"] -= 1
        j = self.job()
        j.state["batches"][0]["revision"] = "different"
        j.save()
        with self.assertRaises(Blocked):
            verify_batch(self.c, self.path, NEW, ["11"], clock=self.c)

    def test_minimum_initial_count_and_exact_rollout_list(self):
        self.c.machines["11"]["draining"] = True
        self.assertEqual(set(ready(self.c, 2, 0, clock=self.c)), {"1", "100"})
        with self.assertRaisesRegex(Blocked, "11"):
            ready(self.c, 2, 0, ids=["1", "11", "100"], clock=self.c)

    def test_takeover_after_unknown_dispatch_and_prevent_abort(self):
        self.c.fault = "dispatch"
        with self.assertRaises(TimeoutError):
            self.job().run()
        self.c.pool["revision"] += 1
        self.c.fault = ""
        with self.assertRaises(Blocked):
            self.job().run("abort")
        self.assertEqual(self.job().run(), "SUCCESS")
        self.assertEqual(len(self.c.sent), 3)

    def test_rollback_partial_dispatch(self):
        self.c.fault = "digest"
        with self.assertRaisesRegex(Blocked, "Timed out"):
            self.job().run()
        self.assertEqual(len(self.c.sent), 1)
        self.assertEqual(self.c.pool["pause_state"], "paused")
        self.assertTrue(self.c.machines["11"]["draining"])
        self.c.fault = ""
        self.assertEqual(self.job().run("rollback"), "ROLLED_BACK")
        self.assertFalse([a for a, _ in self.c.events if a == "set-stable"])
        self.assertEqual(len(self.c.sent), 2)

    def test_rollback_checks_ownership_without_stopping_the_same_process_twice(self):
        self.c.fault = "dispatch"
        with self.assertRaises(TimeoutError):
            self.job().run()
        self.assertTrue(self.c.machines["11"]["draining"])
        self.c.fault = "foreign-stop"
        with self.assertRaisesRegex(Blocked, "stop ownership"):
            self.job().run("rollback")
        self.assertEqual(len(self.c.sent), 1)
        self.assertTrue(self.c.machines["11"]["draining"])
        self.c.fault = ""
        self.assertEqual(self.job().run("rollback"), "ROLLED_BACK")
        self.assertEqual(sum(action == "api-stop" for action, _ in self.c.events), 1)
        self.assertFalse(self.c.machines["11"]["draining"])
        self.assertEqual(self.c.machines["11"]["digest"], OLD["runner"]["binary_digest"])

    def test_rollback_when_original_executable_is_still_stopped(self):
        job = self.job()
        job.pause()
        job.freeze()
        job.schedule("deploy", ["11"])
        job.stop(job.state["batches"][0])
        self.c.fault = "foreign-stop"
        with self.assertRaisesRegex(Blocked, "stop ownership"):
            self.job().run("rollback")
        self.assertTrue(self.c.machines["11"]["draining"])
        self.c.fault = ""
        self.assertEqual(self.job().run("rollback"), "ROLLED_BACK")
        self.assertFalse(self.c.sent)
        self.assertFalse(self.c.machines["11"]["draining"])
        self.assertEqual(sum(action == "api-stop" for action, _ in self.c.events), 1)

    def test_rollback_switched(self):
        self.assertEqual(self.job().run(defer_resume=True), "PAUSED")
        self.assertEqual(self.job().run("rollback"), "ROLLED_BACK")
        self.assertEqual([f["tag"] for a, f in self.c.events if a == "set-stable"], ["candidate", "previous"])
        self.assertEqual(len(self.c.sent), 6)
        self.assertTrue(all(m["digest"] == OLD["runner"]["binary_digest"] for m in self.c.machines.values()))

    def test_only_abort_own_stop(self):
        j = self.job()
        j.pause()
        j.freeze()
        j.schedule("deploy", ["11"])
        j.stop(j.state["batches"][0])
        self.c.pool["release_id"] = "someone-else"
        with self.assertRaises(Blocked):
            self.job().run("abort")
        self.c.pool["release_id"] = self.c.release_id
        self.assertEqual(self.job().run("abort"), "ABORTED")
        self.assertFalse(self.c.sent)
        self.assertFalse(self.c.machines["11"]["draining"])
        self.assertEqual(self.c.events[-1][1]["no_dispatch"], "true")

    def test_deferred_resume_checks_frozen_roster(self):
        self.assertEqual(self.job().run(defer_resume=True), "PAUSED")
        node = self.c.nodes[0]
        node["id"] = node["labels"]["boxlite-host"] = "553"
        with self.assertRaisesRegex(Blocked, "changed"):
            self.job().resume()
        node["id"] = node["labels"]["boxlite-host"] = "100"
        self.assertEqual(self.job().resume(), "SUCCESS")

    def test_no_blind_resume_or_advance(self):
        for fault, sent in (("full", 0), ("pausing", 0), ("foreign-stop", 0), ("old-process", 1),
                            ("rev", 1), ("image", 3), ("resume", 3)):
            with self.subTest(fault=fault):
                self.path.unlink(missing_ok=True)
                self.c = Platform()
                self.c.fault = fault
                with self.assertRaises(Blocked):
                    self.job().run()
                self.assertEqual(len(self.c.sent), sent)
                if fault != "full":
                    self.assertNotEqual(self.c.pool["pause_state"], "active")
                if sent == 1:
                    self.assertTrue(self.c.machines["11"]["draining"])

    def test_replaced_disk_at_same_source_stops_release(self):
        j = self.job()
        j.pause()
        j.freeze()
        self.c.nodes[0]["disk_generation"] = 1
        with self.assertRaisesRegex(Blocked, "Frozen inventory changed"):
            self.job().run()
        self.assertFalse(self.c.sent)

    def test_expired_or_failed_renewal(self):
        j = self.job()
        j.pause()
        self.c.pool["renewal_expired"] = True
        with self.assertRaises(Blocked):
            j.freeze()
        self.c.pool["renewal_expired"] = False
        self.c.sleep(610)
        self.c.fault = "renew"
        with self.assertRaisesRegex(Blocked, "Renewal failed"):
            j.freeze()
        self.assertFalse(self.c.sent)

    def test_slow_policy_creation_and_removal_keep_runner_fenced(self):
        request = self.c.request
        removed = {}

        def delayed(path, method="GET", **kwargs):
            if method == "DELETE":
                _, ids, policy = self.c.sent[-1]
                wait = int(policy["rollout"]["minWaitDuration"].removesuffix("s"))
                removed[path] = (self.c.time() + wait + 65, ids)
            result = request(path, method, **kwargs)
            if method == "GET" and path in removed and self.c.time() < removed[path][0]:
                self.assertTrue(all(self.c.machines[i]["draining"] for i in removed[path][1]))
                return dict(deleted=True)
            if method == "GET" and result and "rolloutState" in result and self.c.time() < 1370:
                return dict(result, rolloutState="IN_PROGRESS")
            return result

        self.c.os.request = delayed
        self.assertEqual(self.job().run(), "SUCCESS")
        self.assertGreaterEqual(self.c.sent[1][0] - self.c.sent[0][0], 370 + 300 + 365)
        self.assertTrue(any(action == "renew" for action, _ in self.c.events))
        self.assertEqual(self.c.pool["pause_state"], "active")
        self.assertFalse(self.c.assignments)

    def test_unconfirmed_removal_still_blocks_admission_and_stable_switch(self):
        with patch.object(self.c.os, "retire", return_value="pending"):
            with self.assertRaisesRegex(Blocked, "Policy retirement unconfirmed"):
                self.job().run()
        self.assertTrue(self.c.machines["11"]["draining"])
        self.assertEqual(self.c.pool["pause_state"], "paused")
        self.assertEqual(self.c.pool["stable_candidate_tag"], OLD["tag"])
        self.assertEqual(len(self.c.sent), 1)

    def test_first_boot_plan_then_rollout_digest(self):
        del self.c.nodes[0]["labels"]["boxlite-host"]
        self.assertEqual(len(ready(self.c, 3, 0, clock=self.c)), 3)
        with self.assertRaises(Blocked):
            self.job().run()
        self.c.machines["11"]["digest"] = NEW["runner"]["binary_digest"]
        with self.assertRaises(Blocked):
            ready(self.c, 1, 0, ids=["11"], clock=self.c)
        self.assertEqual(len(ready(self.c, 1, 0, ids=["11"], digest=NEW["runner"]["binary_digest"], clock=self.c)), 1)

    def test_changed_fence_or_process_between_stop_and_dispatch(self):
        j = self.job()
        j.pause()
        j.freeze()
        j.schedule("deploy", ["11"])
        batch = j.state["batches"][0]
        j.stop(batch)
        self.c.machines["11"]["epoch"] += 1
        with self.assertRaisesRegex(Blocked, "changed"):
            self.job().run()
        self.assertFalse(self.c.sent)

    def test_ready_rejects_matching_but_invalid_process_or_epoch(self):
        for field, value in [
            ("runner_process_id", " "), ("runner_process_id", "proc-1"),
            ("runner_process_id", "00000000-0000-0000-0000-000000000000"),
            ("stream_epoch", "0"), ("ledger_epoch", "0"),
            ("stream_epoch", "-1"), ("ledger_epoch", str(1 << 53)),
        ]:
            with self.subTest(field=field, value=value):
                c = Platform()
                records = c.registry()
                for record in records["11"]:
                    if field in record:
                        record[field] = value
                c.registry = lambda: records
                with self.assertRaises(Blocked):
                    ready(c, 1, 0, ids=["11"], clock=c)

    def test_ready_rejects_inconsistent_snapshot_or_ledger(self):
        for kind, field, value in [
            (1, "heartbeat_at_ms", "999999999"), (1, "snapshot_valid_until_ms", "5"),
            (2, "applied_through", "2"), (2, "allocated_cpu_milli", "1"),
            (1, "retiring", "1"), (1, "retired", "1"), (0, "boot_seq", "0"),
            (1, "heartbeat_seq", "42"), (1, "snapshot_at_ms", "1"),
            (1, "applied_control_rev", "0"), (1, "accepting_start", "0"),
            (0, "binary_digest", ""), (0, "runner_process_id", ""), (2, "runner_process_id", "555"),
        ]:
            with self.subTest(field=field):
                c = Platform()
                reg = c.registry()
                reg["11"][kind][field] = value
                c.registry = lambda: reg
                with self.assertRaises(Blocked):
                    ready(c, 1, 0, ids=["11"], clock=c)

    def test_existing_version_is_not_dispatched(self):
        self.c.machines["11"]["digest"] = NEW["runner"]["binary_digest"]
        self.assertEqual(self.job().run(), "SUCCESS")
        self.assertEqual([ids for _, ids, _ in self.c.sent], [["100"], ["1"]])
        self.assertEqual(self.c.sent[1][0] - self.c.sent[0][0], 300)


class DiscoveryTests(unittest.TestCase):
    def scan(self, pages):
        def get(path, pageToken="", **params):
            if path.endswith("/disks"):
                if "-z/" in path:
                    return disk_page([vm(90, "z")])
                return disk_page([item for page in pages.values() for item in page.get("items", [])])
            if "/regions/" in path:
                return dict(zones=[vm(1)["zone"], vm(2, "z")["zone"]])
            if "-z/" in path:
                return dict(items=[vm(90, "z")])
            return pages[pageToken]
        return discover(get, "p", REGION, "dev")

    def test_all_zones_paginated_mixed_stages_pools_duplicate_page(self):
        legacy, stage = vm(44), vm(45)
        legacy["labels"]["boxlite-pool"] = "legacy"
        stage["labels"]["boxlite-stage"] = "stage"
        hosts = self.scan({"": dict(items=[vm(8), legacy, stage], nextPageToken="b"),
                           "b": dict(items=[vm(8), vm(1)])})
        self.assertEqual(list(hosts), ["1", "8", "90"])
        self.assertEqual(hosts["90"]["zone"], "us-east5-z")

    def test_empty_zone_requires_the_requested_collection_identity(self):
        prefix = "projects/p/zones/us-east5-a/"
        empty = dict(kind="compute#instanceList", id=prefix + "instances")
        self.assertEqual(list(self.scan({"": empty})), ["90"])
        for page in [{}, {"kind": empty["kind"]}, dict(empty, kind="compute#diskList"),
                     dict(empty, id="projects/p/zones/us-east5-b/instances"),
                     dict(empty, warning={"code": "UNREACHABLE"})]:
            with self.subTest(page=page), self.assertRaises(Blocked):
                self.scan({"": page})
        with self.assertRaises(Blocked):
            self.scan({"": dict(items=[vm(1)], nextPageToken="b"), "b": empty})

        def disks(path, **params):
            self.assertIn("kind,id,", params["fields"])
            return dict(kind="compute#diskList", id=prefix + "disks")

        self.assertEqual(list(pages(disks, "compute/v1/" + prefix + "disks", "id,selfLink")), [])

    def test_incomplete_or_ambiguous_inventory(self):
        duplicate, replacement = vm(5), vm(1)
        duplicate["labels"]["boxlite-host"] = "1"
        replacement["id"] = replacement["labels"]["boxlite-host"] = "2"
        for second in [{}, dict(items=[], nextPageToken="b"), dict(warning=dict(code="UNREACHABLE")),
                       dict(items=[duplicate]), dict(items=[replacement]), dict(items=[dict(vm(1), status="STOPPED")])]:
            with self.subTest(page=second), self.assertRaises(Blocked):
                self.scan({"": dict(items=[vm(1)], nextPageToken="b"), "b": second})

    def test_exact_batch_rejects_any_other_selected_host(self):
        live = self.scan({"": dict(items=[vm(3), vm(4)])})
        group = [live["3"]]
        self.assertEqual(exact_selection(live, group), [dict(labels=live["3"]["labels"])])
        mutated = deepcopy(live)
        mutated["4"]["labels"] = mutated["3"]["labels"]
        with self.assertRaises(Blocked):
            exact_selection(mutated, group)
        with self.assertRaises(Blocked):
            exact_selection(live, [live["3"], live["90"]])

    def test_defaults_are_scoped_to_the_explicit_environment(self):
        config = {"stages": {"stage": {"deploy": {"runnerRollout": {"zoneConcurrencyPercent": 50}}}}}
        with self.assertRaises(Blocked):
            rollout_options(config, "dev")
        for stage in ({}, {"deploy": {}}, {"deploy": {"runnerRollout": {}}}):
            config["stages"]["dev"] = stage
            self.assertEqual(options(rollout_options(config, "dev")), {
                "canaryInstances": 1, "canaryWaitSeconds": 300,
                "zoneConcurrencyPercent": 10, "minWaitSeconds": 30})
        self.assertEqual(options(rollout_options(config, "stage"))["zoneConcurrencyPercent"], 50)
        config["stages"]["dev"]["deploy"]["runnerRollout"] = None
        with self.assertRaises(Blocked):
            options(rollout_options(config, "dev"))

    def test_constant_width_per_zone_and_tail(self):
        cfg = options({})
        everyone = [dict(zone="a", id="900")]
        self.assertEqual(list(batches(everyone, cfg)), [(["900"], 300)])
        everyone.extend(dict(zone="z", id=str(i)) for i in range(667, 0, -1))
        result = list(batches(everyone, cfg))
        self.assertEqual(len(result), 12)
        self.assertEqual([len(ids) for ids, _ in result[1:]], [66]*10 + [7])
        self.assertTrue(all(seconds == 30 for _, seconds in result[1:]))
        for percent in (10, 20, 50, 100):
            groups = list(batches(everyone, options(dict(zoneConcurrencyPercent=percent))))
            self.assertEqual(len(groups[1][0]), 667*percent//100)
        for percent in (0, -1, True, 0.1, 101):
            with self.assertRaises(Blocked):
                options(dict(zoneConcurrencyPercent=percent))
