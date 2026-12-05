"""changelog-since-release.sh: each release section lists only its own commits."""
import os
from pathlib import Path
import re
import shutil
import subprocess
import tempfile
import unittest

from require_test_hook_binary import HOOK_NAMES

SCRIPTS = Path(__file__).resolve().parent
ROOT = SCRIPTS.parent


class ChangelogSinceRelease(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.repo = Path(temp.name)
        self.env = {**os.environ, 'GIT_CONFIG_GLOBAL': os.devnull, 'GIT_CONFIG_NOSYSTEM': '1'}
        self.git('init', '-q', '-b', 'alpha')
        (self.repo / 'scripts').mkdir()
        shutil.copy(ROOT / 'cliff.toml', self.repo / 'cliff.toml')
        shutil.copy(SCRIPTS / 'changelog-since-release.sh', self.repo / 'scripts')
        (self.repo / 'CHANGELOG.md').write_text('# Changelog\n\nNewest releases appear first.\n')
        self.commit('chore: release v0.1.0')

    def git(self, *args):
        return subprocess.run(['git', '-c', 'user.email=t@t', '-c', 'user.name=t', *args],
                              cwd=self.repo, env=self.env, capture_output=True, text=True,
                              check=True).stdout.strip()

    def commit(self, message):
        self.commits = getattr(self, 'commits', 0) + 1
        (self.repo / 'change.txt').write_text(f'{message} {self.commits}')
        self.git('add', '.')
        self.git('commit', '-q', '-m', message)

    def bump(self, version):
        subprocess.run(['bash', 'scripts/changelog-since-release.sh', '--tag', f'v{version}',
                        '--prepend', 'CHANGELOG.md'], cwd=self.repo, env=self.env,
                       capture_output=True, text=True, check=True)
        self.commit(f'chore: release v{version}')

    def sections(self):
        text = (self.repo / 'CHANGELOG.md').read_text()
        parts = re.split(r'^## \[', text, flags=re.M)[1:]
        return {part.split(']')[0]: re.findall(r'^- (.+)$', part, flags=re.M) for part in parts}

    def test_bumps_with_no_tag_between_share_no_entry(self):
        self.commit('fix: first (#1)')
        self.bump('0.1.1')
        self.commit('fix: second (#2)')
        self.commit('fix: third (#3)')
        self.bump('0.1.2')
        self.assertEqual(self.sections(), {
            '0.1.2': ['fix: third (#3)', 'fix: second (#2)'],
            '0.1.1': ['fix: first (#1)'],
        })

    def test_prerelease_tags_do_not_split_or_empty_a_section(self):
        self.commit('fix: first (#1)')
        self.git('tag', 'v0.1.1-beta.1')
        self.commit('fix: second (#2)')
        self.bump('0.1.1')
        self.assertEqual(self.sections(), {'0.1.1': ['fix: second (#2)', 'fix: first (#1)']})

    def test_a_long_history_below_the_release_does_not_break_the_lookup(self):
        # The release is at the top with a long history under it, so a lookup that
        # quits early on a pipe is killed by SIGPIPE. A body line or a longer
        # subject is not a release.
        stream = ''
        for n in range(30000):
            message = f'fix: bulk {n:05d}\n'
            stream += (f'commit refs/heads/alpha\ncommitter t <t@t> {1700000000 + n} +0000\n'
                       f'data {len(message)}\n{message}'
                       + ('from refs/heads/alpha^0\n' if n == 0 else '') + '\n')
        subprocess.run(['git', 'fast-import', '--quiet'], cwd=self.repo, env=self.env,
                       input=stream, text=True, check=True)
        self.git('reset', '-q', '--hard', 'alpha')
        self.git('commit', '-q', '--allow-empty', '-m', 'fix: decoy (#9)', '-m', 'chore: release v9.9.9')
        self.git('commit', '-q', '--allow-empty', '-m', 'chore: release notes')
        self.commit('chore: release v0.1.1')
        self.git('commit', '-q', '--allow-empty', '-m', 'fix: after (#10)')
        run = subprocess.run(['bash', 'scripts/changelog-since-release.sh', '--tag', 'v0.1.2'],
                             cwd=self.repo, env=self.env, capture_output=True, text=True)
        self.assertEqual(run.returncode, 0, run.stderr[-300:])
        self.assertEqual(re.findall(r'^- (.+)$', run.stdout, flags=re.M), ['fix: after (#10)'])

    def test_every_argument_shape_gets_the_range(self):
        self.git('tag', 'v0.1.0')  # --bump needs a stable tag to count from, as the real repo has
        self.commit('fix: first (#1)')
        for args in ([], ['--bump'], ['--tag', 'v0.1.1', '--prepend', 'CHANGELOG.md']):
            run = subprocess.run(['bash', 'scripts/changelog-since-release.sh', *args],
                                 cwd=self.repo, env=self.env, capture_output=True, text=True)
            self.assertEqual(run.returncode, 0, f'{args}: {run.stderr[-300:]}')
        self.assertEqual(self.sections(), {'0.1.1': ['fix: first (#1)']})

    def test_test_hook_names_never_reach_the_embedded_changelog(self):
        names = [name.decode() for name in HOOK_NAMES]
        self.commit('fix: honor ' + ' '.join(names))
        self.bump('0.1.1')
        self.assertEqual(self.sections(), {'0.1.1': [
            'fix: honor ' + ' '.join(n.removeprefix('PLEXI_') for n in names)]})

    def test_refuses_a_history_with_no_release_commit(self):
        self.git('commit', '-q', '--amend', '-m', 'initial')
        run = subprocess.run(['bash', 'scripts/changelog-since-release.sh'], cwd=self.repo,
                             env=self.env, capture_output=True, text=True)
        self.assertNotEqual(run.returncode, 0)
        self.assertIn("no 'chore: release' commit", run.stderr)


if __name__ == '__main__':
    unittest.main()
