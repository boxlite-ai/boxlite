"""Exercise the native publisher up to its first provider write."""
import json
import os
from pathlib import Path
import tempfile
from types import SimpleNamespace
from unittest import TestCase
from unittest.mock import patch

from ci import candidate as builder
from release import candidate, images, native_image
from test_native_image import executable, sha


class NativeInputs:
    def setUp(self):
        self.root = Path(self.enterContext(tempfile.TemporaryDirectory()))
        (self.root / "Cargo.lock").write_bytes(b"pinned dependencies")
        self.base = self.root / "private-build-disk"
        self.base.write_bytes(b"clean base")
        self.api = self.root / "private-api-file"
        self.api.write_bytes(executable(b"api"))
        self.args = SimpleNamespace(tag="v2", sha="a" * 40, spec=self.root / "spec", previous=None,
                                    output=self.root / "candidate", evidence="local")
        self.enterContext(patch.object(builder, "APPS", self.root))
        self.enterContext(patch.object(candidate, "ULTRA_PROJECT", "example-ultra"))
        self.enterContext(patch.dict(os.environ, CP_BUILD_CHANNEL="ultra-native",
                                     CP_ULTRA_RELEASE_BUCKET="ultra-builds", CP_BASE_RAW=str(self.base),
                                     CP_NATIVE_RUNTIME_DIR=str(self.root)))
        os.environ.pop("CARGO_TARGET_DIR", None)
        budget = dict(items=5, bytes=4096, age_seconds=1)
        profile = dict(api_port=50052, listen_port=50051, audience="https://api.{environment}.internal/runner",
                       capabilities=["isolation"], queue=64, reserved_cpu_milli=100, reserved_mem_mib=64,
                       results=budget, events=budget)
        native = dict(profile=profile)
        for name, dest in native_image.INPUTS.items():
            path = self.root / Path(dest).name
            path.write_bytes(executable(name.encode()))
            native[name] = candidate.digest(path)
        self.release = self.root / "target/release"
        self.release.mkdir(parents=True)
        for component in ("autoscaler", "runner"):
            main = self.root / component / "src/main.rs"
            main.parent.mkdir(parents=True)
            main.touch()
            (self.release / builder.PROGRAMS[component]).write_bytes(executable(component.encode()))
        ref = "example/upstream@sha256:" + "b" * 64
        self.spec = dict(bucket="ultra-builds", image_project="example-ultra", runtime="v1",
                         base_raw_sha256=candidate.digest(self.base), native=native, template_version="v1",
                         registry="us-east5-docker.pkg.dev/example-ultra/ultra-images",
                         programs=dict(api=dict(commit=self.args.sha, file=str(self.api),
                                                sha256=candidate.digest(self.api))),
                         runner=dict(archive="sha256:" + "a"*64, manifest="sha256:" + "b"*64),
                         compatibility=dict(minimum="v1"),
                         upstream_images={k: ref for k in ("envoy", "otel-collector", "hyperdx")})


class NativePreflight(NativeInputs, TestCase):
    def setUp(self):
        super().setUp()
        self.changes = ""
        self.enterContext(patch.object(builder, "git", side_effect=self.git))
        self.execute = self.enterContext(patch.object(images, "execute"))
        self.oci = self.enterContext(patch.object(images, "oci", side_effect=self.oci_image))
        self.disk = self.enterContext(patch.object(images, "build", side_effect=self.runner))
        self.upload = self.enterContext(patch.object(images, "upload"))

    def git(self, command, *args):
        if command == "rev-parse":
            return self.args.sha
        if "--name-only" in args:
            return self.changes
        if command == "diff":
            self.assertEqual(args, ("--exit-code", "--quiet", self.args.sha))
        return ""

    def oci_image(self, path, component, registry, commit):
        self.assertEqual(path.read_bytes(), executable(component.encode()))
        return f"{registry}/{component}@sha256:" + "f"*64

    def runner(self, path, folder, spec, tag, commit):
        self.assertEqual(path.read_bytes(), executable(b"runner"))
        pins = native_image.fingerprints(spec, native_image.manifest(spec))
        return dict(pool="next", package_uri=f"gs://ultra-builds/releases/{tag}/runner-next.tar.gz",
                    package_sha256="c"*64, binary_digest="sha256:" + candidate.digest(path),
                    image_digest="sha256:" + "d"*64, template_version="v1",
                    system_image=dict(path="projects/example-ultra/global/images/ultra-sys", id="11"),
                    data_image=dict(path="projects/example-ultra/global/images/ultra-data", id="12"), **pins)

    def build(self):
        self.args.output = self.root / f"output-{len(list(self.root.glob('output-*')))}"
        self.args.spec.write_text(json.dumps(self.spec))
        builder.build(self.args)
        return json.loads((self.args.output / "release-candidate.json").read_bytes())

    def blocked(self, reason):
        with self.assertRaisesRegex(ValueError, reason) as exc:
            self.build()
        self.assertNotIn(str(self.root), str(exc.exception))
        self.assertNotIn("private-", str(exc.exception))
        for operation in (self.oci, self.disk, self.upload):
            operation.assert_not_called()

    def test_tag_claim_precedes_cloud_images_and_blocks_ambiguous_retries(self):
        self.args.tag = "ultra-v1.2.3"
        with patch.dict(os.environ, GITHUB_EVENT_NAME="workflow_dispatch"):
            self.blocked("dedicated native tag")
        with patch.dict(os.environ, GITHUB_EVENT_NAME="push", GITHUB_REF="refs/tags/" + self.args.tag):
            self.upload.side_effect = TimeoutError("outcome unknown")
            with self.assertRaises(TimeoutError):
                self.build()
            self.oci.assert_not_called()
            self.disk.assert_not_called()
            self.assertEqual(self.upload.call_args.args[1], "gs://ultra-builds/releases/ultra-v1.2.3/build-claim.json")
            self.upload.side_effect = None
            self.assertEqual(self.build()["tag"], self.args.tag)
            self.assertTrue(self.upload.call_args.args[1].endswith("/release-candidate.json"))

    def test_protected_tag_can_reuse_the_host_pinned_in_its_private_spec(self):
        self.spec["program_source"] = "package-v1"
        base = self.runner(self.release / "cp-runner", None, self.spec, "v1", self.args.sha)
        base["program_source"] = "package-v1"
        base["system_image"]["path"] = "projects/example-ultra/global/images/ultra-runner-next-pkg1-" + "a"*20
        configs, migrations = candidate.snapshots()
        refs = {key: "example/test@sha256:" + "a"*64 for key in candidate.CONFIG}
        raw, checksum = builder.compose("v1", self.args.sha, self.spec, {}, refs, base,
                                        configs, migrations, "verified")
        self.base.unlink()
        self.args.tag = "ultra-v1.2.4"
        self.spec["host_base"] = dict(tag="v1", sha256=checksum)
        with patch.dict(os.environ, GITHUB_EVENT_NAME="push", GITHUB_REF="refs/tags/" + self.args.tag), \
                patch.object(candidate, "download", return_value=(None, json.loads(raw))) as fetch:
            with patch.dict(self.spec, runtime="drift"):
                self.blocked("incompatible")
            new = self.build()
        self.assertEqual(fetch.call_args.args[:2], ("v1", checksum))
        self.assertEqual(new["runner_next"]["system_image"], base["system_image"])
        self.assertIn(self.args.tag, new["runner_next"]["package_uri"])
        self.disk.assert_not_called()

    def test_first_build_checks_disk_and_each_runtime_before_any_upload(self):
        for key, dest in native_image.INPUTS.items():
            with self.subTest(component=key):
                path = self.root / Path(dest).name
                original = path.read_bytes()
                path.write_bytes(original + b"corrupt")
                self.blocked("checksum")
                path.write_bytes(original[:20])
                self.blocked("ELF")
                path.write_bytes(original)
        self.base.write_bytes(b"modified")
        self.blocked("base")
        self.base.unlink()
        self.blocked("base")
        self.execute.assert_not_called()

    def test_application_elf_and_prebuilt_provenance(self):
        for program in (self.api, self.release / "cp-runner", self.release / "autoscaler-next"):
            with self.subTest(program=program.name):
                original = program.read_bytes()
                program.write_bytes(original[:20])
                self.blocked("ELF")
                program.write_bytes(original)
        with patch.dict(self.spec["programs"]["api"], commit="d"*40):
            self.blocked("provenance")
        self.api.write_bytes(executable(b"replacement"))
        self.blocked("provenance")
        self.api.unlink()
        self.blocked("missing")

    def test_invalid_metadata_and_checkout_drift_block_publication(self):
        with patch.dict(self.spec, data_image=dict(path="projects/example-ultra/global/images/ultra-data")):
            self.blocked("invalid")
        with patch.dict(self.spec["upstream_images"], envoy="example/envoy:latest"):
            self.blocked("invalid")
        self.execute.assert_not_called()
        with patch.object(builder, "git", side_effect=[self.args.sha, self.args.sha, "",
                                                      ValueError("checkout changed")]):
            self.blocked("changed")
        self.assertEqual(self.execute.call_count, 2)

    def test_unchanged_disk_reuse_and_changed_runtime_revalidation(self):
        previous = self.build()
        self.assertEqual(self.execute.call_count, 2)
        self.assertEqual(self.oci.call_count, 2)
        self.disk.assert_called_once()
        self.upload.assert_called_once()
        self.base.unlink()
        self.api.unlink()
        self.args.previous = previous["tag"]
        self.args.previous_sha256 = sha((self.args.output / "release-candidate.json").read_bytes())
        self.args.tag = "v3"
        self.args.sha = "b"*40
        self.changes = "src/apps/autoscaler/src/main.rs"
        with patch.object(candidate, "download", return_value=(None, previous)):
            for op in (self.oci, self.disk, self.upload):
                op.reset_mock()
            updated = self.build()
            self.assertEqual(updated["runner_next"], previous["runner_next"])
            self.disk.assert_not_called()
            self.oci.assert_called_once()
            self.upload.assert_called_once()
            self.oci.reset_mock()
            self.upload.reset_mock()
            self.spec["runtime"] = "v2"
            self.blocked("base")
