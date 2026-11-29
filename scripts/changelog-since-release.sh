#!/usr/bin/env bash
# git-cliff over the commits since the last `chore: release` commit, the one
# range rule for `just bump` and `just changelog`. Alpha bumps tag nothing, so
# the last tag is not the last release. Extra arguments go to git-cliff.
set -euo pipefail

command -v git-cliff >/dev/null 2>&1 || { echo "error: git-cliff not found; brew install git-cliff" >&2; exit 1; }
last_release=$(git log --format='%H %s' | awk '$2 == "chore:" && $3 == "release" { print $1; exit }')
[[ -n "$last_release" ]] || { echo "error: no 'chore: release' commit in this history; cannot tell where the next release starts" >&2; exit 1; }
exec git-cliff --config cliff.toml "$@" "$last_release..HEAD"
