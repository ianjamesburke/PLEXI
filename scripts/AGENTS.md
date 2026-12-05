# scripts — Agent Contract

**Read before editing anything under scripts/:** this file, plus the root AGENTS.md.

## Scope

Build, install, release, and channel management scripts. Called from `justfile` recipes. Run `just --list` for a self-documented recipe reference.

## Reference

- [DISTRIBUTION.md](DISTRIBUTION.md) — package, installation and publication contract.
- [RELEASE_CHANNELS.md](RELEASE_CHANNELS.md) — channel table, feature gates, RC flow, bare CLI shim, stable release flow.

- `publish-pr-image.py` publishes inspected PR screenshots as described in [TESTING.md](../src/testing/TESTING.md#visual-review); its publication failure and provenance fixtures run via `just test-infra-scripts`.
- `filter_check.py` guards every libtest filter (`just test-host`, `just test-for`): a filter that matches no test fails with the nearest real names. The path table is `scoped-tests.table`, and a parity test rejects patterns that match no tracked file.
- `run_logged.py` is the logged-run wrapper (`just run-logged <name> -- <cmd>`). The long recipes end with one `RESULT name=... status=... exit=... seconds=... log=...` line, mirrored in a `.status` file beside the log it names. Do not add output after it.
- `build-cache.py` owns persistent exclusive target slots. `pr-install-seed-profile.sh` seeds missing agent/team files without replacement. Self-tests run via `just test-infra-scripts`.
- `merge-pr.sh` closes the GitHub issue and the stint tasks independently (both when both resolve). Stint ids come from the branch (`stint-<id>`) and from explicit PR-body markers only — a `Stint: 0123, 0124` line or `Closes stint 0123` — never from prose. A `Stint-partial: <id>` line releases (unclaims) the stint instead of closing it and needs a non-empty `## Remaining` in the task. A branch such as `<id>-impl-...` carries no id, so put the `Stint:` line in the PR body.

## Stability Ladder

`alpha` → `beta` → `main`. All work lands on alpha first. Never commit directly to `beta` or `main`.

## Rules

- **Channel-agnostic.** Every script must work identically on all build channels.
- **Never hardcode profile paths.** Derive from binary name or `config_dir()`.
- Scripts are the only place `just` recipes call into. Do not duplicate logic in the justfile.
- `default-config.toml` is the config template seeded on install. Keep in sync with `docs/CONFIG.md`.
- **Bump at release boundaries, not after every PR.** Run `just bump` once at end of a batch or before promoting.
- **CHANGELOG is self-building.** `just bump` runs **git-cliff** (`cliff.toml`) to prepend unreleased conventional commits into `CHANGELOG.md`. Preview with `just changelog`. Do not hand-write release notes into CHANGELOG for a cut — fix commit messages if the cliff output is wrong. Full tag/promote flow: `RELEASE_CHANNELS.md`.
- **App seeding is channel-gated.** `packs/core.toml` is the single source of truth for the maintained/core app set (owned by `plugins/AGENTS.md`). `package.py` includes maintained top-level app dirs on `alpha`/`pr-*`, discovered by `manifest.toml`; it must not flatten `plugins/dev/` into the user-visible app registry. On `beta`/`main` it seeds exactly the canonical set through the host's own pack applier (refresh keyed by compiled build identity; examples on a fresh profile) so no app list is duplicated here. Never enumerate app names in this script.

## Traps

- **Unpushed alpha commits are silently lost when a ship agent rebases.** A ship agent runs `git pull --rebase origin alpha` at the start. Commits on local alpha that haven't been pushed will conflict and can be dropped. Every direct commit to alpha must be followed immediately by `git push origin alpha`.
- **PR build GUI won't launch when `PLEXI_SOCKET` is set.** `open -a "Plexi PR<N>"` inside a Plexi pane silently no-ops — the binary detects `PLEXI_SOCKET` and exits. Test scripts that need the PR build GUI must either run outside Plexi or `unset PLEXI_SOCKET` before the `open` call.
- **Uncommitted bump on alpha.** If `Cargo.toml` shows a dirty version bump, `just bump` ran but failed to commit. Commit manually with `git commit -m "chore: bump alpha to X.Y.Z"` before creating a worktree — otherwise the feature branch diverges from origin at a bump commit that isn't on origin, and `gh pr merge` will fail.
- **Session CWD for git commands.** `alpha` is the main checkout. Run git commands bare (`git`, `wtp`, `just`, `gh`) for alpha; use absolute paths for feature worktrees.
- **Worktree dir gone after `wtp remove`.** Finish all file edits and cd away before cleanup steps.
- **Skill file edits don't need `bump + install`.** When the only change is `.agents/skills/**/SKILL.md` or non-Rust config, commit directly to alpha. `just bump && just install` is only needed when Rust code changes should be reflected in the running build.
- **`scripts/install.sh` derives `REPO_ROOT` from `${BASH_SOURCE[0]}/..`** — it installs whatever tree it lives in. Never call it directly for a PR build; `just pr-install <N>` resolves the PR's head into the right worktree and runs the script from there (safe from any cwd).
- **Don't rely on `~/.bashrc` in a pane.** Desktop bash panes start from a generated rcfile (`ensure_bash_shell_integration`) that loads the login file and falls back to `~/.bashrc` only when none exists. Agent bash panes use `bash -l` (`default_shell_args`), and bash panes started with a command first run `bash -i -l -c` (`apply_initial_cmd`). Register bash completion on the login file (`prepare_path_registration`).
- **`just merge-pr` must run from the canonical alpha checkout.** Stint state lives in ignored `.stint/` files that feature worktrees may not have. If a PR body references stint IDs, running merge closeout from a feature worktree can fail before merge with missing `.stint/tasks`; rerun `just merge-pr` from the main checkout on `alpha`.
- **Auto-committing scripts:** `cargo run -p gen_config_docs > website/src/content/docs/config.md` to regenerate config docs without `just`'s auto-commit/push.
- **Runtime topology & channels:** Agent panes run under `plexi-beta`. To target a specific channel, always use the channel-named shim (`plexi-alpha`, `plexi-pr-<N>`) or explicit `env PLEXI_CHANNEL=<ch> plexi ...` — never rely on bare `plexi` or inherited `PLEXI_SOCKET`.
- **Stale git index:** Run `git update-index --refresh` if `git status --porcelain` shows false-dirty files.
- **Parallel worktrees:** When rebasing same-wave branch conflicts on shared files, keep the most complete fix.
- **Alpha divergence before worktree:** `git fetch` and check `git log origin/alpha..HEAD` before `wtp add`.
- **Bundle rebase conflicts:** When a multi-issue bundle conflicts because `alpha` already absorbed one issue's changes, take HEAD for those sections, keep only the branch's additive changes, and build-verify before continuing each rebase step.

## Child DOX Index

- `default-scripts/` — default app scripts bundled into new user profiles.

## Style

Document stable contracts, not history. Update in the same change that makes a rule obsolete.
