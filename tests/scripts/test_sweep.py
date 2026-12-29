"""The cloud sweep records its batch before an interrupted delete can hide it."""
import json
import os
from pathlib import Path
import sys
import tempfile
import unittest
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parents[2] / "apps/e2e"))
import sweep


class SweepTest(unittest.TestCase):
    def test_interrupted_batch_only_records_matching_boxes(self):
        boxes = [
            dict(box_id=name, name=name, created_at="2020-01-01T00:00:00Z")
            for name in ("perf-one", "other", "perf-two")
        ]
        with tempfile.TemporaryDirectory() as directory:
            ids = Path(directory) / "ids"
            with (
                patch.dict(os.environ, BOXLITE_SWEEP_IDS=str(ids)),
                patch.object(sweep, "_list_boxes", return_value=boxes),
                patch.object(sweep, "_delete", side_effect=InterruptedError),
                self.assertRaises(InterruptedError),
            ):
                sweep.sweep(1, True, "perf-")
            self.assertEqual(set(map(json.loads, ids.read_text().splitlines())), {"perf-one", "perf-two"})
