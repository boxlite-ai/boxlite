"""Incremental builds still require a complete verified Linux payload per push."""
import json
import os
from pathlib import Path
import subprocess
from tempfile import TemporaryDirectory
from unittest import TestCase
from unittest.mock import patch
import zipfile

from ci import ci_reuse as ci, manual_inputs as manual, ultra_tag
from release import candidate, state
from test_manual_inputs import ManualFixture
from test_native_image import executable, sha


class SourceSelection(TestCase):
    def setUp(self):
        self.repo = Path(self.enterContext(TemporaryDirectory()))
        env = {k: v for k, v in os.environ.items() if not k.startswith("GIT_")}
        env.update(GIT_CONFIG_GLOBAL=os.devnull, GIT_CONFIG_NOSYSTEM="1",
                   GIT_AUTHOR_NAME="Test", GIT_COMMITTER_NAME="Test",
                   GIT_AUTHOR_EMAIL="noreply@github.com", GIT_COMMITTER_EMAIL="noreply@github.com")
        self.enterContext(patch.dict(os.environ, env, clear=True))
        self.git("init", "-q", "-b", ultra_tag.BRANCH)
        os.environ.update(GIT_DIR=str(self.repo / ".git"), GIT_WORK_TREE=str(self.repo))
        self.tool = self.change("src/apps/deploy/cpctrl/cli.py")
        os.environ.update(CP_OPS_ISOLATED="1", CP_OPS_COMMIT=self.tool)

    def git(self, *args):
        return subprocess.check_output(["git", *args], cwd=self.repo, text=True).strip()

    def change(self, name, data="test"):
        path = self.repo / name
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(data)
        self.git("add", "--", name)
        self.git("commit", "-qm", "fixture")
        return self.git("rev-parse", "HEAD")

    def test_per_program_shared_native_and_unknown_build_inputs(self):
        before = ci.fingerprints(self.tool)
        for path, expected in [
            ("src/apps/api/src/store/sql.lua", {"api"}),
            ("src/apps/runner/src/main.rs", {"runner"}),
            ("src/apps/autoscaler/src/solver/glop.py", {"autoscaler", "management"}),
            ("src/apps/autoscaler/src/bin/cp-scaler.rs", {"management"}),
            ("src/apps/autoscaler/src/main.rs", {"autoscaler"}),
            ("src/apps/crates/contracts/src/lib.rs", ci.APPS),
            ("src/apps/api/Cargo.toml", ci.APPS),
            ("src/apps/runner/build.rs", {"runner"}),
            ("src/apps/Cargo.lock", ci.APPS),
            ("src/shared/proto/guest.proto", {"runtime", "runner"}),
            ("src/hypervisor/src/lib.rs", {"runtime", "runner"}),
            ("src/apps/deploy/cpctrl/main.py", set()),
            ("src/apps/infra/requirements.txt", set()),
            ("make/cp-ops.mk", ci.ALL),
            ("scripts/build/kernel.sh", ci.ALL),
            (".github/actions/setup-go/action.yml", ci.ALL),
            ("rust-toolchain.toml", ci.ALL),
            ("Cargo.lock", ci.ALL),
            ("unknown-build-config", ci.ALL),
            (manual.WORKFLOW, ci.ALL),
        ]:
            with self.subTest(path=path):
                after = ci.fingerprints(self.change(path))
                self.assertEqual({k for k in ci.ALL if before[k] != after[k]}, expected)
                before = after

    def test_verified_tool_cannot_cross_changed_inputs_or_uncommitted_sources(self):
        target = self.change("src/apps/api/src/main.rs")
        new_tool = self.change("src/apps/deploy/cpctrl/cli.py", "different")
        other = self.change("src/apps/infra/project/Pulumi.yaml")
        self.git("checkout", "-q", "--detach", self.tool)
        manual.check_tool(target)
        for wrong in ("HEAD", target[:12], "0"*40, "f"*40, new_tool, other):
            with self.subTest(commit=wrong), self.assertRaises(ValueError):
                manual.check_tool(wrong)
        with patch.dict(os.environ, CP_OPS_COMMIT=new_tool), self.assertRaises(ValueError):
            manual.check_tool(target)
        with patch.dict(os.environ, CP_OPS_ISOLATED="0"), self.assertRaises(ValueError):
            manual.check_tool(target)
        (self.repo / "src/apps/deploy/cpctrl/extra.py").touch()
        with self.assertRaises(ValueError):
            manual.check_tool(target)

    def test_make_preserves_startup_and_packaging_on_reuse(self):
        def plan(target, keys):
            return subprocess.check_output(["make", "-n", target, "CP_REUSED=" + keys], text=True)
        build = plan("cp-native-linux-test", "runner autoscaler")
        self.assertIn("--bin cp-api", build)
        self.assertNotIn("--bin cp-runner", build)
        self.assertNotIn("--bin autoscaler-next", build)
        self.assertIn("native_release.py services", build)
        self.assertIn("native_release.py disk", build)
        full = plan("cp-native-linux-test", "")
        for name in manual.FILES["services"].values():
            self.assertIn("--bin " + name, full)
        tools = plan("cp-management-bundle", "management")
        self.assertNotIn("--bin cp-scaler", tools)
        self.assertIn("ci/management.py", tools)
        self.assertIn("--bin cp-scaler", plan("cp-management-bundle", ""))


class PreviousBuild(ManualFixture, TestCase):
    def setUp(self):
        super().setUp()
        self.next = "b" * 40
        self.enterContext(patch.dict(os.environ, GITHUB_STEP_SUMMARY=str(self.root / "summary")))
        self.enterContext(patch.object(manual, "hosted", return_value=self.next))
        self.enterContext(patch.object(manual, "source_dir", side_effect=lambda k: self.output / k))
        self.enterContext(patch.object(ci.privacy, "git"))
        self.changed = {"api"}
        self.enterContext(patch.object(ci, "fingerprints", side_effect=lambda commit:
                                       {k: commit if k in self.changed else self.sha for k in ci.ALL}))

    def api_response(self, path):
        if path == (f"actions/workflows/control-plane.yml/runs?branch={ultra_tag.BRANCH}"
                    "&event=push&status=success&per_page=1"):
            return dict(workflow_runs=[self.run_info])
        return super().api_response(path)

    def test_api_only_skips_unchanged_programs_and_reissues_complete_payload(self):
        self.assertEqual(ci.reuse("services"), ["autoscaler", "runner"])
        programs = self.output / "services"
        self.assertEqual({p.name for p in programs.iterdir()}, {"autoscaler-next", "cp-runner"})
        (programs / "cp-api").write_bytes(executable(b"new api"))
        self.assertEqual(ci.reuse("runtime"), ["runtime"])
        for kind in manual.FILES:
            source = self.output / kind
            stage = self.root / ("staged-" + kind)
            manual.export(kind, self.next, source, stage)
            self.assertEqual(state.read(stage / (kind + ".json"))["commit"], self.next)
            archive = self.root / ("new-" + kind + ".zip")
            with zipfile.ZipFile(archive, "w") as z:
                for p in stage.iterdir():
                    z.write(p, p.name)
            pins = manual.unpack(archive, "sha256:" + candidate.digest(archive), self.root / ("read-" + kind),
                                 kind, self.next)
            self.assertEqual(pins, {k: candidate.digest(source / name) for k, name in manual.FILES[kind].items()})
        self.assertIn(self.artifacts[1]["digest"], (self.root / "summary").read_text())

    def test_changed_inputs_or_untrusted_prior_run_fall_back_without_files(self):
        for obj, invalid in [(self.run_info, dict(event="workflow_dispatch")),
                             (self.run_info, dict(head_sha="HEAD")),
                             (self.run_info, dict(head_sha="0"*40)),
                             (self.run_info, dict(head_repository=dict(full_name="example/fork"))),
                             (self.run_info, dict(path=".github/workflows/other.yml")),
                             (self.jobs[-1], dict(conclusion="failure")),
                             (self.jobs[0], dict(conclusion="skipped")),
                             (self.artifacts[0], dict(expired=True)),
                             (self.artifacts[0], dict(digest="sha256:" + "0"*64)),
                             (self.artifacts[0]["workflow_run"], dict(id=14))]:
            with self.subTest(invalid=invalid), patch.dict(obj, invalid):
                self.assertEqual(ci.reuse("services"), [])
                self.assertFalse((self.output / "services").exists())
        with patch.object(ci.privacy, "git", side_effect=subprocess.CalledProcessError(1, "git")):
            self.assertEqual(ci.reuse("services"), [])
        self.changed = ci.ALL
        with patch.object(manual, "retrieve", side_effect=AssertionError("unexpected artifact access")):
            for kind in ("services", "runtime", "management"):
                self.assertEqual(ci.reuse(kind), [])

    def test_native_readback_rejects_corrupt_or_mixed_attempts(self):
        manual.hosted.return_value = self.sha
        with patch.dict(os.environ, GITHUB_RUN_ID="12", GITHUB_RUN_ATTEMPT="1"):
            ci.verify("services")
            ci.verify("runtime")
            with patch.dict(self.artifacts[1], digest="sha256:" + "0"*64), self.assertRaises(ValueError):
                ci.verify("runtime")
            with patch.dict(self.jobs[0], run_id=17), self.assertRaises(ValueError):
                ci.verify("services")

    def test_management_restores_only_the_verified_scaler(self):
        raw, bundle = executable(b"scaler"), b"previous archive"
        descriptor = json.dumps(dict(format=1, platform="linux-x86_64", commit=self.sha, tag="ops-" + self.sha,
                                     files={"cp-scaler": sha(raw), "cpctrl.tar.gz": sha(bundle)})).encode()
        package = self.packages[3] = self.root / "management.zip"
        asset = dict(self.artifacts[0], id=3, name=f"cp-management-{self.sha}-1")
        self.artifacts.append(asset)
        for data in (raw + b"!", raw):
            with zipfile.ZipFile(package, "w") as z:
                z.writestr("management.json", descriptor)
                z.writestr("management.sha256", sha(descriptor) + "\n")
                z.writestr("cpctrl.tar.gz", bundle)
                z.writestr("cp-scaler", data)
            asset.update(digest="sha256:" + candidate.digest(package), size_in_bytes=package.stat().st_size)
            self.assertEqual(ci.reuse("management"), ["management"] if data == raw else [])
        directory = self.output / "management"
        self.assertEqual(list(directory.iterdir()), [directory / "cp-scaler"])
        self.assertEqual((directory / "cp-scaler").read_bytes(), raw)
