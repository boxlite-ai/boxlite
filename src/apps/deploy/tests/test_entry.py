import json
from pathlib import Path
import tempfile
import unittest
from unittest.mock import Mock
import uuid

from release.entry import bind, transaction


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
        new = dict(old, stable_candidate_tag=op["tag"], stable_manifest_sha256=op["sha256"])
        client = Mock()
        client.scaler.side_effect = [old, {}, new, new, new]
        self.assertEqual(bind(client, op)["after"], new)
        self.assertEqual(bind(client, op)["before"], new)
        self.assertEqual([c.args[0] for c in client.scaler.call_args_list].count("set-stable"), 1)
        for attr in ({"instances": 1}, {"unresolved": True}, {"verified": False}, {"mode": "auto"}):
            client.scaler.side_effect = [dict(old, **attr)]
            with self.assertRaises(RuntimeError):
                bind(client, op)
        client.scaler.side_effect = [old, {}, old]
        with self.assertRaisesRegex(RuntimeError, "unconfirmed"):
            bind(client, op)
