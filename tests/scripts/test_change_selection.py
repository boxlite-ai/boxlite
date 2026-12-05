"""Exercise component selection against real local and remote Git histories."""

import os
import subprocess
import tempfile
import unittest
from pathlib import Path

CHANGES = Path(__file__).resolve().parents[2] / "make/changes.mk"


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
