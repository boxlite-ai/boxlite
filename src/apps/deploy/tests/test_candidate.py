import hashlib
import json
from pathlib import Path
import tempfile
import unittest

from ci.candidate import affected, compose
from release import candidate, images


class Artifacts(unittest.TestCase):
    def test_scoped_build(self):
        for name in ("src/shared/src/lib.rs", "src/deps/build.rs", "Cargo.toml", "Cargo.lock"):
            self.assertEqual(affected([name]), {"api", "runner", "autoscaler"})
        self.assertEqual(affected(["src/apps/api/src/lib.rs"]), {"api"})
        self.assertEqual(affected(["src/apps/crates/contracts/src/lib.rs"]), {"api", "runner", "autoscaler"})
        self.assertEqual(affected(["src/apps/deploy/envoy/config.json", "apps/runner/foo.go",
                                   "apps/infra/.mstage.config.json"]), set())
        self.assertEqual(affected(["src/boxlite/src/lib.rs"]), {"runner"})

    def test_two_payloads_checked_against_actual_program(self):
        with tempfile.TemporaryDirectory() as tmp:
            installed = Path(tmp) / "preinstalled"
            archive = Path(tmp) / "runner-next.tar.gz"
            installed.write_bytes(Path("/bin/sh").read_bytes())
            images.package(installed, archive)
            self.assertEqual(images.verify(archive, installed), "sha256:" + candidate.digest(installed))
            installed.write_bytes(b"changed")
            with self.assertRaises(ValueError):
                images.verify(archive, installed)

    def test_manifest_reuses_unchanged_runner_and_checks_raw_bytes(self):
        previous = json.loads((candidate.APPS / "autoscaler/tests/fixtures/release-candidate.json").read_bytes())
        ref = "example/image@sha256:" + "a" * 64
        previous["images"] = {"autoscaler": ref}
        spec = dict(upstream_images={k: ref for k in ("envoy", "otel-collector", "hyperdx")},
                    runner=previous["runner"], runtime="v2", compatibility={"minimum": "v1"})
        raw, checksum = compose("v2", "b"*40, spec, previous, {"api": ref}, None,
                                *candidate.snapshots(), "offline build test")
        current = candidate.parse(raw, "v2", checksum)
        self.assertEqual(current["runner"], previous["runner"])
        self.assertEqual(current["runner_next"], previous["runner_next"])
        self.assertEqual(current["images"]["autoscaler"], ref)
        for data, tag in [(raw + b" ", "v2"), (raw, "v1")]:
            with self.assertRaises(ValueError):
                candidate.parse(data, tag, checksum)
        duplicate = b'{"tag":"v2",' + raw[1:]
        with self.assertRaisesRegex(ValueError, "duplicate"):
            candidate.parse(duplicate, "v2", hashlib.sha256(duplicate).hexdigest())

    def test_no_deployment_from_automatic_ci(self):
        workflows = candidate.APPS.parents[1] / ".github/workflows"
        for file in ("cp-infra.yml", "cp-deploy.yml"):
            workflow = (workflows / file).read_text()
            self.assertIn("format('cp-core-{0}', inputs.environment)", workflow)
            self.assertIn("cancel-in-progress: false", workflow)
            self.assertIn("workflow_dispatch:", workflow)
            self.assertNotIn("  push:", workflow)
            self.assertNotIn("  pull_request:", workflow)
            self.assertIn("-m release.entry", workflow)
