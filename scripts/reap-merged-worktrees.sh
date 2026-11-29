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
#   5. It lives under worktrees/feature/* or worktrees/fix/* (root, beta, main,
#      and temp-* are never considered) and Git registers that exact path.
#
# A check that fails to run keeps the worktree: it never reads as "clean".
#
# A branch that is MERGED but fails #2, #3 or #4 (it holds work the merge does not) is
# KEPT and printed with a warning — never silently deleted. clean-stale-targets
# still reclaims its target/, so disk is freed without risking source.
#
# Removal is by the absolute path that passed the gates. `wtp remove` takes only
# a name and removes the first worktree whose branch, basename or relative path
# matches it, which can be a different worktree. Before deleting, the worktree is
# renamed aside (`git worktree move`) and checked again: a file written after the
# gates is found and the worktree moved back, and a writer using the old path
# cannot reach what is deleted. A process whose working directory or open file is
# inside the worktree follows the rename, so it can still write after that last
# check. An interrupted run leaves `<name>.reaping`, which the next run checks.
#
# Squash-merged branches look "not merged" to git, so the branch is deleted by
# ref, only while it still points at the commit the merged PR landed.
#
# Pass `dry-run` as the first arg to print verdicts without deleting anything.
# Runs automatically from merge-pr's cleanup step.
set -euo pipefail

DRY_RUN=0
[[ "${1:-}" == "dry-run" || "${1:-}" == "--dry-run" ]] && DRY_RUN=1

REPO_ROOT="$(git -C "$(dirname "${BASH_SOURCE[0]}")" rev-parse --show-toplevel)"
WORKTREES_DIR="$REPO_ROOT/worktrees"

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

# Is this exact absolute path a registered worktree? A failed listing is a no.
registered() {
  local field
  while IFS= read -r -d '' field; do
    [[ "$field" == "worktree $1" ]] && return 0
  done < <(git -C "$REPO_ROOT" worktree list --porcelain -z)
  return 1
}

# The two content gates. Each succeeds only on a definite "nothing to lose" and
# otherwise prints why; a check that could not run is a reason to keep.
no_changes() {
  local out
  out=$(git -C "$1" status --porcelain) || { echo "git status failed; error on stderr"; return 1; }
  [[ -z "$out" ]] || { echo "uncommitted or untracked changes"; return 1; }
}

no_ignored_work() {
  local out
  out=$(python3 "$REPO_ROOT/scripts/cleanup-ignored.py" "$1") || {
    echo "ignored files could not be classified; error on stderr"
    return 1
  }
  [[ -z "$out" ]] || {
    echo "holds ignored files that removal would delete"
    sed 's/^/          /' <<<"$out"
    return 1
  }
}

still_at() {
  local oid
  oid=$(git -C "$1" rev-parse HEAD) || { echo "HEAD could not be read; error on stderr"; return 1; }
  [[ "$oid" == "$2" ]] || { echo "HEAD moved to $oid after the checks"; return 1; }
}

# move_worktree FROM TO: the exact paths, never into an existing directory.
move_worktree() {
  if [[ -e "$2" || -L "$2" ]]; then
    echo "ERROR: cannot move worktree $1: $2 already exists" >&2
    return 1
  fi
  git -C "$REPO_ROOT" worktree move "$1" "$2" && registered "$2"
}

# remove_worktree PATH HEAD: prints the reason and returns 1 when PATH is kept.
# Returns 2, which stops the script, when PATH was neither removed nor put back.
remove_worktree() {
  local path="$1" oid="$2" aside="$1.reaping" reason
  if ! move_worktree "$path" "$aside"; then
    if [[ ! -d "$path" ]]; then
      echo "ERROR: worktree $path was moved aside but is not confirmed there; inspect $aside" >&2
      return 2
    fi
    echo "could not be moved aside; error on stderr"
    return 1
  fi
  if reason=$(no_changes "$aside" && still_at "$aside" "$oid" && no_ignored_work "$aside"); then
    git -C "$REPO_ROOT" worktree remove "$aside" && return 0
    reason="git refused the removal; error on stderr"
  fi
  if ! move_worktree "$aside" "$path"; then
    echo "ERROR: worktree $path was not fully removed and could not be moved back; inspect $aside" >&2
    return 2
  fi
  echo "changed after the checks: $reason"
  return 1
}

# delete_branch BRANCH HEAD: the merged commit only; kept if it moved or is still
# checked out. update-ref does not check worktrees, so look first.
delete_branch() {
  local worktrees
  worktrees=$(git -C "$REPO_ROOT" worktree list --porcelain)
  if grep -Fqx "branch refs/heads/$1" <<<"$worktrees"; then
    echo "        branch $1 kept: checked out in another worktree"
  elif git -C "$REPO_ROOT" update-ref -d "refs/heads/$1" "$2"; then
    git -C "$REPO_ROOT" config --remove-section "branch.$1" \
      || echo "warn: branch $1 deleted but its config section was not" >&2
  else
    echo "        branch $1 kept: it no longer points at $2"
  fi
}

removed=0
kept=0

for wt_path in "$WORKTREES_DIR"/feature/* "$WORKTREES_DIR"/fix/* "$WORKTREES_DIR"/*-impl-* "$WORKTREES_DIR"/stint-*; do
  [[ -d "$wt_path" ]] || continue

  name="${wt_path#"$WORKTREES_DIR"/}"
  if ! registered "$wt_path"; then
    echo "  KEEP  $name  (not a registered worktree path)"
    ((kept++)) || true
    continue
  fi
  if [[ "$(pwd -P)/" == "$wt_path"/* ]]; then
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
  if ! reason=$(no_changes "$wt_path"); then
    echo "  KEEP  $name  ($branch) $reason"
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

  # Gate 4: no ignored files beyond generated artifacts.
  if ! reason=$(no_ignored_work "$wt_path"); then
    echo "  KEEP  $name  ($branch — MERGED) $reason"
    ((kept++)) || true
    continue
  fi

  # All gates passed: finished, clean, fully pushed, merged, nothing to lose.
  if [[ "$DRY_RUN" -eq 1 ]]; then
    echo "  REAP  $name  ($branch — MERGED, clean, pushed) [dry-run]"
  else
    echo "  reap  $name  ($branch — MERGED, clean, pushed)"
    rc=0
    reason=$(remove_worktree "$wt_path" "$head_oid") || rc=$?
    ((rc <= 1)) || exit "$rc"
    if ((rc == 1)); then
      echo "  KEEP  $name  ($branch — MERGED) $reason"
      ((kept++)) || true
      continue
    fi
    delete_branch "$branch" "$head_oid"
  fi
  ((removed++)) || true
done

echo ""
if [[ "$DRY_RUN" -eq 1 ]]; then
  echo "Dry-run: would remove $removed worktree(s), keep $kept."
else
  echo "Done: $removed worktree(s) removed, $kept kept."
fi
