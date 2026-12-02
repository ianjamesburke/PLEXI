"""reap-merged-worktrees.sh fixtures in temporary repositories with stubbed gh and wtp."""
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import unittest

from fake_build_volume import fake_source

SCRIPT = Path(__file__).resolve().parent / 'reap-merged-worktrees.sh'
CLASSIFIER = SCRIPT.parent / 'cleanup-ignored.py'
BUILD_VOLUME = SCRIPT.parent / 'build_volume.py'

# Like wtp 2.10.3, select the first managed worktree whose branch, basename,
# or name relative to the configured base matches. Record what would be removed.
WTP_STUB = """
import os, subprocess, sys
from pathlib import Path

name = sys.argv[-1] if '--' in sys.argv else sys.argv[2]
listing = subprocess.check_output(['git', 'worktree', 'list', '--porcelain'], text=True)
blocks = [b.split('\\n') for b in listing.strip().split('\\n\\n')]
base = Path(blocks[0][0].removeprefix('worktree ')) / 'worktrees'
for block in blocks[1:]:
    path = Path(block[0].removeprefix('worktree '))
    if not path.is_relative_to(base):
        continue
    branch = block[2].removeprefix('branch refs/heads/')
    if name in (branch, path.name, str(path.relative_to(base))):
        with open(os.environ['REMOVED_FILE'], 'a') as log:
            print(path, file=log)
        if os.environ.get('WTP_REMOVES'):
            print('build dir present:', os.path.exists(os.environ['WTP_REMOVES']))
            subprocess.check_call(['git', 'worktree', 'remove', '--force', str(path)])
        sys.exit(0)
sys.exit(f'worktree not found: {name}')
"""


class Reap(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        root = Path(temp.name).resolve()
        self.repo = root / 'repo'
        self.bin = root / 'bin'
        self.bin.mkdir()
        (self.repo / 'scripts').mkdir(parents=True)
        for source in (SCRIPT, CLASSIFIER, BUILD_VOLUME):
            (self.repo / 'scripts' / source.name).write_text(source.read_text())
        shutil.copy(SCRIPT.parent.parent / '.wtp.yml', self.repo / '.wtp.yml')
        self.removed = root / 'removed.log'
        self.env = {**os.environ, 'PATH': f'{self.bin}{os.pathsep}{os.environ["PATH"]}',
                    'GIT_CONFIG_GLOBAL': os.devnull, 'GIT_CONFIG_NOSYSTEM': '1',
                    'PRS_FILE': str(root / 'prs.tsv'), 'REMOVED_FILE': str(self.removed)}
        (root / 'prs.tsv').write_text('')
        self.stub('gh', 'cat "$PRS_FILE"')
        (root / 'wtp.py').write_text(WTP_STUB)
        self.stub('wtp', f'exec "{sys.executable}" "{root}/wtp.py" "$@"')
        self.git(self.repo, 'init', '-q', '-b', 'alpha')
        self.git(self.repo, 'remote', 'add', 'origin', str(root / 'nowhere.git'))
        (self.repo / '.gitignore').write_text('/worktrees/\n/target/\n/.stint/\n*.secret\n')
        self.commit(self.repo, 'base')
        self.git(self.repo, 'update-ref', 'refs/remotes/origin/alpha', 'HEAD')

    def stub(self, name, body):
        f = self.bin / name
        f.write_text(f'#!/bin/sh\n{body}\n')
        f.chmod(0o755)

    def git(self, cwd, *args):
        return subprocess.run(['git', '-c', 'user.email=t@t', '-c', 'user.name=t', *args], cwd=cwd,
                              env=self.env, capture_output=True, text=True, check=True).stdout.strip()

    def commit(self, cwd, msg):
        (Path(cwd) / f'{msg}.txt').write_text(msg)
        self.git(cwd, 'add', '.')
        self.git(cwd, 'commit', '-q', '-m', msg)

    def worktree(self, name, own_commit):
        path = self.repo / 'worktrees' / name
        self.git(self.repo, 'worktree', 'add', '-q', '-b', name, str(path), 'alpha')
        if own_commit:
            self.commit(path, 'work')
        self.git(path, 'update-ref', f'refs/remotes/origin/{name}', 'HEAD')
        self.git(path, 'branch', '-q', f'--set-upstream-to=origin/{name}')
        return path

    def pr(self, name, state, oid):
        with open(self.env['PRS_FILE'], 'a') as f:
            f.write(f'{name}\t{state}\t{oid}\n')

    def reap(self, *args):
        r = subprocess.run(['bash', str(self.repo / 'scripts' / SCRIPT.name), *args], env=self.env,
                           capture_output=True, text=True, cwd=self.repo)
        self.assertEqual(r.returncode, 0, r.stderr)
        self.stderr = r.stderr
        return r.stdout

    def removal_targets(self):
        return self.removed.read_text().splitlines() if self.removed.exists() else []

    def test_dirty_tree_is_kept(self):
        path = self.worktree('feature/1-dirty', True)
        self.pr('feature/1-dirty', 'MERGED', self.git(path, 'rev-parse', 'HEAD'))
        (path / 'wip.txt').write_text('uncommitted')
        out = self.reap()
        self.assertIn('KEEP  feature/1-dirty', out)
        self.assertEqual(self.removal_targets(), [])

    def test_no_commits_and_no_pr_is_kept(self):
        self.worktree('feature/2-empty', False)
        out = self.reap()
        self.assertIn('KEEP  feature/2-empty', out)
        self.assertIn('no commits of its own', out)
        self.assertEqual(self.removal_targets(), [])

    def test_no_commits_with_old_merged_pr_of_same_name_is_kept(self):
        self.worktree('feature/3-reused', False)
        self.pr('feature/3-reused', 'MERGED', 'f' * 40)
        self.reap()
        self.assertEqual(self.removal_targets(), [])

    def test_clean_merged_pr_is_removed(self):
        path = self.worktree('feature/4-done', True)
        self.pr('feature/4-done', 'MERGED', self.git(path, 'rev-parse', 'HEAD'))
        out = self.reap()
        self.assertIn('reap  feature/4-done', out)
        self.assertEqual(self.removal_targets(), [str(path)])

    def test_dry_run_removes_nothing(self):
        self.merged_worktree('feature/4-dry')
        self.assertIn('REAP  feature/4-dry', self.reap('dry-run'))
        self.assertEqual(self.removal_targets(), [])

    def merged_worktree(self, name):
        path = self.worktree(name, True)
        self.pr(name, 'MERGED', self.git(path, 'rev-parse', 'HEAD'))
        return path

    def ignored_file(self, worktree, relative):
        path = worktree / relative
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text('ignored')
        self.assertEqual(self.git(worktree, 'status', '--porcelain'), '')

    def test_unrecognized_ignored_content_is_kept_and_named(self):
        path = self.merged_worktree('feature/5-ignored')
        self.ignored_file(path, '.stint/tasks/1.md')
        self.ignored_file(path, '.stint/runs/logs/build.log')
        self.ignored_file(path, 'notes/key.secret')
        self.ignored_file(path, 'target/debug/out')
        out = self.reap()
        self.assertIn('KEEP  feature/5-ignored', out)
        self.assertIn('          .stint/tasks/\n          notes/\n', out)
        self.assertNotIn('target/', out)
        self.assertNotIn('.stint/runs', out)
        self.assertEqual(self.removal_targets(), [])

    def test_run_output_and_the_stint_lock_never_keep_a_lane(self):
        self.tracked_dirs('.codex')
        path = self.merged_worktree('feature/8-runs')
        self.ignored_file(path, '.stint/runs/logs/pr-install-1.log')
        self.ignored_file(path, '.stint/runs/8-design.md')
        (path / '.stint/writer.lock').write_text('')
        self.exclude('.codex/config.toml\n')
        self.ignored_file(path, '.codex/config.toml')
        out = self.reap()
        self.assertIn('reap  feature/8-runs', out)
        self.assertEqual(self.removal_targets(), [str(path)])

    def test_python_caches_and_environments_never_keep_a_lane(self):
        self.tracked_dirs('plugins/dev/demo', 'sdk/python')
        path = self.merged_worktree('feature/11-caches')
        self.exclude('__pycache__/\n.venv/\n.pytest_cache/\n.mypy_cache/\n')
        for cache in ('.pytest_cache/v', '.mypy_cache/v', '.venv/pyvenv.cfg', 'plugins/__pycache__/a.pyc',
                      'plugins/dev/demo/.venv/pyvenv.cfg', 'sdk/python/.pytest_cache/v', 'scripts/__pycache__/a.pyc'):
            self.ignored_file(path, cache)
        out = self.reap()
        self.assertIn('reap  feature/11-caches', out)
        self.assertEqual(self.removal_targets(), [str(path)])

    def test_cache_name_outside_the_known_roots_is_kept(self):
        self.tracked_dirs('notes')
        path = self.merged_worktree('feature/12-stray')
        self.exclude('.venv/\n')
        self.ignored_file(path, 'notes/.venv/only-copy')
        out = self.reap()
        self.assertIn('KEEP  feature/12-stray', out)
        self.assertIn('          notes/.venv/\n', out)
        self.assertEqual(self.removal_targets(), [])

    def tracked_dirs(self, *directories):
        """Git reports a directory with no tracked file as one ignored entry; the real tree tracks these."""
        for directory in directories:
            (self.repo / directory).mkdir(parents=True)
            (self.repo / directory / 'tracked.txt').write_text('tracked')
        self.git(self.repo, 'add', '.')
        self.git(self.repo, 'commit', '-q', '-m', 'tracked directories')

    def exclude(self, patterns):
        path = self.repo / '.git/info/exclude'
        path.parent.mkdir(exist_ok=True)
        path.write_text(patterns)

    def test_stint_writer_journal_is_kept(self):
        path = self.merged_worktree('feature/9-journal')
        self.ignored_file(path, '.stint/runs/logs/build.log')
        self.ignored_file(path, '.stint/writer-journal.json')
        out = self.reap()
        self.assertIn('KEEP  feature/9-journal', out)
        self.assertIn('          .stint/writer-journal.json\n', out)
        self.assertEqual(self.removal_targets(), [])

    def test_symlinked_run_directory_is_kept(self):
        path = self.merged_worktree('feature/10-linked')
        outside = self.repo.parent / 'outside-runs'
        outside.mkdir()
        (path / '.stint').mkdir()
        (path / '.stint/runs').symlink_to(outside)
        out = self.reap()
        self.assertIn('KEEP  feature/10-linked', out)
        self.assertIn('          .stint/runs\n', out)
        self.assertEqual(self.removal_targets(), [])

    def test_only_generated_artifacts_is_removed(self):
        path = self.merged_worktree('feature/6-generated')
        self.ignored_file(path, 'target/debug/out')
        out = self.reap()
        self.assertIn('reap  feature/6-generated', out)
        self.assertEqual(self.removal_targets(), [str(path)])

    def volume_worktrees(self):
        """A merged lane, a live lane and a foreign project, each with a build dir on a fake volume."""
        volumes = self.repo.parent / 'Volumes'
        home = self.repo.parent / 'home'
        (volumes / 'Build').mkdir(parents=True)
        home.mkdir()
        (home / 'config.toml').write_text(f'[build]\nbuild-dir = "{volumes}/Build/cargo/{{workspace-path-hash}}"\n')
        self.env['CARGO_HOME'] = str(home)
        self.env['RUSTUP_HOME'] = os.environ.get('RUSTUP_HOME', str(Path.home() / '.rustup'))
        for name in ('CARGO_BUILD_BUILD_DIR', 'CARGO_TARGET_DIR', 'CARGO_BUILD_TARGET_DIR'):
            self.env.pop(name, None)
        (self.repo / 'scripts' / BUILD_VOLUME.name).write_text(fake_source(volumes, {'Build': {'container': 'disk3'}}))
        (self.repo / 'src').mkdir()
        (self.repo / 'src/lib.rs').write_text('')
        (self.repo / 'Cargo.toml').write_text('[workspace]\n[package]\nname="probe"\nversion="0.1.0"\nedition="2021"\n')
        self.commit(self.repo, 'project')
        done, live = self.merged_worktree('feature/20-done'), self.worktree('feature/21-live', True)
        foreign = self.repo.parent / 'foreign'
        shutil.copytree(self.repo / 'src', foreign / 'src')
        shutil.copy(self.repo / 'Cargo.toml', foreign)
        builds = []
        for tree in (done, live, foreign):
            data = subprocess.check_output(['cargo', 'metadata', '--no-deps', '--offline', '--format-version', '1'],
                                           cwd=tree, env=self.env, text=True)
            builds.append(Path(json.loads(data)['build_directory']))
            (builds[-1] / 'debug').mkdir(parents=True)
        return done, builds

    def test_reaping_removes_only_that_worktrees_build_dir(self):
        path, (done, live, foreign) = self.volume_worktrees()
        self.reap('dry-run')
        self.assertTrue(done.exists(), 'a dry run removes nothing')
        self.env['WTP_REMOVES'] = str(done)
        out = self.reap()
        # Deleting tens of GB before the worktree would make the ignored-file answer stale.
        self.assertIn('build dir present: True', out)
        self.assertEqual(self.removal_targets(), [str(path)])
        self.assertFalse(path.exists())
        self.assertEqual([done.exists(), live.exists(), foreign.exists()], [False, True, True])

    def test_a_worktree_that_is_not_removed_keeps_its_build_dir(self):
        _path, (done, _live, _foreign) = self.volume_worktrees()
        self.reap()  # this wtp reports success but leaves the directory
        self.assertTrue(done.exists())
        self.assertIn('still exists', self.stderr)

    def test_unusable_build_volume_keeps_the_worktree(self):
        _path, (done, _live, _foreign) = self.volume_worktrees()
        (self.repo / 'scripts' / BUILD_VOLUME.name).write_text(fake_source(self.repo.parent / 'Volumes', {}))
        out = self.reap()
        self.assertIn('build dir could not be checked', out)
        self.assertIn('ordinary folder', self.stderr)
        self.assertEqual(self.removal_targets(), [])
        self.assertTrue(done.exists())

    def test_failing_classifier_keeps_the_worktree(self):
        self.merged_worktree('feature/7-unclassified')
        (self.repo / 'scripts' / CLASSIFIER.name).write_text('raise SystemExit("classifier broke")\n')
        out = self.reap()
        self.assertIn('KEEP  feature/7-unclassified', out)
        self.assertIn('could not be classified', out)
        self.assertEqual(self.removal_targets(), [])

    def test_ambiguous_wtp_name_keeps_both_worktrees(self):
        other = self.worktree('feature/stint-old', True)
        self.ignored_file(other, 'only-copy.secret')
        done = self.merged_worktree('stint-old')
        listed = self.git(self.repo, 'worktree', 'list', '--porcelain')
        self.assertLess(listed.index(f'worktree {other}\n'), listed.index(f'worktree {done}\n'))
        out = self.reap()
        self.assertEqual(self.removal_targets(), [])
        self.assertIn('KEEP  stint-old', out)
        self.assertIn('ambiguous wtp name', out)

    # A scan that cannot answer, or whose answer is invisible, keeps the worktree.

    def test_ignored_file_named_only_with_newlines_is_kept(self):
        path = self.merged_worktree('feature/14-newline')
        exclude = self.repo / '.git/info/exclude'
        exclude.parent.mkdir(exist_ok=True)
        exclude.write_text('/??\n')
        self.ignored_file(path, '\n\n')
        out = self.reap()
        self.assertIn('KEEP  feature/14-newline', out)
        self.assertIn(r"          '\n\n'", out)
        self.assertTrue((path / '\n\n').is_file())
        self.assertEqual(self.removal_targets(), [])

    def test_failing_status_is_kept_and_reported(self):
        self.merged_worktree('feature/15-status')
        real = shutil.which('git')
        self.stub('git', f'case " $* " in *" status "*) echo "status broke" >&2; exit 128;; esac\nexec "{real}" "$@"')
        out = self.reap()
        (self.bin / 'git').unlink()
        self.assertIn('KEEP  feature/15-status', out)
        self.assertIn('git status failed', out)
        self.assertIn('status broke', self.stderr)
        self.assertEqual(self.removal_targets(), [])


if __name__ == '__main__':
    unittest.main()
