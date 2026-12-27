"""Exercise tag admission against local Git objects and simulated GitHub responses."""
import json
import os
from pathlib import Path
import subprocess
import tempfile
from unittest import TestCase
from unittest.mock import patch

from ci import ultra_tag as gate

ROOT = Path(__file__).resolve().parents[4]


class UltraTag(TestCase):
    def setUp(self):
        self.temp = Path(self.enterContext(tempfile.TemporaryDirectory()))
        # Never use the parent checkout or its index when running inside a hook.
        env = {k: v for k, v in os.environ.items() if not k.startswith("GIT_")}
        env.update(GIT_CONFIG_GLOBAL=os.devnull, GIT_CONFIG_NOSYSTEM="1",
                   GIT_AUTHOR_NAME="Test", GIT_COMMITTER_NAME="Test",
                   GIT_AUTHOR_EMAIL="noreply@github.com", GIT_COMMITTER_EMAIL="noreply@github.com")
        self.enterContext(patch.dict(os.environ, env, clear=True))
        self.enterContext(patch.object(gate, "api"))
        self.git("init", "-q", "-b", gate.BRANCH)
        self.git("commit", "--allow-empty", "-qm", "fixture")
        sha = self.git("rev-parse", "HEAD")
        tag = "ultra-v1.0.0-rc.1"
        self.git("tag", tag)
        self.git("update-ref", "refs/remotes/origin/" + gate.BRANCH, sha)
        self.env = dict(GITHUB_REPOSITORY=gate.REPO, GITHUB_EVENT_NAME="push",
                        GITHUB_REF_PROTECTED="true", GITHUB_RUN_ATTEMPT="1", GITHUB_SHA=sha,
                        GITHUB_REF_NAME=tag, GITHUB_REF="refs/tags/" + tag)
        self.event = dict(ref=self.env["GITHUB_REF"], created=True, deleted=False, forced=False)
        self.run = dict(id=123, run_attempt=1, head_sha=sha, event="push", head_branch=gate.BRANCH,
                        path=".github/workflows/control-plane.yml", status="completed", conclusion="success",
                        repository=dict(full_name=gate.REPO), head_repository=dict(full_name=gate.REPO))
        self.jobs = [dict(name=name, head_sha=sha, run_id=123, status="completed", conclusion="success")
                     for name in ("check", "native-services", "native-runtime", "management")]

    def git(self, *args):
        return subprocess.check_output(["git", *args], cwd=self.temp, text=True).strip()

    def verify(self):
        gate.api.side_effect = [dict(total_count=1, workflow_runs=[self.run]),
                                dict(total_count=len(self.jobs), jobs=self.jobs)]
        with patch.dict(os.environ, GIT_DIR=str(self.temp / ".git")):
            return gate.verify(self.env, self.event)

    def test_lightweight_and_annotated_tags_at_tip(self):
        self.assertEqual(self.verify(), 123)
        self.git("tag", "-d", self.env["GITHUB_REF_NAME"])
        self.git("tag", "-a", self.env["GITHUB_REF_NAME"], "-m", "fixture")
        self.assertEqual(self.verify(), 123)
        self.git("commit", "--allow-empty", "-qm", "new tip")
        self.git("update-ref", "refs/remotes/origin/" + gate.BRANCH, "HEAD")
        self.git("checkout", "-q", "--detach", self.env["GITHUB_SHA"])
        with self.assertRaisesRegex(ValueError, "branch tip"):
            self.verify()

    def test_reject_invalid_events_before_querying_ci(self):
        for update in (dict(GITHUB_REPOSITORY="other/repo"), dict(GITHUB_RUN_ATTEMPT="2"),
                       dict(GITHUB_REF_PROTECTED="false"), dict(GITHUB_EVENT_NAME="workflow_dispatch"),
                       dict(GITHUB_REF="refs/heads/main")):
            with patch.dict(self.env, update), self.assertRaises(ValueError):
                self.verify()
        for update in (dict(created=False), dict(deleted=True), dict(forced=True)):
            with patch.dict(self.event, update), self.assertRaises(ValueError):
                self.verify()
        for tag in ("ultra-v1", "ultra-v1.0.0;id", "ultra-v01.0.0", "v1.0.0", "ultra-v1.2.3-rc.0"):
            ref = "refs/tags/" + tag
            with patch.dict(self.event, ref=ref), patch.dict(self.env, GITHUB_REF_NAME=tag, GITHUB_REF=ref):
                with self.assertRaises(ValueError):
                    self.verify()
        gate.api.assert_not_called()

    def test_ci_must_be_complete_and_match_branch_push(self):
        for change in (dict(head_branch="main"), dict(head_sha="c"*40), dict(event="pull_request"),
                       dict(path="other"), dict(head_repository=dict(full_name="other/repo")),
                       dict(conclusion="failure"), dict(status="in_progress")):
            with patch.dict(self.run, change), self.assertRaises(ValueError):
                self.verify()
        for change in (dict(conclusion="skipped"), dict(run_id=999), dict(head_sha="c"*40)):
            with patch.dict(self.jobs[0], change), self.assertRaises(ValueError):
                self.verify()
        self.jobs.pop()
        with self.assertRaises(ValueError):
            self.verify()

    def test_private_job_rechecks_before_authentication_and_never_deploys(self):
        workflows = ROOT / ".github/workflows"
        tag = (workflows / "cp-ultra-tag.yml").read_text()
        self.assertIn("tags: ['ultra-v*']", tag)
        self.assertIn("needs: verify", tag)
        self.assertIn("ultra_native: true", tag)
        for forbidden in ("cp-deploy", "cp-infra", "secrets:", "workflow_dispatch"):
            self.assertNotIn(forbidden, tag)
        build = (workflows / "cp-build.yml").read_text()
        self.assertLess(build.index("ultra_tag.py"), build.index("google-github-actions/auth"))
        self.assertIn("!startsWith(inputs.tag, 'ultra-v')", build)
        self.assertIn("inputs.tag == github.ref_name", build)


class AdminBootstrap(TestCase):
    def test_dry_run_separate_bypass_and_no_overwrite(self):
        with tempfile.TemporaryDirectory() as tmp:
            folder = Path(tmp)
            cli = folder / "gh"
            cli.write_text("""#!/bin/sh
case "$*" in
  *--method*) jq -c . >> "$LOG" ;;
  *deployment-branch-policies*) echo '{"total_count":1,"branch_policies":[{"name":"ultra-v*","type":"tag"}]}' ;;
  *environments*) echo "$EXISTING" ;;
  *rulesets*) echo '[[]]' ;;
  *matching-refs*) echo '[]' ;;
  *members*) echo 'operator' ;;
  *teams*) echo '{"id":123,"privacy":"closed"}' ;;
  *) echo '{"permissions":{"admin":true}}' ;;
esac
""")
            cli.chmod(0o700)
            log = folder / "requests"
            env = dict(PATH=f"{tmp}:{os.environ['PATH']}", LOG=str(log), EXISTING='[{"environments":[]}]')
            cmd = ["bash", ROOT / "src/apps/ci/ultra_tag_admin.sh"]
            subprocess.run(cmd, env=env, check=True, capture_output=True)
            self.assertFalse(log.exists())
            existing = dict(env, EXISTING='[{"environments":[{"name":"CP-BUILD"}]}]')
            result = subprocess.run(cmd + ["apply"], env=existing, capture_output=True)
            self.assertNotEqual(result.returncode, 0)
            self.assertFalse(log.exists())
            subprocess.run(cmd + ["apply"], env=env, check=True, capture_output=True)
            create, protect, environment, policy = map(json.loads, log.read_text().splitlines())
            self.assertEqual(create["rules"], [{"type": "creation"}])
            self.assertEqual(create["bypass_actors"], [dict(actor_type="Team", actor_id=123, bypass_mode="always")])
            self.assertEqual(protect["bypass_actors"], [])
            self.assertEqual(protect["rules"], [{"type": "update"}, {"type": "deletion"}])
            for rule in (create, protect):
                self.assertEqual(rule["conditions"]["ref_name"]["include"], ["refs/tags/ultra-v*"])
            self.assertTrue(environment["deployment_branch_policy"]["custom_branch_policies"])
            self.assertEqual(policy, dict(type="tag", name="ultra-v*"))
