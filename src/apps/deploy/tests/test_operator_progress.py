"""Exercise live progress and diagnostics without credentials or cloud operations."""
import contextlib
import dataclasses
import io
import json
import os
import subprocess
import threading
import time
import unittest
from unittest.mock import patch

import test_operator_flow as harness
from cpctrl import output
from release import operator_flow as flow, operator_progress as progress, state


class ReleaseProgress(unittest.TestCase):
    def setUp(self):
        self.client = harness.Session()
        self.addCleanup(self.client.doCleanups)
        self.client.setUp()
        self.out = self.enterContext(contextlib.redirect_stdout(io.StringIO()))
        self.err = self.enterContext(contextlib.redirect_stderr(io.StringIO()))

    def deploy(self, *args):
        return self.client.run_cli("deploy", "api", "--commit", "a"*40, *args)

    def test_progress_separate_from_machine_result(self):
        result = self.deploy()
        self.assertEqual(result["status"], "VERIFIED")
        self.assertEqual(result["stage_total_us"], sum(e["elapsed_us"] for e in result["events"]))
        self.assertIn("Preparing the candidate", self.err.getvalue())
        self.assertIn("management apply receipt", self.err.getvalue())
        self.assertIn("(elapsed)", self.err.getvalue())
        self.assertEqual(self.out.getvalue(), "")
        args = self.client.parse("--output", "json", "release", "watch", result["request_id"])
        self.assertEqual(output.emit(result, args, time.monotonic_ns()), 0)
        self.assertEqual(json.loads(self.out.getvalue())["next_query"],
                         "cpctrl release status " + result["request_id"])

    def test_heartbeat_for_slow_operation_and_stops_after_exception(self):
        pulse = threading.Event()
        def capture(stage, seconds, detail=""):
            if detail == " (waiting)":
                pulse.set()
        with patch.object(progress, "PULSE_SECONDS", .01), patch.object(progress, "display", capture):
            with self.assertRaises(TimeoutError), progress.reporting("apply"):
                self.assertTrue(pulse.wait(2))
                raise TimeoutError()
            pulse.clear()
            self.assertFalse(pulse.wait(.04))

    def test_input_substep_diagnosed_without_logging_private_details(self):
        def unavailable(*args):
            progress.checkpoint("inputs")
            raise subprocess.CalledProcessError(1, ["gh", "private-argument"],
                                                stderr=b"API rate limit exceeded: private-detail")
        self.client.prepare.side_effect = unavailable
        result = self.deploy()
        self.assertEqual((result["status"], result["stage"], result["step"], result["issue"]),
                         ("BLOCKED", "prepare", "inputs", "RATE_LIMITED"))
        self.assertIn("API quota", result["hint"])
        self.assertNotIn("private-", str(result) + self.err.getvalue())
        self.assertIn("verifying CI inputs", self.err.getvalue())
        self.client.upload.assert_not_called()

    def test_observer_does_not_block_writer_or_replay_its_request(self):
        # Inspect a real flock on disk and atomically saved intermediate state.
        resume = self.deploy("--plan-only")
        rid = resume["request_id"]
        path = flow.operator_profile.home() / "requests" / rid
        with state.locked(path):
            record = state.read(path / "request.json")
            record.update(stage="apply", stage_started_ns=time.time_ns(), dispatched=True, status="UNKNOWN")
            flow.write_record(path / "request.json", record)
            baseline = (path / "request.json").read_bytes()
            with patch.object(flow.operator_profile, "ssh", side_effect=AssertionError("writer in progress")):
                status = self.client.run_cli("release", "status", rid)
            self.assertTrue(status["writer_active"])
            self.assertGreaterEqual(status["active_stage_us"], 0)
            self.assertEqual(status["next"], "cpctrl release watch " + rid)
            self.assertEqual(baseline, (path / "request.json").read_bytes())
            with self.assertRaises(BlockingIOError):
                self.client.run_cli("release", "resume", rid)
        observed = self.client.run_cli("release", "watch", rid)
        self.assertEqual(observed["status"], "UNKNOWN")
        self.assertEqual(observed["next"], "cpctrl release status " + rid)
        self.assertEqual(self.client.cmds, ["operator-view", "plan", "operator-view"])
        self.assertEqual(baseline, (path / "request.json").read_bytes())

    def test_watch_follows_until_writer_exits(self):
        result = self.deploy()
        rid = result["request_id"]
        directory = flow.operator_profile.home() / "requests" / rid
        with contextlib.ExitStack() as stack:
            stack.enter_context(state.locked(directory))
            with patch.object(progress.time, "sleep", side_effect=lambda _: stack.close()) as pause:
                watched = self.client.run_cli("release", "watch", rid)
            pause.assert_called_once()
        self.assertEqual(watched["observed"]["status"], "VERIFIED")
        self.assertEqual(self.client.cmds.count("apply"), 1)

    def test_client_and_remote_pins_bound_independently(self):
        self.client.cfg = dataclasses.replace(self.client.cfg, client_sha256="c"*64,
                                              management_ops_sha256="f"*64)
        with patch.dict(os.environ, CP_TOOL_MANIFEST="c"*64, CP_OPS_SHA256="b"*64):
            first = self.deploy("--plan-only")
            self.assertEqual(first["status"], "PLANNED")
            self.client.snapshot["tool"] = "b"*64
            self.assertEqual(self.deploy()["status"], "BLOCKED")
        with self.assertRaisesRegex(ValueError, "tool changed"):
            self.client.run_cli("release", "resume", first["request_id"])
        self.assertNotIn("apply", self.client.cmds)

    def test_readback_failure_does_not_replace_terminal_result(self):
        original = self.deploy()
        with patch.object(flow, "remote", side_effect=TimeoutError("private-value")):
            missing = self.client.run_cli("release", "status", original["request_id"])
        self.assertEqual(missing["status"], "UNKNOWN")
        self.assertEqual(missing["issue"], "TIMEOUT")
        self.assertNotIn("private-value", str(missing))
        self.assertEqual(self.client.run_cli("release", "status", original["request_id"])["status"], "VERIFIED")
        self.assertEqual(self.client.cmds.count("apply"), 1)

    def test_personal_key_and_management_failures_have_safe_remediation(self):
        with patch.object(flow.operator_profile, "ssh", side_effect=ValueError("No local OS Login key: private-path")):
            result = self.deploy()
        self.assertEqual(result["stage"], "host")
        self.assertEqual(result["issue"], "LOCAL_KEY_REQUIRED")
        self.assertIn("SSH key", result["hint"])
        self.assertNotIn("private-path", str(result))
        self.client.snapshot["management"] = "b"*64
        mismatch = self.client.run_cli("status", "ultra")
        self.assertEqual(mismatch["issue"], "TOOL_MISMATCH")
        self.assertEqual(mismatch["status"], "BLOCKED")
        self.assertNotIn("b"*64, str(mismatch))
        with patch.object(flow, "remote", side_effect=subprocess.CalledProcessError(
                255, ["ssh", "private-target"], stderr=b"host key verification failed: private-detail")):
            failed = self.client.run_cli("status", "ultra")
        self.assertEqual(failed["issue"], "HOST_KEY_MISMATCH")
        self.assertNotIn("private-", str(failed) + self.err.getvalue())
