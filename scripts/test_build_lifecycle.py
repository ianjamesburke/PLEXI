"""Build-cache ownership, leases and real-Cargo cache controls."""
from contextlib import redirect_stdout
import fcntl
import importlib.util
import io
import json
import os
from pathlib import Path
import shutil
import signal
import subprocess
import sys
import tempfile
import time
import unittest
from unittest import mock

from fixture_env import utf8_env

ROOT = Path(__file__).resolve().parents[1]

def module(name):
    spec = importlib.util.spec_from_file_location(name, ROOT / 'scripts' / f'{name}.py')
    result = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(result)
    return result

CACHE = module('build-cache')

@unittest.skipUnless(sys.platform == 'darwin', 'APFS clone requires macOS')
class WorktreeTargetSeed(unittest.TestCase):
    def setUp(self):
        build_dir = ROOT / 'target'
        build_dir.mkdir(exist_ok=True)
        temp = tempfile.TemporaryDirectory(prefix='seed-worktree-test-', dir=build_dir)
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name)
        self.worktree = self.root / 'worktree'
        self.worktree.mkdir()
        (self.worktree / 'Cargo.lock').write_text(
            '[[package]]\nname = "plexi"\nversion = "0.1.0"\n'
        )
        self.source = self.root / 'warm' / 'debug'
        for name in ('plexi-123', 'registry-lib-456'):
            fingerprint = self.source / '.fingerprint' / name
            fingerprint.mkdir(parents=True)
            (fingerprint / 'lib').write_text(name)
        self.target = self.worktree / 'target'

    def seed(self, prefix=()):
        result = subprocess.run(
            [*prefix, sys.executable, str(ROOT / 'scripts' / 'build-cache.py'),
             'seed-worktree', str(self.source), str(self.worktree)],
            env={**os.environ, 'PLEXI_BUILD_MIN_FREE_BYTES': '1',
                 'PLEXI_BUILD_CACHE_ROOT': str(self.root / 'cache')},
            capture_output=True, text=True, timeout=30,
        )
        return result

    def seed_output(self):
        result = self.seed()
        self.assertEqual(result.returncode, 0, result.stderr)
        return result.stdout

    @unittest.skipUnless(shutil.which('wtp'), 'wtp is required to exercise post_create')
    def test_wtp_add_seeds_from_the_main_checkout_or_reports_busy(self):
        main = self.root / 'main checkout'
        main.mkdir()
        for command in (['init', '-b', 'alpha'], ['config', 'core.hooksPath', '/dev/null']):
            subprocess.run(['git', *command], cwd=main, capture_output=True, check=True, timeout=10)
        shutil.copyfile(ROOT / '.wtp.yml', main / '.wtp.yml')
        shutil.copyfile(self.worktree / 'Cargo.lock', main / 'Cargo.lock')
        subprocess.run(['git', 'add', '.wtp.yml', 'Cargo.lock'], cwd=main,
                       capture_output=True, check=True, timeout=10)
        subprocess.run(['git', '-c', 'user.name=Fixture', '-c', 'user.email=fixture@example.test',
                        'commit', '-m', 'Worktree hook fixture'], cwd=main,
                       capture_output=True, check=True, timeout=10)
        (main / 'scripts').mkdir()
        for name in ('build-cache.py', 'build_volume.py'):
            shutil.copyfile(ROOT / 'scripts' / name, main / 'scripts' / name)
        warm = main / 'target' / 'debug'
        warm.parent.mkdir()
        self.source.rename(warm)

        with (warm / '.cargo-build-lock').open('wb') as lock:
            for branch in ('idle', 'busy'):
                with self.subTest(branch=branch):
                    if branch == 'busy':
                        fcntl.flock(lock, fcntl.LOCK_EX)
                    result = subprocess.run(['wtp', 'add', '-b', branch, 'alpha'], cwd=main,
                                            env={**os.environ, 'PLEXI_BUILD_MIN_FREE_BYTES': '1'},
                                            capture_output=True, text=True, timeout=30)
                    output = result.stdout + result.stderr
                    self.assertEqual(result.returncode, 0, output)
                    debug = main / 'worktrees' / branch / 'target' / 'debug'
                    if branch == 'idle':
                        self.assertIn('seeded worktree target', output)
                        self.assertTrue((debug / '.fingerprint' / 'registry-lib-456').is_dir())
                        self.assertFalse((debug / '.fingerprint' / 'plexi-123').exists())
                    else:
                        self.assertRegex(output, r'warm target busy[^\n]*first build will be cold')
                        self.assertFalse(debug.exists())

    def test_seeds_empty_target_and_invalidates_only_path_packages(self):
        self.target.mkdir()
        self.assertIn('seeded worktree target', self.seed_output())
        fingerprints = self.target / 'debug' / '.fingerprint'
        registry_artifact = fingerprints / 'registry-lib-456' / 'lib'
        self.assertEqual(registry_artifact.read_text(), 'registry-lib-456')
        self.assertFalse((fingerprints / 'plexi-123').exists())
        registry_artifact.write_text('worktree')
        self.assertEqual((self.source / '.fingerprint' / 'registry-lib-456' / 'lib').read_text(),
                         'registry-lib-456')

    def test_missing_warm_target_is_a_no_op(self):
        shutil.rmtree(self.source)
        self.assertRegex(self.seed_output(), r'no warm target[^\n]*first build will be cold')
        self.assertFalse(self.target.exists())

    def test_disk_floor_reserves_seed_size(self):
        output = io.StringIO()
        with mock.patch.dict(os.environ, {'PLEXI_BUILD_MIN_FREE_BYTES': '99'}), \
                mock.patch.object(CACHE, 'free_bytes', return_value=100), redirect_stdout(output):
            CACHE.seed_worktree(self.source, self.worktree)
        self.assertRegex(output.getvalue(), r'low disk space[^\n]*PLEXI_BUILD_MIN_FREE_BYTES=99; first build will be cold')
        self.assertFalse(self.target.exists())

    def test_non_apfs_volume_is_a_no_op(self):
        output = io.StringIO()
        with mock.patch.object(CACHE.subprocess, 'run', return_value=subprocess.CompletedProcess([], 1)), \
                redirect_stdout(output):
            CACHE.seed_worktree(self.source, self.worktree)
        self.assertIn('same APFS volume; first build will be cold', output.getvalue())
        self.assertFalse(self.target.exists())

    def test_busy_warm_target_is_a_no_op(self):
        with (self.source / '.cargo-build-lock').open('wb') as lock:
            fcntl.flock(lock, fcntl.LOCK_EX)
            self.assertIn('warm target busy', self.seed_output())
        self.assertFalse(self.target.exists())

    def test_existing_target_is_preserved(self):
        self.target.mkdir()
        (self.target / 'existing').write_text('keep')
        self.assertIn('target already populated', self.seed_output())
        self.assertEqual(list(self.target.iterdir()), [self.target / 'existing'])
        self.assertEqual((self.target / 'existing').read_text(), 'keep')

    def test_interrupted_copy_cleans_staging_and_seed_can_retry(self):
        run = subprocess.run

        def interrupted_copy(command, **kwargs):
            if command[0] != '/bin/cp':
                return run(command, **kwargs)
            partial = Path(command[-1]) / '.fingerprint' / 'partial'
            partial.mkdir(parents=True)
            (partial / 'lib').write_text('incomplete')
            raise subprocess.CalledProcessError(-signal.SIGINT, command)

        with mock.patch.dict(os.environ, {'PLEXI_BUILD_MIN_FREE_BYTES': '1'}), \
                mock.patch.object(CACHE.subprocess, 'run', side_effect=interrupted_copy):
            with self.assertRaises(subprocess.CalledProcessError) as error:
                CACHE.seed_worktree(self.source, self.worktree)
        self.assertEqual(error.exception.returncode, -signal.SIGINT)
        self.assertEqual(list(self.target.glob('*')), [])
        self.assertIn('seeded worktree target', self.seed_output())
        self.assertEqual(list(self.target.iterdir()), [self.target / 'debug'])

    def test_sandboxed_seed_refuses_symlinked_target(self):
        referent = self.root / 'outside-target'
        referent.mkdir()
        self.target.symlink_to(referent, target_is_directory=True)
        profile = f'(version 1) (allow default) (deny file-write* (subpath {json.dumps(str(referent))}))'
        result = self.seed(('/usr/bin/sandbox-exec', '-p', profile))
        if result.stderr.strip() == 'sandbox-exec: sandbox_apply: Operation not permitted':
            # Codex's Seatbelt sandbox forbids nesting another profile. Keep
            # the referent read-only and exercise the same pre-copy refusal.
            referent.chmod(0o555)
            self.addCleanup(referent.chmod, 0o755)
            result = self.seed()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn('target already populated', result.stdout)
        self.assertEqual(self.target.readlink(), referent)
        self.assertEqual(list(referent.iterdir()), [])

    def build_seed_fixture(self, project):
        env = dict(os.environ)
        for key in ('CARGO_TARGET_DIR', 'CARGO_BUILD_TARGET_DIR', 'CARGO_BUILD_BUILD_DIR',
                    'CARGO_BUILD_DIR', 'CARGO_BUILD_TARGET', 'CARGO_ENCODED_RUSTFLAGS',
                    'RUSTFLAGS', 'PLEXI_BUILD_CACHE_SLOT'):
            env.pop(key, None)
        env.update(RUSTC_WRAPPER='', RUSTC_WORKSPACE_WRAPPER='', CARGO_INCREMENTAL='0')
        cargo = ['cargo', 'build', '--offline', '--message-format=json', '--verbose']
        if env.get('PLEXI_CARGO_LOCK'):
            cargo = ['bash', str(ROOT / 'scripts/cargo-with-lease.sh'), '--class', 'short', *cargo]
        result = subprocess.run(cargo, cwd=project, env=env, capture_output=True, text=True, timeout=120)
        self.assertEqual(result.returncode, 0, result.stderr + result.stdout)
        return [json.loads(line) for line in result.stdout.splitlines()], result.stderr

    def warm_seed_fixture(self):
        # A directory source has registry identity in Cargo.lock and requires
        # neither a network connection nor a populated global registry cache.
        dependency = self.root / 'vendor' / 'seed_dependency'
        (dependency / 'src').mkdir(parents=True)
        (dependency / 'Cargo.toml').write_text(
            '[package]\nname="seed_dependency"\nversion="0.1.0"\nedition="2021"\n'
        )
        (dependency / '.cargo-checksum.json').write_text('{"files":{},"package":null}')
        (dependency / 'build.rs').write_text(
            'fn main() {\n'
            '    println!("cargo:rerun-if-changed=build.rs");\n'
            '    let out = std::env::var_os("OUT_DIR").unwrap();\n'
            '    std::fs::write(std::path::Path::new(&out).join("message.txt"), "generated").unwrap();\n'
            '}\n'
        )
        (dependency / 'src/lib.rs').write_text(
            'pub const MESSAGE: &str = include_str!(concat!(env!("OUT_DIR"), "/message.txt"));\n'
        )
        (self.root / '.cargo').mkdir()
        (self.root / '.cargo/config.toml').write_text(
            '[source.crates-io]\nreplace-with = "seed-fixture"\n'
            '[source.seed-fixture]\ndirectory = "vendor"\n'
        )
        warm = self.root / 'warm-project'
        for project, label in ((warm, 'warm'), (self.worktree, 'worktree')):
            (project / 'src').mkdir(parents=True)
            (project / '.cargo').mkdir()
            (project / '.cargo/config.toml').write_text('[build]\ntarget-dir = "target"\nbuild-dir = "target"\n')
            (project / 'Cargo.toml').write_text(
                '[workspace]\n[package]\nname="seed_probe"\nversion="0.1.0"\nedition="2021"\n'
                '[dependencies]\nseed_dependency="0.1.0"\n'
            )
            (project / 'src/main.rs').write_text(
                f'fn main() {{ println!("{label}: {{}}", seed_dependency::MESSAGE); }}\n'
            )
        cold, _ = self.build_seed_fixture(warm)
        shutil.copyfile(warm / 'Cargo.lock', self.worktree / 'Cargo.lock')
        self.source = warm / 'target/debug'
        self.assertIn('seeded worktree target', self.seed_output())
        return cold

    def test_real_cargo_build_reuses_seeded_registry_artifact(self):
        cold = self.warm_seed_fixture()
        seeded, build_output = self.build_seed_fixture(self.worktree)
        for messages, expected in ((cold, {'seed_dependency': False, 'seed_probe': False}),
                                   (seeded, {'seed_dependency': True, 'seed_probe': False})):
            freshness = {message['target']['name']: message['fresh'] for message in messages
                         if message['reason'] == 'compiler-artifact'
                         and message['target']['kind'] in (['lib'], ['bin'])}
            self.assertEqual(freshness, expected, build_output)
        executable = self.target / 'debug/seed_probe'
        output = subprocess.check_output([str(executable)], text=True, timeout=10).strip()
        self.assertEqual(output, 'worktree: generated')
        print('\n'.join(line for line in build_output.splitlines()
                        if line.lstrip().startswith(('Fresh ', 'Compiling ', 'Finished '))), flush=True)
        print(f'seeded debug binary: {output}', flush=True)

    def test_debug_out_dir_reused_from_seeded_build_script(self):
        cold = self.warm_seed_fixture()
        source_out = Path(next(message['out_dir'] for message in cold
                               if message['reason'] == 'build-script-executed'))
        seeded_out = self.target / 'debug' / source_out.relative_to(self.source)
        generated = seeded_out / 'message.txt'
        self.assertEqual(generated.read_text(), 'generated')
        before = generated.stat().st_mtime_ns
        shutil.rmtree(self.source)
        seeded, build_output = self.build_seed_fixture(self.worktree)
        out_dirs = [Path(message['out_dir']) for message in seeded
                    if message['reason'] == 'build-script-executed']
        self.assertEqual(out_dirs, [seeded_out], build_output)
        self.assertEqual(generated.read_text(), 'generated')
        self.assertEqual(generated.stat().st_mtime_ns, before, build_output)


class Lifecycle(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name)
        self.repo = self.root / 'repo'
        self.repo.mkdir()
        self.env = {**utf8_env(), 'PLEXI_BUILD_CACHE_ROOT': str(self.root / 'cache'),
                    # A home config's build-dir is not cleared by unsetting the variable.
                    'CARGO_BUILD_BUILD_DIR': str(self.root / 'target')}
        self.call('git', 'init', '-q')
        self.call('git', '-c', 'user.email=t@t', '-c', 'user.name=t', 'commit', '-qm', 'initial', '--allow-empty')

    def call(self, *args, **kwargs):
        return subprocess.run(args, cwd=kwargs.pop('cwd', self.repo), env=kwargs.pop('env', self.env),
                              capture_output=True, text=True, check=True, **kwargs)

    def test_slots_retain_and_reject_unowned_target(self):
        command = ['python3', str(ROOT / 'scripts/build-cache.py'), 'pr-1',
                   'python3', '-c', 'import os,pathlib; p=pathlib.Path(os.environ["CARGO_TARGET_DIR"]); p.mkdir(exist_ok=True); print(p); (p/"keep").touch()']
        result = self.call(*command)
        target = Path(result.stdout.splitlines()[-1])
        self.assertTrue((target / 'keep').is_file())
        self.assertEqual(self.call(*command).stdout.splitlines()[-1], str(target))
        (target.parent / 'owner').write_text('unknown')
        with self.assertRaises(subprocess.CalledProcessError):
            self.call(*command)
        self.assertTrue((target / 'keep').is_file())

    def test_task_owner_carries_slot_without_claiming_pr_identity(self):
        script = str(ROOT / 'scripts/build-cache.py')
        probe = ['python3', '-c', 'import os; print(os.environ["CARGO_TARGET_DIR"], os.environ.get("PLEXI_BUILD_TEST_CHANNEL", "none"))']
        task = self.call('python3', script, 'task-1164', *probe,
                         env={**self.env, 'PLEXI_BUILD_TEST_CHANNEL': 'pr-999'}).stdout.splitlines()[-1].split()
        candidate = self.call('python3', script, 'pr-42', *probe,
                              env={**self.env, 'PLEXI_BUILD_CACHE_OWNER': 'task-1164'}).stdout.splitlines()[-1].split()
        self.assertEqual(task[0], candidate[0])
        self.assertEqual(task[1], 'none')
        self.assertEqual(candidate[1], 'pr-42')
        with self.assertRaises(subprocess.CalledProcessError):
            self.call('python3', script, 'pr-42', 'true', env={**self.env, 'PLEXI_BUILD_CACHE_OWNER': '../bad'})
        with self.assertRaises(subprocess.CalledProcessError):
            self.call('python3', script, 'pr-²', 'true')

    def test_busy_slots_timeout_and_oversized_retention(self):
        import fcntl
        command = ['python3', str(ROOT / 'scripts/build-cache.py'), 'pr-1', 'true']
        self.call(*command)
        namespace = next((self.root / 'cache').iterdir())
        locks = [(slot / 'lock').open('a+') for slot in namespace.iterdir() if slot.is_dir()]
        try:
            for lock in locks:
                fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
            with self.assertRaises(subprocess.CalledProcessError):
                self.call(*command, env={**self.env, 'PLEXI_BUILD_CACHE_TIMEOUT': '0'})
        finally:
            for lock in locks:
                lock.close()
        self.call(*command, env={**self.env, 'PLEXI_BUILD_CACHE_MAX_BYTES': '0'})

    def test_free_space_floor_refuses_before_the_build_command(self):
        # A floor above any real disk forces the refusal without filling one.
        marker = self.root / 'built'
        command = ['python3', str(ROOT / 'scripts/build-cache.py'), 'pr-1',
                   'python3', '-c', f'import pathlib; pathlib.Path({str(marker)!r}).touch()']
        result = subprocess.run(command, cwd=self.repo, capture_output=True, text=True,
                                env={**self.env, 'PLEXI_BUILD_MIN_FREE_BYTES': str(10**18)})
        self.assertNotEqual(result.returncode, 0)
        self.assertFalse(marker.exists(), 'the build command must not start')
        self.assertIn('free', result.stderr)
        self.assertIn('floor', result.stderr)
        self.assertIn('just clean-stale-targets', result.stderr)

    def test_free_space_floor_names_volume_free_and_floor(self):
        with self.assertRaises(CACHE.DiskFloorError) as raised:
            CACHE.require_free_space(self.root, floor=12 * 1024**3, free=3 * 1024**3)
        message = str(raised.exception)
        self.assertIn(str(self.root), message)
        self.assertIn('3.0 GiB free', message)
        self.assertIn('floor 12.0 GiB', message)
        CACHE.require_free_space(self.root, floor=12 * 1024**3, free=13 * 1024**3)

    def _slot(self, namespace, index, payload, age, artifact=True):
        slot = self.root / 'cache' / namespace / f'slot-{index}'
        (slot / 'target' / 'debug').mkdir(parents=True)
        (slot / 'owner').write_text(CACHE.MARKER)
        (slot / 'target' / 'debug' / 'deps.bin').write_bytes(b'x' * payload)
        if artifact:
            (slot / 'target' / 'release').mkdir()
            (slot / 'target' / 'release' / 'plexi').write_bytes(b'b' * 10)
        record = slot / 'last-channel'
        record.write_text(f'pr-{index}')
        os.utime(record, (age, age))
        return slot

    def test_total_cap_prunes_oldest_unleased_slots_and_keeps_artifacts(self):
        import fcntl
        oldest = self._slot('ns-a', 0, 1000, 100)
        leased = self._slot('ns-a', 1, 1000, 50)
        newer = self._slot('ns-b', 0, 1000, 200)
        current = self._slot('ns-b', 1, 1000, 300)
        lock = (leased / 'lock').open('a+')
        self.addCleanup(lock.close)
        fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
        CACHE.prune_to_cap(self.root / 'cache', cap=3100, keep=current)
        self.assertFalse((oldest / 'target' / 'debug').exists(), 'oldest unleased slot pruned first')
        self.assertTrue((leased / 'target' / 'debug' / 'deps.bin').exists(), 'a live lease is never pruned')
        self.assertTrue((newer / 'target' / 'debug' / 'deps.bin').exists(), 'stops once under the cap')
        self.assertTrue((current / 'target' / 'debug' / 'deps.bin').exists())
        for slot in (oldest, leased, newer, current):
            self.assertTrue((slot / 'target' / 'release' / 'plexi').exists(), 'release artifacts survive')

    def test_default_cap_fits_two_warm_lanes_and_floor_stays_12_gib(self):
        self.assertEqual(CACHE.DEFAULT_TOTAL_MAX_BYTES, 64 * 1024**3)
        self.assertEqual(CACHE.DEFAULT_MIN_FREE_BYTES, 12 * 1024**3)

    def test_oversized_slot_keeps_its_release_artifact(self):
        slot = self._slot('ns-a', 0, 1000, 100)
        CACHE.prune_slot(slot)
        self.assertFalse((slot / 'target' / 'debug').exists())
        self.assertEqual((slot / 'target' / 'release' / 'plexi').read_bytes(), b'b' * 10)

    def test_prune_skips_a_slot_reached_through_a_symlinked_namespace(self):
        outside = self.root / 'outside'
        foreign = outside / 'slot-0'
        (foreign / 'target' / 'debug').mkdir(parents=True)
        (foreign / 'owner').write_text(CACHE.MARKER)
        (foreign / 'target' / 'debug' / 'deps.bin').write_bytes(b'x' * 1000)
        (self.root / 'cache').mkdir(exist_ok=True)
        (self.root / 'cache' / 'ns-link').symlink_to(outside)
        current = self._slot('ns-a', 0, 10, 300)
        CACHE.prune_to_cap(self.root / 'cache', cap=1, keep=current)
        self.assertTrue((foreign / 'target' / 'debug' / 'deps.bin').exists(),
                        'nothing outside the cache root is pruned')

    def test_invalid_overrides_are_rejected_by_name_before_the_command(self):
        marker = self.root / 'built'
        command = ['python3', str(ROOT / 'scripts/build-cache.py'), 'pr-1',
                   'python3', '-c', f'import pathlib; pathlib.Path({str(marker)!r}).touch()']
        for name in ('PLEXI_BUILD_MIN_FREE_BYTES', 'PLEXI_BUILD_CACHE_TOTAL_MAX_BYTES'):
            for value in ('abc', '0', '-5'):
                result = subprocess.run(command, cwd=self.repo, capture_output=True, text=True,
                                        env={**self.env, name: value})
                self.assertNotEqual(result.returncode, 0, f'{name}={value}')
                self.assertIn(name, result.stderr, f'{name}={value}')
                self.assertFalse(marker.exists(), f'{name}={value} must not start the build')

    def test_sizing_tolerates_a_file_another_build_removes(self):
        from unittest import mock
        slot = self._slot('ns-a', 0, 1000, 100)
        (slot / 'target' / 'debug' / 'gone.bin').write_bytes(b'y' * 500)
        real = os.lstat
        def vanishing(path, *args, **kwargs):
            if str(path).endswith('gone.bin'):
                raise FileNotFoundError(path)
            return real(path, *args, **kwargs)
        with mock.patch.object(CACHE.os, 'lstat', side_effect=vanishing):
            self.assertEqual(CACHE.tree_bytes(slot / 'target'), 1000 + 10)

    def test_floor_check_failure_is_named(self):
        from unittest import mock
        with mock.patch.object(CACHE.shutil, 'disk_usage', side_effect=OSError(5, 'Input/output error')):
            with self.assertRaises(CACHE.DiskFloorError) as raised:
                CACHE.require_free_space(self.root, floor=1)
        self.assertIn('floor check failed', str(raised.exception))

    def test_lease_records_queue_execution_and_failure(self):
        env = {**self.env, 'PLEXI_CARGO_LOCK': str(self.root / 'lease'),
               'PLEXI_BUILD_TELEMETRY': str(self.root / 'telemetry')}
        env.pop('PLEXI_CARGO_LOCK_HELD', None)
        self.call('bash', str(ROOT / 'scripts/cargo-with-lease.sh'), 'true', env=env)
        events = [json.loads(line) for line in (self.root / 'telemetry').read_text().splitlines()]
        self.assertEqual([event['event'] for event in events], ['request', 'acquire', 'finish'])
        self.assertEqual(events[-1]['result'], 0)
        self.call('bash', str(ROOT / 'scripts/cargo-with-lease.sh'), 'true',
                  env={**env, 'PLEXI_BUILD_TELEMETRY': str(self.root / 'missing/telemetry')})
        self.assertGreaterEqual(events[-1]['execution_seconds'], 0)
        with self.assertRaises(subprocess.CalledProcessError):
            self.call('bash', str(ROOT / 'scripts/cargo-with-lease.sh'), 'false', env=env)
        self.assertEqual(json.loads((self.root / 'telemetry').read_text().splitlines()[-1])['result'], 1)

    # --- Permit queueing (stint 1250) -------------------------------------
    # Permits 0 and 1 are general; permit 2 (`<lock>.short`) is short-only.
    # Full jobs may use both general permits (PLEXI_CARGO_FULL_PERMITS=2, the default).

    LEASE = str(ROOT / 'scripts/cargo-with-lease.sh')
    # A short job must start within this many seconds while a full job holds
    # the lease. Generous for loaded CI, still far below the 900 s default queue.
    SHORT_START_BOUND_SECS = 5.0

    def lease_env(self, **extra):
        env = {**self.env, 'PLEXI_CARGO_LOCK': str(self.root / 'permits'),
               'PLEXI_BUILD_TELEMETRY': str(self.root / 'permit-telemetry'),
               'PLEXI_CARGO_LEASE_REPORT_SECS': '1', **extra}
        env.pop('PLEXI_CARGO_LOCK_HELD', None)
        return env

    def start_holder(self, cls, seconds, env):
        """Start a wrapped `sleep` and wait until it owns a permit."""
        args = ['bash', self.LEASE] + (['--class', cls] if cls else []) + ['sleep', str(seconds)]
        proc = subprocess.Popen(args, env=env, cwd=self.repo, stderr=subprocess.DEVNULL,
                                start_new_session=True)
        self.addCleanup(self.reap, proc)
        deadline = time.monotonic() + 10
        while time.monotonic() < deadline:
            if self.holder_record():
                return proc
            time.sleep(0.05)
        self.fail('holder never acquired a permit')

    def holder_record(self):
        for path in self.root.glob('permits*.holder'):
            try:
                return json.loads(path.read_text())
            except (ValueError, OSError):
                continue
        return None

    def reap(self, proc):
        try:
            os.killpg(proc.pid, signal.SIGKILL)
        except (ProcessLookupError, PermissionError):
            pass  # group already gone (PermissionError: macOS, reaped leader)
        proc.wait()

    def run_lease(self, *args, env, timeout=30):
        return subprocess.run(['bash', self.LEASE, *args], env=env, cwd=self.repo, capture_output=True,
                              text=True, timeout=timeout)

    def test_lease_caps_build_jobs_unless_caller_sets_them(self):
        env = self.lease_env()
        env.pop('CARGO_BUILD_JOBS', None)
        expected = str(max(1, (os.cpu_count() or 1) // 3))
        result = self.run_lease('sh', '-c', 'printf %s "$CARGO_BUILD_JOBS"', env=env)
        self.assertEqual(result.stdout, expected, result.stderr)
        result = self.run_lease('sh', '-c', 'printf %s "$CARGO_BUILD_JOBS"', env={**env, 'CARGO_BUILD_JOBS': '7'})
        self.assertEqual(result.stdout, '7', result.stderr)

    def test_short_job_starts_while_full_job_holds_the_lease(self):
        env = self.lease_env()
        self.start_holder(None, 30, env)
        started = time.monotonic()
        result = self.run_lease('--class', 'short', 'true', env=env)
        elapsed = time.monotonic() - started
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertLess(elapsed, self.SHORT_START_BOUND_SECS)
        events = [json.loads(l) for l in (self.root / 'permit-telemetry').read_text().splitlines()]
        short_acquire = [e for e in events if e['event'] == 'acquire' and e['class'] == 'short'][0]
        self.assertEqual(short_acquire['permit'], 2)

    def test_full_jobs_serialize_on_permit_zero_when_confined_and_waiter_names_the_holder(self):
        env = self.lease_env(PLEXI_CARGO_FULL_PERMITS='1')
        self.start_holder('full', 3, env)
        started = time.monotonic()
        result = self.run_lease('true', env=env)  # unmarked call defaults to full
        waited = time.monotonic() - started
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertGreater(waited, 1.5, 'second full job must queue behind the first')
        self.assertIn('waiting', result.stderr)
        self.assertIn('permit 0 held by pid', result.stderr)
        self.assertNotIn('permit 1', result.stderr)
        self.assertIn('class=full', result.stderr)
        self.assertIn('sleep 3', result.stderr)
        self.assertRegex(result.stderr, r'for \d+s')
        events = [json.loads(l) for l in (self.root / 'permit-telemetry').read_text().splitlines()]
        second = [e for e in events if e['event'] == 'acquire' and e['command'] == ['true']][0]
        self.assertEqual((second['class'], second['permit']), ('full', 0))
        self.assertGreater(second['queue_seconds'], 1.5)

    def test_two_full_jobs_run_together_and_a_third_queues(self):
        env = self.lease_env()
        self.start_holder('full', 30, env)
        second = subprocess.Popen(['bash', self.LEASE, 'sleep', '30'], env=env, cwd=self.repo,
                                  stderr=subprocess.DEVNULL, start_new_session=True)
        self.addCleanup(self.reap, second)
        deadline = time.monotonic() + 10
        while time.monotonic() < deadline and len(list(self.root.glob('permits*.holder'))) < 2:
            time.sleep(0.05)
        self.assertEqual(len(list(self.root.glob('permits*.holder'))), 2, 'both permits held by full jobs')
        env_short_timeout = {**env, 'PLEXI_CARGO_LEASE_TIMEOUT_SECS': '1'}
        third = self.run_lease('true', env=env_short_timeout)
        self.assertEqual(third.returncode, 1)
        self.assertIn('permit 0 held by pid', third.stderr)
        self.assertIn('permit 1 held by pid', third.stderr)

    def test_short_job_starts_while_two_full_jobs_hold_both_general_permits(self):
        env = self.lease_env()
        self.start_holder('full', 30, env)
        second = subprocess.Popen(['bash', self.LEASE, 'sleep', '30'], env=env, cwd=self.repo,
                                  stderr=subprocess.DEVNULL, start_new_session=True)
        self.addCleanup(self.reap, second)
        deadline = time.monotonic() + 10
        while time.monotonic() < deadline and len(list(self.root.glob('permits*.holder'))) < 2:
            time.sleep(0.05)
        self.assertEqual(len(list(self.root.glob('permits*.holder'))), 2, 'both general permits held by full jobs')
        started = time.monotonic()
        result = self.run_lease('--class', 'short', 'true', env=env)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertLess(time.monotonic() - started, self.SHORT_START_BOUND_SECS)
        events = [json.loads(l) for l in (self.root / 'permit-telemetry').read_text().splitlines()]
        acquire = [e for e in events if e['event'] == 'acquire' and e['class'] == 'short'][0]
        self.assertEqual(acquire['permit'], 2, 'short-only permit')

    def test_short_job_falls_back_to_a_free_general_permit(self):
        env = self.lease_env()
        self.start_holder('short', 30, env)  # takes the short-only permit
        started = time.monotonic()
        result = self.run_lease('--class', 'short', 'true', env=env)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertLess(time.monotonic() - started, self.SHORT_START_BOUND_SECS)
        events = [json.loads(l) for l in (self.root / 'permit-telemetry').read_text().splitlines()]
        acquires = [e for e in events if e['event'] == 'acquire' and e['command'] == ['true']]
        self.assertIn(acquires[0]['permit'], (0, 1))

    def test_full_job_never_takes_the_short_only_permit(self):
        env = self.lease_env(PLEXI_CARGO_FULL_PERMITS='1', PLEXI_CARGO_LEASE_TIMEOUT_SECS='1')
        self.start_holder('full', 30, env)
        result = self.run_lease('true', env=env)
        self.assertEqual(result.returncode, 1, 'short-only permit is free but a full job must not use it')

    def test_killed_holder_frees_its_permit(self):
        env = self.lease_env(PLEXI_CARGO_FULL_PERMITS='1')  # only permit 0 usable: the freed permit is what lets it in
        holder = self.start_holder('full', 60, env)
        record = self.holder_record()
        os.kill(record['pid'], signal.SIGKILL)  # no trap runs; only the kernel releases the flock
        started = time.monotonic()
        result = self.run_lease('true', env=env)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertLess(time.monotonic() - started, self.SHORT_START_BOUND_SECS)
        self.assertNotIn('held by', result.stderr, 'stale record must not be reported as a live holder')

    def test_timeout_names_the_holder(self):
        env = self.lease_env(PLEXI_CARGO_LEASE_TIMEOUT_SECS='1', PLEXI_CARGO_FULL_PERMITS='1')
        holder = self.start_holder('full', 30, env)
        record = self.holder_record()
        result = self.run_lease('true', env=env)
        self.assertEqual(result.returncode, 1)
        self.assertIn('timed out', result.stderr)
        self.assertIn(f"pid {record['pid']}", result.stderr)
        self.assertIn('sleep 30', result.stderr)
        events = [json.loads(l) for l in (self.root / 'permit-telemetry').read_text().splitlines()]
        self.assertEqual(events[-1]['event'], 'timeout')

    def test_nesting_guard_strips_class_and_runs_directly(self):
        env = self.lease_env()
        result = self.run_lease('bash', self.LEASE, '--class', 'short', 'echo', 'nested-ok', env=env)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(result.stdout.strip(), 'nested-ok')
        events = [json.loads(l) for l in (self.root / 'permit-telemetry').read_text().splitlines()]
        self.assertEqual([e['event'] for e in events], ['request', 'acquire', 'finish'])

    def test_unknown_class_is_rejected(self):
        result = self.run_lease('--class', 'medium', 'true', env=self.lease_env())
        self.assertEqual(result.returncode, 2)
        self.assertIn('--class', result.stderr)

    def test_actual_build_info_reports_compiled_channel_and_cargo_invalidates(self):
        source = (ROOT / 'src/distribution.rs').read_text()
        function = source[source.index('pub fn build_info()'):].split('\n}', 1)[0] + '\n}\n'
        (self.repo / 'Cargo.toml').write_text('[package]\nname="identity_probe"\nversion="0.1.0"\nedition="2021"\n[dependencies]\nserde_json="1"\n')
        (self.repo / 'src').mkdir()
        (self.repo / 'src/main.rs').write_text(function +
            'fn version_text() -> &' + "'static str" + ' { "fixture" }\n'
            'fn build_tag() -> String { "fixture".into() }\n'
            'fn main() { println!("{}", build_info()); }\n')
        env = {**self.env, 'CARGO_TARGET_DIR': str(self.root / 'target'),
               'RUSTC_WRAPPER': '', 'PLEXI_CARGO_LOCK': str(self.root / 'fixture-lease'),
               'CARGO_BUILD_JOBS': '1', 'PLEXI_SOURCE_COMMIT': 'fixture', 'PLEXI_BUILD_ID': 'fixture'}
        for channel in ('pr-1', 'pr-2', None):
            if channel:
                env['PLEXI_BUILD_TEST_CHANNEL'] = channel
            else:
                env.pop('PLEXI_BUILD_TEST_CHANNEL', None)
            self.call('bash', str(ROOT / 'scripts/cargo-with-lease.sh'), 'cargo', 'build', '--offline', env=env)
            info = json.loads(self.call(str(self.root / 'target/debug/identity_probe'), env=env).stdout)
            self.assertEqual(info['test_channel'], channel)

    def test_real_cargo_warm_path_move_and_seed(self):
        (self.repo / 'Cargo.toml').write_text('[package]\nname="cache_probe"\nversion="0.1.0"\nedition="2021"\n')
        (self.repo / 'src').mkdir()
        (self.repo / 'src/main.rs').write_text('fn main() { println!("probe"); }\n')
        target = self.root / 'target'
        env = {**self.env, 'CARGO_TARGET_DIR': str(target), 'RUSTC_WRAPPER': '', 'CARGO_BUILD_JOBS': '1', 'PLEXI_CARGO_LOCK': str(self.root / 'fixture-lease')}
        timings = []
        def build(repo, env):
            started = time.monotonic()
            result = self.call('bash', str(ROOT / 'scripts/cargo-with-lease.sh'), 'cargo', 'build', '--offline', '--message-format=json', cwd=repo, env=env)
            timings.append(time.monotonic() - started)
            return [json.loads(line)['fresh'] for line in result.stdout.splitlines()
                    if json.loads(line).get('reason') == 'compiler-artifact']
        self.assertEqual(build(self.repo, env), [False])
        self.assertEqual(build(self.repo, env), [True])
        other = self.root / 'moved-source'
        shutil.copytree(self.repo, other)
        moved = build(other, env)
        seeded = self.root / 'seeded'
        seed_started = time.monotonic()
        shutil.copytree(target, seeded)
        seed_seconds = time.monotonic() - seed_started
        seeded_result = build(other, {**env, 'CARGO_TARGET_DIR': str(seeded), 'CARGO_BUILD_BUILD_DIR': str(seeded)})
        print(json.dumps({'fixture': 'small real Cargo', 'warm': True, 'moved_fresh': moved, 'seeded_fresh': seeded_result, 'build_seconds_cold_warm_moved_seeded': timings, 'seed_copy_seconds': seed_seconds}))

if __name__ == '__main__':
    unittest.main()
