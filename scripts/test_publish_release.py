import hashlib
import os
import re
from pathlib import Path
import subprocess
import tempfile
import unittest

SCRIPT = Path(__file__).with_name('publish-release.sh')


class PublishReleaseTests(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.root = Path(self.tmp.name)
        self.dist = self.root / 'dist'
        self.dist.mkdir()
        self.bin = self.root / 'bin'
        self.bin.mkdir()
        gh = self.bin / 'gh'
        gh.write_text('''#!/bin/bash
printf "%s\\n" "$*" >> "$GH_CALL_LOG"
if [[ "$1 $2" == "release view" ]]; then
  [[ -n "${GH_DRAFT_ASSET:-}" ]] || exit 1
  printf 'true\\n'
  if [[ "$*" == *isDraft,assets* ]]; then printf '%s\\n' "$GH_DRAFT_ASSET"; fi
fi
''')
        gh.chmod(0o755)
        self.env = dict(os.environ, PATH=f'{self.bin}:{os.environ["PATH"]}',
                        GH_CALL_LOG=str(self.root / 'gh.log'), GH_DRAFT_ASSET='')

    def tearDown(self):
        self.tmp.cleanup()

    def assets(self, channels):
        names = [f'plexi-macos-arm64{suffix}.tar.gz' for suffix in channels] + ['plexi-installer-macos-arm64']
        for name in names:
            data = name.encode()
            (self.dist / name).write_bytes(data)
            (self.dist / (name + '.sha256')).write_text(f'{hashlib.sha256(data).hexdigest()}  {name}\n')

    def run_publish(self, tag='v0.4.4'):
        return subprocess.run(['bash', str(SCRIPT), tag, str(self.dist)], env=self.env, text=True, capture_output=True)

    def test_beta_and_stable_succeed_without_alpha_artifacts(self):
        self.assets(['', '-beta'])
        for tag in ('v0.4.4-beta.1', 'v0.4.4'):
            with self.subTest(tag=tag):
                result = self.run_publish(tag)
                self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
                self.assertIn(f'release upload {tag} ', (self.root / 'gh.log').read_text())

    def test_beta_and_stable_upload_only_the_required_artifacts(self):
        self.assets(['', '-beta', '-alpha'])
        names = ['plexi-macos-arm64.tar.gz', 'plexi-macos-arm64-beta.tar.gz', 'plexi-installer-macos-arm64']
        paths = ' '.join(str(self.dist / asset) for name in names for asset in (name, name + '.sha256'))
        for tag in ('v0.4.4-beta.1', 'v0.4.4'):
            with self.subTest(tag=tag):
                result = self.run_publish(tag)
                self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
                calls = (self.root / 'gh.log').read_text().splitlines()
                self.assertIn(f'release upload {tag} {paths}', calls)

    def test_bad_checksum_fails_before_gh(self):
        self.assets(['', '-beta'])
        (self.dist / 'plexi-macos-arm64-beta.tar.gz').write_text('corrupt')
        result = self.run_publish()
        self.assertNotEqual(result.returncode, 0)
        self.assertIn('plexi-macos-arm64-beta.tar.gz: FAILED', result.stdout + result.stderr)
        self.assertFalse((self.root / 'gh.log').exists())

    def test_draft_with_alpha_assets_cannot_be_published(self):
        self.assets(['', '-beta'])
        self.env['GH_DRAFT_ASSET'] = 'plexi-macos-arm64-alpha.tar.gz.sha256'
        result = self.run_publish('v0.4.4-beta.1')
        self.assertNotEqual(result.returncode, 0)
        self.assertIn('already contains alpha assets', result.stderr)
        calls = (self.root / 'gh.log').read_text().splitlines()
        self.assertEqual(len(calls), 1)
        self.assertTrue(calls[0].startswith('release view '))

    def test_required_mac_missing_fails_before_gh(self):
        result = self.run_publish()
        self.assertNotEqual(result.returncode, 0)
        self.assertIn('macos-arm64', result.stderr)
        self.assertFalse((self.root / 'gh.log').exists())

    def test_signing_workflow_uses_packaged_channel_archive_names(self):
        workflow = SCRIPT.parent.parent / '.github/workflows/distribution.yml'
        match = re.search(r'--archive "(dist/plexi-.*?)" --expected-authority', workflow.read_text())
        self.assertIsNotNone(match)
        expression = match.group(1).replace('${{ matrix.platform }}', 'macos-arm64')
        lines = re.findall(r'^\s+(archive_suffix=.*)$', workflow.read_text(), re.M)
        self.assertEqual(len(lines), 2)
        for channel, suffix in [('stable', ''), ('beta', '-beta'), ('alpha', '-alpha')]:
            script = 'channel=$1; ' + '; '.join(lines) + '; printf "%s" "' + expression + '"'
            actual = subprocess.check_output(['bash', '-c', script, '_', channel], text=True)
            self.assertEqual(actual, f'dist/plexi-macos-arm64{suffix}.tar.gz')

    def test_alpha_tags_are_source_only(self):
        self.assets(['-alpha'])
        result = self.run_publish('v0.4.4-alpha.1')
        self.assertNotEqual(result.returncode, 0)
        self.assertIn('installed from source', result.stderr)
        self.assertFalse((self.root / 'gh.log').exists())

    def test_release_packaging_excludes_alpha_and_keeps_alpha_verification(self):
        workflow = SCRIPT.parent.parent / '.github/workflows/distribution.yml'
        channels = next(line.strip() for line in workflow.read_text().splitlines()
                        if line.strip().startswith('PACKAGE_CHANNELS:'))
        self.assertEqual(
            channels,
            "PACKAGE_CHANNELS: ${{ (inputs.tag != '' && !contains(inputs.tag, '-alpha.')) && 'stable beta' || 'alpha' }}",
        )


if __name__ == '__main__':
    unittest.main()
