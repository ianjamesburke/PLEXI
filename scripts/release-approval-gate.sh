#!/usr/bin/env bash
# Print prerelease=true for an alpha or beta tag, which signs and publishes
# unattended. Any other tag counts as stable: print prerelease=false, and refuse
# unless the release-stable environment names a required reviewer. GitHub
# creates a missing environment with no rules, so without this check a stable
# release would publish with nobody asked.
# Usage: release-approval-gate.sh <tag>   (needs GH_TOKEN and GITHUB_REPOSITORY)
set -euo pipefail

refuse() { echo "error: release-stable environment: $*. See Stable approval in scripts/RELEASE_CHANNELS.md" >&2; exit 1; }

tag="${1:?release tag required to check the release-stable environment}"
if [[ "$tag" =~ ^v[0-9]+\.[0-9]+\.[0-9]+-(alpha|beta)\.[0-9]+$ ]]; then
    echo "prerelease=true"
    exit 0
fi
: "${GITHUB_REPOSITORY:?GITHUB_REPOSITORY is required to read the release-stable environment}"
reviewers=$(gh api "repos/$GITHUB_REPOSITORY/environments/release-stable" \
    --jq '[.protection_rules[] | select(.type == "required_reviewers") | .reviewers[].reviewer | .login // .slug] | join(", ")') \
    || refuse "could not read it, so $tag has no approval"
[[ -n "$reviewers" ]] || refuse "no required reviewer, so $tag would publish without approval"
echo "Stable $tag: signing and publishing each wait for $reviewers" >&2
echo "prerelease=false"
