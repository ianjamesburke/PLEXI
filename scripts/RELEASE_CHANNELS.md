# Release Channels

Plexi uses one code version and multiple isolated runtime channels.

| Channel | Binary | Profile dir | Tier |
|---|---|---|---|
| Stable | `plexi` | `~/.plexi/` | stable |
| Release candidate | `plexi-rc-<version>` | `~/.plexi-rc-<version>/` | stable |
| Beta | `plexi-beta` | `~/.plexi-beta/` | beta |
| Alpha | `plexi-alpha` | `~/.plexi-alpha/` | alpha |
| PR | `plexi-pr-<N>` | `~/.plexi-pr-<N>/` | alpha |

## Versioning

Use one semantic version from `Cargo.toml`. Do not maintain separate
alpha/beta/stable version streams. Channels are isolated install targets and
feature policy tiers; the version identifies the commit that is being tested or
released.

For a stable `0.1.0` release, alpha, beta, RC, and main all report `0.1.0`
when they are built from the same release commit.

## Feature Gates

Experiments are centralized in `src/release.rs`. Channels do not decide
features: every experiment is off by default on every channel, including alpha,
and is turned on per user with `plexi experiments enable <name>` (see
`docs/CONFIG.md`). Channels still decide update cadence and profile directory.

Use an experiment for product surface that is not part of stable v1. Use config
sections for stable user preferences, such as `[effects]`. CLI app wrappers
(`app open --cli`) are part of stable v1; `--mcp` wrappers are the `mcp_client`
experiment.

## Local RC Flow

Create an isolated stable-tier install without touching beta:

```sh
just channel-install rc-010
plexi-rc-010 --version
just channel-list
```

Installation destinations and ownership are defined in [Distribution contract](DISTRIBUTION.md).

After installing a new or updated channel, open a fresh Plexi pane before testing
completion behavior. Shell registration and cache handling follow the
[Distribution contract](DISTRIBUTION.md).

Workspace config for that RC lives under `.plexi-rc-010/` inside the project
root. For example:

```text
my-project/.plexi-rc-010/config.toml
```

That config affects preferences only. It does not change release tier. The
running binary name decides release-gated feature availability.

## CLI launchers

The contextual bare command and channel-scoped launchers are defined in
[Distribution contract](DISTRIBUTION.md).

## Release Tags

The package requirements, unsigned policy and publication gates live in
[Distribution contract](DISTRIBUTION.md).

Releases are cut by `.github/workflows/release.yml` (tag chosen by
`scripts/release-next-tag.sh`). Apple Silicon only. A started release always
finishes.

| Branch | Publishes | Tag |
|---|---|---|
| `alpha` | nothing; install from source with `just install` on alpha | `vX.Y.Z-alpha.N`, counted locally |
| `beta` | the release run `just promote beta` starts | `vX.Y.Z-beta.N` |
| `main` | a push, made by `just promote main` | `vX.Y.Z` |

`just promote beta` fast-forwards the `beta` branch to `origin/alpha` and starts
the release run. The run does nothing when beta has no commits since the last
beta tag. Otherwise it builds, tests and packages beta's head commit; only if
everything passes it tags that exact commit and publishes the next beta. Run
`just promote beta` again to retry a beta that did not publish.

The workflow's cron is only a backstop for a beta that did not publish. GitHub
starts this repo's scheduled runs 4 to 10 hours after the cron time and
sometimes skips them, so a beta never waits on it.

A source install of alpha is tagged by `scripts/local-alpha-tag.sh`: N counts
up on every install and restarts when `X.Y.Z` changes.

Per-push alpha releases cost about 55 hosted minutes each and served no one but
the owner. The full suite now gates each beta instead of each merge.

`X.Y.Z` is `Cargo.toml`'s version. Once `vX.Y.Z` is released, alpha and beta
count on the next patch, because SemVer ranks `X.Y.Z-alpha.N` below `X.Y.Z`
and the updater only offers newer versions. `main` fails the release when it
has commits but `vX.Y.Z` already exists: bump first. The Python SDK publishes
on stable tags only.

### Stable approval

A stable release run stops twice, before it signs and again before it publishes.
Each stop waits for a reviewer of the GitHub environment `release-stable`. Alpha
and beta runs use no environment and never wait. A stable run fails before it
builds when the environment has no required reviewer
(`scripts/release-approval-gate.sh`). `scripts/test_release_workflow.py` fails
when a job that signs or publishes release assets lacks the environment.

One-time setup by the repository owner:

1. Open <https://github.com/ianjamesburke/PLEXI/settings/environments>, choose
   **New environment**, enter `release-stable`, choose **Configure environment**.
2. Tick **Required reviewers**, add `ianjamesburke`. Leave **Prevent self-review**
   unticked: the owner starts the run and approves it.
3. Untick **Allow administrators to bypass configured protection rules**.
   Choose **Save protection rules**.
4. Under **Deployment branches and tags**, choose **Selected branches and tags**,
   then **Add deployment branch or tag rule**: branch, `main`.

Add no secrets to the environment. To approve, open the run, choose **Review
deployments**, check the commit, tick `release-stable`, then **Approve and
deploy**. Rejecting either stop publishes nothing. A dispatch that republishes a
stable tag or sets `verify_stable` needs `--ref main`, because the branch rule refuses other
refs.

Two limits. Any credential that can act as the reviewer, including a `gh` login on
a machine where agents run, can approve. Signing secrets are repository secrets
because beta signs unattended, so a branch that edits the workflow can still use
them; the environment guards this workflow, not the key.

### Cutting a release

```sh
just changelog       # preview unreleased commits
just bump            # on alpha: version + CHANGELOG commit, pushed (minor|major optional)
just promote beta    # fast-forward beta to alpha and start the run that publishes vX.Y.Z-beta.N
just promote main    # fast-forward main to the newest beta tag's commit; CI publishes vX.Y.Z after approval
```

The full host suite with PTY tests runs on demand via the `Rust host`
workflow (`workflow_dispatch`).

## Channel Update Policy

Release selection, channel acceptance, immutable identity and rollback are
defined in [Distribution contract](DISTRIBUTION.md).
