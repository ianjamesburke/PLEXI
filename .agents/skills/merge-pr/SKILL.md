---
name: merge-pr
description: "Squash-merge an approved PLEXI PR to alpha and clean up. Input: PR number."
---

# Merge PR

Run from the alpha checkout, only after the owner approved the PR.

```
just merge-pr <PR>            # closes the stints named in the PR body and any linked issue
just merge-pr <PR> no-issue   # standalone PR, nothing to close
```

It confirms the PR is open and targets alpha, squash-merges it with `gh pr merge --squash` (never `--delete-branch`), fast-forwards local alpha while keeping local edits, closes stints and issue, then removes the `pr-<PR>` channel and the PR's worktree if clean. A failed cleanup exits nonzero after closeout and names the `just merge-cleanup` rerun.

A PR behind alpha merges when GitHub can squash it. After sync and closeout, `merge-pr` compiles alpha's host test targets when the merged diff affects Rust build inputs; a compile failure names the PR and alpha commit, still runs lane cleanup, and exits non-zero.

- Conflict: it stops with a message. Resolve on the PR branch and rerun.
- Local alpha refuses the fast-forward (overlapping edits): the PR is already merged. Fix local alpha, rerun; it resumes.
- Stint ids come from `Stint: 0123` lines in the PR body; `Stint-partial: 0123` releases a stint instead of closing it.

Report the merge commit on alpha.
