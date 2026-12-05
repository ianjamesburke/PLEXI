"""Build output on a separate volume (stint 1889): never falls back to the Data volume.

Everything runs in throwaway directories with a private CARGO_HOME. The one real
/Volumes path used is a random name that is not mounted.
"""
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import unittest
import uuid

from fake_build_volume import fake_source
from fixture_env import utf8_env

ROOT = Path(__file__).resolve().parents[1]
MOUNTED = {'Build': {'container': 'disk3'}}


class Fixture(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name).resolve()
        self.home, self.volumes, self.repo = self.root / 'home', self.root / 'Volumes', self.root / 'repo'
        for path in (self.home, self.volumes):
            path.mkdir()
        self.env = utf8_env()
        for name in list(self.env):
            if name.startswith(('CARGO_', 'PLEXI_', 'RUSTC_')) or name == 'RUSTFLAGS':
                del self.env[name]
        self.env.update(HOME=str(self.home), CARGO_HOME=str(self.home / '.cargo'),
                        RUSTUP_HOME=os.environ.get('RUSTUP_HOME', str(Path.home() / '.rustup')),
                        CARGO_NET_OFFLINE='true', PLEXI_BUILD_MIN_FREE_BYTES='1',
                        PLEXI_CARGO_LOCK=str(self.root / 'lease/lock'), GIT_CONFIG_GLOBAL=os.devnull,
                        GIT_CONFIG_NOSYSTEM='1', PYTHONDONTWRITEBYTECODE='1')
        self.project(self.repo)

    def project(self, root):
        (root / 'src').mkdir(parents=True)
        (root / '.cargo').mkdir()
        (root / 'scripts').mkdir()
        (root / '.cargo/config.toml').write_text('[build]\ntarget-dir = "target"\n')
        (root / 'Cargo.toml').write_text('[workspace]\n[package]\nname="probe"\nversion="0.1.0"\nedition="2021"\n')
        (root / 'Cargo.lock').write_text('version = 4\n\n[[package]]\nname = "probe"\nversion = "0.1.0"\n')
        (root / 'src/main.rs').write_text('fn main() { println!("probe"); }\n')
        (root / '.gitignore').write_text('/target/\n/worktrees/\n')
        for name in ('build-cache.py', 'build_volume.py', 'cargo-with-lease.sh', 'clean-stale-targets.sh', 'trim-targets.sh'):
            shutil.copyfile(ROOT / 'scripts' / name, root / 'scripts' / name)
        self.git(root, 'init', '-q', '-b', 'alpha')
        self.git(root, 'add', '.')
        self.git(root, 'commit', '-qm', 'base')

    def git(self, cwd, *args):
        return self.call(['git', '-c', 'user.email=t@t', '-c', 'user.name=t', *args], cwd).stdout.strip()

    def call(self, args, cwd=None, ok=True, **env):
        result = subprocess.run([str(a) for a in args], cwd=cwd or self.repo, env={**self.env, **env},
                                capture_output=True, text=True, timeout=120)
        if ok:
            self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        return result

    def configure(self, volume):
        (self.home / '.cargo').mkdir(exist_ok=True)
        (self.home / '.cargo/config.toml').write_text(f'[build]\nbuild-dir = "{volume}/cargo/{{workspace-path-hash}}"\n')

    def install_fake(self, mounted=MOUNTED):
        (self.repo / 'scripts/build_volume.py').write_text(fake_source(self.volumes, mounted))

    def mount(self):
        """A working build volume."""
        self.volume = self.volumes / 'Build'
        self.volume.mkdir()
        self.configure(self.volume)
        self.install_fake()
        return self.volume

    def volume_cli(self, *args, ok=True, cwd=None, **env):
        return self.call([sys.executable, self.repo / 'scripts/build_volume.py', *args], cwd, ok, **env)

    def build(self, tree):
        """A lane build through the lease; returns its build dir."""
        self.call(['bash', self.repo / 'scripts/cargo-with-lease.sh', 'cargo', 'build', '-q'], tree)
        data = self.call(['cargo', 'metadata', '--no-deps', '--format-version', '1'], tree).stdout
        return Path(json.loads(data)['build_directory'])

    def worktree(self, name):
        path = self.repo / 'worktrees' / name
        self.git(self.repo, 'worktree', 'add', '-q', '-b', name, str(path))
        return path


class Refusal(Fixture):
    def assert_refused(self, *says):
        """Neither a slot run nor a lane build starts its command, and nothing is written."""
        marker = self.root / 'built'
        command = [sys.executable, '-c', f'import pathlib; pathlib.Path({str(marker)!r}).touch()']
        before = sorted(self.root.rglob('*'))
        for wrapper in ([sys.executable, self.repo / 'scripts/build-cache.py', 'task-1'],
                        ['bash', self.repo / 'scripts/cargo-with-lease.sh']):
            result = self.call([*wrapper, *command], ok=False)
            self.assertNotEqual(result.returncode, 0, wrapper)
            for text in says:
                self.assertIn(text, result.stderr)
            self.assertEqual(sorted(self.root.rglob('*')), before, 'a refusal writes nothing')

    def test_unmounted_volume(self):
        missing = Path('/Volumes') / f'PlexiTest-{uuid.uuid4().hex}'
        self.configure(missing)
        self.assert_refused(str(missing), 'not mounted', f'diskutil mount {missing.name}')
        self.assertFalse(missing.exists())

    def test_plain_folder_at_the_mount_point(self):
        (self.volumes / 'Build').mkdir()
        self.configure(self.volumes / 'Build')
        self.install_fake(mounted={})
        self.assert_refused('ordinary folder on the Data volume', 'diskutil mount Build')

    def test_symlink_at_the_mount_point(self):
        (self.root / 'elsewhere').mkdir()
        (self.volumes / 'Build').symlink_to(self.root / 'elsewhere')
        self.configure(self.volumes / 'Build')
        self.install_fake(mounted={})
        self.assert_refused('symlink')

    def test_another_disk_with_the_same_name(self):
        self.mount()
        self.install_fake({'Build': {'container': 'disk9'}})
        self.assert_refused('wrong device', 'disk9', 'expected disk3')

    def test_the_home_device_under_another_mount_point(self):
        self.mount()
        self.install_fake({'Build': {'container': 'disk3', 'device': os.stat(self.home).st_dev}})
        (self.repo / 'scripts/build_volume.py').write_text(
            (self.repo / 'scripts/build_volume.py').read_text().replace(
                'if name not in _FAKE_MOUNTS:', 'if os.path.realpath(path) == os.path.realpath(VOLUMES):\n        return -99\n    if name not in _FAKE_MOUNTS:'))
        self.assert_refused('wrong device', 'home directory')

    def test_a_symlink_on_the_volume_that_leads_back_to_data(self):
        self.mount()
        (self.root / 'elsewhere').mkdir()
        (self.volume / 'cargo').symlink_to(self.root / 'elsewhere')
        self.install_fake()
        # Slots have their own directory; the lane build would follow the link.
        result = self.call(['bash', self.repo / 'scripts/cargo-with-lease.sh', 'true'], ok=False)
        self.assertNotEqual(result.returncode, 0)
        self.assertIn('leads off the volume', result.stderr)
        self.assertEqual(list((self.root / 'elsewhere').iterdir()), [])

    def test_explicit_cache_root_on_an_unmounted_volume(self):
        missing = Path('/Volumes') / f'PlexiTest-{uuid.uuid4().hex}'
        result = self.call([sys.executable, self.repo / 'scripts/build-cache.py', 'task-1', 'true'], ok=False,
                           PLEXI_BUILD_CACHE_ROOT=str(missing / 'cache'))
        self.assertNotEqual(result.returncode, 0)
        self.assertIn('not mounted', result.stderr)


class Unconfigured(Fixture):
    def test_builds_and_slots_stay_where_they_were(self):
        result = self.call(['bash', self.repo / 'scripts/cargo-with-lease.sh', 'cargo', 'build', '-q'])
        self.assertIn('volume=none', result.stderr)
        self.assertTrue((self.repo / 'target/debug/deps').is_dir())
        out = self.call([sys.executable, self.repo / 'scripts/build-cache.py', 'task-1', 'true']).stdout
        self.assertIn(f'slot={self.home}/.cache/plexi-build/', out)
        self.assertEqual(self.volume_cli('path', self.repo).stdout, '')
        self.volume_cli('remove', self.repo)
        self.assertTrue((self.repo / 'target/debug/deps').is_dir())
        self.assertIn('nothing to sweep', self.volume_cli('sweep', 'delete').stdout)

    def test_a_checkout_on_another_disk_is_not_a_configured_build_volume(self):
        self.install_fake({'External': {'container': 'disk9'}})
        self.volumes.joinpath('External').mkdir()
        self.repo = self.repo.rename(self.volumes / 'External/repo')
        # A nested workspace writes to the checkout's target/, outside itself.
        nested = self.repo / 'tools/nested'
        (nested / 'src').mkdir(parents=True)
        (nested / 'src/lib.rs').write_text('')
        (nested / 'Cargo.toml').write_text('[workspace]\n[package]\nname="nested"\nversion="0.1.0"\nedition="2021"\n')
        for tree in (self.repo, nested):
            result = self.call(['bash', self.repo / 'scripts/cargo-with-lease.sh', 'true'], tree)
            self.assertIn('volume=none', result.stderr)
        out = self.call([sys.executable, self.repo / 'scripts/build-cache.py', 'task-1', 'true']).stdout
        self.assertIn(f'slot={self.home}/.cache/plexi-build/', out)
        self.assertFalse((self.volumes / 'External/plexi-build-dirs').exists())

    def test_a_command_with_no_cargo_project_runs(self):
        shutil.rmtree(self.repo / 'src')
        (self.repo / 'Cargo.toml').unlink()
        self.assertEqual(self.call(['bash', self.repo / 'scripts/cargo-with-lease.sh', 'echo', 'ran']).stdout, 'ran\n')


class Slots(Fixture):
    def slot_build(self):
        out = self.call([sys.executable, self.repo / 'scripts/build-cache.py', 'task-1', 'bash',
                         'scripts/cargo-with-lease.sh', 'cargo', 'build', '-q']).stdout
        return Path(next(line for line in out.splitlines() if 'build-cache: slot=' in line).split('slot=')[1].split()[0])

    def test_slot_intermediates_are_in_the_slot_on_the_volume(self):
        self.mount()
        slot = self.slot_build()
        self.assertTrue(slot.is_relative_to(self.volume / 'plexi-build'), slot)
        self.assertTrue((slot / 'target/debug/deps').is_dir())
        self.assertFalse((self.volume / 'cargo').exists(), 'no per-worktree hash dir')
        self.assertFalse((self.volume / 'plexi-build-dirs').exists(), 'a slot is not a worktree build dir')
        self.assertFalse((self.home / '.cache').exists())
        self.assertFalse((self.repo / 'target').exists())

    @unittest.skipUnless(sys.platform == 'darwin', 'Time Machine')
    def test_fresh_slot_target_is_excluded_from_backups(self):
        # The temporary directory may be excluded as a whole, so also require the
        # mark Cargo puts on a directory it creates.
        slot = self.slot_build()
        self.call(['/usr/bin/xattr', '-p', 'com.apple.metadata:com_apple_backup_excludeItem', slot / 'target'])
        self.assertIn('[Excluded]', self.call(['/usr/bin/tmutil', 'isexcluded', slot / 'target']).stdout)

    @unittest.skipUnless(sys.platform == 'darwin', 'APFS clone')
    def test_seed_reads_and_writes_build_directories(self):
        self.mount()
        lane = self.worktree('stint-9')
        warm = self.build(self.repo)
        (warm / 'debug/.fingerprint/registry-lib-456').mkdir()
        out = self.call([sys.executable, self.repo / 'scripts/build-cache.py', 'seed-worktree',
                         self.repo / 'target/debug', lane]).stdout
        self.assertIn('seeded worktree target', out)
        build = Path(self.volume_cli('path', lane).stdout.strip())
        self.assertNotEqual(build, warm)
        self.assertTrue((build / 'debug/.fingerprint/registry-lib-456').is_dir())
        self.assertFalse(list((build / 'debug/.fingerprint').glob('probe-*')), 'path packages rebuild')
        self.assertFalse((lane / 'target').exists())
        self.build(lane)


class Cleanup(Fixture):
    def setUp(self):
        super().setUp()
        self.mount()
        self.one, self.two = self.worktree('stint-1'), self.worktree('stint-2')
        self.foreign_project = self.root / 'foreign'
        self.project(self.foreign_project)
        self.main_build, self.one_build, self.two_build = map(self.build, (self.repo, self.one, self.two))
        self.foreign_build = self.build(self.foreign_project)
        self.everything = {self.main_build, self.one_build, self.two_build, self.foreign_build}
        self.assertEqual(len(self.everything), 4)

    def assert_gone(self, *gone):
        self.assertEqual({path for path in self.everything if not path.exists()}, set(gone))

    def test_lane_build_keeps_intermediates_off_the_worktree(self):
        self.assertTrue((self.one / 'target/debug/probe').is_file())
        for name in ('deps', 'incremental'):
            self.assertFalse((self.one / 'target/debug' / name).exists())

    def test_remove_takes_only_that_worktrees_dir(self):
        self.volume_cli('remove', self.one)
        self.assert_gone(self.one_build)

    def test_a_directory_without_its_own_project_never_reaches_the_main_checkout(self):
        (self.one / 'Cargo.toml').unlink()  # Cargo would now resolve the main checkout's
        self.assertEqual(self.volume_cli('path', self.one).stdout, '')
        self.volume_cli('remove', self.one)
        self.assert_gone()

    def test_a_callers_environment_cannot_redirect_a_removal(self):
        self.volume_cli('remove', self.one, CARGO_BUILD_BUILD_DIR=str(self.two_build), CARGO_TARGET_DIR=str(self.two_build))
        self.assert_gone(self.one_build)

    def test_a_build_dir_shared_by_worktrees_is_never_removed(self):
        (self.home / '.cargo/config.toml').write_text(f'[build]\nbuild-dir = "{self.volume}/cargo"\n')
        result = self.volume_cli('remove', self.one, ok=False)
        self.assertNotEqual(result.returncode, 0)
        self.assertIn('workspace-path-hash', result.stderr)
        self.assert_gone()

    def test_sweep_is_a_dry_run_then_removes_only_dirs_of_gone_worktrees(self):
        self.git(self.repo, 'worktree', 'remove', '--force', str(self.one))
        out = self.volume_cli('sweep').stdout
        self.assertIn(f'would remove build dir={self.one_build}', out)
        self.assert_gone()
        shutil.rmtree(self.foreign_project)  # another project's gone checkout stays its own business
        self.volume_cli('sweep', 'delete')
        self.assert_gone(self.one_build)
        self.assertIn('removed=0', self.volume_cli('sweep', 'delete').stdout)

    def test_sweep_keeps_a_missing_worktree_git_still_registers(self):
        shutil.rmtree(self.one)
        self.volume_cli('sweep', 'delete')
        self.assert_gone()

    def test_sweep_refuses_a_record_that_points_elsewhere(self):
        self.git(self.repo, 'worktree', 'remove', '--force', str(self.one))
        for record in (self.volume / 'plexi-build-dirs').glob('*.json'):
            entry = json.loads(record.read_text())
            if entry['build'] == str(self.one_build):
                entry['build'] = str(self.two_build)
                record.write_text(json.dumps(entry))
        self.volume_cli('sweep', 'delete')
        self.assert_gone()

    def stub_gh(self, rows):
        stub = self.root / 'bin/gh'
        stub.parent.mkdir()
        stub.write_text(f"#!/bin/sh\nprintf '{rows}'\n")
        stub.chmod(0o755)
        return {'PATH': f'{stub.parent}{os.pathsep}{self.env["PATH"]}'}

    def test_clean_stale_removes_the_merged_worktrees_build_dir(self):
        shutil.rmtree(self.one / 'target')  # no target/ left: the build dir alone still counts
        self.call(['bash', self.repo / 'scripts/clean-stale-targets.sh'], **self.stub_gh('stint-1\\tMERGED\\nstint-2\\tOPEN\\n'))
        self.assert_gone(self.one_build)
        self.assertTrue((self.two / 'target').is_dir())

    def test_clean_stale_with_the_volume_unmounted_still_cleans_target_and_says_so(self):
        self.install_fake(mounted={})
        result = self.call(['bash', self.repo / 'scripts/clean-stale-targets.sh'], **self.stub_gh('stint-1\\tMERGED\\n'))
        self.assertIn('ordinary folder', result.stderr)
        self.assertFalse((self.one / 'target').exists())
        self.assert_gone()

    def test_trim_removes_debug_output_in_both_places(self):
        self.call(['bash', self.repo / 'scripts/trim-targets.sh', 'dry-run'])
        self.assertTrue((self.one_build / 'debug').is_dir())
        self.call(['bash', self.repo / 'scripts/trim-targets.sh'])
        for build in (self.main_build, self.one_build, self.two_build):
            self.assertFalse((build / 'debug').exists())
        self.assertFalse((self.one / 'target/debug').exists())
        self.assertTrue((self.foreign_build / 'debug').is_dir())


if __name__ == '__main__':
    unittest.main()
