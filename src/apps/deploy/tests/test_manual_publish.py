"""Run the manual native CLI with file-backed guest, registry and bucket substitutes."""
from contextlib import redirect_stdout
import io
import json
import os
from pathlib import Path
import subprocess
from types import SimpleNamespace
from unittest import TestCase
from unittest.mock import Mock, patch

from ci import candidate as builder, ops_bundle
from cpctrl import cli, publisher
from release import candidate, images, native_image, runner_clients
import test_native_image
from test_native_preflight import NativeInputs


class Manual(NativeInputs, TestCase):
    def setUp(self):
        super().setUp()
        self.enterContext(patch.dict(os.environ, CP_OPS_COMMIT=self.args.sha, CP_OPS_ISOLATED="1",
                                     CP_OPS_SHA256="e"*64, CP_ULTRA_REGISTRY=self.spec["registry"]))
        for key in ("GITHUB_ACTIONS", "CP_MANAGEMENT_SHA256"):
            os.environ.pop(key, None)
        self.enterContext(patch.object(publisher, "builder_ready"))
        self.enterContext(patch.object(images, "execute", side_effect=self.execute))
        self.enterContext(patch.object(runner_clients, "access_token", return_value="fixture"))
        self.enterContext(patch.object(runner_clients, "request", side_effect=self.gce))
        self.enterContext(patch.object(builder, "git", side_effect=AssertionError("manual path used Git")))
        self.disk, self.modes, self.objects, self.writes = test_native_image.base_files(), {}, {}, []
        self.corrupt = self.timeout = None
        self.owner = "123"
        self.spec["data_image"] = dict(path="projects/example-ultra/global/images/ultra-data", id="12")
        self.version = "manual-v1.2.3"
        self.args_cli = ["--env", "ultra", "--output", "json", "release"]
        self.inputs = ["publish", "--version", self.version, "--spec", str(self.args.spec)]
        for name, path in dict(api=self.api, runner=self.release / "cp-runner",
                               autoscaler=self.release / "autoscaler-next").items():
            self.spec["programs"][name] = dict(commit=self.args.sha, sha256=candidate.digest(path))
            self.inputs.extend(["--" + name, str(path)])
        self.inventory = self.root / "runtime.json"
        files = {name: self.spec["native"][name] for name in native_image.INPUTS}
        self.inventory.write_text(json.dumps(dict(commit=self.args.sha, files=files)))
        self.enterContext(patch.object(subprocess, "run", side_effect=self.download))

    def image(self, name):
        system = name.startswith("ultra-runner-next-")
        return dict(id="11" if system else "12", name=name, status="READY",
                    selfLink=f"https://compute.googleapis.com/compute/v1/projects/example-ultra/global/images/{name}",
                    storageLocations=["us-east5"],
                    guestOsFeatures=[dict(type="UEFI_COMPATIBLE"), dict(type="GVNIC")] if system else [])

    def gce(self, url, token, method="GET", **params):
        if method == "POST":
            body = params["body"]
            image = self.image(body["name"])
            self.assertEqual(body["storageLocations"], image["storageLocations"])
            self.assertCountEqual(body.get("guestOsFeatures", []), image["guestOsFeatures"])
            self.writes.append("image")
            return dict(status="DONE", name="operation-1", targetLink=image["selfLink"], targetId=image["id"],
                        operationType="insert", clientOperationId=params["requestId"])
        return self.image(url.split("/")[-1])

    def download(self, cmd, **kwargs):
        self.assertEqual(cmd[:3], ["gcloud", "storage", "cp"])
        Path(cmd[4]).write_bytes(self.objects[cmd[3]])

    def execute(self, *args, **kwargs):
        if args[0] == "guestfish":
            return test_native_image.NativeImage.guestfish(self, *args, **kwargs)
        if args[0] == "tar":
            Path(args[2]).write_bytes(b"compressed disk")
            return
        if args[0] == "docker":
            self.assertIn("--push", args)
            self.assertTrue(args[args.index("-t") + 1].endswith(":" + self.version))
            self.writes.append("docker")
            meta = Path(args[args.index("--metadata-file") + 1])
            meta.write_text(json.dumps({"containerimage.digest": "sha256:" + "b"*64}))
            return
        self.assertEqual(args[0], "gcloud")
        if args[1:3] == ("storage", "cp"):
            if "--if-generation-match=0" in args:
                path, uri = args[-2:]
                if uri in self.objects:
                    raise RuntimeError("already exists")
                self.writes.append(path.name)
                self.objects[uri] = path.read_bytes()
                if path.name == self.timeout:
                    raise TimeoutError("lost response")
            else:
                Path(args[-1]).write_bytes(self.objects[args[-2].split("#")[0]])
            return
        if args[1:4] == ("storage", "objects", "describe"):
            return SimpleNamespace(stdout="17")
        if args[1:4] == ("compute", "images", "describe"):
            self.assertEqual(args[-1], "--format=json")
            return SimpleNamespace(stdout=json.dumps(self.image(args[4])))
        if args[1:3] == ("projects", "describe"):
            return SimpleNamespace(stdout="123")
        if args[1:4] == ("storage", "buckets", "describe"):
            return SimpleNamespace(stdout=self.owner)
        if args[1:4] == ("artifacts", "repositories", "describe"):
            return SimpleNamespace(stdout="DOCKER")
        self.assertEqual(args[1:5], ("artifacts", "docker", "images", "describe"))
        return SimpleNamespace(stdout="sha256:" + "b"*64)

    def invoke(self, arguments, expected=0):
        self.args.spec.write_text(json.dumps(self.spec))
        with redirect_stdout(io.StringIO()) as output:
            code = cli.main(self.args_cli + arguments)
        text = output.getvalue()
        self.assertEqual(code, expected, text)
        for private in (str(self.root), "example-ultra", "ultra-builds", "private-api-file"):
            self.assertNotIn(private, text)
        return json.loads(text)

    def publish(self, expected=0, folder="receipt"):
        return self.invoke(self.inputs + ["--output-dir", str(self.root / folder)], expected)

    def api_only(self):
        base = self.publish()
        self.version = "manual-v1.2.4"
        self.writes.clear()
        self.spec["programs"] = {"api": self.spec["programs"]["api"]}
        os.environ.pop("CP_BASE_RAW")
        os.environ.pop("CP_NATIVE_RUNTIME_DIR")
        return ["publish-api", "--version", self.version, "--base-version", base["tag"],
                "--base-sha256", base["sha256"], "--spec", str(self.args.spec),
                "--api", str(self.api), "--output-dir", str(self.root / "api-only")]

    def component_args(self, component, base, *, folder="component"):
        args = ["publish-" + component, "--version", self.version, "--base-version", base["tag"],
                "--base-sha256", base["sha256"], "--spec", str(self.args.spec),
                "--output-dir", str(self.root / folder)]
        if component in builder.PROGRAMS:
            args += ["--" + component, str(self.release / builder.PROGRAMS[component])]
        return args

    def assert_upgrade_only(self, manifest, receipt, component):
        from release import dispatch
        reason = "API-only candidate" if component == "api" else "component candidate"
        for name, action in ((component, "deploy"), ("runner", "bind")):
            req = dict(component=name, action=action, environment="ultra", tag=self.version,
                       sha256=receipt["sha256"], options={"bootstrap": True} if action == "deploy" else {})
            client = Mock()
            with (self.subTest(component=component, action=action),
                  patch.object(candidate, "download", return_value=(None, manifest)) as download,
                  patch.object(dispatch.infra, "outputs", side_effect=AssertionError),
                  patch.object(dispatch, "runner", side_effect=AssertionError)):
                with self.assertRaisesRegex(ValueError, reason):
                    dispatch.perform(req, self.root, client)
                download.assert_called_once()
                self.assertFalse(client.mock_calls)

    def test_package_host_is_built_once_across_two_runner_versions_and_scaler(self):
        self.spec["program_source"] = "package-v1"
        stable = self.publish()
        self.assertNotIn("/opt/boxlite/bin/runner-next", self.disk)
        old = json.loads((self.root / "receipt/release-candidate.json").read_bytes())
        self.assertEqual(old["runner_next"]["program_source"], "package-v1")
        self.assertIn("ultra-runner-next-pkg1-", old["runner_next"]["system_image"]["path"])
        for name in ("CP_BASE_RAW", "CP_NATIVE_RUNTIME_DIR"):
            os.environ.pop(name)
        with patch.object(images, "build", side_effect=AssertionError("unexpected disk build")):
            for number, component in enumerate(("runner", "runner", "autoscaler"), 4):
                self.writes.clear()
                self.version = f"manual-v1.2.{number}"
                binary = self.release / builder.PROGRAMS[component]
                binary.write_bytes(test_native_image.executable(self.version.encode()))
                self.spec["programs"][component]["sha256"] = candidate.digest(binary)
                args = self.component_args(component, stable, folder=str(number))
                self.assertFalse(self.invoke([*args, "--preflight"])["published"])
                self.assertFalse(self.writes)
                published = self.invoke(args)
                self.assertTrue(published["published"])
                output = json.loads((self.root / str(number) / "release-candidate.json").read_bytes())
                self.assertEqual(self.writes, ["build-claim.json", "runner-next.tar.gz" if component == "runner"
                                               else "docker", "release-candidate.json"])
                candidate.check_component_base(output, old)
                self.assert_upgrade_only(output, published, component)
                for key in ("system_image", "data_image", "image_digest", "native_sha256", "build_sha256"):
                    self.assertEqual(output["runner_next"][key], old["runner_next"][key])
                if component == "runner":
                    self.assertEqual(output["runner_next"]["binary_digest"], "sha256:" + candidate.digest(binary))
                    self.assertEqual(output["images"], old["images"])
                else:
                    self.assertEqual(output["runner_next"], old["runner_next"])
                stable, old = published, output

    def test_full_publication_can_pin_the_host_without_a_disk_or_fallback(self):
        self.spec["program_source"] = "package-v1"
        stable = self.publish()
        old = json.loads((self.root / "receipt/release-candidate.json").read_bytes())
        self.version = "manual-v1.2.4"
        self.writes.clear()
        os.environ.pop("CP_BASE_RAW")
        args = list(self.inputs)
        args[args.index("--version") + 1] = self.version
        args += ["--base-version", stable["tag"], "--base-sha256", stable["sha256"]]
        with patch.object(images, "build", side_effect=AssertionError("unexpected disk build")):
            self.invoke([*args[:-2], "--preflight"], 3)
            with patch.dict(self.spec, runtime="v2"):
                self.invoke([*args, "--preflight"], 3)
            self.assertFalse(self.invoke([*args, "--preflight"])["published"])
            self.assertFalse(self.writes)
            self.assertTrue(self.invoke([*args, "--output-dir", str(self.root / "next")])["published"])
        after = json.loads((self.root / "next/release-candidate.json").read_bytes())
        self.assertEqual(after["evidence"]["host_base"], dict(tag=stable["tag"], sha256=stable["sha256"]))
        for key in ("system_image", "data_image", "native_sha256", "build_sha256"):
            self.assertEqual(old["runner_next"][key], after["runner_next"][key])
        self.assertEqual(self.writes, ["build-claim.json", "docker", "docker", "runner-next.tar.gz",
                                       "release-candidate.json"])

    def test_api_preserves_pins_from_an_older_host_and_unrelated_ci_outputs(self):
        args = self.api_only()
        old = json.loads((self.root / "receipt/release-candidate.json").read_bytes())
        configs, migrations = candidate.snapshots()
        self.spec["upstream_images"]["envoy"] = "example/different@sha256:" + "d"*64
        for key in ("runner", "autoscaler"):
            self.spec["programs"][key] = dict(commit=self.args.sha, sha256="a"*64)
        self.spec["native"]["shim"] = "e"*64
        newer = dict(configs, envoy="b"*64), dict(migrations, **{"9999_later.sql": "f"*64})
        with patch.object(candidate, "snapshots", return_value=newer), patch.object(
                images, "build", side_effect=AssertionError("unexpected disk build")):
            self.assertTrue(self.invoke(args)["published"])
        after = json.loads((self.root / "api-only/release-candidate.json").read_bytes())
        candidate.check_api_base(after, old)
        self.assertEqual(after["migrations"], migrations)
        self.assertEqual(after["configs"], configs)
        self.assertEqual(after["images"]["envoy"], old["images"]["envoy"])
        self.assertEqual(after["runner_next"], old["runner_next"])

    def test_package_host_drift_and_original_embedded_image_fail_before_claim(self):
        stable = self.publish()
        self.writes.clear()
        self.version = "manual-v1.2.4"
        binary = self.release / "cp-runner"
        binary.write_bytes(test_native_image.executable(b"replacement"))
        self.spec["programs"]["runner"]["sha256"] = candidate.digest(binary)
        args = self.component_args("runner", stable)
        self.invoke(args, 3)
        for change in ({"program_source": "package-v1"}, {"program_source": "invalid"}):
            with patch.dict(self.spec, change):
                self.invoke(args, 3)
        self.assertFalse(self.writes)

    def test_upstream_components_and_migration_never_build_or_publish_another_image(self):
        from release import dispatch
        stable = self.publish()
        original = json.loads((self.root / "receipt/release-candidate.json").read_bytes())
        for number, component in enumerate(("envoy", "otel-collector", "hyperdx", "migrate"), 4):
            self.writes.clear()
            self.version = f"manual-v1.2.{number}"
            args = self.component_args(component, stable, folder=str(number))
            refs = self.spec["upstream_images"]
            current = {} if component == "migrate" else {component: "example/new@sha256:" + "c"*64}
            with patch.dict(refs, current), patch.object(images, "build", side_effect=AssertionError):
                published = self.invoke(args)
                self.assertTrue(published["published"])
            self.assertEqual(self.writes, ["build-claim.json", "release-candidate.json"])
            output = json.loads((self.root / str(number) / "release-candidate.json").read_bytes())
            self.assertEqual(output["images"], dict(original["images"], **current))
            self.assert_upgrade_only(output, published, component)
            req = dict(component=component, action="deploy", options={}, environment="ultra")
            pool = dict(stable_candidate_tag=stable["tag"], stable_manifest_sha256=stable["sha256"])
            client = SimpleNamespace(scaler=lambda _: pool)
            with patch.object(candidate, "download", return_value=(None, original)):
                dispatch.check_component(req, output, self.root, client)
                for change in ({"component": "runner"}, {"options": {"bootstrap": True}}):
                    with self.assertRaises(ValueError):
                        dispatch.check_component(dict(req, **change), output, self.root, client)
                with patch.dict(pool, stable_candidate_tag="v0"), self.assertRaises(ValueError):
                    dispatch.check_component(req, output, self.root, client)
            output["runner_next"]["system_image"]["id"] = "17"
            with self.assertRaises(ValueError):
                candidate.check_component_base(output, original)

    def test_api_only_keeps_the_runner_package_and_needs_no_disk_inputs(self):
        args = self.api_only()
        with patch.object(images, "build", side_effect=AssertionError("unexpected disk build")):
            self.assertFalse(self.invoke([*args, "--preflight"])["published"])
            self.assertFalse(self.writes)
            result = self.invoke(args)
        self.assertEqual(self.writes, ["build-claim.json", "docker", "release-candidate.json"])
        new = json.loads((self.root / "api-only/release-candidate.json").read_bytes())
        old = json.loads((self.root / "receipt/release-candidate.json").read_bytes())
        self.assertEqual(old["runner_next"], new["runner_next"])
        self.assert_upgrade_only(new, result, "api")
        self.assertEqual(old["images"]["autoscaler"], new["images"]["autoscaler"])
        self.assertTrue(self.invoke(["verify", "--version", self.version, "--sha256", result["sha256"]])["published"])
        new["runner_next"]["system_image"]["id"] = "23"
        with self.assertRaises(ValueError):
            candidate.check_api_base(new, old)

    def test_api_only_blocks_drift_before_claim(self):
        args = self.api_only()
        for key, value in [("template_version", "new"), ("runtime", "v2"),
                           ("compatibility", {"minimum": "v3"}), ("base_raw_sha256", "a"*64)]:
            with patch.dict(self.spec, {key: value}):
                self.invoke(args, 3)
        self.invoke([*args, "--base-data-location", "us"], 3)
        self.invoke([*args, "--base-sha256", "f"*64], 3)
        with patch.object(candidate, "snapshots", return_value=({}, {})):
            self.invoke(args, 3)
        self.assertFalse(self.writes)
        self.assertFalse((self.root / "api-only").exists())

    def test_publish_then_managed_download_and_duplicate_rejection(self):
        result = self.publish()
        self.assertTrue(result["published"])
        self.assertEqual(self.writes[:3], ["build-claim.json", "docker", "docker"])
        self.assertEqual(self.writes[-1], "release-candidate.json")
        raw = (self.root / "receipt/release-candidate.json").read_bytes()
        manifest = candidate.parse(raw, self.version, result["sha256"])
        with patch.dict(os.environ, CP_RELEASE_BUCKET="ultra-builds"):
            candidate.validate_managed(manifest, "ultra-builds")
        self.assertEqual(manifest["runner_next"]["binary_digest"], "sha256:" + self.spec["programs"]["runner"]["sha256"])
        before = list(self.writes)
        self.assertEqual(self.publish(5, "duplicate")["status"], "UNKNOWN")
        self.assertEqual(before, self.writes)

    def test_losses_after_claim_or_final_write_never_retry(self):
        self.timeout = "release-candidate.json"
        self.assertEqual(self.publish(5)["status"], "UNKNOWN")
        checksum = (self.root / "receipt/release-candidate.sha256").read_text().strip()
        verify = ["verify", "--version", self.version, "--sha256", checksum]
        before = list(self.writes)
        self.assertTrue(self.invoke(verify)["published"])
        uri = next(k for k in self.objects if k.endswith("runner-next.tar.gz"))
        self.objects[uri] += b"corrupt"
        self.invoke(verify, 3)
        self.assertEqual(before, self.writes)

    def test_claim_timeout_blocks_all_other_writes(self):
        self.timeout = "build-claim.json"
        self.publish(5)
        self.assertEqual(self.writes, ["build-claim.json"])

    def test_legacy_location_is_explicit_and_never_applies_to_the_system_disk(self):
        image = self.image

        def legacy(name):
            info = image(name)
            if name == "ultra-data":
                info["storageLocations"] = ["us"]
            return info

        with patch.object(self, "image", side_effect=legacy):
            args = [*self.inputs, "--base-data-location", "us"]
            self.invoke([*self.inputs, "--preflight"], 3)
            self.invoke([*args, "--preflight"])
            with patch.dict(self.spec["data_image"], id="99"):
                self.invoke([*args, "--preflight"], 3)
            with patch.dict(self.spec, data_image=None):
                self.invoke([*args, "--preflight"], 3)
            self.assertFalse(self.writes)
            result = self.invoke([*args, "--output-dir", str(self.root / "legacy")])
            self.assertTrue(result["published"])
            verify = ["verify", "--version", self.version, "--sha256", result["sha256"]]
            self.invoke(verify, 3)
            self.assertTrue(self.invoke([*verify, "--base-data-location", "us"])["published"])

    def test_management_job_import_uses_only_the_verified_cloud_generation(self):
        folder = self.root / "assembled"
        result = self.invoke(["pack", *self.inputs[1:], "--output-dir", str(folder)])
        receipt = (folder / "pack.json").read_bytes()
        args = self.inputs + ["--pack-job", "job", "--management-generation", "generation",
                              "--pack-sha256", result["sha256"]]
        with patch("release.direct_pack.ManagementJob") as job:
            job.return_value.receipt.return_value = receipt
            self.invoke([*args, "--preflight"])
            os.environ.pop("CP_BASE_RAW")
            self.invoke([*self.inputs, "--check-only"], 3)
            self.invoke([*args, "--preflight"])
            with patch.dict(self.spec, base_raw_sha256="f"*64):
                self.invoke([*args, "--preflight"], 3)
            job.return_value.transfer.assert_not_called()
            self.assertFalse(self.writes)
            job.return_value.receipt.return_value = receipt + b" "
            self.invoke([*args, "--preflight"], 3)
            self.assertFalse(self.writes)
            job.return_value.receipt.return_value = receipt
            job.return_value.transfer.return_value = "17"
            self.assertTrue(self.invoke([*args, "--output-dir", str(self.root / "direct")])["published"])
            job.return_value.transfer.assert_called_once()
            uri, metadata, digest = job.return_value.transfer.call_args.args
            self.assertEqual(metadata, receipt)
            self.assertEqual(digest, candidate.digest(folder / "system.tar.gz"))
            self.assertNotIn(uri, self.objects)
            self.assertEqual(self.writes.count("runner-next.tar.gz"), 1)

    def test_offline_management_pack_then_workstation_publish(self):
        for reuse in (True, False):
            if not reuse:
                del self.spec["data_image"]
            self.objects.clear()
            self.writes.clear()
            folder = self.root / f"pack-{reuse}"
            with patch.dict(os.environ, CP_MANAGEMENT_SHA256="d"*64), patch.object(
                    images, "prepare_data_disk", side_effect=lambda path: path.write_bytes(b"data")):
                result = self.invoke(["pack", *self.inputs[1:], "--output-dir", str(folder)])
                self.assertFalse(result["published"])
                self.invoke(self.inputs + ["--check-only"], 3)
            self.assertFalse(self.writes)
            self.assertEqual(result["sha256"], candidate.digest(folder / "pack.json"))
            expected = {"system.tar.gz", "pack.json"}
            if not reuse:
                expected.add("data.tar.gz")
            self.assertEqual({p.name for p in folder.iterdir()}, expected)
            args = [*self.inputs, "--packed-dir", str(folder)]
            self.invoke(args + ["--check-only"], 3)
            self.invoke(args + ["--pack-sha256", "0"*64, "--check-only"], 3)
            args += ["--pack-sha256", result["sha256"]]
            extra = ["--output-dir", str(self.root / f"published-{reuse}")]
            self.invoke([*args, "--version", "manual-v1.2.4", *extra], 3)
            disk = folder / "system.tar.gz"
            original = disk.read_bytes()
            disk.write_bytes(original + b"changed")
            self.invoke(args + extra, 3)
            self.assertFalse(self.writes)
            disk.write_bytes(original)
            self.assertFalse(self.invoke(args + ["--check-only"])["published"])
            with patch.object(images, "build", side_effect=AssertionError("unexpected workstation build")):
                self.assertTrue(self.invoke(args + extra)["published"])
            self.assertEqual(self.writes[0], "build-claim.json")
            self.assertEqual(self.writes.count("image"), 1 if reuse else 2)

    def test_readback_rejects_another_disk_or_container_without_resubmitting(self):
        result = self.publish()
        before = list(self.writes)
        verify = ["verify", "--version", self.version, "--sha256", result["sha256"]]
        actual = publisher.cloud_value

        def substitute(*args, field):
            return "sha256:" + "c"*64 if field == "image_summary.digest" else actual(*args, field=field)

        with patch.object(publisher, "cloud_value", side_effect=substitute):
            self.invoke(verify, 3)
        describe = self.image
        for field, value in (("id", "19"), ("status", "PENDING"), ("guestOsFeatures", [])):
            with self.subTest(field=field), patch.object(
                    self, "image", side_effect=lambda name: {**describe(name), field: value}):
                self.invoke(verify, 3)
        self.assertEqual(self.writes, before)

    def test_offline_checks_and_rejection_before_first_write(self):
        args = self.inputs + ["--check-only"]
        self.assertFalse(self.invoke(args)["published"])
        images.execute.assert_not_called()
        self.assertFalse(self.invoke(self.inputs + ["--preflight"])["published"])
        self.assertFalse(self.writes)
        with patch.dict(os.environ, CP_OPS_COMMIT="d"*40):
            self.invoke(args, 3)
        for channel in ("mock-1", "ultra-v1.2.3", "manual-v1.2.3/path"):
            self.invoke(["publish", "--version", channel] + args[3:], 3)
        with patch.dict(self.spec["programs"]["runner"], sha256="c"*64):
            self.invoke(args, 3)
        with patch.dict(self.spec["programs"]["api"], commit="c"*40):
            self.invoke(args, 3)
        with patch.dict(self.spec, registry="us-east5-docker.pkg.dev/example-ultra/ultra-other"):
            self.invoke(args, 3)
        self.owner = "456"
        self.publish(3)
        self.inventory.write_text("{}")
        self.invoke(args, 3)
        self.assertFalse(self.writes)


class Packaged(NativeInputs, TestCase):
    def test_actual_isolated_launcher_offline_no_git_tag_or_cloud(self):
        files, manifest = ops_bundle.snapshot(Path(__file__).resolve().parents[4])
        root = self.root / "checkout"
        for name, data in files.items():
            path = root / name
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_bytes(data)
        stub = root / "git"
        stub.write_text(f'#!/bin/sh\ntest "$*" = "rev-parse HEAD" || exit 1\necho {manifest["commit"]}\n')
        stub.chmod(0o755)
        pin = ops_bundle.build(root / ops_bundle.OUTPUT, files).split()[0]
        env = dict(PATH=f"{root}:{os.environ['PATH']}", CP_OPS_SHA256=pin, CP_ULTRA_PROJECT="example-ultra",
                   CP_ULTRA_RELEASE_BUCKET=self.spec["bucket"], CP_ULTRA_REGISTRY=self.spec["registry"],
                   CP_BASE_RAW=str(self.base), CP_NATIVE_RUNTIME_DIR=str(self.root))
        command = [root / ops_bundle.OUTPUT / "cpctrl", "--env", "ultra", "--output", "json",
                   "release", "publish", "--version", "manual-v1.0.0", "--spec", self.args.spec, "--check-only"]
        for name, path in dict(api=self.api, runner=self.release / "cp-runner",
                               autoscaler=self.release / "autoscaler-next").items():
            self.spec["programs"][name] = dict(commit=manifest["commit"], sha256=candidate.digest(path))
            command.extend(["--" + name, path])
        self.args.spec.write_text(json.dumps(self.spec))
        checksums = {name: self.spec["native"][name] for name in native_image.INPUTS}
        (self.root / "runtime.json").write_text(json.dumps(dict(commit=manifest["commit"], files=checksums)))
        result = subprocess.run(command, env=env, cwd=root, text=True, capture_output=True)
        self.assertEqual(result.returncode, 0, result.stderr + result.stdout)
        self.assertFalse(json.loads(result.stdout)["published"])
        self.api.write_bytes(b"modified")
        result = subprocess.run(command, env=env, cwd=root, text=True, capture_output=True)
        self.assertEqual(result.returncode, 3)

    def test_ops_archive_contains_publisher_dependencies(self):
        files, _ = ops_bundle.snapshot(Path(__file__).resolve().parents[4])
        for name in ("ci/candidate.py", "deploy/cpctrl/publisher.py", "Cargo.lock",
                     "deploy/runner-image/Dockerfile", "runner/src/next/store/schema.sql"):
            self.assertIn("src/apps/" + name, files)
