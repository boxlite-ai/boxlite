"""Exercise the CI privacy check against real Git commit objects."""
import contextlib
import os
from pathlib import Path
import subprocess
import tempfile
from unittest import TestCase
from unittest.mock import patch

from ci import privacy

BOT = "noreply@github.com"
PERSON = "person@example.invalid"


class PullRequestPrivacy(TestCase):
    def setUp(self):
        repo = self.enterContext(tempfile.TemporaryDirectory())
        self.enterContext(contextlib.chdir(repo))
        self.enterContext(patch.dict(os.environ, dict(
            PATH=os.environ["PATH"], HOME=repo, GIT_CONFIG_NOSYSTEM="1",
            GIT_AUTHOR_NAME="Author", GIT_COMMITTER_NAME="Committer",
            GITHUB_EVENT_NAME="pull_request", GITHUB_REF="refs/pull/42/merge"), clear=True))
        self.scan = self.enterContext(patch.object(privacy, "scan"))
        self.enterContext(patch.object(privacy, "private_values", return_value=[b"restricted"]))
        privacy.git("init", "-q", "--object-format=sha1")
        self.base = self.commit(message="base")
        os.environ["CP_BASE_SHA"] = self.base
        self.tip = self.commit(self.base)
        self.merge = self.commit(self.base, self.tip, author=PERSON, message="Synthetic merge")

    def commit(self, *parents, author=BOT, committer=BOT, message="change"):
        tree = privacy.git("write-tree").strip()
        args = [arg for parent in parents for arg in ("-p", parent)]
        with patch.dict(os.environ, GIT_AUTHOR_EMAIL=author, GIT_COMMITTER_EMAIL=committer):
            return privacy.git("commit-tree", tree, *args, "-m", message).decode().strip()

    def check(self, head, **env):
        privacy.git("update-ref", "HEAD", head)
        with patch.dict(os.environ, {"GITHUB_SHA": head, **env}):
            privacy.main(["ci"])

    def test_merge_author_exemption_keeps_message_and_full_history_scans(self):
        self.check(self.merge)
        self.assertIn(b"Synthetic merge", self.scan.call_args_list[0].kwargs["data"])
        self.scan.assert_called_with("git", "--log-opts=-m --full-history " + self.base + ".." + self.merge)

    def test_merge_can_include_new_base_commits_after_the_event_base(self):
        updated = self.commit(self.base, message="New base commit")
        merge = self.commit(updated, self.tip, author=PERSON)
        self.check(merge)
        self.assertIn(b"New base commit", self.scan.call_args_list[0].kwargs["data"])
        self.scan.assert_called_with("git", "--log-opts=-m --full-history " + self.base + ".." + merge)
        private = self.commit(self.base, author=PERSON, message="New base commit")
        with self.assertRaisesRegex(ValueError, "noreply"):
            self.check(self.commit(private, self.tip, author=PERSON))

    def test_event_base_must_be_in_the_first_parents_history(self):
        unrelated = self.commit(message="Unrelated root")
        with self.assertRaises((subprocess.CalledProcessError, ValueError)):
            self.check(self.commit(unrelated, self.tip, author=PERSON))

    def test_only_the_current_pr_merge_qualifies(self):
        for env in (dict(GITHUB_EVENT_NAME="push"), dict(GITHUB_EVENT_NAME="workflow_dispatch"),
                    dict(GITHUB_REF="refs/heads/main"), dict(GITHUB_SHA=self.tip)):
            with self.subTest(env=env), self.assertRaisesRegex(ValueError, "noreply"):
                self.check(self.merge, **env)
        for head in (self.commit(self.base, author=PERSON),
                     self.commit(self.tip, self.base, author=PERSON),
                     self.commit(self.base, self.merge),
                     self.commit(self.base, self.tip, committer=PERSON),
                     self.commit(self.base, self.tip, message="Co-authored-by: <" + PERSON + ">")):
            with self.subTest(head=head), self.assertRaisesRegex(ValueError, "noreply"):
                self.check(head)

    def test_merge_only_content_is_still_checked(self):
        Path("result").write_text("restricted\n")
        privacy.git("add", "result")
        with self.assertRaisesRegex(ValueError, "private project or account"):
            self.check(self.commit(self.base, self.tip, author=PERSON))
