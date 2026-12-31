"""The Mac CLI must preserve original intent across transport failures."""
import base64
import hashlib
import json
import os
from pathlib import Path
from types import SimpleNamespace
import tempfile
import unittest
from unittest.mock import Mock, patch
import uuid

from cpctrl import cli
from release import candidate, engine, operator_candidate, operator_flow as flow
from release import operator_profile as profile, operator_view as view, plan, state, targets


def ident():
    return str(uuid.uuid4())


class Session(unittest.TestCase):
    def setUp(self):
        self.home = Path(self.enterContext(tempfile.TemporaryDirectory())).resolve()
        self.enterContext(patch.dict(os.environ, HOME=str(self.home), CP_OPS_SHA256="f" * 64,
                                     CP_TOOL_MANIFEST="e" * 64, CP_OPS_ISOLATED="1"))
        self.cfg = profile.Profile(candidate.ULTRA_PROJECT, "us-east5-a", "ultra-management",
                                   "SHA256:" + "x" * 43, "api.ultra.internal", self.home / "ca.pem",
                                   hashlib.sha256(b"der").hexdigest(), 18443, "e" * 64, "ultra-test",
                                   f"us-east5-docker.pkg.dev/{candidate.ULTRA_PROJECT}/ultra-test", "2" * 64, "us")
        self.generation = ident()
        self.opts = {"hpa": {"min": 3, "max": 4}}
        self.snapshot = dict(status="VERIFIED", observed=dict(stable_candidate_tag="manual-v1.0.0",
                             stable_manifest_sha256="b" * 64), uid=501, generation=self.generation,
                             management="e" * 64, tool="f" * 64, components={"api": dict(options=self.opts)})
        self.cmds = []
        self.allow = self.enterContext(patch.object(flow, "confirm", return_value=True))
        self.enterContext(patch.object(profile, "ssh", return_value=["ssh"]))
        self.person = self.enterContext(patch.object(flow.workstation, "account", return_value="person"))
        self.enterContext(patch.object(flow, "remote", side_effect=self.server))
        self.prepare = self.enterContext(patch.object(operator_candidate, "prepare", side_effect=self.prepared))
        self.upload = self.enterContext(patch.object(operator_candidate, "publish", side_effect=self.published))
        self.proof = None
        self.drop = False
        self.missing = False
        self.block = False

    def prepared(self, path, component, commit, tag, base, sha, location):
        self.artifact = dict(status="VERIFIED", sha=commit, tag=tag, published=True, sha256="6"*64)
        state.publish(path / "prepared.json", dict(component=component, sha=commit, tag=tag,
                      base_tag=base, base_sha256=sha, location=location))

    def published(self, path):
        state.publish(path / "submitted.json", {})
        return self.artifact

    def parse(self, *args):
        return cli.parser().parse_args(args)

    def run_cli(self, *args):
        return flow.run(self.parse(*args), self.cfg)

    def server(self, command, *args):
        self.cmds.append(args[0])
        req = self.parse("--env", "ultra", *args)
        if req.command == "operator-view":
            if req.request_id:
                return self.proof or dict(status="UNKNOWN", intent=False)
            return self.snapshot
        if req.command == "plan":
            request = cli.request(req)
            targets.validate(request)
            facts = dict(executable=not self.block, reasons=["NO_AUTH"] if self.block else [])
            self.doc = dict(status="PLANNED", plan_id=ident(), request=request, facts=dict(target=facts),
                            digest="1" * 64, created_by=dict(operator_uid=501),
                            scope=dict(generation=self.generation, tool=dict(sha256="f" * 64)))
            return self.doc
        self.assertIn(req.command, ["apply", "resume"])
        self.assertEqual((req.plan_id, req.digest), (self.doc["plan_id"], self.doc["digest"]))
        if not self.missing:
            self.proof = dict(self.doc["request"], intent=True, plan_id=req.plan_id, digest=req.digest,
                              status="VERIFIED", operator_uid=501, elapsed_us=5)
        if self.drop:
            raise TimeoutError("private transport detail")
        return self.proof

    def test_profile_binding_certificate_and_no_shell_evaluation(self):
        self.cfg.ca_path.write_text("-----BEGIN CERTIFICATE-----\n" + base64.b64encode(b"der").decode()
                                    + "\n-----END CERTIFICATE-----\n")
        env = profile.home() / "ultra.env"
        env.write_text("".join(f"export {k}='{v}'\n" for k, v in self.cfg.environment().items()))
        env.chmod(0o600)
        init = self.parse("init", "ultra", "--zone", self.cfg.zone, "--host-key", self.cfg.host_key,
                          "--ca", str(self.cfg.ca_path), "--ca-sha256", self.cfg.ca_sha256,
                          "--data-location", "us")
        self.assertEqual(profile.initialize(init)["status"], "VERIFIED")
        self.assertEqual(profile.load(), self.cfg)
        with self.assertRaises(FileExistsError):
            profile.initialize(init)
        env.write_text("export CP_ULTRA_PROJECT=$(echo invalid)\n")
        with self.assertRaises(ValueError):
            profile.initialize(init)
        self.cfg.ca_path.write_text("invalid")
        with self.assertRaises(ValueError):
            profile.load()

    def test_legacy_status_and_inspect_still_route_to_engine(self):
        from cpctrl.operator_cli import selected
        self.assertFalse(selected(self.parse("status")))
        self.assertFalse(selected(self.parse("release", "inspect", ident())))
        self.assertTrue(selected(self.parse("status", "ultra")))
        self.assertTrue(selected(self.parse("release", "resume", ident())))

    def test_apply_then_status_is_read_only(self):
        first = self.run_cli("deploy", "api", "--commit", "a" * 40)
        self.assertEqual(first["status"], "VERIFIED")
        self.assertEqual(self.doc["request"]["options"], self.opts)
        self.assertEqual(first["result"]["operator_uid"], 501)
        self.assertEqual([e["stage"] for e in first["events"]], ["inspect", "prepare", "publish", "plan", "apply"])
        self.assertEqual(self.run_cli("release", "status", first["request_id"])["observed"]["status"], "VERIFIED")
        self.assertEqual(self.run_cli("release", "status")["recent"][0]["request_id"], first["request_id"])
        self.assertEqual(self.cmds, ["operator-view", "plan", "apply", "operator-view"])

    def test_api_runtime_is_bound_to_the_plan_and_reset_is_explicit(self):
        self.opts["api_runtime"] = {"TOKIO_WORKER_THREADS": 2}
        args = ("deploy", "api", "--commit", "a"*40)
        self.assertEqual(self.run_cli(*args)["status"], "VERIFIED")
        self.assertEqual(self.doc["request"]["options"], self.opts)
        for runtime in ({"TOKIO_WORKER_THREADS": 4, "CP_API_PG_MAX_CONNECTIONS": 12}, {}):
            self.assertEqual(self.run_cli(*args, "--api-runtime", json.dumps(runtime))["status"], "VERIFIED")
            self.assertEqual(self.doc["request"]["options"], dict(self.opts, api_runtime=runtime))

    def test_configure_skips_build_upload_and_never_resends_after_lost_reply(self):
        from cpctrl.operator_cli import selected
        args = ("configure", "api", "--api-runtime", '{"TOKIO_WORKER_THREADS":4}')
        self.assertTrue(selected(self.parse(*args)))
        self.drop = True
        first = self.run_cli(*args)
        self.assertEqual(first["status"], "UNKNOWN")
        self.assertEqual(self.doc["request"]["options"], {"api_runtime": {"TOKIO_WORKER_THREADS": 4}})
        self.assertIsNone(self.doc["request"]["tag"])
        self.assertEqual(self.run_cli("release", "resume", first["request_id"])["status"], "VERIFIED")
        self.assertEqual(self.cmds, ["operator-view", "plan", "apply", "operator-view"])

    def test_invalid_runtime_cannot_prepare_a_candidate(self):
        for component, raw in (("runner", "{}"), ("api", '{"TOKIO_WORKER_THREADS":0}'),
                               ("api", '{"TOKIO_WORKER_THREADS":2,"TOKIO_WORKER_THREADS":4}'),
                               ("api", '{"CP_API_PG_MAX_CONNECTIONS":7}'), ("api", '{"PATH":1}')):
            with self.assertRaises(ValueError):
                self.run_cli("deploy", component, "--commit", "a"*40, "--api-runtime", raw)
        self.assertEqual(self.cmds, [])

    def test_reject_changed_preparation_before_upload(self):
        self.allow.return_value = False
        first = self.run_cli("deploy", "api", "--commit", "a"*40)
        saved = profile.home() / "requests" / first["request_id"] / "candidate" / "prepared.json"
        flow.write_record(saved, dict(state.read(saved), component="runner"))
        self.allow.return_value = True
        self.assertEqual(self.run_cli("release", "resume", first["request_id"])["status"], "BLOCKED")
        self.upload.assert_not_called()

    def test_original_unknown_intent_must_be_observed_before_resume(self):
        self.drop = True
        first = self.run_cli("deploy", "api", "--commit", "a"*40)
        self.assertEqual(first["status"], "UNKNOWN")
        self.assertNotIn("private transport detail", str(first))
        self.drop = False
        self.proof["status"] = "UNKNOWN"
        done = self.run_cli("release", "resume", first["request_id"])
        self.assertEqual(done["status"], "VERIFIED")
        self.assertEqual(self.cmds, ["operator-view", "plan", "apply", "operator-view", "resume"])
        self.upload.assert_called_once()
        self.assertEqual(done["digest"], first["digest"])

    def test_lost_terminal_response_is_not_resent(self):
        self.drop = True
        first = self.run_cli("deploy", "api", "--commit", "a"*40)
        done = self.run_cli("release", "resume", first["request_id"])
        self.assertEqual(done["status"], "VERIFIED")
        self.assertEqual(self.cmds[-1], "operator-view")
        self.assertEqual(self.cmds.count("apply"), 1)

    def test_missing_intent_never_replays(self):
        self.missing = self.drop = True
        first = self.run_cli("deploy", "api", "--commit", "a"*40)
        self.assertEqual(self.run_cli("release", "resume", first["request_id"])["status"], "UNKNOWN")
        self.assertEqual(self.cmds[-1], "operator-view")
        self.assertNotIn("resume", self.cmds)

    def test_no_confirmation_no_upload_and_binding_change_blocks(self):
        self.allow.return_value = False
        first = self.run_cli("deploy", "api", "--commit", "a"*40)
        self.assertEqual(first["status"], "BLOCKED")
        self.snapshot["generation"] = ident()
        self.allow.return_value = True
        self.assertEqual(self.run_cli("release", "resume", first["request_id"])["status"], "BLOCKED")
        self.upload.assert_not_called()
        self.person.return_value = "other"
        with self.assertRaises(ValueError):
            self.run_cli("release", "resume", first["request_id"])

    def test_staged_replacement_blocks_before_writes(self):
        self.block = True
        first = self.run_cli("deploy", "runner", "--commit", "a"*40)
        self.assertEqual(first["reasons"], ["NO_AUTH"])
        self.assertNotIn("apply", self.cmds)
        req = self.doc["request"]
        self.assertTrue(req["options"]["replacement"])
        self.assertFalse(engine._reverse(engine._owner(req, "1"*64), dict(req, action="abort", request_id=ident())))
        self.block = False
        self.assertEqual(self.run_cli("release", "resume", first["request_id"])["status"], "VERIFIED")
        self.assertEqual(self.allow.call_args.args[-1], first["request_id"])
        self.upload.assert_called_once()

    def test_explicit_rollback_uses_previous_pin_and_new_request(self):
        first = self.run_cli("rollback", "api", "--tag", "manual-v1.2.0", "--sha256", "1"*64, "--plan-only")
        self.assertEqual(first["status"], "PLANNED")
        self.assertNotIn("apply", self.cmds)
        done = self.run_cli("release", "resume", first["request_id"])
        self.assertEqual(done["status"], "VERIFIED")
        self.upload.assert_not_called()
        self.assertEqual(self.doc["request"]["action"], "rollback")

    def test_doctor_rejects_profile_failure_not_just_cli_success(self):
        with patch.object(profile, "output"), patch.object(flow.build_profile, "read_profile", side_effect=ValueError):
            result = self.run_cli("doctor", "ultra")
        self.assertEqual(result["status"], "BLOCKED")
        self.assertEqual(result["local_checks"]["profile"], flow.HINTS["profile"])
        self.assertEqual(self.cmds, ["operator-view"])

    def test_readonly_lookup_rejects_receipt_drift_and_missing_ownership(self):
        ctx = Mock(directory=self.home)
        ctx.path.return_value = self.home / "plan"
        ctx.scope.return_value = {"generation": self.generation}
        rid, pid = ident(), ident()
        req = dict(environment="ultra", request_id=rid, release_id=ident(), component="api", tag="v1", action="deploy")
        doc = dict(plan_id=pid, request=req, scope=ctx.scope.return_value, created_by={"operator_uid": 5})
        self.assertFalse(view.receipt(ctx, rid)["intent"])
        state.publish(ctx.path(pid), doc)
        state.publish(self.home / f"intent-{rid}.json", dict(request=req, plan_id=pid, digest=plan.digest(doc)))
        self.assertEqual(view.receipt(ctx, rid)["status"], "UNKNOWN")
        work, _, path = engine._paths(ctx, req)
        work.mkdir()
        state.publish(path, dict(digest="x", status="VERIFIED"))
        with self.assertRaises(ValueError):
            view.receipt(ctx, rid)
        self.assertFalse((self.home / "core.lock").exists())
