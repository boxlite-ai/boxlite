"""Exercise the CI privacy check against real Git commit objects."""
import contextlib
import json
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

    def stack_event(self, base, tip, position=2):
        return {"pull_request": {
            "number": 42, "base": {"sha": base}, "head": {"sha": tip},
            "stack": {"position": position, "size": position,
                      "base": {"ref": "milion-boxes", "sha": self.base}},
        }}

    def check_stack(self, head, event, **env):
        Path("event.json").write_text(json.dumps(event))
        base = event["pull_request"]["base"]["sha"]
        self.check(head, GITHUB_EVENT_PATH="event.json", **{"CP_BASE_SHA": base, **env})

    def test_stack_scans_both_merges_and_the_original_range(self):
        tip = self.commit(self.tip, message="Upper change")
        outer = self.commit(self.merge, tip, author=PERSON, message="Upper merge")
        self.check_stack(outer, self.stack_event(self.tip, tip))
        messages = self.scan.call_args_list[0].kwargs["data"]
        for message in (b"Synthetic merge", b"Upper merge", b"Upper change"):
            self.assertIn(message, messages)
        self.scan.assert_called_with("git", "--log-opts=-m --full-history " + self.tip + ".." + outer)

    def test_deeper_stack_checks_the_lower_branches(self):
        middle = self.commit(self.tip, message="Middle change")
        tip = self.commit(middle)
        event = self.stack_event(middle, tip, position=3)
        second = self.commit(self.merge, middle, author=PERSON)
        self.check_stack(self.commit(second, tip, author=PERSON), event)
        unrelated = self.commit(self.base, message="Unrelated change")
        other = self.commit(self.base, unrelated, author=PERSON)
        with self.assertRaisesRegex(ValueError, "noreply"):
            self.check_stack(self.commit(self.commit(other, middle), tip), event)

    def test_inner_author_requires_the_matching_event_and_parent_chain(self):
        tip = self.commit(self.tip)
        outer = self.commit(self.merge, tip)
        event = self.stack_event(self.tip, tip)
        self.check_stack(outer, event)
        for env in (dict(GITHUB_EVENT_NAME="push"), dict(GITHUB_EVENT_NAME="workflow_dispatch"),
                    dict(GITHUB_REF="refs/pull/43/merge"), dict(GITHUB_SHA=self.merge),
                    dict(CP_BASE_SHA=self.base)):
            with self.subTest(env=env), self.assertRaisesRegex(ValueError, "noreply"):
                self.check_stack(outer, event, **env)
        with self.assertRaisesRegex(ValueError, "noreply"):
            self.check(outer, CP_BASE_SHA=self.tip)
        pr = event["pull_request"]
        stack = pr["stack"]
        for change in ({"stack": None}, {"base": {"sha": self.base}}, {"head": {"sha": self.merge}},
                       {"head": {"sha": "--all"}}, {"stack": dict(stack, position=1)},
                       {"stack": dict(stack, position="2")}, {"stack": dict(stack, size=1)},
                       {"stack": dict(stack, position=3, size=3)},
                       {"stack": dict(stack, base=dict(stack["base"], ref="other"))},
                       {"stack": dict(stack, base=dict(stack["base"], sha=self.tip))}):
            with self.subTest(change=change), self.assertRaisesRegex(ValueError, "noreply"):
                self.check_stack(outer, {"pull_request": {**pr, **change}})
        side = self.commit(self.tip, message="Other branch")
        for inner in (self.commit(self.base, side, author=PERSON),
                      self.commit(self.base, self.tip, side, author=PERSON)):
            with self.subTest(inner=inner), self.assertRaisesRegex(ValueError, "noreply"):
                self.check_stack(self.commit(inner, tip), event)

    def test_contributor_merges_never_get_the_inner_author_exception(self):
        tip = self.commit(self.tip)
        self.check_stack(self.commit(self.merge, tip), self.stack_event(self.tip, tip))
        side = self.commit(self.tip, message="Side branch")
        private = self.commit(self.tip, side, author=PERSON, message="Synthetic merge")
        for proposed in (private, self.commit(self.tip, self.merge), self.commit(self.tip, author=PERSON)):
            with self.subTest(proposed=proposed), self.assertRaisesRegex(ValueError, "noreply"):
                self.check_stack(self.commit(self.merge, proposed), self.stack_event(self.tip, proposed))

    def test_inner_merge_still_checks_committer_message_and_content(self):
        tip = self.commit(self.tip)
        event = self.stack_event(self.tip, tip)
        self.check_stack(self.commit(self.merge, tip), event)
        for fields in (dict(committer=PERSON), dict(message="Co-authored-by: <" + PERSON + ">")):
            inner = self.commit(self.base, self.tip, author=PERSON, **fields)
            with self.subTest(fields=fields), self.assertRaisesRegex(ValueError, "noreply"):
                self.check_stack(self.commit(inner, tip), event)
        Path("result").write_text("restricted\n")
        privacy.git("add", "result")
        inner = self.commit(self.base, self.tip, author=PERSON)
        privacy.git("read-tree", self.base)
        with self.assertRaisesRegex(ValueError, "private project or account"):
            self.check_stack(self.commit(inner, tip), event)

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
