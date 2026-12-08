"""The pre-push test matrix must not inherit the repository of the hook that runs it."""

import os
import shutil
import subprocess
import tempfile
import unittest
from pathlib import Path

WRAPPER = Path(__file__).resolve().parents[2] / "scripts/test/without-git-env.sh"
SETUP_SUBMODULES_TEST = Path(__file__).resolve().parents[2] / "scripts/test/test-setup-submodules.sh"


class WithoutGitEnvTest(unittest.TestCase):
    def setUp(self):
        self.scratch = Path(self.enterContext(tempfile.TemporaryDirectory())).resolve()
        self.hook = Path(self.scratch) / "hook"
        self.fixture = Path(self.scratch) / "fixture"
        self.env = {
            key: value for key, value in os.environ.items()
            if not key.startswith("GIT_")
        }
        self.env.update(GIT_CONFIG_NOSYSTEM="1", GIT_CONFIG_GLOBAL=os.devnull)
        for repository in (self.hook, self.fixture):
            subprocess.run(
                ["git", "init", "-q", os.fspath(repository)],
                env=self.env, check=True, timeout=10,
            )
        self.env.update(
            GIT_DIR=os.fspath(self.hook / ".git"), GIT_WORK_TREE=os.fspath(self.hook)
        )

    def git_dir_of(self, *command):
        completed = subprocess.run(
            [*command, "git", "rev-parse", "--absolute-git-dir"],
            cwd=self.fixture, env=self.env, check=True, text=True,
            capture_output=True, timeout=10,
        )
        return Path(completed.stdout.strip())

    def test_fixture_git_keeps_its_own_repository(self):
        # A hook's variables retarget any fixture that inherits them.
        self.assertEqual(self.git_dir_of("env"), self.hook / ".git")
        self.assertEqual(
            self.git_dir_of("bash", os.fspath(WRAPPER)), self.fixture / ".git"
        )

    def test_command_status_is_passed_through(self):
        for status in (0, 3):
            with self.subTest(status=status):
                completed = subprocess.run(
                    ["bash", os.fspath(WRAPPER), "sh", "-c", f"exit {status}"],
                    env=self.env, timeout=10,
                )
                self.assertEqual(completed.returncode, status)


class SetupSubmodulesFixtureTest(unittest.TestCase):
    """The submodule fixture test runs in the pre-push matrix."""

    def git(self, *command, cwd=None):
        return subprocess.run(
            ["git", "-C", os.fspath(cwd or self.checkout), *command], env=self.env,
            check=True, text=True, capture_output=True, timeout=20,
        ).stdout.strip()

    def setUp(self):
        self.scratch = Path(self.enterContext(tempfile.TemporaryDirectory())).resolve()
        self.checkout, self.worktree = self.scratch / "checkout", self.scratch / "worktree"
        self.env = {
            key: value for key, value in os.environ.items()
            if not key.startswith("GIT_")
        }
        self.env.update(GIT_CONFIG_NOSYSTEM="1", GIT_CONFIG_GLOBAL=os.devnull)
        self.git("init", "-q", "-b", "main", os.fspath(self.checkout), cwd=self.scratch)
        for key, value in (
            ("user.name", "Fixture"),
            ("user.email", "fixture@example.invalid"),
            # This repository's settings: worktrees share one configuration.
            ("core.bare", "false"),
            ("extensions.worktreeConfig", "true"),
        ):
            self.git("config", key, value)
        repository = SETUP_SUBMODULES_TEST.parents[2]
        shutil.copytree(repository / "scripts", self.checkout / "scripts")
        shutil.copy2(repository / ".gitmodules", self.checkout / ".gitmodules")
        self.git("add", "--all")
        self.git("commit", "-qm", "fixture")
        self.git("worktree", "add", "-q", os.fspath(self.worktree), "-b", "topic")
        self.config = self.checkout / ".git" / "config"

    def test_hook_variables_do_not_reach_the_fixture_repositories(self):
        # A pre-push hook exports the git directory of the worktree being pushed.
        hook_env = dict(
            self.env,
            GIT_DIR=self.git("rev-parse", "--absolute-git-dir", cwd=self.worktree),
            GIT_EDITOR="true",
            GIT_TERMINAL_PROMPT="0",
        )
        config_before = self.config.read_bytes()

        completed = subprocess.run(
            ["bash", "scripts/test/test-setup-submodules.sh"],
            cwd=self.worktree, env=hook_env, text=True, capture_output=True, timeout=120,
        )

        self.assertEqual(completed.returncode, 0, completed.stdout + completed.stderr)
        self.assertEqual(self.config.read_bytes(), config_before)
        self.assertEqual(
            self.git("rev-parse", "--show-toplevel"), os.fspath(self.checkout)
        )
