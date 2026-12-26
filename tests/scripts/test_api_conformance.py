"""Exercise the same exit status and summary used in the Test workflow."""

import io
import os
import subprocess
import sys
import tempfile
import unittest
from contextlib import redirect_stdout
from pathlib import Path
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
from api_conformance import check

KNOWN = "CONFORMANCE remove.serve forced\n"
FIXED = "CONFORMANCE remove.serve pass\n"


class ConformanceGate(unittest.TestCase):
    def gate(self, output, code=0, *, strict=False, resolved=False):
        with tempfile.TemporaryDirectory() as directory:
            summary = Path(directory) / "summary.md"
            env = {"GITHUB_STEP_SUMMARY": str(summary), "CONFORMANCE_STRICT": str(int(strict))}
            child = subprocess.CompletedProcess(["make"], code, output)
            with (
                patch.dict(os.environ, env),
                patch.object(check, "REQUIRED", {"serve": "remove.serve"}),
                patch.object(check, "KNOWN", {} if resolved else {"remove.serve": "forced"}),
                patch.object(check.subprocess, "run", return_value=child) as run,
                redirect_stdout(io.StringIO()),
            ):
                status = check.main()
            self.assertEqual(run.call_args.args[0], ["make", "test:api-conformance:serve"])
            return status, summary.read_text()

    def test_only_the_recorded_mismatch_is_tolerated(self):
        status, report = self.gate(KNOWN)
        self.assertEqual(status, 0)
        self.assertIn("XFAIL", report)
        self.assertEqual(self.gate(KNOWN, strict=True)[0], 1)
        self.assertEqual(self.gate(KNOWN, code=2)[0], 1)
        for output in ("", KNOWN * 2, "CONFORMANCE remove.serve other\n",
                       KNOWN + "CONFORMANCE unrelated pass\n", KNOWN + "CONFORMANCE malformed\n"):
            with self.subTest(output=output):
                self.assertEqual(self.gate(output)[0], 1)

    def test_a_fix_retires_the_exception_but_keeps_the_regression_test(self):
        status, report = self.gate(FIXED)
        self.assertEqual(status, 1)
        self.assertIn("XPASS", report)
        self.assertEqual(self.gate(FIXED, resolved=True)[0], 0)
        self.assertEqual(self.gate(KNOWN, resolved=True)[0], 1)
        self.assertEqual(self.gate("", resolved=True)[0], 1)
