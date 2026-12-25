"""Cross-entry execution with real process locks and ephemeral SSH approvals."""
import contextlib
import io
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import time
from unittest import TestCase
from unittest.mock import patch
import uuid

from cpctrl import cli
from release import engine, plan, state, targets


class Pool:
    def __init__(self):
        self.data = dict(env="ultra", pool_id="ultra-us-east5-next", region="us-east5",
                         pause_state="active", release_id=None, revision=9, mode="auto",
                         verified=True, floor=None, takeover=None, ready=2, inflight=1,
                         compatible_inflight=1, instances=2, max_instances=4, min_instances=1,
                         stable_candidate_tag="v1", stable_manifest_sha256="a"*64)
        self.writes = []
        self.interrupt = False

    def scaler(self, action, **kwargs):
        if action == "status":
            return dict(self.receipt if "request_id" in kwargs else self.data)
        assert action == "reserve" and kwargs["expected_revision"] == self.data["revision"]
        self.writes.append(kwargs)
        self.data.update(revision=10, floor=kwargs["count"])
        self.receipt = dict(action=action, request_id=kwargs["request_id"], release_id=kwargs["release_id"],
                            revision=10, status="completed", requested=3, target=3)
        if self.interrupt:
            raise TimeoutError("do not expose postgresql://user:secret@host/db")
        return self.receipt


class Command(TestCase):
    def setUp(self):
        root = Path(self.enterContext(tempfile.TemporaryDirectory())).resolve()
        self.directory = root / "ultra"
        self.directory.mkdir()
        self.keys = root / "trusted"
        trusted = self.keys / "ultra"
        trusted.mkdir(parents=True)
        self.key = root / "key"
        subprocess.run(["ssh-keygen", "-q", "-t", "ed25519", "-N", "", "-f", self.key], check=True)
        signers = "approver " + self.key.with_suffix(".pub").read_text()
        (trusted / "ops.allowed_signers").write_text(signers)
        mount = str(uuid.uuid4())
        (trusted / "state-id").write_text(mount)
        (self.directory / ".state-id").write_text(mount)
        self.enterContext(patch.object(plan, "TRUST", self.keys))
        self.enterContext(patch.dict(os.environ, dict(
            CP_ENVIRONMENT="ultra", CP_REGION="us-east5", CP_GCP_PROJECT="example-ultra",
            CP_RELEASE_IDENTITY="ultra-release@example-ultra.iam.gserviceaccount.com",
            CP_OPS_ACTOR="oncall", CP_OPS_SESSION="laptop", CP_OPS_ROLE="ops", CP_STATE_ROOT=str(root),
            CP_OPS_SHA256="f"*64, CP_OPS_COMMIT="b"*40, CP_OPS_PYTHON="3.12",
            CP_OPS_COST_LIMIT_USD="1.50", GITHUB_ACTIONS="false")))
        self.pool = Pool()
        self.enterContext(patch("release.engine.new_client", side_effect=self.client))
        self.reason = "temporary floor"

    def client(self, ctx, release_id):
        self.pool.release_id = release_id
        self.pool.env = "ultra"
        self.pool.region = ctx.region
        return self.pool

    def workflow(self):
        os.environ.update(GITHUB_ACTIONS="true", GITHUB_RUN_ID="123", GITHUB_ACTOR="oncall",
                          GITHUB_REPOSITORY="boxlite-ai/boxlite", GITHUB_REF="refs/heads/milion-boxes",
                          GITHUB_SHA="b"*40, CP_OPS_SESSION="123")

    def run_cli(self, *args, code=0):
        output = io.StringIO()
        with contextlib.redirect_stdout(output):
            actual = cli.main(["--env", "ultra", "--region", "us-east5", "--output", "json", *args])
        self.assertEqual(actual, code, output.getvalue())
        return json.loads(output.getvalue())

    def preview(self, *extra):
        return self.run_cli("plan", "runner", "reserve", "--count", "3", "--ttl", "30m", *extra)

    def approve(self, doc, phase="apply", ttl=120):
        path = self.directory / f"{doc['digest']}.{phase}.json"
        message = dict(approver="approver", expires=int(time.time()) + ttl, role="ops", phase=phase,
                       digest=doc["digest"], reason=self.reason, actor="oncall",
                       entry="actions" if os.environ["GITHUB_ACTIONS"] == "true" else "manual")
        output = io.StringIO()
        with contextlib.redirect_stdout(output):
            code = cli.main(["--env", "ultra", "--region", "us-east5", "approval-message",
                             doc["plan_id"], "--digest", doc["digest"], "--phase", phase,
                             "--approver", "approver", "--actor", "oncall", "--entry", message["entry"],
                             "--reason", self.reason, "--expires", str(message["expires"])])
        self.assertEqual(code, 0)
        self.assertEqual(output.getvalue().encode(), plan.canonical(message))
        path.write_bytes(output.getvalue().encode())
        subprocess.run(["ssh-keygen", "-Y", "sign", "-q", "-f", self.key,
                        "-n", "boxlite-cpctrl-v1", path], check=True)
        return path

    def apply(self, doc, phase="apply", code=0, extra=()):
        req = doc["request"]
        return self.run_cli(phase, doc["plan_id"], "--reason", self.reason,
                            "--digest", doc["digest"], "--component", "runner", "--action", "reserve",
                            "--request-id", req["request_id"], "--release-id", req["release_id"],
                            *extra, code=code)

    def test_manual_plan_action_apply_wait_replay(self):
        doc = self.preview()
        self.assertEqual(doc["facts"]["target"]["additional"], 0)
        self.assertFalse(self.pool.writes)
        self.workflow()
        self.approve(doc)
        pending = self.apply(doc, code=6)
        self.assertEqual(pending["run_id"], "123")
        self.assertEqual(pending["status"], "ACCEPTED")
        self.assertTrue((self.directory / "active.json").exists())
        self.pool.data.update(instances=3, ready=3, inflight=0, compatible_inflight=0)
        result = self.run_cli("operation", "get", pending["request_id"], "--watch")
        self.assertEqual(result["status"], "VERIFIED")
        self.assertFalse((self.directory / "active.json").exists())
        self.assertEqual(self.apply(doc)["digest"], doc["digest"])
        self.assertEqual(len(self.pool.writes), 1)
        other = self.preview("--request-id", pending["request_id"])
        self.assertIn("different parameters", self.apply(other, code=3)["reason"])

    def test_recover_after_lost_response_no_second_mutation(self):
        doc = self.preview()
        self.approve(doc)
        self.pool.interrupt = True
        lost = self.apply(doc, code=5)
        self.assertNotIn("secret", str(lost))
        self.assertEqual(self.apply(doc, code=5)["status"], "UNKNOWN")
        self.assertIn("unfinished", self.apply(self.preview(), code=3)["reason"])
        self.pool.data.update(ready=3, instances=3, inflight=0, compatible_inflight=0)
        self.workflow()
        self.approve(doc, "resume")
        recovered = self.apply(doc, "resume")
        self.assertEqual(recovered["status"], "VERIFIED")
        self.assertEqual(recovered["entry"], "actions")
        self.assertEqual(len(self.pool.writes), 1)

    def test_no_unsigned_or_modified_plan(self):
        doc = self.preview()
        self.assertIn("approval", self.apply(doc, code=3)["reason"])
        signature = self.approve(doc)
        data = state.read(signature)
        data["expires"] += 100
        signature.write_bytes(plan.canonical(data))
        self.assertIn("unverified", self.apply(doc, code=3)["reason"])
        self.apply(doc, code=3, extra=("--options", '{"count":10}'))
        path = self.directory / ("plan-" + doc["plan_id"] + ".json")
        tampered = state.read(path)
        tampered["request"]["options"]["count"] = 4
        path.write_bytes(plan.canonical(tampered))
        self.assertIn("digest", self.apply(doc, code=3)["reason"])
        self.assertFalse(self.pool.writes)
        self.assertFalse((self.directory / "active.json").exists())

    def test_scope_expiry_drift_and_redaction(self):
        doc = self.preview()
        self.approve(doc, ttl=-2)
        self.assertIn("expired", self.apply(doc, code=3)["reason"])
        self.pool.data["revision"] += 1
        self.assertIn("changed", self.apply(doc, code=3)["reason"])
        self.pool.data["revision"] -= 1
        with patch.dict(os.environ, CP_OPS_SHA256="d"*64):
            self.apply(doc, code=3)
        with patch.dict(os.environ, CP_OPS_ROLE="read"):
            self.apply(doc, code=3)
        with patch.dict(os.environ, CP_REGION="other"):
            self.run_cli("status", code=3)
        with patch.dict(os.environ, CP_STATE_ROOT="/missing"):
            self.run_cli("status", code=3)
        self.run_cli("plan", "runner", "reserve", "--options", '{"token":"never"}', code=3)
        self.assertFalse(self.pool.writes)

    def test_conflict_observable_from_another_process(self):
        doc = self.preview()
        self.approve(doc)
        code = ("import fcntl,sys; f=open(sys.argv[1],'a'); fcntl.flock(f,fcntl.LOCK_EX); "
                "print('held', flush=True); sys.stdin.readline()")
        with subprocess.Popen([sys.executable, "-c", code, self.directory / "core.lock"],
                              stdin=subprocess.PIPE, stdout=subprocess.PIPE) as other:
            self.assertEqual(other.stdout.readline(), b"held\n")
            try:
                self.assertEqual(self.apply(doc, code=3)["reason"], "ENVIRONMENT_BUSY")
                self.assertEqual(self.run_cli("status")["observed"]["revision"], 9)
            finally:
                other.stdin.close()
        self.assertEqual(other.returncode, 0)
        self.assertFalse(self.pool.writes)

    def test_visible_capabilities_and_block_foreign_actions(self):
        for component in state.SERVICES | targets.INFRA:
            result = self.run_cli("capabilities", component)
            self.assertTrue(result["actions"])
        self.run_cli("plan", "runner", "recover", "--runner", "abc", code=3)
        self.run_cli("plan", "autoscaler", "scale", "--replicas", "1", code=3)
        self.run_cli("plan", "migrate", "rollback", code=3)
        self.assertFalse(self.pool.writes)

    def test_plan_expires_even_when_approval_is_current(self):
        with patch("time.time", return_value=time.time() - 1900):
            doc = self.preview()
        self.approve(doc)
        self.assertIn("expired", self.apply(doc, code=3)["reason"])
        self.assertFalse(self.pool.writes)

    def test_terminated_process_cannot_replay_an_ambiguous_request(self):
        doc = self.preview()
        self.approve(doc)
        with patch("jobs.operations.execute", side_effect=KeyboardInterrupt):
            with self.assertRaises(KeyboardInterrupt):
                self.apply(doc)
        rid = doc["request"]["request_id"]
        self.assertEqual(self.run_cli("operation", "get", rid, code=5)["status"], "UNKNOWN")
        self.apply(doc, code=3)
        self.approve(doc, "resume")
        self.pool.receipt = {"request_id": "different"}
        self.apply(doc, "resume", code=5)
        self.assertTrue((self.directory / "active.json").is_file())
        self.assertFalse(self.pool.writes)

    def test_changed_volume_and_expired_owner_never_authorize(self):
        ctx = plan.Context.load("ultra", "us-east5")
        doc = self.preview()
        self.approve(doc)
        (self.directory / ".state-id").write_text(str(uuid.uuid4()))
        with self.assertRaisesRegex(ValueError, "volume"):
            engine.apply(ctx, doc["plan_id"], doc["digest"], self.reason)
        self.assertFalse(self.pool.writes)

    def test_infra_authorization_cannot_write_without_ticket(self):
        os.environ.update(CP_INFRA_IDENTITY="ultra-infra@example-ultra.iam.gserviceaccount.com",
                          CP_PULUMI_ORG="org", CP_OPS_ROLE="infra")
        with patch("release.dispatch.source", return_value=("c"*40, "d"*64)), patch(
                "infra.run.cli", return_value="[]") as provider:
            doc = self.run_cli("plan", "network", "apply", "--options", '{"bootstrap":true}')
            self.assertEqual(doc["facts"]["target"]["status"], "initialize-only")
            self.assertTrue(all(c.args[2][:2] == ["stack", "ls"] for c in provider.call_args_list))
            self.run_cli("apply", doc["plan_id"], "--reason", "bootstrap", code=3)
            self.assertEqual(len(provider.call_args_list), 1)
