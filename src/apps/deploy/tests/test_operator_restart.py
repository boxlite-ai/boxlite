"""Interrupt the real journal boundaries. No cloud credentials or connections."""
from pathlib import Path
from tempfile import TemporaryDirectory
from types import SimpleNamespace
from unittest import TestCase
from unittest.mock import patch
import uuid

from release import engine, lifecycle, operator_candidate, operator_view, plan, state


def uid():
    return str(uuid.uuid4())


class Journal(TestCase):
    def setUp(self):
        self.home = Path(self.enterContext(TemporaryDirectory())).resolve()
        self.req = dict(request_id=uid(), release_id=uid(), action="deploy", component="api",
                        environment="ultra", tag="manual-v1.1.1", sha256="b"*64, options={})
        self.pid = uid()
        self.scope = dict(account="mock", tool={}, generation=uid())
        criteria = dict(request=self.req, scope=self.scope, created_by=dict(operator_uid=1))
        doc = dict(plan_id=self.pid, facts=dict(target={}), **criteria)
        self.checksum = plan.digest(doc)
        state.publish(self.home / self.pid, doc)
        self.ctx = SimpleNamespace(audit=lambda: dict(entry="managed-iam", operator_uid=1), directory=self.home,
                                   load_plan=lambda *a: (doc, self.checksum), path=lambda p: self.home/p,
                                   approve=lambda *a: dict(approver="mock"), tool={}, check_mount=lambda: None,
                                   scope=lambda r: self.scope, operator_uid=1)
        self.enterContext(patch.object(engine, "new_client"))
        self.enterContext(patch.object(engine, "_ticket"))
        self.enterContext(patch.object(engine.targets, "inspect", return_value=doc["facts"]))
        self.enterContext(patch.object(engine.isolation, "managed", return_value=True))
        self.enterContext(patch.object(lifecycle, "finish_managed"))
        status = dict(env="ultra", pool_id="ultra-test-next", region="test", pause_state="active")
        self.enterContext(patch.object(engine.runner_ops, "pool", return_value=status))
        self.route = self.enterContext(patch.object(engine, "_route", return_value=("VERIFIED", {})))
        self.lock = self.home / "active.json"

    def apply(self, resume=False):
        return engine.apply(self.ctx, self.pid, self.checksum, "release", resume=resume)

    def test_claim_without_intent_only_original_owner_can_cancel(self):
        publish = state.publish
        def stop(path, data):
            if path.name.startswith("intent-"):
                raise InterruptedError()
            publish(path, data)

        with patch.object(state, "publish", stop), self.assertRaises(InterruptedError):
            self.apply()
        proof = operator_view.receipt(self.ctx, self.req["request_id"])
        self.assertTrue(proof["claim"])
        self.assertFalse(proof["intent"])
        self.assertTrue(self.lock.exists())
        self.ctx.operator_uid = 2
        with self.assertRaises(ValueError):
            self.apply(True)
        self.ctx.operator_uid = 1
        self.assertEqual(self.apply(True)["status"], "FAILED")
        self.assertFalse(self.lock.exists())
        self.assertEqual(self.apply(True)["evidence"], {"dispatched": False})
        self.route.assert_not_called()

    def test_terminal_requires_cleanup_before_reporting_success(self):
        original = Path.unlink
        def stop(path, *args, **kwargs):
            if path == self.lock:
                raise InterruptedError()
            return original(path, *args, **kwargs)
        with patch.object(Path, "unlink", stop), self.assertRaises(InterruptedError):
            self.apply()
        proof = operator_view.receipt(self.ctx, self.req["request_id"])
        self.assertEqual((proof["status"], proof["terminal"]), ("ACCEPTED", "VERIFIED"))
        self.assertTrue(self.lock.exists())
        self.assertEqual(self.apply(True)["status"], "VERIFIED")
        self.assertFalse(self.lock.exists())
        self.assertEqual(operator_view.receipt(self.ctx, self.req["request_id"])["status"], "VERIFIED")
        self.route.assert_called_once()


class Retry(TestCase):
    def test_preflight_timeout_restarts_in_clean_workspace(self):
        root = Path(self.enterContext(TemporaryDirectory())).resolve() / "candidate"
        root.mkdir(mode=0o700)
        def fetch(verb, req, output_dir, component):
            self.assertEqual((verb, component), ("fetch-inputs", "api"))
            output_dir.mkdir()
            (output_dir / "spec.json").write_bytes(b"{}")
            return dict(status="VERIFIED", sha=req["sha"], profile_verified=True, run_id=1, attempt=1)
        args = root, "api", "a"*40, "manual-v1.0.1", "manual-v1.0.0", "b"*64, "us-east5"
        good = dict(status="VERIFIED", sha=args[2], tag=args[3], published=False)
        self.enterContext(patch.object(operator_candidate, "_scope", return_value={}))
        self.enterContext(patch.object(operator_candidate, "_fetch_source"))
        self.enterContext(patch.object(operator_candidate, "_run", side_effect=fetch))
        build = self.enterContext(patch.object(operator_candidate, "_build", side_effect=[TimeoutError(), good]))
        with self.assertRaises(TimeoutError):
            operator_candidate.prepare(*args)
        self.assertFalse(list(root.iterdir()))
        self.assertEqual(operator_candidate.prepare(*args)["status"], "VERIFIED")
        self.assertTrue((root / "prepared.json").is_file())
        with self.assertRaises(ValueError):
            operator_candidate.prepare(*args)
        self.assertEqual(build.call_count, 2)
