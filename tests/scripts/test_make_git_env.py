"""Make recipes must not inherit the repository variables git exports to hooks.

During a hook, git exports GIT_DIR, GIT_WORK_TREE and GIT_INDEX_FILE. A recipe that
then runs `git init` in a temporary directory, as test fixtures do, writes into the
hook's repository instead. The Makefile unexports git's local variables so recipes
discover the repository they run in.
"""

import os
import subprocess
import tempfile
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
PROBE = """\
git-env-probe:
\t@git init -q "$(FIXTURE)"
\t@git rev-parse --absolute-git-dir
"""


def clean_env():
    local = subprocess.run(['git', 'rev-parse', '--local-env-vars'], capture_output=True,
                           text=True, check=True).stdout.split()
    return {key: value for key, value in os.environ.items() if key not in local}


class MakeGitEnvTest(unittest.TestCase):
    def test_recipes_ignore_hook_repository_variables(self):
        env = clean_env()
        real_git_dir = subprocess.run(['git', 'rev-parse', '--absolute-git-dir'], cwd=ROOT, env=env,
                                      capture_output=True, text=True, check=True).stdout.strip()
        with tempfile.TemporaryDirectory() as scratch:
            scratch = Path(scratch)
            sentinel = scratch / 'sentinel'
            subprocess.run(['git', 'init', '-q', str(sentinel)], env=env, check=True)
            config = (sentinel / '.git' / 'config').read_text()
            probe = scratch / 'probe.mk'
            probe.write_text(PROBE)
            fixture = scratch / 'fixture'

            hook_env = {**env, 'GIT_DIR': str(sentinel / '.git'), 'GIT_WORK_TREE': str(sentinel),
                        'GIT_INDEX_FILE': str(sentinel / '.git' / 'index')}
            result = subprocess.run(
                ['make', '--no-print-directory', '-f', 'Makefile', '-f', str(probe),
                 'git-env-probe', f'FIXTURE={fixture}'],
                cwd=ROOT, env=hook_env, capture_output=True, text=True, timeout=60)

            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertEqual(result.stdout.strip().splitlines()[-1], real_git_dir)
            self.assertTrue((fixture / '.git').is_dir(), 'git init did not create the fixture repository')
            self.assertEqual((sentinel / '.git' / 'config').read_text(), config,
                             'a recipe wrote into the hook repository')


if __name__ == '__main__':
    unittest.main()
