---
name: implement-stint-v2
description: Implement and test a batch of stints off alpha, then follow the repo's risk and PR batching rules.
---

# Implement Stint

1. Apply the [PR batching rule](../../../AGENTS.md#batch-stints-into-pull-requests). Run `stint claim <id>` for each stint as work begins. Use `wtp add -b feature/stint-<id>-<slug>` off alpha for the batch, using the first implementation stint's ID. Check the new HEAD equals `git rev-parse origin/alpha`.
2. Implement. Follow [TESTING.md](../../../src/testing/TESTING.md): run the tests that cover the change, add one if none does, and look at the screenshot for visible UI changes (see the `testing` skill).
3. Commit each tested change. Workers hand off their commits and test results here. The integrator validates the combined head before publishing.
4. Follow the [risk rules](../../create-stint.md) for landing. If a PR is required, push the combined branch and open one PR against `alpha` listing the stints it completes. When installed testing is needed, run `just pr-install <PR>` and give the PR URL plus what to check.
5. On approval: `just merge-pr <PR>` (see the `merge-pr` skill).

For a direct landing on alpha, run `stint done <id>` for each completed stint after pushing.

Pre-existing defects outside your diff become stints, not fixes. Never `git stash`; use a `WIP:` commit.
