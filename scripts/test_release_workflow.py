"""Offline guard for the release and hosted-CI workflow triggers and the stable approval gate."""

import json
import os
import re
import subprocess
import tempfile
import unittest
from pathlib import Path

import yaml


ROOT = Path(__file__).resolve().parent.parent
WORKFLOWS = ROOT / ".github/workflows"
GATE = ROOT / "scripts/release-approval-gate.sh"
# Only an explicit prerelease skips the environment; a missing output is gated.
STABLE_ENVIRONMENT = "${{ needs.next-tag.outputs.prerelease != 'true' && 'release-stable' || '' }}"
PUBLISHES = re.compile(r"publish-release\.sh|gh release (create|upload|edit)|action-gh-release")
SIGNS_RELEASE = "secrets.PLEXI_RELEASE_SIGNING_"


def workflow(name):
    return yaml.safe_load((WORKFLOWS / name).read_text())


def all_jobs():
    for path in sorted([*WORKFLOWS.glob("*.yml"), *WORKFLOWS.glob("*.yaml")]):
        for job_id, job in yaml.safe_load(path.read_text())["jobs"].items():
            yield path.name, job_id, job


class ReleaseWorkflowTests(unittest.TestCase):
    def test_rust_host_is_manual_and_release_publishes_on_main_push_and_nightly(self):
        root = ROOT
        host = (root / ".github/workflows/rust-host.yml").read_text()
        self.assertIn("\non:\n  workflow_dispatch:\n\n", host)
        self.assertIn("\npermissions:\n  contents: read\n", host)
        for banned in ("secrets.", "secrets:", "pull_request", "environment:", "codesign", "notary"):
            self.assertNotIn(banned, host)
        release = (root / ".github/workflows/release.yml").read_text()
        self.assertIn("  push:\n    branches: [main]\n", release)
        self.assertIn('  schedule:\n    - cron: "17 10 * * *"', release)
        self.assertIn("sha=$(git rev-parse refs/remotes/origin/beta)", release)
        self.assertNotIn("refs/heads/beta", release)
        self.assertNotIn("\n    tags:\n", release)
        self.assertFalse((root / ".github/workflows/nightly.yml").exists())
        distribution = (root / ".github/workflows/distribution.yml").read_text()
        self.assertNotIn("pull_request", distribution)


class StableApprovalTests(unittest.TestCase):
    def test_every_publish_job_declares_the_stable_environment(self):
        publishers = []
        for name, job_id, job in all_jobs():
            if PUBLISHES.search(json.dumps(job)):
                publishers.append(f"{name}:{job_id}")
                self.assertEqual(job.get("environment"), STABLE_ENVIRONMENT, f"{name}:{job_id}")
        self.assertEqual(publishers, ["release.yml:publish"])

    def test_every_release_signing_job_declares_the_callers_environment(self):
        signers = []
        for name, job_id, job in all_jobs():
            if SIGNS_RELEASE in json.dumps(job):
                signers.append(f"{name}:{job_id}")
                self.assertEqual(job.get("environment"), "${{ inputs.environment }}", f"{name}:{job_id}")
        self.assertEqual(signers, ["distribution.yml:package"])
        # PyYAML reads the bare key `on` as True.
        declared = workflow("distribution.yml")[True]["workflow_call"]["inputs"]["environment"]
        self.assertEqual(declared, {"type": "string", "required": True})
        callers = [job for _, _, job in all_jobs() if job.get("uses") == "./.github/workflows/distribution.yml"]
        self.assertEqual(len(callers), 1)
        self.assertEqual(callers[0]["with"]["environment"], STABLE_ENVIRONMENT)

    def test_packages_and_publish_wait_for_the_gate(self):
        jobs = workflow("release.yml")["jobs"]
        self.assertEqual(jobs["packages"]["needs"], "next-tag")
        self.assertIn("needs.next-tag.result == 'success'", jobs["packages"]["if"])
        self.assertEqual(jobs["publish"]["needs"], ["next-tag", "packages"])
        self.assertIn("needs.packages.result == 'success'", jobs["publish"]["if"])
        next_tag = jobs["next-tag"]
        self.assertEqual(next_tag["permissions"], {"contents": "read", "actions": "read"})
        self.assertEqual(next_tag["outputs"]["prerelease"], "${{ steps.gate.outputs.prerelease }}")
        gate = next(step for step in next_tag["steps"] if step.get("id") == "gate")
        self.assertNotIn("continue-on-error", gate)
        self.assertIn('scripts/release-approval-gate.sh "$TAG"', gate["run"])
        # The gate classifies the tag that is packaged and published.
        packaged = jobs["packages"]["with"]["tag"].replace("needs.next-tag.outputs.tag", "steps.tag.outputs.tag")
        self.assertEqual(gate["env"]["TAG"], packaged)
        publish = next(step for step in jobs["publish"]["steps"] if PUBLISHES.search(str(step.get("run"))))
        self.assertEqual(publish["env"]["TAG"], "${{ needs.next-tag.outputs.tag || inputs.tag }}")

    def run_gate(self, tag, reviewers="", code=0):
        with tempfile.TemporaryDirectory() as tmp:
            gh = Path(tmp) / "gh"
            gh.write_text('#!/bin/bash\necho "$*" > "$GH_ARGS"\nprintf "%s\\n" "$GH_REVIEWERS"\nexit "$GH_EXIT"\n')
            gh.chmod(0o755)
            args = Path(tmp) / "args"
            env = dict(os.environ, PATH=f"{tmp}:{os.environ['PATH']}", GH_ARGS=str(args), GH_REVIEWERS=reviewers,
                       GH_EXIT=str(code), GITHUB_REPOSITORY="owner/repo")
            result = subprocess.run(["bash", str(GATE), tag], env=env, capture_output=True, text=True)
            return result, args.read_text() if args.exists() else None

    def test_prereleases_skip_approval_without_reading_settings(self):
        for tag in ("v0.6.0-alpha.1", "v0.6.0-beta.12", "v0.0.0-alpha.0"):
            result, args = self.run_gate(tag)
            self.assertEqual((result.returncode, result.stdout, args), (0, "prerelease=true\n", None), tag)

    def test_anything_else_is_stable_and_needs_a_reviewer(self):
        for tag in ("v0.6.0", "v0.0.0", "main", "v0.6.0-rc.1", "v0.6.0-beta", "x-v0.6.0-beta.1", "v0.6.0-beta.1\n"):
            result, args = self.run_gate(tag, reviewers="owner")
            self.assertEqual((result.returncode, result.stdout), (0, "prerelease=false\n"), tag)
            self.assertIn("repos/owner/repo/environments/release-stable", args)

    def test_stable_refuses_without_a_reviewer_or_a_readable_environment(self):
        for reviewers, code in (("", 0), ("", 1), ("owner", 1)):
            result, _ = self.run_gate("v0.6.0", reviewers, code)
            self.assertNotEqual(result.returncode, 0)
            self.assertEqual(result.stdout, "")
            self.assertIn("release-stable", result.stderr)
        result, args = self.run_gate("")
        self.assertNotEqual(result.returncode, 0)
        self.assertIsNone(args)


if __name__ == "__main__":
    unittest.main()
