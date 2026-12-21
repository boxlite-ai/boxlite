"""Exercise CI placement and result checks without requiring a hypervisor."""
from pathlib import Path
import sys
import tempfile
from types import SimpleNamespace
import unittest
from unittest.mock import patch
from xml.etree import ElementTree as ET

sys.path.insert(0, str(Path(__file__).resolve().parents[2] / "apps/e2e"))
import dual_runner as dual  # noqa: E402


class DualRunnerTest(unittest.TestCase):
    @patch.object(dual, "sudo")
    @patch.object(dual.local, "wait_http")
    @patch.object(dual.local, "request", return_value=[{"name": dual.A, "state": "ready", "id": "a"}])
    def test_runner_writes_private_service_settings(self, request, wait_http, sudo):
        from collections import defaultdict

        with tempfile.TemporaryDirectory() as tmp, patch.object(dual.local, "STATE", Path(tmp)):
            env = defaultdict(str, BOXLITE_E2E_RUNNER_LOG=str(Path(tmp) / "runner.log"))
            dual.Runner(dual.A, 38080, "test-key").start(env, "runner")
            settings = Path(tmp) / "38080.env"
            self.assertEqual(settings.stat().st_mode & 0o777, 0o600)
            self.assertIn('BOXLITE_RUNNER_TOKEN="test-key"', settings.read_text())

    def setUp(self):
        self.pair = dual.Placement(SimpleNamespace(id="id-a"), SimpleNamespace(id="id-b"), {})

    @patch.object(dual.local, "compose", return_value="boxlite-e2e\nboxlite-e2e-b\n")
    def test_selects_opposite_runner_and_only_drains_a(self, compose):
        for source, excluded in (("id-a", dual.A), ("id-b", dual.B)):
            self.pair.select(source)
            sql = compose.call_args.args[0][-1]
            self.assertIn(f"unschedulable=(name='{excluded}')", sql)
            self.assertIn("AND false", sql)
        self.pair.select("id-a", drain=True)
        self.assertIn("draining=(name='boxlite-e2e' AND true)", compose.call_args.args[0][-1])
        compose.reset_mock()
        for source in ("unknown", "id-b"):
            with self.assertRaises(dual.local.Failure):
                self.pair.select(source, drain=True)
        compose.assert_not_called()

    @patch.object(dual.local, "compose", return_value="boxlite-e2e\n")
    def test_missing_destination_fails_before_restore(self, _):
        with self.assertRaises(dual.local.Failure):
            self.pair.select("id-a")

    def test_skipped_or_missing_cases_cannot_turn_the_job_green(self):
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / "results.xml"
            suite = ET.Element("testsuite")
            for name in dual.EXPECTED:
                ET.SubElement(suite, "testcase", name=name)
            ET.ElementTree(suite).write(path)
            dual.verify_report(path)
            for tag in ("skipped", "failure", "error", "missing"):
                case = suite[-1]
                if tag == "missing":
                    suite.remove(case)
                else:
                    ET.SubElement(case, tag)
                ET.ElementTree(suite).write(path)
                with self.assertRaises(dual.local.Failure):
                    dual.verify_report(path)
                if tag != "missing":
                    case.remove(case[0])
