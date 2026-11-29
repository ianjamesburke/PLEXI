"""reap-merged-worktrees.sh: never removes live work. Local fixtures, stubbed gh, real Git removal."""
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import unittest

SCRIPT = Path(__file__).resolve().parent / 'reap-merged-worktrees.sh'
CLASSIFIER = SCRIPT.parent / 'cleanup-ignored.py'

# Resolves a name as wtp 2.10.3 `remove` does (cmd/wtp/remove.go): the first
# listed worktree whose branch, basename or path under worktrees/ matches. Reap
# must not remove by name; this is here so a return to that fails these tests.
WTP_STUB = """
import os, subprocess, sys
name = sys.argv[2]
def git(*args):
    return subprocess.run(['git', '-C', os.environ['FIXTURE_REPO'], *args], check=True, capture_output=True, text=True).stdout
blocks = [b.splitlines() for b in git('worktree', 'list', '--porcelain').strip().split('\\n\\n')]
base = blocks[0][0].removeprefix('worktree ') + '/worktrees'
for block in blocks[1:]:
    path, branch = block[0].removeprefix('worktree '), block[2].removeprefix('branch refs/heads/')
    if name in (branch, os.path.basename(path), os.path.relpath(path, base)):
        git('worktree', 'remove', path)
        git('branch', '-q', '-D', branch)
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
        for source in (SCRIPT, CLASSIFIER):
            (self.repo / 'scripts' / source.name).write_text(source.read_text())
        self.env = {**os.environ, 'PATH': f'{self.bin}{os.pathsep}{os.environ["PATH"]}',
                    'GIT_CONFIG_GLOBAL': os.devnull, 'GIT_CONFIG_NOSYSTEM': '1',
                    'PRS_FILE': str(root / 'prs.tsv'), 'FIXTURE_REPO': str(self.repo)}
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

    def branches(self):
        return self.git(self.repo, 'for-each-ref', '--format=%(refname:short)', 'refs/heads').split()

    def assert_kept(self, path, branch):
        """At its own path, registered there, whole, and with its branch."""
        self.assertTrue((path / 'base.txt').is_file())
        self.assertIn(f'worktree {path}', self.git(self.repo, 'worktree', 'list', '--porcelain').splitlines())
        self.assertIn(branch, self.branches())
        self.assertFalse(path.with_name(f'{path.name}.reaping').exists())

    def assert_removed(self, path, branch):
        self.assertFalse(path.exists())
        self.assertFalse(path.with_name(f'{path.name}.reaping').exists())
        self.assertNotIn(str(path), self.git(self.repo, 'worktree', 'list', '--porcelain'))
        self.assertNotIn(branch, self.branches())

    def test_dirty_tree_is_kept(self):
        path = self.worktree('feature/1-dirty', True)
        self.pr('feature/1-dirty', 'MERGED', self.git(path, 'rev-parse', 'HEAD'))
        (path / 'wip.txt').write_text('uncommitted')
        out = self.reap()
        self.assertIn('KEEP  feature/1-dirty', out)
        self.assert_kept(path, 'feature/1-dirty')

    def test_no_commits_and_no_pr_is_kept(self):
        path = self.worktree('feature/2-empty', False)
        out = self.reap()
        self.assertIn('KEEP  feature/2-empty', out)
        self.assertIn('no commits of its own', out)
        self.assert_kept(path, 'feature/2-empty')

    def test_no_commits_with_old_merged_pr_of_same_name_is_kept(self):
        path = self.worktree('feature/3-reused', False)
        self.pr('feature/3-reused', 'MERGED', 'f' * 40)
        self.reap()
        self.assert_kept(path, 'feature/3-reused')

    def test_clean_merged_pr_is_removed(self):
        path = self.worktree('feature/4-done', True)
        self.pr('feature/4-done', 'MERGED', self.git(path, 'rev-parse', 'HEAD'))
        out = self.reap()
        self.assertIn('reap  feature/4-done', out)
        self.assert_removed(path, 'feature/4-done')
        self.assertNotIn('branch.feature/4-done', self.git(self.repo, 'config', '--list'))

    def test_dry_run_removes_nothing(self):
        path = self.merged_worktree('feature/4-dry')
        self.assertIn('REAP  feature/4-dry', self.reap('dry-run'))
        self.assert_kept(path, 'feature/4-dry')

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
        self.ignored_file(path, 'notes/key.secret')
        self.ignored_file(path, 'target/debug/out')
        out = self.reap()
        self.assertIn('KEEP  feature/5-ignored', out)
        self.assertIn('          .stint/\n          notes/\n', out)
        self.assertNotIn('target/', out)
        self.assert_kept(path, 'feature/5-ignored')

    def test_only_generated_artifacts_is_removed(self):
        path = self.merged_worktree('feature/6-generated')
        self.ignored_file(path, 'target/debug/out')
        out = self.reap()
        self.assertIn('reap  feature/6-generated', out)
        self.assert_removed(path, 'feature/6-generated')

    def test_failing_classifier_keeps_the_worktree(self):
        path = self.merged_worktree('feature/7-unclassified')
        (self.repo / 'scripts' / CLASSIFIER.name).write_text('raise SystemExit("classifier broke")\n')
        out = self.reap()
        self.assertIn('KEEP  feature/7-unclassified', out)
        self.assertIn('could not be classified', out)
        self.assert_kept(path, 'feature/7-unclassified')

    # Removal targets the exact path that passed the gates.

    def test_removal_never_reaches_a_worktree_that_shares_the_name(self):
        other = self.worktree('feature/stint-old', True)
        self.ignored_file(other, 'only-copy.secret')
        done = self.merged_worktree('stint-old')
        listed = self.git(self.repo, 'worktree', 'list', '--porcelain')
        self.assertLess(listed.index(f'worktree {other}\n'), listed.index(f'worktree {done}\n'))
        self.assertIn('reap  stint-old', self.reap())
        self.assert_kept(other, 'feature/stint-old')
        self.assertTrue((other / 'only-copy.secret').is_file())
        self.assert_removed(done, 'stint-old')

    def test_directory_that_is_not_a_worktree_is_kept(self):
        plain = self.repo / 'worktrees/feature/plain'
        plain.mkdir(parents=True)
        self.assertIn('KEEP  feature/plain  (not a registered worktree path)', self.reap())
        self.assertTrue(plain.is_dir())

    def test_locked_worktree_is_kept(self):
        path = self.merged_worktree('feature/8-locked')
        self.git(self.repo, 'worktree', 'lock', str(path))
        self.assertIn('could not be moved aside', self.reap())
        self.assert_kept(path, 'feature/8-locked')

    # Changes between classification and removal.

    def after_scan(self, number, code):
        """Run `code` as scan `number` of a worktree ends. Scan 1 is the gate, scan 2 the check before removal.

        `origin` is the worktree's own path, `here` where the scan saw it.
        """
        scripts = self.repo / 'scripts'
        shutil.copy(CLASSIFIER, scripts / 'real-classifier.py')
        (scripts / CLASSIFIER.name).write_text(f"""
from pathlib import Path
import subprocess, sys
here = Path(sys.argv[1])
origin = Path(str(here).removesuffix('.reaping'))
subprocess.run([sys.executable, {str(scripts / 'real-classifier.py')!r}, sys.argv[1]], check=True)
count = Path({str(self.bin)!r}) / 'scans'
scan = int(count.read_text()) + 1 if count.exists() else 1
count.write_text(str(scan))
if scan == {number}:
    {code}
""")

    def test_ignored_file_written_after_the_scan_is_kept(self):
        path = self.merged_worktree('feature/9-late')
        self.after_scan(1, "(here / 'late.secret').write_text('only copy')")
        out = self.reap()
        self.assertIn('KEEP  feature/9-late', out)
        self.assertIn('changed after the checks: holds ignored files', out)
        self.assertEqual((path / 'late.secret').read_text(), 'only copy')
        self.assert_kept(path, 'feature/9-late')

    def test_edit_made_after_the_scan_is_kept(self):
        path = self.merged_worktree('feature/10-edit')
        self.after_scan(1, "(here / 'base.txt').write_text('edited')")
        self.assertIn('changed after the checks: uncommitted', self.reap())
        self.assertEqual((path / 'base.txt').read_text(), 'edited')
        self.assert_kept(path, 'feature/10-edit')

    def test_commit_made_after_the_scan_is_kept(self):
        path = self.merged_worktree('feature/11-commit')
        self.after_scan(1, "subprocess.run(['git', '-C', str(here), '-c', 'user.email=t@t', '-c', 'user.name=t', "
                           "'commit', '-q', '--allow-empty', '-m', 'late'], check=True)")
        self.assertIn('changed after the checks: HEAD moved', self.reap())
        self.assert_kept(path, 'feature/11-commit')

    def test_write_by_path_after_the_last_check_is_never_deleted(self):
        path = self.merged_worktree('feature/12-last')
        self.after_scan(2, "origin.mkdir(exist_ok=True); (origin / 'late.secret').write_text('only copy')")
        self.reap()
        self.assertEqual((path / 'late.secret').read_text(), 'only copy')

    def test_worktree_that_cannot_go_back_is_left_aside_and_reported(self):
        path = self.merged_worktree('feature/13-blocked')
        self.after_scan(2, "origin.mkdir(); (here / 'base.txt').write_text('edited')")
        r = subprocess.run(['bash', str(self.repo / 'scripts' / SCRIPT.name)], env=self.env,
                           capture_output=True, text=True, cwd=self.repo)
        self.assertEqual(r.returncode, 2, r.stderr)
        self.assertIn(f'could not be moved back; inspect {path}.reaping', r.stderr)
        self.assertEqual((Path(f'{path}.reaping') / 'base.txt').read_text(), 'edited')
        self.assertIn('feature/13-blocked', self.branches())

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
        self.assert_kept(path, 'feature/14-newline')

    def test_failing_status_is_kept_and_reported(self):
        path = self.merged_worktree('feature/15-status')
        real = shutil.which('git')
        self.stub('git', f'case " $* " in *" status "*) echo "status broke" >&2; exit 128;; esac\nexec "{real}" "$@"')
        out = self.reap()
        (self.bin / 'git').unlink()
        self.assertIn('KEEP  feature/15-status', out)
        self.assertIn('git status failed', out)
        self.assertIn('status broke', self.stderr)
        self.assert_kept(path, 'feature/15-status')


if __name__ == '__main__':
    unittest.main()
