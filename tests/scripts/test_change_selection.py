"""Exercise component selection against real local and remote Git histories."""

import json
import os
import subprocess
import tempfile
import unittest
from pathlib import Path

CHANGES = Path(__file__).resolve().parents[2] / "make/changes.mk"
SUITES = Path(__file__).resolve().parents[2] / "make/test.mk"


class ChangeSelectionTest(unittest.TestCase):
    def setUp(self):
        self.scratch = self.enterContext(tempfile.TemporaryDirectory())
        self.root = Path(self.scratch) / "repository with spaces"
        self.root.mkdir()
        self.env = {
            key: value for key, value in os.environ.items()
            if not key.startswith(("GIT_", "MAKE"))
        }
        self.env.update(GIT_CONFIG_NOSYSTEM="1", GIT_CONFIG_GLOBAL=os.devnull)
        self.git("init", "-q", "-b", "main")
        self.git("config", "user.name", "Fixture")
        self.git("config", "user.email", "fixture@example.invalid")
        self.git("config", "core.hooksPath", os.devnull)
        self.git("config", "commit.gpgsign", "false")
        self.change("apps/api/change.ts", "base")
        self.change("src/vmm/change.rs", "base")
        self.base = self.commit()

    def run_command(self, *args, **kwargs):
        return subprocess.run(
            args, cwd=self.root, env=self.env, check=True, text=True,
            capture_output=True, timeout=10, **kwargs,
        ).stdout.strip()

    def git(self, *args):
        return self.run_command("git", *args)

    def change(self, name, content="changed"):
        path = self.root / name
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(content)

    def commit(self):
        self.git("add", "--all")
        self.git("commit", "-qm", "fixture")
        return self.git("rev-parse", "HEAD")

    def select(self, variable="CHANGED_COMPONENTS"):
        return self.run_command(
            "make", "--no-print-directory", "-f", str(CHANGES), "-f", "-", "selection",
            input=f'selection:\n\t@echo "$({variable})"\n',
        )

    def test_unpushed_local_main_commit_remains_in_topic_selection(self):
        self.git("update-ref", "refs/remotes/origin/main", self.base)
        self.change("apps/api/change.ts")
        self.commit()
        self.git("checkout", "-qb", "topic")
        self.change("src/vmm/change.rs")
        self.commit()
        self.assertEqual(self.select(), "apps rust")

    def test_stale_local_main_does_not_select_upstream_changes(self):
        self.change("apps/api/change.ts")
        upstream = self.commit()
        self.git("update-ref", "refs/remotes/origin/main", upstream)
        self.git("checkout", "-qb", "topic")
        self.git("update-ref", "refs/heads/main", self.base)
        self.change("src/vmm/change.rs")
        self.commit()
        self.assertEqual(self.select(), "rust")

    def test_other_remote_cannot_hide_changes_against_origin(self):
        self.git("update-ref", "refs/remotes/origin/main", self.base)
        self.git("checkout", "-qb", "topic")
        self.change("apps/api/change.ts")
        fork = self.commit()
        self.git("update-ref", "refs/remotes/fork/main", fork)
        self.change("src/vmm/change.rs")
        self.commit()
        self.assertEqual(self.select(), "apps rust")

    def test_remote_base_works_without_local_default_branch(self):
        self.git("update-ref", "refs/remotes/origin/main", self.base)
        self.git("checkout", "-qb", "topic")
        self.git("branch", "-D", "main")
        self.change("apps/api/change.ts")
        self.commit()
        self.change("src/vmm/change.rs")
        self.commit()
        self.assertEqual(self.select(), "apps rust")

    def test_local_base_is_used_without_remote_default_ref(self):
        self.change("apps/api/change.ts")
        self.commit()
        self.git("checkout", "-qb", "topic")
        self.change("src/vmm/change.rs")
        self.commit()
        self.assertEqual(self.select(), "rust")

    def test_missing_default_refs_fall_back_to_previous_commit(self):
        self.git("checkout", "-qb", "topic")
        self.git("branch", "-D", "main")
        self.change("apps/api/change.ts")
        self.commit()
        self.change("src/vmm/change.rs")
        self.commit()
        self.assertEqual(self.select(), "rust")

    def test_index_and_working_tree_changes_are_included(self):
        self.git("update-ref", "refs/remotes/origin/main", self.base)
        self.git("checkout", "-qb", "topic")
        self.change("apps/api/change.ts")
        self.git("add", "apps/api/change.ts")
        self.change("src/vmm/change.rs")
        self.assertEqual(self.select(), "apps rust")

    def test_default_branch_keeps_previous_commit_behavior(self):
        self.change("apps/api/change.ts")
        self.commit()
        self.change("src/vmm/change.rs")
        self.commit()
        self.assertEqual(self.select(), "rust")

    def test_remote_master_is_preferred_to_local_master(self):
        self.git("branch", "-m", "main", "master")
        self.git("update-ref", "refs/remotes/origin/master", self.base)
        self.change("apps/api/change.ts")
        self.commit()
        self.git("checkout", "-qb", "topic")
        self.change("src/vmm/change.rs")
        self.commit()
        self.assertEqual(self.select(), "apps rust")

    def test_environment_inputs_select_development_contract_tests(self):
        self.git("update-ref", "refs/remotes/origin/main", self.base)
        self.git("checkout", "-qb", "topic")
        for path in (
            "Makefile", "make/changes.mk", "make/vars.mk", "scripts/setup/setup-test.sh",
            "tests/scripts/test_environment.py", "flake.nix", "flake.lock",
            ".pre-commit-config.yaml", "rust-toolchain.toml",
        ):
            with self.subTest(path=path):
                self.git("reset", "--hard", self.base)
                self.change(path)
                self.commit()
                self.assertEqual(self.select(), "dev")

    def test_environment_inputs_do_not_request_language_formatters(self):
        self.git("update-ref", "refs/remotes/origin/main", self.base)
        self.git("checkout", "-qb", "topic")
        self.change("flake.nix")
        self.commit()
        self.assertEqual(self.select("FMT_COMPONENTS"), "")

    def test_environment_and_rust_changes_keep_both_checks(self):
        self.git("update-ref", "refs/remotes/origin/main", self.base)
        self.git("checkout", "-qb", "topic")
        self.change("flake.nix")
        self.change("src/vmm/change.rs")
        self.commit()
        self.assertEqual(self.select(), "dev rust")

    def test_changed_apps_files_lists_typescript_relative_to_apps(self):
        self.git("update-ref", "refs/remotes/origin/main", self.base)
        self.git("checkout", "-qb", "topic")
        self.change("apps/api/change.ts")
        self.change("apps/dashboard/panel.tsx")
        self.change("apps/e2e/local.py")
        self.change("src/vmm/change.rs")
        self.git("add", "--all")
        self.assertEqual(
            self.select("CHANGED_APPS_FILES"), "api/change.ts dashboard/panel.tsx"
        )

    def test_changed_apps_files_omits_deleted_paths(self):
        self.git("update-ref", "refs/remotes/origin/main", self.base)
        self.git("checkout", "-qb", "topic")
        self.git("rm", "-q", "apps/api/change.ts")
        self.assertEqual(self.select(), "apps")
        self.assertEqual(self.select("CHANGED_APPS_FILES"), "")

    def test_changed_apps_files_exclude_typescript_outside_apps(self):
        self.git("update-ref", "refs/remotes/origin/main", self.base)
        self.git("checkout", "-qb", "topic")
        self.change("apps/api/change.ts")
        self.change("sdks/node/lib/change.ts")
        self.commit()
        self.assertEqual(self.select("CHANGED_APPS_PATHS"), "apps/api/change.ts")
        self.assertEqual(self.select("CHANGED_APPS_FILES"), "api/change.ts")

    def test_changed_apps_files_exclude_unstaged_typescript_outside_apps(self):
        self.change("sdks/node/lib/change.ts")
        tracked = self.commit()
        self.git("update-ref", "refs/remotes/origin/main", tracked)
        self.git("checkout", "-qb", "topic")
        self.change("apps/api/change.ts")
        self.change("sdks/node/lib/change.ts", "edited")
        self.assertEqual(self.select("CHANGED_APPS_FILES"), "api/change.ts")

    def test_changed_apps_files_omit_paths_deleted_in_commits(self):
        self.git("update-ref", "refs/remotes/origin/main", self.base)
        self.git("checkout", "-qb", "topic")
        self.git("rm", "-q", "apps/api/change.ts")
        self.change("apps/api/keep.ts")
        self.commit()
        self.assertEqual(self.select("CHANGED_APPS_FILES"), "api/keep.ts")

    def test_prettier_files_keep_the_formatter_covered_apps_paths(self):
        self.git("update-ref", "refs/remotes/origin/main", self.base)
        self.git("checkout", "-qb", "topic")
        self.change("apps/api/change.ts")
        self.change("apps/dashboard/panel.tsx")
        self.change("apps/infra/tool.test.ts")
        self.git("add", "--all")
        self.assertEqual(
            self.select("CHANGED_PRETTIER_FILES"), "api/change.ts dashboard/panel.tsx"
        )


class AppsSuiteSelectionTest(unittest.TestCase):
    """Route apps changes to the suite the test workflow runs for those paths."""

    def setUp(self):
        self.scratch = self.enterContext(tempfile.TemporaryDirectory())
        recorder = Path(self.scratch) / "record-make"
        recorder.write_text(
            "#!/usr/bin/env python3\n"
            "import json, pathlib, sys\n"
            "with pathlib.Path(__file__).with_suffix('.log').open('a') as log:\n"
            '    log.write(json.dumps(sys.argv[1:]) + "\\n")\n'
        )
        recorder.chmod(0o755)
        self.recorder = recorder
        (Path(self.scratch) / "Makefile").write_text(f"include {SUITES}\n")

    def selected_suite(self, paths):
        result = subprocess.run(
            ["make", "--no-print-directory", "test:changed:apps",
             f"MAKE={self.recorder}", f"CHANGED_APPS_PATHS={paths}"],
            cwd=self.scratch, capture_output=True, text=True, timeout=15,
        )
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        return json.loads(self.recorder.with_suffix(".log").read_text())

    def test_infrastructure_and_e2e_changes_run_the_infrastructure_suite(self):
        paths = "apps/infra/mdeploy/test/workflow.test.ts apps/e2e/local.py"
        self.assertEqual(self.selected_suite(paths), ["test:apps:infra"])

    def test_any_other_apps_change_runs_the_workspace_matrix(self):
        paths = "apps/api/src/main.ts apps/e2e/local.py"
        self.assertEqual(self.selected_suite(paths), ["test:apps"])
