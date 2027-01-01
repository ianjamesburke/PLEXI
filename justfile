# Prefer minimal recipes. Any recipe with real logic belongs in scripts/ and
# should be invoked here with a single `bash scripts/<name>.sh` call.

export RUSTFLAGS := "-D warnings"

# Pane-inherited Plexi vars that must not reach a test process: they would let
# a test resolve real channel state instead of its own isolated profile.
TEST_ENV_SCRUB := "env -u PLEXI_CHANNEL -u PLEXI_CONTEXT_ROOT -u PLEXI_CONTEXT_ID -u PLEXI_CONTEXT_NAME -u PLEXI_SOCKET -u PLEXI_RUNNING -u PLEXI_PANE_ID"

dev:
    bash scripts/cargo-with-lease.sh python3 scripts/cargo-channel-inputs.py build
    target/debug/plexi --profile dev

# Run the website dev server at http://localhost:4321
web:
    npm --prefix website run dev

# Deploy the website to Railway production from the current tree.
website-deploy:
    railway up --detach -m "website deploy from $(git branch --show-current)@$(git rev-parse --short HEAD)"

# Smoke-check production: pages, install redirect, registry index + artifact checksums.
website-smoke:
    bash website/scripts/prod-smoke.sh

# Every host test that needs no extra setup; about a minute once built.
test *args:
    {{TEST_ENV_SCRUB}} bash scripts/cargo-with-lease.sh cargo test --bin plexi --tests -- {{args}}

# Full release host suite, test-target compilation and strict lint.
release-host-gate:
    {{TEST_ENV_SCRUB}} python3 scripts/run_logged.py --tee release-host-gate -- bash scripts/release-host-gate.sh

# Run any long command with the full output in a named log, a one-line heartbeat,
# a bounded error tail on failure, and one final machine-readable line:
#   RESULT name=<name> status=<pass|fail> exit=<code> seconds=<n> log=<abs path>
# The same line is written to <name>.status beside the log (.stint/runs/logs/ by
# default, PLEXI_RUN_LOG_DIR to override), so a later process can check completion
# without reading output. The exit code is the command's. See scripts/run_logged.py.
#   just run-logged build-1 -- just build
[positional-arguments, no-exit-message]
run-logged name *command:
    @python3 scripts/run_logged.py "$@"

# Generate an HTML line-coverage report and open it in the browser.
# Requires: cargo install cargo-llvm-cov && rustup component add llvm-tools-preview
coverage:
    bash scripts/cargo-with-lease.sh cargo llvm-cov --bin plexi --html --open -- --skip "welcome_tab_falls_back_to_home_dir_when_no_root"

# Print per-file coverage summary to stdout (no browser).
coverage-summary:
    bash scripts/cargo-with-lease.sh cargo llvm-cov --bin plexi --summary-only -- --skip "welcome_tab_falls_back_to_home_dir_when_no_root"

# Perf lint gate — run before and after any perf work; must exit clean.
# Scoped to the perf lint set only (`-A clippy::all` silences unrelated lints);
# vendored deps/egui_term opts out via crate-level allows in its lib.rs.
perf-clippy:
    RUSTC_WRAPPER= RUSTFLAGS= bash scripts/cargo-with-lease.sh python3 scripts/cargo-channel-inputs.py clippy --all-targets --all-features --locked -- -A clippy::all -D clippy::perf -D clippy::redundant_clone -D clippy::needless_collect -D clippy::large_enum_variant -D clippy::clone_on_copy

# Strict lint gate with the same managed build inputs and warning flags.
clippy:
    python3 scripts/run_logged.py --tee clippy -- bash scripts/cargo-with-lease.sh python3 scripts/cargo-channel-inputs.py clippy --bin plexi -- -D warnings

# Check a release artifact before packaging it.
check-release-hook-names $binary:
    bash scripts/check-release-hook-names.sh "$binary"

build:
    bash scripts/cargo-with-lease.sh python3 scripts/cargo-channel-inputs.py build --release

# Linux bringup smoke check: drives a real host through the CLI on an X
# display and asserts a signal at every step. Takes an installed PR build.
linux-smoke pr:
    bash scripts/linux-smoke.sh "$(command -v plexi-pr-{{pr}})"

run:
    bash scripts/cargo-with-lease.sh python3 scripts/cargo-channel-inputs.py build --release
    target/release/plexi --profile dev

# One-time: create a stable self-signed "Plexi Dev" code-signing identity in the
# login keychain so `just install` signs the bundle with a persistent designated
# requirement (kills the per-install keychain re-prompt for the AI broker's API
# key). Idempotent — re-running is a no-op. May pop ONE admin dialog to trust the
# cert for code signing.
codesign-setup:
    bash scripts/codesign-setup.sh

# Derives channel from git branch (main/alpha/beta). Alias for: just channel-install
# Run from repo root or any worktree: just install
install:
    bash scripts/install.sh --from-source

# Installs as "Plexi PR<number>.app" with isolated profile ~/.plexi-pr-<number>/;
# removes the previous managed PR installation and profile first. This does not
# boot it: testers then run `plexi-pr-<N> host start --background`. Resolves the
# PR head via gh and builds THAT tree, from anywhere inside the repo. Runs no tests.
# The profile starts clean; add `seed` to copy alpha's agents/ and teams/ (no-clobber).
#   just pr-install 123       — build and install PR 123's head as plexi-pr-123
#   just pr-install 123 seed  — same, with alpha's agents/ and teams/ copied in
pr-install number seed="":
    python3 scripts/run_logged.py --tee pr-install-{{number}} -- python3 scripts/build-cache.py pr-{{number}} just _pr-prepare {{number}} "{{seed}}"

[private]
_pr-prepare number seed="":
    #!/usr/bin/env bash
    set -euo pipefail
    # Fail before the build, not after it, on a mistyped seed argument.
    [[ -z "{{seed}}" || "{{seed}}" == "seed" ]] || { echo "Error: unknown pr-install argument '{{seed}}' (only 'seed' is accepted)."; exit 2; }
    # pr-install must never build whatever tree the caller happens to be
    # standing in: a wrong-tree install silently validates the wrong code
    # (stint 0503; false-FAIL incident 2026-07-21). Resolve the PR's head,
    # pick a worktree that provably contains it, and build from THAT.
    _repo_root="$(git rev-parse --path-format=absolute --git-common-dir)"
    _repo_root="${_repo_root%/.git}"
    _driver_root="$(git rev-parse --show-toplevel)"
    _head_json="$(gh pr view {{number}} --json headRefName,headRefOid 2>/dev/null || echo "")"
    if [[ -z "$_head_json" ]]; then
      echo "Error: could not resolve PR #{{number}} via gh (gh pr view failed)."
      exit 1
    fi
    _head_ref="$(python3 -c 'import sys,json; print(json.load(sys.stdin)["headRefName"])' <<<"$_head_json")"
    _head_oid="$(python3 -c 'import sys,json; print(json.load(sys.stdin)["headRefOid"])' <<<"$_head_json")"
    if [[ -z "$_head_oid" ]]; then
      echo "Error: PR #{{number}} has no resolvable head commit."
      exit 1
    fi
    bash "$_driver_root/scripts/check-pr-install-head.sh" "{{number}}" "$_head_ref" "$_head_oid"
    git -C "$_repo_root" fetch -q origin "refs/pull/{{number}}/head" 2>/dev/null \
      || git -C "$_repo_root" fetch -q origin "$_head_ref" 2>/dev/null || true
    if ! git -C "$_repo_root" cat-file -e "${_head_oid}^{commit}" 2>/dev/null; then
      echo "Error: PR #{{number}} head ${_head_oid:0:8} not found locally after fetch."
      exit 1
    fi
    # Fast path: the PR branch's own worktree, when it exists, is clean, and
    # sits EXACTLY at the PR head — reuses its warm incremental target dir.
    # Exact-match, not ancestor: a clean worktree ahead of the head (unpushed
    # follow-up commits) would silently install unreviewed code.
    _wt=""
    _branch_wt="$(git -C "$_repo_root" worktree list --porcelain | awk -v ref="refs/heads/${_head_ref}" '/^worktree /{wt=substr($0,10)} /^branch /{if (substr($0,8)==ref) print wt}')"
    if [[ -n "$_branch_wt" ]] && [[ "$(git -C "$_branch_wt" rev-parse HEAD 2>/dev/null)" == "$_head_oid" ]]; then
      git -C "$_branch_wt" update-index -q --refresh 2>/dev/null || true
      if [[ -z "$(git -C "$_branch_wt" status --porcelain)" ]]; then
        _wt="$_branch_wt"
      else
        echo "note: worktree for $_head_ref is dirty — building the PR head in the canonical pr-install tree instead."
      fi
    fi
    if [[ -n "$_branch_wt" && -z "$_wt" && "$(git -C "$_branch_wt" rev-parse HEAD 2>/dev/null)" != "$_head_oid" ]]; then
      echo "note: worktree for $_head_ref is not at the PR head — building the PR head in the canonical pr-install tree instead."
    fi
    # A separate detached source tree per PR; dependency warmth lives in the
    # exclusive persistent slot, never in a shared mutable source checkout.
    if [[ -z "$_wt" ]]; then
      _wt="$_repo_root/worktrees/pr-install-{{number}}"
      git -C "$_repo_root" worktree prune 2>/dev/null || true
      if [[ -d "$_wt" ]]; then
        if [[ -n "$(git -C "$_wt" status --porcelain)" ]]; then
          echo "Error: detached PR source tree is dirty; preserving it: $_wt" >&2
          exit 1
        fi
        git -C "$_wt" checkout -q --detach "$_head_oid"
      else
        git -C "$_repo_root" worktree add -q --detach "$_wt" "$_head_oid"
      fi
    fi
    # Backstop (PR #2463 guard, kept as defense in depth): the selected tree
    # must contain the PR's head commit.
    if [[ "$(git -C "$_wt" rev-parse HEAD)" != "$_head_oid" ]]; then
      echo "Error: selected tree $_wt does not contain PR #{{number}}'s head commit ${_head_oid:0:8}."
      exit 1
    fi
    echo "pr-install: PR #{{number}} head=${_head_oid:0:8} ref=$_head_ref worktree=$_wt"
    ( cd "$_wt" && bash scripts/pr-clean.sh {{number}} )
    ( cd "$_wt" && bash scripts/install.sh --from-source "pr-{{number}}" )
    bash "$_driver_root/scripts/pr-install-seed-profile.sh" profile "{{number}}" "{{seed}}"

# Generic channel install. Auto-detects from branch if no channel given.
# Errors if branch is not main/alpha/beta — pass channel name explicitly for dev builds.
#   just channel-install          — auto-detect from branch
#   just channel-install gpui     — install as plexi-gpui channel
#   just channel-install pr-123   — install as PR build
#   just channel-install rc-010   — install a stable-tier local release candidate
channel-install channel="":
    bash scripts/install.sh --from-source {{channel}}

# Remove a channel installation (retains user data for main/alpha/beta; removes ephemeral profile & keychain for pr-*/hex/test channels).
# Works for any channel name: main, alpha, beta, pr-123, gpui, etc.
#   just channel-clean gpui       — remove plexi-gpui artifacts
#   just channel-clean pr-123     — remove PR 123 installation, ~/.plexi-pr-123, and PR keychain items
#   just channel-clean rc-010     — remove local release candidate artifacts
channel-clean channel:
    bash scripts/channel-clean.sh {{channel}}

# Remove all ephemeral channels (pr-*) whose GitHub PR is no longer open.
channel-clean-merged:
    bash scripts/channel-clean-merged.sh

# Reap ephemeral ~/.plexi-* profiles (16-hex hashes, ad-hoc test names) idle
# for 7+ days. Never touches alpha/beta/main/pr-*/rc-*/src.
#   just channel-clean-ephemeral --dry-run      — list what would be reaped
#   just channel-clean-ephemeral --age-days 30  — raise the idle threshold
channel-clean-ephemeral *args:
    bash scripts/channel-clean-ephemeral.sh {{args}}

# Remove target/ from worktrees whose branch is already merged to alpha.
# Safe: never touches active branches.
clean-stale-targets:
    bash scripts/clean-stale-targets.sh

# Remove whole worktrees whose PR is MERGED — only when clean and fully pushed.
# Destructive (deletes worktree + local branch); keeps open-PR, pre-PR, dirty,
# and unpushed worktrees. Pass `dry-run` to preview without deleting.
#   just reap-merged-worktrees           — remove safe merged worktrees
#   just reap-merged-worktrees dry-run   — preview verdicts only
reap-merged-worktrees mode="":
    bash scripts/reap-merged-worktrees.sh {{mode}}

# List PLEXI build dirs on the build volume whose worktree is gone; `delete` removes them.
sweep-build-dirs mode="":
    python3 scripts/build_volume.py sweep {{mode}}

# Run `cargo clean` in every worktree to reclaim incremental/debug artifacts.
# Deps cache is preserved (only removes target/debug and incremental/).
# Use when disk is low and you don't want to full-clean.
trim-targets:
    bash scripts/trim-targets.sh

# List all installed Plexi channels with tier, binary path, and profile dir.
channel-list:
    bash scripts/channel-list.sh

# Preview what the next changelog would look like without committing anything.
changelog:
    bash scripts/changelog-since-release.sh --bump

# Bump the version on alpha and write the CHANGELOG as one commit pushed to GitHub.
# Publishes nothing; promote does (scripts/RELEASE_CHANNELS.md). Defaults to patch.
#   just bump | just bump minor | just bump major
bump bump="patch":
    bash scripts/release-version.sh "{{bump}}"

# beta: fast-forward the beta branch to origin/alpha, then start the release
# run that tests and publishes it. Run again to retry a beta that did not publish.
# main: fast-forward main to the newest beta tag's commit; that push publishes.
# Refuses a non-fast-forward.
#   just promote beta | just promote main
promote to:
    #!/usr/bin/env bash
    set -euo pipefail
    case "{{to}}" in
        beta)
            git fetch -q origin alpha beta --tags
            if git rev-parse -q --verify refs/heads/alpha >/dev/null; then
                ahead=$(git rev-list --count origin/alpha..refs/heads/alpha)
                [[ "$ahead" == 0 ]] || { echo "error: local alpha has $ahead commit(s) that are not on GitHub, so beta would not get them. Run 'git push origin alpha', then 'just promote beta' again." >&2; exit 1; }
            fi
            sha=$(git rev-parse origin/alpha)
            if [[ "$sha" == "$(git rev-parse origin/beta)" ]]; then
                echo "beta is already at alpha: $(git log -1 --format='%h %s' "$sha")"
            else
                git push origin "$sha:refs/heads/beta"
                echo "beta -> $(git log -1 --format='%h %s' "$sha")"
            fi
            tag=$(bash scripts/release-next-tag.sh beta "$sha")
            [[ -n "$tag" ]] || { echo "this commit is already published as a beta; nothing to release"; exit 0; }
            gh workflow run release.yml --ref alpha -f nightly=true >/dev/null \
                || { echo "error: beta is at ${sha:0:9} but the $tag release run did not start ('gh workflow run release.yml' failed). Run 'just promote beta' again." >&2; exit 1; }
            echo "release run started for $tag. Watch it: gh run list --workflow release.yml --limit 1"
            exit 0
            ;;
        main) ;;
        *) echo "error: just promote beta|main (got '{{to}}')" >&2; exit 1 ;;
    esac
    git fetch -q origin main --tags
    tag=$(git tag -l 'v*-beta.*' --sort=-v:refname | head -1)
    [[ -n "$tag" ]] || { echo "error: no beta release to promote" >&2; exit 1; }
    echo "promoting $tag to main"
    git push origin "$(git rev-list -n1 "$tag"):refs/heads/main"

# Compare the public roadmap (website/src/lib/roadmap.json) with the stints
# that deliver it; exit 1 on drift. Needs the `stint` CLI and the release
# owner's .stint/. Not for CI.
#   just check-roadmap                            working-tree roadmap, commits on HEAD
#   just check-roadmap origin/alpha <beta-tag>    published roadmap, that beta's commits
check-roadmap roadmap_ref="" commits_ref="":
    uv run --no-project python scripts/check_roadmap.py {{ if roadmap_ref == "" { "" } else { "--roadmap-ref " + roadmap_ref } }} {{ if commits_ref == "" { "" } else { "--commits-ref " + commits_ref } }}

# Remove a Plexi channel and its profile dir, app bundle, and CLI binary.
# Defaults to removing all channels plus shell integration and completions.
# Backlog folders inside profile dirs are archived to ~/plexi-backlog-archive/.
#   just uninstall              — remove all channels
#   just uninstall main         — remove main only (also removes bare symlink, shell integration, completions)
#   just uninstall alpha        — remove alpha only
#   just uninstall beta         — remove beta only
#   just uninstall pr-123       — remove a specific PR build
#   just uninstall gpui         — remove any named development channel
uninstall channel="all":
    bash scripts/uninstall.sh {{channel}}

# Squash-merge an approved PR to alpha: merge, sync, cleanup, close issue/stints.
# Intended for the merge-pr skill — run from the alpha checkout.
#   just merge-pr 2155
#   just merge-pr 2202 no-issue   — standalone follow-up PR, skips issue/stint close
merge-pr PR *FLAGS:
    bash scripts/merge-pr.sh {{PR}} {{FLAGS}}

# Real Cargo fixtures for managed optional channel inputs (offline builds).
test-build-inputs:
    uv run --no-project python scripts/test_cargo_channel_inputs.py

# Infrastructure checks, including offline Cargo build-input fixtures.
test-infra-scripts: test-build-inputs
    uv run --no-project python scripts/test_release_next_tag.py
    uv run --no-project python scripts/test_changelog_since_release.py
    uv run --no-project --with pyyaml python scripts/test_release_workflow.py
    uv run --no-project python scripts/test_run_logged.py
    uv run --no-project python scripts/test_build_lifecycle.py
    uv run --no-project python scripts/test_build_cache_sources.py
    uv run --no-project python scripts/test_build_volume.py
    uv run --no-project python scripts/test_distribution_cache.py
    uv run --no-project python scripts/test_publish_pr_image.py
    uv run --no-project python scripts/test_check_roadmap.py
    bash scripts/merge-pr.sh test-resolve-issue
    bash scripts/merge-pr.sh test-resolve-stints
    bash scripts/merge-pr.sh test-resolve-both
    bash scripts/merge-pr.sh test-resolve-partial
    python3 scripts/test_landing_safety.py
    uv run --no-project python scripts/test_reap_merged_worktrees.py
    uv run --no-project python scripts/test_pr_install.py
    bash scripts/pr-install-seed-profile.sh self-test

# Sub-steps for recovery. Call individually to resume a failed merge-pr.
#   just merge-sync                      — fast-forward local alpha, keeping local work
#   just merge-cleanup 2155 feature/2155-foo <SHA>
#   just merge-close 2144 2155
#   just merge-close-stints 2186 0015 0016
#   just merge-close-stints 2186 0015 --partial 0016   — 0016 released, not closed
merge-sync:
    bash scripts/merge-pr.sh sync

merge-cleanup PR BRANCH SHA:
    bash scripts/merge-pr.sh cleanup {{PR}} {{BRANCH}} {{SHA}}

merge-close ISSUE PR:
    bash scripts/merge-pr.sh close {{ISSUE}} {{PR}}

merge-close-stints PR +STINTS:
    bash scripts/merge-pr.sh close-stints {{PR}} {{STINTS}}

