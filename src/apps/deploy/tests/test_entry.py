import json
import os
from pathlib import Path
import subprocess
import tempfile
import time
import unittest
from unittest.mock import Mock, call, patch
import uuid

from release import candidate, engine, plan, state
from release.entry import bind, transaction
import test_cpctrl
from test_ultra import artifact


def request(**changes):
    return dict(dict(environment="dev", component="api", action="deploy", options={},
                     request_id=str(uuid.uuid4()), release_id=str(uuid.uuid4()),
                     tag="v1", sha256="a" * 64), **changes)


def status(env="dev", **changes):
    return dict(dict(env=env, region="us-east5", pool_id=env + "-us-east5-next",
                     pause_state="active", release_id=None), **changes)


class Release(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)

    def test_missing_state_mount_cannot_create_an_independent_lock(self):
        for path in ("", ".", self.root / "not-mounted"):
            with self.assertRaisesRegex(ValueError, "state directory"):
                with transaction(path, request(), status):
                    self.fail()

    def test_lock_excludes_both_workflows_only_in_same_environment(self):
        with transaction(self.root, request(), status):
            with self.assertRaises(BlockingIOError):
                with transaction(self.root, request(component="gke", action="apply"), status):
                    self.fail()
            with transaction(self.root, request(environment="stage"), lambda: status("stage")):
                self.assertTrue((self.root / "stage/active.json").exists())
            with transaction(self.root, request(action="preview"), Mock(side_effect=AssertionError)):
                pass

    def test_recovery_after_interruption(self):
        original = request(component="runner")
        with self.assertRaises(TimeoutError):
            with transaction(self.root, original, status):
                raise TimeoutError
        for changed in (request(), dict(original, options={"changed": True}),
                        dict(original, sha256="0" * 64)):
            with self.assertRaises(RuntimeError):
                with transaction(self.root, changed, status):
                    self.fail()
        paused = status(pause_state="paused", release_id=original["release_id"])
        with self.assertRaisesRegex(RuntimeError, "without resuming"):
            with transaction(self.root, original, lambda: paused):
                pass
        with transaction(self.root, original, Mock(side_effect=[paused, status()])):
            pass
        self.assertFalse((self.root / "dev/active.json").exists())

    def test_no_cross_release_or_unknown_status(self):
        for invalid in (status(pause_state="paused", release_id=str(uuid.uuid4())),
                        status("stage"), status(pause_state="unknown")):
            with self.assertRaises((RuntimeError, ValueError)):
                with transaction(self.root, request(), lambda: invalid):
                    self.fail()

    def test_bootstrap_requires_matching_ticket_and_seals_after_first_online_job(self):
        op = request(component="all", action="apply", options={"bootstrap": True})
        ticket = self.root / "dev/initializing.json"
        with self.assertRaises(FileNotFoundError):
            with transaction(self.root, op, status, initializing=True):
                self.fail()
        ticket.write_text(json.dumps(dict(environment="dev", release_id=op["release_id"])))
        with transaction(self.root, op, Mock(side_effect=AssertionError), initializing=True):
            pass
        with transaction(self.root, request(), status):
            pass
        with self.assertRaises(RuntimeError):
            with transaction(self.root, op, status, initializing=True):
                self.fail()

    def test_first_binding_and_readback(self):
        op = request(component="runner", action="bind")
        old = status(mode="observe", stable_candidate_tag=None, stable_manifest_sha256=None,
                     instances=0, unresolved=False, verified=True, revision=11)
        new = dict(old, revision=12, stable_candidate_tag=op["tag"], stable_manifest_sha256=op["sha256"])
        client = Mock()
        client.scaler.side_effect = [old, {}, new, new, new]
        self.assertEqual(bind(client, op), dict(before=old, after=new))
        self.assertEqual(bind(client, op), dict(before=new, after=new))
        write = call("set-stable", tag=op["tag"], sha256=op["sha256"], expected_revision=11,
                     release_id=op["release_id"], request_id=op["request_id"])
        self.assertEqual(client.scaler.call_args_list, [call("status"), write] + [call("status")] * 3)
        for attr in ({"instances": 1}, {"unresolved": True}, {"verified": False}, {"mode": "auto"},
                     {"stable_candidate_tag": op["tag"]}, {"stable_manifest_sha256": op["sha256"]}):
            client.scaler.reset_mock()
            client.scaler.side_effect = [dict(old, **attr)]
            with self.subTest(attr=attr), self.assertRaisesRegex(RuntimeError, "initial binding"):
                bind(client, op)
            client.scaler.assert_called_once_with("status")
        for observed in (old, dict(new, stable_candidate_tag="v2"), dict(new, stable_manifest_sha256="b" * 64)):
            client.scaler.side_effect = [old, {}, observed]
            with self.subTest(observed=observed), self.assertRaisesRegex(RuntimeError, "unconfirmed"):
                bind(client, op)


class FirstBinding(unittest.TestCase):
    def setUp(self):
        self.cli = test_cpctrl.Command()
        self.addCleanup(self.cli.doCleanups)
        self.cli.setUp()
        signers = self.cli.keys / "ultra"
        (signers / "ops.allowed_signers").rename(signers / "release.allowed_signers")
        os.environ["CP_OPS_ROLE"] = "release"
        self.ctx = plan.Context.load("ultra", "us-east5")
        manifest, checksum = artifact()
        self.enterContext(patch.object(candidate, "download", return_value=(None, manifest)))
        self.op = request(environment="ultra", component="runner", action="bind", tag=manifest["tag"],
                          sha256=checksum)
        self.before = status("ultra", mode="observe", revision=11, config_version=3, verified=True,
                             instances=0, unresolved=False, stable_candidate_tag=None, stable_manifest_sha256=None)
        self.after = dict(self.before, revision=12, stable_candidate_tag=manifest["tag"],
                          stable_manifest_sha256=checksum)
        self.cli.pool = Mock()
        self.cli.pool.discover.return_value = {}
        self.scaler = self.cli.pool.scaler
        self.scaler.return_value = self.before
        self.doc = engine.preview(self.ctx, self.op)
        self.reason = "initial Runner binding"
        self.sign("apply")
        self.active = self.ctx.directory / "active.json"
        self.receipt = self.ctx.directory / self.op["release_id"] / (self.op["request_id"] + ".json")
        self.scaler.reset_mock()

    def sign(self, phase):
        message = self.cli.run_cli("approval-message", self.doc["plan_id"], "--digest", self.doc["digest"],
                                   "--phase", phase, "--approver", "approver", "--actor", self.ctx.actor,
                                   "--entry", "manual", "--reason", self.reason,
                                   "--expires", str(int(time.time()) + 120))
        path = self.ctx.directory / f"{self.doc['digest']}.{phase}.json"
        path.write_bytes(plan.canonical(message))
        subprocess.run(["ssh-keygen", "-Y", "sign", "-q", "-f", self.cli.key,
                        "-n", "boxlite-cpctrl-v1", path], check=True)

    def apply(self, *, resume=False):
        return engine.apply(self.ctx, self.doc["plan_id"], self.doc["digest"], self.reason, resume=resume)

    def test_manual_plan_rechecks_revision_pause_and_empty_inventory_before_writing(self):
        for changed, reason in ((dict(revision=12), "target changed"),
                                (dict(pause_state="paused", release_id=str(uuid.uuid4())), "another release"),
                                (dict(pause_state="pausing", release_id=self.op["release_id"]), "target changed"),
                                (dict(instances=1), "empty verified"), (dict(unresolved=True), "empty verified")):
            self.scaler.reset_mock()
            self.scaler.return_value = dict(self.before, **changed)
            with self.subTest(changed=changed), self.assertRaisesRegex((RuntimeError, ValueError), reason):
                self.apply()
            self.scaler.assert_called_once_with("status")
        self.scaler.return_value = self.before
        self.cli.pool.discover.return_value = {"123": {}}
        with self.assertRaisesRegex(ValueError, "unexpected Runner VM"):
            self.apply()
        self.assertFalse(self.active.exists())
        self.assertFalse(self.receipt.exists())

    def test_concurrent_apply_cannot_interleave_and_replay_returns_the_original_receipt(self):
        def write(action, **fields):
            if action == "status":
                return self.before
            self.assertEqual(action, "set-stable")
            with self.assertRaises(BlockingIOError):
                self.apply()
            self.scaler.side_effect = None
            self.scaler.return_value = self.after
            return {}

        self.scaler.side_effect = write
        result = self.apply()
        self.assertEqual([c.args for c in self.scaler.call_args_list if c != call("status")], [("set-stable",)])
        self.assertEqual(result["status"], "VERIFIED")
        self.assertEqual(result["evidence"], dict(before=self.before, after=self.after))
        for key in ("request_id", "release_id"):
            self.assertEqual(result[key], self.op[key])
        self.assertEqual(result["digest"], self.doc["digest"])
        self.assertEqual(state.read(self.receipt), result)
        self.assertFalse(self.active.exists())
        self.scaler.reset_mock()
        self.assertEqual(self.apply(), result)
        self.assertEqual(engine.operation(self.ctx, self.op["request_id"]), result)
        self.scaler.assert_not_called()

    def test_interrupted_readback_keeps_ownership_until_both_pointer_fields_match(self):
        self.scaler.side_effect = [self.before, self.before, {}, TimeoutError()]
        lost = self.apply()
        self.assertEqual(lost["status"], "UNKNOWN")
        self.assertEqual(lost["evidence"], {"error": "TimeoutError"})
        self.assertEqual(state.read(self.receipt), lost)
        self.assertEqual(state.read(self.active)["request_id"], self.op["request_id"])
        self.assertEqual(self.scaler.call_args_list[-2].args, ("set-stable",))
        self.assertEqual(self.scaler.call_args_list[-1], call("status"))
        self.scaler.reset_mock()
        self.scaler.side_effect = None
        self.assertEqual(self.apply(), lost)
        self.scaler.assert_not_called()
        self.sign("resume")
        for observed in (self.before, dict(self.after, stable_candidate_tag="other"),
                         dict(self.after, stable_manifest_sha256="b" * 64)):
            self.scaler.return_value = observed
            with self.subTest(observed=observed):
                self.assertEqual(self.apply(resume=True)["status"], "UNKNOWN")
                self.assertTrue(self.active.exists())
        self.scaler.return_value = self.after
        recovered = self.apply(resume=True)
        self.assertEqual(recovered["status"], "VERIFIED")
        self.assertEqual(recovered["evidence"], self.after)
        self.assertEqual(state.read(self.receipt), recovered)
        self.assertFalse(self.active.exists())
        self.assertTrue(all(invocation == call("status") for invocation in self.scaler.call_args_list))
