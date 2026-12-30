"""Exercise one-shot publisher, including the GCS object-written/lost-reply boundary."""
import json
import os
import shutil
import subprocess
from unittest import TestCase
from unittest.mock import patch
import uuid

from certificates import material
from ci import candidate as builder, manual_inputs
from cpctrl import workstation
from release import candidate, images, operator_candidate as job
import test_manual_publish
import test_native_image


class CandidateFlow(TestCase):
    def setUp(self):
        # Retain the manual publisher's file-backed GCS/GCE and registry adapters.
        # Real OpenSSL signs and validates the synthetic public trust roots.
        run = subprocess.run
        self.cloud = c = test_manual_publish.Manual()
        self.addCleanup(c.doCleanups)
        c.setUp()
        self.enterContext(patch.object(subprocess, "run", side_effect=lambda cmd, **kw:
                                       run(cmd, **kw) if cmd[0] == "openssl" else c.download(cmd, **kw)))
        root = c.root.resolve()
        offline = root / "offline"
        offline.mkdir(mode=0o700)
        material.generate(root, offline, os.urandom(24).hex().encode() + b"\n")
        c.spec["program_source"] = "package-v1"
        c.spec["native"]["profile"]["trust_pub_sha256"] = candidate.digest(root / "trust/trust.pub")
        os.environ.update(CP_RUNNER_TRUST_DIR=str(root / "trust"), CP_MANUAL_PROFILE_SHA256="c" * 64)
        os.environ.pop("CP_MANUAL_PROFILE", None)
        self.base = c.publish()
        c.writes.clear()
        self.enterContext(patch.object(images, "build", side_effect=AssertionError("unexpected disk build")))
        self.enterContext(patch.object(manual_inputs, "check_tool"))
        self.fetch = self.enterContext(patch.object(manual_inputs, "fetch", side_effect=self.inputs))
        self.enterContext(patch.object(job, "_fetch_source"))
        self.account = self.enterContext(patch.object(workstation, "account", return_value="one@example.org"))

    def inputs(self, sha, directory, *, private, component):
        c = self.cloud
        self.assertTrue(private)
        self.assertIn(component, candidate.COMPONENTS)
        directory.mkdir(mode=0o700)
        shutil.copytree(c.root / "trust", directory / "trust")
        services = directory / "services"
        services.mkdir()
        for component, name in builder.PROGRAMS.items():
            binary = services / name
            binary.write_bytes(test_native_image.executable((component + "-new").encode()))
            c.spec["programs"][component]["sha256"] = candidate.digest(binary)
        (directory / "spec.json").write_text(json.dumps(c.spec))
        return dict(status="VERIFIED", sha=sha, profile_verified=True, run_id=123, attempt=2)

    def prepare(self, component, location="us-east5"):
        c = self.cloud
        req = str(uuid.uuid4())
        path = c.root.resolve() / req
        path.mkdir(mode=0o700)
        c.version = job.version(req)
        before = dict(os.environ)
        check = job.prepare(path, component, c.args.sha, c.version,
                            self.base["tag"], self.base["sha256"], location)
        self.assertFalse(check["published"])
        self.assertEqual(check["scope"], component + "-only")
        self.assertEqual(self.fetch.call_args.kwargs["component"], component)
        self.assertEqual(os.environ, before)
        self.assertEqual(c.writes, [])
        return path

    def test_legacy_data_image_location_is_carried_through_recovery(self):
        original = self.cloud.image

        def legacy(name):
            asset = original(name)
            if name == "ultra-data":
                asset["storageLocations"] = ["us"]
            return asset

        with patch.object(self.cloud, "image", side_effect=legacy):
            with self.assertRaises(ValueError):
                self.prepare("api")
            path = self.prepare("api", "us")
            self.cloud.timeout = "release-candidate.json"
            self.assertEqual(job.publish(path)["status"], "UNKNOWN")
            self.assertEqual(job.recover(path)["status"], "VERIFIED")
            self.assertEqual(self.cloud.writes.count("docker"), 1)

    def test_all_components_only_push_their_own_delta_once(self):
        for component in sorted(candidate.COMPONENTS):
            with self.subTest(component=component):
                self.cloud.writes.clear()
                path = self.prepare(component)
                result = job.publish(path)
                self.assertEqual(result["status"], "VERIFIED")
                self.assertEqual(result["tag"], self.cloud.version)
                self.assertEqual(result["sha256"], candidate.digest(path / "receipt/release-candidate.json"))
                self.assertEqual(job.recover(path), result)
                self.assertEqual(job.publish(path), result)
                extra = {"api": ["docker"], "autoscaler": ["docker"], "runner": ["runner-next.tar.gz"]}
                self.assertEqual(self.cloud.writes, ["build-claim.json", *extra.get(component, []),
                                                     "release-candidate.json"])

    def test_single_service_reuses_unchanged_package_but_verification_redownloads(self):
        for component in ("api", "autoscaler"):
            with self.subTest(component=component):
                images.execute.reset_mock()
                self.cloud.writes.clear()
                path = self.prepare(component)
                result = job.publish(path)
                self.assertEqual(result["status"], "VERIFIED")

                def downloads():
                    return [c.args[-2] for c in images.execute.call_args_list
                            if c.args[:3] == ("gcloud", "storage", "cp") and "--if-generation-match=0" not in c.args]

                only, = downloads()
                self.assertTrue(only.endswith("runner-next.tar.gz#17"))
                self.assertEqual(job.recover(path), result)
                self.assertEqual(downloads(), [only, only.split("#")[0]])

    def test_corrupt_local_runner_package_is_replaced_before_submission(self):
        path = self.prepare("api")
        cached, = (path / "inputs/.runner-cache").iterdir()
        self.assertEqual(cached.stat().st_mode & 0o777, 0o600)
        expected = candidate.digest(cached)
        cached.write_bytes(b"corrupted")
        self.assertEqual(job.publish(path)["status"], "VERIFIED")
        self.assertEqual(candidate.digest(cached), expected)

    def test_overwritten_remote_generation_cannot_reuse_an_older_package(self):
        path = self.prepare("autoscaler")
        package, = [uri for uri in self.cloud.objects if uri.endswith("runner-next.tar.gz")]
        self.cloud.objects[package] += b"changed"
        with patch("release.package_cache.image_import._generation", return_value="18"):
            self.assertEqual(job.publish(path)["status"], "UNKNOWN")
        self.assertEqual(self.cloud.writes, [])

    def test_partial_claim_stays_unknown_and_final_upload_can_be_recovered(self):
        for failed, outcome in (("build-claim.json", "UNKNOWN"), ("runner-next.tar.gz", "UNKNOWN"),
                                ("release-candidate.json", "VERIFIED")):
            with self.subTest(failed=failed):
                self.cloud.writes.clear()
                path = self.prepare("runner")
                self.cloud.timeout = failed
                self.assertEqual(job.publish(path)["status"], "UNKNOWN")
                writes = self.cloud.writes.copy()
                self.assertEqual(writes[-1], failed)
                self.assertEqual(job.recover(path)["status"], outcome)
                self.assertEqual(job.publish(path)["status"], outcome)
                self.assertEqual(self.cloud.writes, writes)

    def test_drift_prevents_submission_and_wrong_cloud_bytes_block_recovery(self):
        path = self.prepare("envoy")
        self.account.return_value = "two@example.org"
        with self.assertRaisesRegex(ValueError, "scope changed"):
            job.publish(path)
        self.assertFalse((path / "submitted.json").exists())
        self.account.return_value = "one@example.org"
        spec = path / "inputs/spec.json"
        spec.write_bytes(spec.read_bytes() + b" ")
        self.assertEqual(job.publish(path)["status"], "UNKNOWN")
        self.assertFalse(self.cloud.writes)
        path = self.prepare("api")
        self.assertEqual(job.publish(path)["status"], "VERIFIED")
        name, = [uri for uri in self.cloud.objects if uri.endswith(self.cloud.version + "/release-candidate.json")]
        self.cloud.objects[name] += b" "
        self.assertEqual(job.recover(path)["status"], "UNKNOWN")
        self.assertEqual(self.cloud.writes.count("docker"), 1)

    def test_reject_unknown_source_before_fetching_private_material(self):
        with self.assertRaises(ValueError):
            job.version("not-a-uuid")
        for tag in ("invalid", self.base["tag"]):
            directory = self.cloud.root.resolve() / tag
            directory.mkdir(mode=0o700)
            with self.assertRaises(ValueError):
                job.prepare(directory, "api", self.cloud.args.sha, tag, self.base["tag"], self.base["sha256"], "us")
        self.fetch.assert_not_called()


class Source(TestCase):
    def test_fetches_only_branch_and_rejects_unreachable_commit(self):
        with patch.object(subprocess, "run", side_effect=[None, subprocess.CalledProcessError(1, "git")]) as git:
            with self.assertRaises(subprocess.CalledProcessError):
                job._fetch_source("a" * 40)
        self.assertEqual(git.call_count, 2)
        self.assertIn("fetch", git.call_args_list[0].args[0])
        self.assertIn("--is-ancestor", git.call_args_list[1].args[0])
