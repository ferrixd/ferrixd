# Releasing

Cutting a release is publishing a GitHub Release. Everything else — building for
13 targets, checksumming, attaching the assets, and pushing a multi-arch
container image to ghcr.io — is done by
[`release.yml`](https://github.com/ferrixd/ferrixd/blob/main/.github/workflows/release.yml),
which is triggered by the `release: published` event (a bare tag push does
nothing).

This page covers the mechanics. **What** gets released, which versions are
supported, how backports work and the full **release checklist** are in the
[Release & Support Policy](/internals/release-policy).

## The one rule

**Bump the version before you release.** The release workflow's first job refuses
a release whose tag name disagrees with `[workspace.package] version` in
`Cargo.toml` — otherwise the published binaries would report a version they are
not.

## Checklist

```sh
# 1. Bump the version (workspace + the internal dependency's `version = "…"`,
#    web/package.json, the README and the install/deployment guide pins).
$EDITOR Cargo.toml web/package.json
cargo check --workspace          # refreshes Cargo.lock
(cd web && npm install --package-lock-only)

# 2. Record what changed.
$EDITOR CHANGELOG.md

# 3. The gates CI will run anyway — run them first.
cargo fmt --all --check
cargo clippy --workspace --all-targets --all-features -- -D warnings
cargo test --workspace --all-features
cargo deny check

# 4. Prove the artifact, not just the source.
cargo build --release -p ferrixd && ./target/release/ferrixd --version
docker build -t ferrixd:test . && docker run --rm ferrixd:test --version

# 5. Commit and push, then publish the GitHub Release — publishing is what
#    triggers release.yml; a bare tag push no longer does.
git commit -am "Release vX.Y.Z"
git push origin main
gh release create vX.Y.Z --title "ferrixd vX.Y.Z" --generate-notes
#   `gh release create` tags HEAD and publishes in one step — that publish is
#   what starts release.yml. (You can also do it from the GitHub UI.)
```

A `workflow_dispatch` run of the release workflow builds every target and smoke-tests those
[marked as tested](/guide/installation) **without publishing** — use it to smoke-test a change to the build matrix before releasing.

## What the workflow produces

For each of the 13 targets, a version-less archive plus its checksum
(`ferrixd-<target>.tar.gz` / `.zip`, and `.sha256`), attached to a GitHub
release along with a `SHA256SUMS` file. The names carry no version so that
`releases/latest/download/…` stays a stable URL — which is exactly what
[`scripts/install.sh`](https://github.com/ferrixd/ferrixd/blob/main/scripts/install.sh)
downloads and verifies.

Before anything is attached or pushed, `ci/smoke/smoke.py` runs each archive
on its platform (the [platform table](/guide/installation) says which).

At the end the workflow starts `docs.yml` on `main`, which publishes the
[documentation](#documentation) of the new version.

A separate job runs irctest against the tagged source and attaches the
results (`irctest-results.xml`, `.json` and `.md`, and the same as
`irctest-results-rfc1459.*` for that case mapping; see
[IRC Conformance](/reference/conformance)). It does not depend on the
binaries, and a failing test does not keep the report from being attached.

If a job is cancelled or fails, the assets are missing and the install
script finds nothing for that version: re-run the failed jobs, and check the
release page before announcing.

**Finish the previous release's run before publishing the next one.** The
container job tags its image `latest` and with the major version, whether or
not a newer release exists, so an old run completed late moves both tags
back. If that has happened, re-run the container job of the newest release.

## Documentation

The site is built from git by `docs/scripts/build-site.mjs`; nothing has to
be copied or tagged by hand.

| Address | Content |
| --- | --- |
| `/ferrixd/` | the latest release: `main` while its version is the released one (so corrections appear without a release), otherwise the newest tag |
| `/ferrixd/dev/` | the `dev` branch, marked as development version |
| `/ferrixd/vX.Y/` | older minor lines since 1.9, each from its last tag, marked as outdated with the end of support |
| `/ferrixd/releases.json` | the manifest for the [update check](/guide/updates), made from the tags whose release has its downloads: date and `### Security` heading from each tag's `CHANGELOG.md`, the plugin ABI, and the support windows of the [policy](/internals/release-policy#supported-versions) |

A `### Security` section in the changelog therefore makes servers announce
the release as a security release: use it for fixes of vulnerabilities, and
always for them.

To see the whole site locally: `cd docs && npm run build:site` (needs the
tags; the development version is your last commit).

## Publishing to crates.io (optional)

The crates carry complete metadata, but `ferrixd` depends on `ferrix-protocol`,
so the order matters:

```sh
cargo publish -p ferrix-protocol
cargo publish -p ferrixd          # only after the first is on the index
```

## Versioning

[Semantic versioning](https://semver.org/). What 1.x guarantees — the config
schema, the client protocol, the CLI, the plugin ABI, and S2S wire
compatibility — is spelled out in the [roadmap](/internals/roadmap#stability-promise-1-x);
release channels, support windows and the handling of incompatible changes
in the [Release & Support Policy](/internals/release-policy).
