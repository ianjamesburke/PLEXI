#!/usr/bin/env bash
# Bump version and regenerate CHANGELOG via git-cliff, as one commit pushed
# to origin/alpha. Tags nothing: release.yml tags vX.Y.Z when the commit reaches main.
# Usage: scripts/release-version.sh [patch|minor|major]   — called by `just bump`
set -euo pipefail

SCRIPT_DIR=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
if [[ "${1:-}" == --alpha-lock-inner ]]; then
    shift
    python3 -I "$SCRIPT_DIR/alpha_lock.py" --verify
else
    exec python3 -I "$SCRIPT_DIR/alpha_lock.py" bash "$SCRIPT_DIR/release-version.sh" --alpha-lock-inner "$@"
fi
REPO_ROOT=$(dirname "$(git rev-parse --path-format=absolute --git-common-dir)")
TREE="$REPO_ROOT"

die() { echo "error: $*" >&2; exit 1; }

# ── validate args ─────────────────────────────────────────────────────────────

bump="${1:-patch}"
case "$bump" in
    patch|minor|major) ;;
    *) die "unknown arg '$bump' — must be: patch | minor | major" ;;
esac

# ── require clean state ───────────────────────────────────────────────────────

git -C "$TREE" diff --quiet && git -C "$TREE" diff --cached --quiet \
    || die "alpha has uncommitted changes — commit first"

branch=$(git -C "$TREE" branch --show-current)
[[ "$branch" == alpha ]] || die "bump runs on alpha, not '$branch'"
git -C "$TREE" fetch -q origin alpha || die "cannot fetch origin/alpha — nothing was changed"
behind=$(git -C "$TREE" rev-list --count HEAD..FETCH_HEAD)
[[ "$behind" == 0 ]] || die "local alpha is missing $behind commit(s) from GitHub. Run 'git pull --rebase origin alpha', then bump again."
ahead=$(git -C "$TREE" rev-list --count FETCH_HEAD..HEAD)
[[ "$ahead" == 0 ]] || die "local alpha has $ahead commit(s) that are not on GitHub. Run 'git push origin alpha', then bump again unless the last commit is already the release."

# ── require git-cliff ─────────────────────────────────────────────────────────

command -v git-cliff >/dev/null 2>&1 || die "git-cliff not found — brew install git-cliff"

# ── calculate new version ─────────────────────────────────────────────────────

current=$(grep '^version' "$TREE/Cargo.toml" | head -1 | sed 's/version = "\(.*\)"/\1/')
base=$(echo "$current" | sed 's/-.*//')

# ── refuse an empty bump ──────────────────────────────────────────────────────
# Cargo.toml's current version is the last release commit's tag. If nothing has
# landed on alpha since that tag, bumping again produces a version + changelog
# entry with no changes (see v0.2.2).

if git -C "$TREE" rev-parse -q --verify "refs/tags/v$current" >/dev/null; then
    unreleased=$(git -C "$TREE" log "v$current..HEAD" --oneline | wc -l | tr -d ' ')
    [[ "$unreleased" -gt 0 ]] || die "no commits since v$current — nothing to release"
fi

IFS='.' read -r major minor patch <<< "$base"

case "$bump" in
    patch) new="$major.$minor.$((patch + 1))" ;;
    minor) new="$major.$((minor + 1)).0" ;;
    major) new="$((major + 1)).0.0" ;;
esac

echo "Bumping $current → $new ($bump)..."
tag="v$new"

if git -C "$TREE" rev-parse -q --verify "refs/tags/$tag" >/dev/null; then
    die "tag $tag already exists — refusing to reuse a release boundary"
fi

# ── bump Cargo.toml ───────────────────────────────────────────────────────────

sed -i '' "s/^version = \"$current\"/version = \"$new\"/" "$TREE/Cargo.toml"
(cd "$TREE" && cargo update --workspace)

# ── update CHANGELOG via git-cliff ───────────────────────────────────────────

echo "Generating changelog..."
(cd "$TREE" && bash scripts/changelog-since-release.sh --tag "v$new" --prepend CHANGELOG.md)

# ── commit ────────────────────────────────────────────────────────────────────

git -C "$TREE" add Cargo.toml Cargo.lock CHANGELOG.md
git -C "$TREE" commit -m "chore: release v$new"

git -C "$TREE" push origin alpha \
    || die "v$new is committed locally but the push failed. Do not bump again. If GitHub moved, run 'git pull --rebase origin alpha'; then 'git push origin alpha'."

echo ""
echo "v$new is on GitHub alpha. Next: just promote beta, just promote main."
