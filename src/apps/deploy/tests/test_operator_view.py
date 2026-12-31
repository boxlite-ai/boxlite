"""Exercise the JSON boundary and read-only preflight without a cloud identity."""
import contextlib
import io
import json
from pathlib import Path
import subprocess
import tempfile
import unittest
from unittest.mock import Mock, patch
import uuid

from cpctrl import cli
from release import operator_flow, operator_view as view


class OperatorViewTest(unittest.TestCase):
    def test_plan_exit_code_is_shared_with_verified(self):
        result = subprocess.CompletedProcess([], 0, b'{"status":"PLANNED"}')
        with patch.object(subprocess, "run", return_value=result):
            self.assertEqual(operator_flow.remote(["ssh"], "plan")["status"], "PLANNED")
            with self.assertRaises(ValueError):
                operator_flow.remote(["ssh"], "apply")

    def test_mac_next_query_uses_the_original_request(self):
        rid = str(uuid.uuid4())
        with contextlib.redirect_stdout(io.StringIO()) as output, patch.object(
                cli, "invoke", return_value=dict(status="PLANNED", request_id=rid)):
            self.assertEqual(cli.main(["--output", "json", "deploy", "api", "--commit", "1"*40]), 0)
        self.assertEqual(json.loads(output.getvalue())["next_query"], "cpctrl release status " + rid)

    def test_keep_delivery_mode_and_reject_unrecognized_setting(self):
        item = dict(name="CP_ULTRA_NATIVE_DELIVERY", value="mac")
        deployment = dict(spec=dict(template=dict(spec=dict(containers=[dict(env=[item])]))))
        current = dict(resources={})
        self.assertEqual(view.options("autoscaler", current, deployment, 0), {"native_delivery": "mac"})
        item["value"] = "other"
        with self.assertRaises(ValueError):
            view.options("autoscaler", current, deployment, 0)

    def test_doctor_does_not_allow_inactive_hpa_or_iam_failure(self):
        home = Path(self.enterContext(tempfile.TemporaryDirectory()))
        ctx = Mock(directory=home, operator_uid=42, tool=dict(package="e"*64, sha256="f"*64))
        args = cli.parser().parse_args(["operator-view", "--component", "api", "--doctor"])
        hpa = dict(min=3, max=4, active=True)
        current = dict(image="service@sha256:"+"1"*64, uid="u", ready=True, resources={}, hpa=hpa, replicas=3)
        pool = dict(verified=True, unresolved=False, pause_state="active", stable_candidate_tag="v1",
                    stable_manifest_sha256="a"*64)
        self.enterContext(patch.object(view.isolation, "managed", return_value=True))
        self.enterContext(patch.object(view.lifecycle, "current", return_value={"id": str(uuid.uuid4())}))
        self.enterContext(patch.object(view.engine, "new_client"))
        self.enterContext(patch.object(view.runner_ops, "pool", return_value=pool))
        self.enterContext(patch.object(view.k8s_ops, "_cluster"))
        auth = self.enterContext(patch.object(view.lifecycle, "authorize"))
        deployment = dict(spec=dict(template=dict(spec=dict(containers=[dict(name="api")]))))
        read = self.enterContext(patch.object(view.k8s_ops, "_read", return_value=(current, deployment, 0, None)))
        result = view.snapshot(ctx, args)
        self.assertEqual(result["status"], "VERIFIED")
        self.assertEqual(result["components"]["api"]["options"], {"hpa": {"min": 3, "max": 4}})
        auth.side_effect = ValueError()
        hpa["active"] = False
        result = view.snapshot(ctx, args)
        self.assertEqual(result["status"], "BLOCKED")
        self.assertEqual(result["reasons"], ["RELEASE_IAM_UNCONFIRMED", "api_UNCONFIRMED"])
        read.side_effect = subprocess.TimeoutExpired("kubectl", 30)
        self.assertIn("api_UNCONFIRMED", view.snapshot(ctx, args)["reasons"])
