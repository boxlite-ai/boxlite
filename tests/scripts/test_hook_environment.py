"""The pre-push test matrix must not inherit the repository of the hook that runs it."""

import os
import subprocess
import tempfile
import unittest
from pathlib import Path

WRAPPER = Path(__file__).resolve().parents[2] / "scripts/test/without-git-env.sh"


class WithoutGitEnvTest(unittest.TestCase):
    def setUp(self):
        self.scratch = self.enterContext(tempfile.TemporaryDirectory())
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
