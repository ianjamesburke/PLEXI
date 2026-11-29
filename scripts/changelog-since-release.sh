#!/usr/bin/env bash
# git-cliff over the commits since the last `chore: release` commit, the one
# range rule for `just bump` and `just changelog`. Alpha bumps tag nothing, so
# the last tag is not the last release. Extra arguments go to git-cliff.
set -euo pipefail

command -v git-cliff >/dev/null 2>&1 || { echo "error: git-cliff not found; brew install git-cliff" >&2; exit 1; }
# Subject-anchored, and read from a variable: awk quitting early on a pipe
# would SIGPIPE git log under pipefail on a long history.
subjects=$(git log --format='%H %s')
last_release=$(awk '$2 == "chore:" && $3 == "release" && $4 ~ /^v[0-9]+\.[0-9]+\.[0-9]+$/ { print $1; exit }' <<<"$subjects")
[[ -n "$last_release" ]] || { echo "error: no 'chore: release' commit in this history; cannot tell where the next release starts" >&2; exit 1; }
# The range comes first: `--bump` takes an optional value and would swallow a trailing one.
exec git-cliff --config cliff.toml "$last_release..HEAD" "$@"
