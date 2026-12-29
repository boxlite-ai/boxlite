"""Exercise the CI privacy check against real Git commit objects."""
import contextlib
import io
import os
from pathlib import Path
import subprocess
import tempfile
from unittest import TestCase
from unittest.mock import patch

from ci import privacy

PERSON = "person@example.invalid"
SERVICE = "worker@" + "private-test.iam.gserviceaccount.com"


class PullRequestPrivacy(TestCase):
    def setUp(self):
        repo = self.enterContext(tempfile.TemporaryDirectory())
        self.enterContext(contextlib.chdir(repo))
        self.enterContext(patch.dict(os.environ, dict(
            PATH=os.environ["PATH"], HOME=repo, GIT_CONFIG_NOSYSTEM="1",
            CP_GCP_PROJECT="restricted",
            GIT_AUTHOR_NAME="Author", GIT_COMMITTER_NAME="Committer",
            GITHUB_EVENT_NAME="pull_request", GITHUB_REF="refs/pull/42/merge"), clear=True))
        Path(repo, ".gitconfig").write_text(f"[user]\nemail = {PERSON}\n")
        privacy.private_values.cache_clear()
        self.addCleanup(privacy.private_values.cache_clear)
        self.scan = self.enterContext(patch.object(privacy, "scan"))
        privacy.git("init", "-q", "--object-format=sha1")
        self.base = self.commit(message="base")
        os.environ["CP_BASE_SHA"] = self.base
        self.tip = self.commit(self.base)
        self.merge = self.commit(self.base, self.tip, message="Synthetic merge")

    def commit(self, *parents, author=PERSON, committer=PERSON, message="change"):
        tree = privacy.git("write-tree").strip()
        args = [arg for parent in parents for arg in ("-p", parent)]
        with patch.dict(os.environ, GIT_AUTHOR_EMAIL=author, GIT_COMMITTER_EMAIL=committer):
            return privacy.git("commit-tree", tree, *args, "-m", message).decode().strip()

    def check(self, head, **env):
        privacy.git("update-ref", "HEAD", head)
        with patch.dict(os.environ, {"GITHUB_SHA": head, **env}):
            privacy.main(["ci"])

    def test_ci_accepts_contributors_and_scans_their_messages(self):
        trailer = "Co-authored-by: Contributor <contributor@example.invalid>"
        tip = self.commit(self.base, committer="other@example.invalid", message="Change\n\n" + trailer)
        merge = self.commit(self.base, tip)
        for event, head in (("pull_request", merge), ("push", tip), ("workflow_dispatch", tip)):
            with self.subTest(event=event):
                self.scan.reset_mock()
                self.check(head, GITHUB_EVENT_NAME=event)
                self.assertIn(trailer.encode(), self.scan.call_args_list[0].kwargs["data"])
                self.scan.assert_called_with("git", "--log-opts=-m --full-history " + self.base + ".." + head)

    def test_hooks_accept_the_configured_email_and_scan_changes(self):
        message = Path("message")
        message.write_text(f"Signed-off-by: Author <{PERSON}>")
        privacy.git("add", "message")
        privacy.main(["commit-msg", str(message)])
        self.scan.assert_any_call("stdin", data=message.read_bytes())
        self.scan.assert_called_with("git", "--staged")
        head = self.commit(self.base, message=message.read_text())
        with patch("sys.stdin", io.StringIO(f"HEAD {head} {privacy.BRANCH} {self.base}\n")):
            privacy.main(["pre-push"])
        self.scan.assert_called_with("git", "--log-opts=-m --full-history " + self.base + ".." + head)

    def test_configured_email_is_not_a_private_project(self):
        log = Path("tests.log")
        log.write_text(PERSON)
        privacy.main(["artifact", str(log)])
        self.scan.assert_called_once_with("dir", str(log))
        log.write_text("restricted")
        with self.assertRaisesRegex(ValueError, "private project or account"):
            privacy.main(["artifact", str(log)])

    def test_private_projects_and_service_accounts_still_block_commits(self):
        for fields in (dict(author=SERVICE), dict(committer=SERVICE),
                       dict(message=SERVICE), dict(message="restricted")):
            with self.subTest(fields=fields), self.assertRaisesRegex(ValueError, "private project or account"):
                self.check(self.commit(self.base, **fields), GITHUB_EVENT_NAME="push")
        with patch.dict(os.environ, GIT_AUTHOR_EMAIL=SERVICE), self.assertRaisesRegex(ValueError, "private project or account"):
            privacy.main(["staged"])

    def test_stack_scans_both_merges_and_the_original_range(self):
        tip = self.commit(self.tip, message="Upper change")
        outer = self.commit(self.merge, tip, message="Upper merge")
        self.check(outer, CP_BASE_SHA=self.tip)
        messages = self.scan.call_args_list[0].kwargs["data"]
        for message in (b"Synthetic merge", b"Upper merge", b"Upper change"):
            self.assertIn(message, messages)
        self.scan.assert_called_with("git", "--log-opts=-m --full-history " + self.tip + ".." + outer)

    def test_inner_merge_checks_message_and_content(self):
        tip = self.commit(self.tip)
        inner = self.commit(self.base, self.tip, message="restricted")
        with self.assertRaisesRegex(ValueError, "private project or account"):
            self.check(self.commit(inner, tip), CP_BASE_SHA=self.tip)
        Path("result").write_text("restricted\n")
        privacy.git("add", "result")
        inner = self.commit(self.base, self.tip)
        privacy.git("read-tree", self.base)
        with self.assertRaisesRegex(ValueError, "private project or account"):
            self.check(self.commit(inner, tip), CP_BASE_SHA=self.tip)

    def test_merge_can_include_new_base_commits_after_the_event_base(self):
        updated = self.commit(self.base, message="New base commit")
        merge = self.commit(updated, self.tip)
        self.check(merge)
        self.assertIn(b"New base commit", self.scan.call_args_list[0].kwargs["data"])
        self.scan.assert_called_with("git", "--log-opts=-m --full-history " + self.base + ".." + merge)
        private = self.commit(self.base, message="restricted")
        with self.assertRaisesRegex(ValueError, "private project or account"):
            self.check(self.commit(private, self.tip))

    def test_event_base_must_be_in_the_first_parents_history(self):
        unrelated = self.commit(message="Unrelated root")
        with self.assertRaises(subprocess.CalledProcessError):
            self.check(self.commit(unrelated, self.tip))

    def test_merge_only_content_is_still_checked(self):
        Path("result").write_text("restricted\n")
        privacy.git("add", "result")
        with self.assertRaisesRegex(ValueError, "private project or account"):
            self.check(self.commit(self.base, self.tip))
