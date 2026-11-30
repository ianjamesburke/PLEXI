#!/usr/bin/env bash
# Removes whole worktrees whose PR is MERGED — only when provably safe to delete.
#
# Destructive (deletes the worktree dir and its local branch), so the bar is
# high. A worktree is removed only when ALL of these hold:
#   1. Its checked-out branch has a MERGED PR (not just "no open PR" — that
#      would also match pre-PR dev work and abandoned/closed PRs).
#   2. Working tree is clean (checked first, for every worktree): `git status --porcelain` is empty (covers
#      uncommitted tracked files AND untracked files).
#   3. Zero unpushed commits: every local commit is on the remote. If the
#      upstream ref can't be resolved, the work is unverifiable → keep.
#   4. Its ignored files are all generated artifacts by cleanup-ignored.py, the
#      rule merge-pr.sh uses. Removing a worktree deletes ignored files, and
#      `git status` does not show them. A failed classification → keep.
#   5. It has a unique wtp name and Git registers it at the path we checked.
#
# A check that fails to run keeps the worktree: it never reads as "clean".
#
# A branch that is MERGED but fails #2, #3 or #4 (it holds work the merge does not) is
# KEPT and printed with a warning — never silently deleted. clean-stale-targets
# still reclaims its target/, so disk is freed without risking source.
#
# Detection is by checked-out branch. Removal uses the worktree's name with
# wtp. Squash-merged branches look unmerged to Git, so the verified MERGED
# state justifies --force-branch.
#
# Pass `dry-run` as the first arg to print verdicts without deleting anything.
# Runs automatically from merge-pr's cleanup step.
set -euo pipefail

DRY_RUN=0
[[ "${1:-}" == "dry-run" || "${1:-}" == "--dry-run" ]] && DRY_RUN=1

REPO_ROOT="$(git -C "$(dirname "${BASH_SOURCE[0]}")" rev-parse --show-toplevel)"
WORKTREES_DIR="$REPO_ROOT/worktrees"
caller_dir=$(cd -P . && printf '%s/' "$PWD")

if [[ ! -d "$WORKTREES_DIR" ]]; then
  echo "No worktrees directory found at $WORKTREES_DIR"
  exit 0
fi

if ! command -v gh >/dev/null 2>&1; then
  echo "warn: gh CLI not found — skipping merged-worktree reap (needs PR state)"
  exit 0
fi

# One network call: every PR's head branch + state.
pr_states="$(gh pr list --state all --limit 1000 --json headRefName,state,headRefOid \
  --jq '.[] | "\(.headRefName)\t\(.state)\t\(.headRefOid)"' 2>/dev/null || true)"

branch_states() {
  awk -F'\t' -v b="$1" '$1 == b { print $2 }' <<<"$pr_states"
}

# Head commits of this branch's MERGED PRs.
merged_oids() {
  awk -F'\t' -v b="$1" '$1 == b && $2 == "MERGED" { print $3 }' <<<"$pr_states"
}

# wtp selects the first managed worktree matching a branch, basename, or name
# relative to its base directory. Any path ending in /NAME could match under
# some base directory, so treat it as a collision even outside worktrees/.
unique_wtp_target() {
  local name="$1" expected_path="$2" expected_branch="$3"
  local field path='' branch='' main=1 found=0
  git -C "$REPO_ROOT" worktree list --porcelain -z | {
    while IFS= read -r -d '' field; do
      case "$field" in
        'worktree '*) path=${field#worktree } ;;
        'branch refs/heads/'*) branch=${field#branch refs/heads/} ;;
        '')
          if ((main)); then
            main=0
          elif [[ "$path" == "$expected_path" ]]; then
            [[ "$branch" == "$expected_branch" ]] && found=1
          elif [[ "$branch" == "$name" || "$path" == */"$name" ]]; then
            echo "ambiguous wtp name also matches $path"
            return 1
          fi
          path=''
          branch=''
          ;;
      esac
    done
    if ((!found)); then
      echo "worktree path and branch could not be confirmed"
      return 1
    fi
  }
}

removed=0
kept=0

for wt_path in "$WORKTREES_DIR"/feature/* "$WORKTREES_DIR"/fix/* "$WORKTREES_DIR"/*-impl-* "$WORKTREES_DIR"/stint-*; do
  [[ -d "$wt_path" ]] || continue

  name="${wt_path#"$WORKTREES_DIR"/}"
  if [[ "$caller_dir" == "$wt_path"/* ]]; then
    echo "  KEEP  $name  (current directory is inside it)"
    ((kept++)) || true
    continue
  fi
  branch=$(git -C "$wt_path" rev-parse --abbrev-ref HEAD 2>/dev/null || echo "")
  if [[ -z "$branch" ]]; then
    echo "  keep  $name (could not determine branch)"
    ((kept++)) || true
    continue
  fi

  # Gate 0: live work is never reaped, whatever the PR state.
  if ! status=$(git -C "$wt_path" status --porcelain); then
    echo "  KEEP  $name  ($branch — git status failed; error on stderr)"
    ((kept++)) || true
    continue
  fi
  if [[ -n "$status" ]]; then
    echo "  KEEP  $name  ($branch — uncommitted or untracked changes)"
    ((kept++)) || true
    continue
  fi
  if git -C "$wt_path" merge-base --is-ancestor HEAD origin/alpha 2>/dev/null \
    && ! grep -qx "$(git -C "$wt_path" rev-parse HEAD)" <<<"$(merged_oids "$branch")"; then
    echo "  KEEP  $name  ($branch — no commits of its own, no merged PR)"
    ((kept++)) || true
    continue
  fi

  states="$(branch_states "$branch")"

  # Gate 1: must be MERGED, with nothing still open.
  if grep -qx "OPEN" <<<"$states"; then
    echo "  keep  $name  ($branch — open PR)"
    ((kept++)) || true
    continue
  fi
  if ! grep -qx "MERGED" <<<"$states"; then
    if [[ -n "$states" ]]; then
      echo "  keep  $name  ($branch — PR $(paste -sd, - <<<"$states"), not merged)"
    else
      echo "  keep  $name  ($branch — no PR yet, work in flight)"
    fi
    ((kept++)) || true
    continue
  fi

  # Gate 2: a merged PR must have this exact commit as its head. A branch
  # with no commits of its own (tip on origin/alpha) or one that reuses the
  # name of an old merged PR is not proven merged.
  head_oid="$(git -C "$wt_path" rev-parse HEAD)"
  if ! grep -qx "$head_oid" <<<"$(merged_oids "$branch")"; then
    echo "  KEEP  $name  ($branch — MERGED PR head differs from local HEAD; not proven merged)"
    ((kept++)) || true
    continue
  fi

  # Gate 3: no unpushed commits, and upstream must be resolvable.
  if ! git -C "$wt_path" rev-parse --abbrev-ref --symbolic-full-name '@{upstream}' >/dev/null 2>&1; then
    echo "  KEEP  $name  ($branch — MERGED but no upstream; cannot verify pushed)"
    ((kept++)) || true
    continue
  fi
  unpushed=$(git -C "$wt_path" rev-list '@{upstream}..HEAD' --count 2>/dev/null || echo "?")
  if [[ "$unpushed" != "0" ]]; then
    echo "  KEEP  $name  ($branch — MERGED but $unpushed unpushed commit(s); investigate)"
    ((kept++)) || true
    continue
  fi

  # Bind the name passed to wtp to the registered path and checked branch.
  if ! reason=$(unique_wtp_target "$name" "$wt_path" "$branch"); then
    echo "  KEEP  $name  ($branch — ${reason:-worktree listing failed; error on stderr})"
    ((kept++)) || true
    continue
  fi

  # Once the worktree is gone, Cargo can no longer say which build dir on the
  # build volume was its own.
  if ! build_dir=$(python3 "$REPO_ROOT/scripts/build_volume.py" path "$wt_path"); then
    echo "  KEEP  $name  ($branch — MERGED but its build dir could not be checked; error on stderr)"
    ((kept++)) || true
    continue
  fi

  # Gate 4: no ignored files beyond generated artifacts. Last, so the answer is
  # fresh when the worktree is removed.
  if ! ignored=$(python3 "$REPO_ROOT/scripts/cleanup-ignored.py" "$wt_path"); then
    echo "  KEEP  $name  ($branch — MERGED but ignored files could not be classified; error on stderr)"
    ((kept++)) || true
    continue
  fi
  if [[ -n "$ignored" ]]; then
    echo "  KEEP  $name  ($branch — MERGED but holds ignored files that removal would delete)"
    sed 's/^/          /' <<<"$ignored"
    ((kept++)) || true
    continue
  fi

  # All gates passed: finished, clean, fully pushed, merged, nothing to lose.
  if [[ "$DRY_RUN" -eq 1 ]]; then
    echo "  REAP  $name  ($branch — MERGED, clean, pushed) [dry-run]"
  else
    echo "  reap  $name  ($branch — MERGED, clean, pushed)"
    (cd "$REPO_ROOT" && wtp remove --with-branch --force-branch -- "$name")
    # After the worktree, so deleting it cannot make gate 4's answer stale.
    if [[ -n "$build_dir" ]]; then
      python3 "$REPO_ROOT/scripts/build_volume.py" discard "$build_dir" "$wt_path" ||
        echo "warn: build dir $build_dir not removed (error above); run: just sweep-build-dirs delete" >&2
    fi
  fi
  ((removed++)) || true
done

echo ""
if [[ "$DRY_RUN" -eq 1 ]]; then
  echo "Dry-run: would remove $removed worktree(s), keep $kept."
else
  echo "Done: $removed worktree(s) removed, $kept kept."
fi
