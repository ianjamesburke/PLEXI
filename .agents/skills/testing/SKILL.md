---
name: testing
description: "Agent self-validation before commit. Picks the checks that cover the diff, runs them, and takes a screenshot for visible changes. Used by implement-stint-v2 before a PR is opened."
---

# Testing

Run what the change can break, then the whole suite; it takes about a minute once built.

| Changed | Run |
|---|---|
| Anything under `src/` | `just test`, `just clippy` |
| `crates/` | `cargo test -p <crate>` |
| `deps/egui_term/` | `cargo test -p egui_term` and `just test` |
| Something visible | the above, then a real host: `cargo run -- --profile dev`, `plexi host screenshot` |
| `scripts/` | `just test-infra-scripts` |

- Write the failing test first. `HostHarness` runs the real app with real shells and no window; `PlexiUiHarness` also lays out and paints it. Both are described in `src/AGENTS.md`.
- A change to saving, restoring or quitting needs a test that launches twice.
- A change to keyboard input, the shell environment or files must also pass the Windows workflow.
- Report what ran with its real output, and say what was not checked.

## Flaky Test Policy

**A failing test is never dismissed as "flaky" without proof.** The word "flaky" is a hypothesis, not a finding; treating it as a finding stops investigation prematurely.

Before a test can be called flaky:
1. It must pass twice in isolation: `cargo test --bin plexi <test_name> -- --exact`
2. If it passes in isolation but fails in the full suite → **it has a concurrency bug**. Find and fix the shared state.
3. Even after confirming flakiness, file a stint — don't shrug it off.

Never report "passed in isolation, likely flaky" as a result. Report either a green suite, or the test name and that it fails under parallelism with the stint filed.

**Concurrency interference was the root cause of issue #2229.** Tests shared `config_dir()` (a real $HOME subdir) across threads. The fix: HostHarness now auto-isolates every test into a per-test tempdir. Any new shared-state interference must be fixed the same way — not dismissed.
