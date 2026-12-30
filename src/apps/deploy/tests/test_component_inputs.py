"""Partial CI artifacts retain the full admission gates and match the tested Linux bytes."""
import json
import os
from pathlib import Path
import shutil
import threading
from unittest import TestCase
from unittest.mock import patch
import zipfile

from ci import ci_reuse, manual_inputs as manual
from release import candidate, state
from test_manual_inputs import ManualFixture


class ComponentInputs(ManualFixture, TestCase):
    def setUp(self):
        super().setUp()
        for ident, part in enumerate([*manual.FILES["services"], "runtime"], 3):
            kind = "runtime" if part == "runtime" else "services"
            path = self.packages[ident] = self.root / ("part-" + part + ".zip")
            with zipfile.ZipFile(path, "w") as output:
                public = self.root / kind / "public"
                output.write(public / (kind + ".json"), kind + ".json")
                if kind == "services":
                    filename = manual.FILES[kind][part]
                    output.write(public / filename, filename)
            self.artifacts.append(dict(self.artifacts[0], id=ident, name=f"cp-input-{part}-{self.sha}-1",
                                       size_in_bytes=path.stat().st_size, digest="sha256:" + candidate.digest(path)))

    def test_service_downloads_one_elf_and_runtime_pins_concurrently(self):
        for part, filename in manual.FILES["services"].items():
            barrier = threading.Barrier(2, timeout=5)
            used = []

            def copy(item, dest):
                used.append(item)
                barrier.wait()
                shutil.copyfile(self.packages[item["id"]], dest)

            path = self.root / ("fetch-" + part)
            with self.subTest(component=part), patch.object(manual, "retrieve", side_effect=copy):
                manual.fetch(self.sha, path, component=part)
                self.assertCountEqual([item["name"] for item in used],
                                      [f"cp-input-{k}-{self.sha}-1" for k in (part, "runtime")])
                self.assertLess(sum(a["size_in_bytes"] for a in used),
                                sum(a["size_in_bytes"] for a in self.artifacts[:2]))
                self.assertEqual({p.name for p in (path / "services").iterdir()}, {filename, "services.json"})
                self.assertEqual([p.name for p in (path / "runtime").iterdir()], ["runtime.json"])
                pins = state.read(path / "pins.json")
                self.assertEqual(pins["programs"], {part: dict(commit=self.sha,
                                 sha256=candidate.digest(path / "services" / filename))})
                self.assertEqual(pins["native"], state.read(self.root / "runtime.json")["files"])

    def test_config_only_and_legacy_fetch(self):
        for name in sorted(candidate.COMPONENTS - manual.FILES["services"].keys()):
            path = self.root / ("fetch-" + name)
            manual.fetch(self.sha, path, component=name)
            self.assertFalse((path / "services").exists())
            self.assertEqual(state.read(path / "pins.json")["programs"], {})
        self.artifacts = self.artifacts[:2]
        manual.fetch(self.sha, self.output, component="api")
        self.assertEqual(set(state.read(self.output / "pins.json")["programs"]), set(manual.FILES["services"]))
        self.assertTrue((self.output / "runtime" / manual.FILES["runtime"]["kernel"]).is_file())

    def test_invalid_parts_and_failed_gates_never_downgrade(self):
        api = self.artifacts[2]
        for obj, change in [(api, dict(expired=True)), (api, dict(digest="sha256:" + "1"*64)),
                            (api, dict(name=api["name"][:-1] + "2")),
                            (api, dict(workflow_run=dict(id=99, head_sha=self.sha))),
                            (self.artifacts[1], dict(expired=True)), (self.jobs[1], dict(conclusion="skipped")),
                            (self.run_info, dict(conclusion="failure"))]:
            with self.subTest(change=change), patch.dict(obj, change), self.assertRaises(ValueError):
                manual.fetch(self.sha, self.output, component="api")
            self.assertFalse(self.output.exists())
        with patch.object(manual, "recheck", side_effect=ValueError), self.assertRaises(ValueError):
            manual.fetch(self.sha, self.output, component="api")
        self.assertFalse(self.output.exists())

    def test_ci_compares_runtime_inventory_with_checked_full_archive(self):
        with patch.object(manual, "hosted", return_value=self.sha), patch.dict(
                os.environ, GITHUB_RUN_ID="12", GITHUB_RUN_ATTEMPT="1"):
            ci_reuse.verify("runtime")
            ci_reuse.verify("services")
            item = self.artifacts[-1]
            path = self.packages[item["id"]]
            record = state.read(self.root / "runtime.json")
            record["files"]["shim"] = "b"*64
            with zipfile.ZipFile(path, "w") as output:
                output.writestr("runtime.json", json.dumps(record))
            item["digest"] = "sha256:" + candidate.digest(path)
            with self.assertRaisesRegex(ValueError, "archives differ"):
                ci_reuse.verify("runtime")

    def test_workflow_emits_all_compact_inputs(self):
        workflow = (Path(__file__).resolve().parents[4] / manual.WORKFLOW).read_text()
        for part in [*manual.FILES["services"], "runtime"]:
            block = workflow.split("name: cp-input-" + part + "-${{ github.sha }}-${{ github.run_attempt }}")[1]
            block = block.split("retention-days: 3")[0]
            if part == "runtime":
                self.assertIn("path: target/cp-manual-runtime/runtime.json", block)
            else:
                self.assertIn("target/cp-manual-services/" + manual.FILES["services"][part], block)
                self.assertIn("target/cp-manual-services/services.json", block)
