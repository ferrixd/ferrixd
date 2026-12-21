# Release & Support Policy

ferrixd moves fast — sixteen releases between July and December 2026.
This page is the binding policy for what a release is, which versions get
fixes and for how long, how fixes reach older versions, and how
incompatible changes are handled. It applies from **1.10.0** on.
The mechanics of cutting a release are in [Releasing](/internals/releasing).

## Versioning

ferrixd follows [Semantic Versioning](https://semver.org/):

| Part | Raised for | Upgrade |
| --- | --- | --- |
| **major** (`2.0.0`) | incompatible changes to a surface covered by the [stability promise](/internals/roadmap#stability-promise-1-x) | read the upgrade notes; configuration or clients may need changes |
| **minor** (`1.10.0`) | new features, behaviour refinements of Beta features, maturity changes, documentation releases of a milestone | drop-in within 1.x; the changelog's *Upgrading from* section lists anything operators or clients will notice |
| **patch** (`1.10.1`) | bug and security fixes only; no new configuration keys, no new capabilities | drop-in |

## Release channels

| Channel | What it is | For whom |
| --- | --- | --- |
| **`dev` branch** | integration branch; every change lands here first via pull request | contributors; not for production |
| **Pre-release** `vX.Y.Z-rc.N` | an optional release candidate, published as a GitHub *pre-release*; binaries and images are built, but the container `latest` tag is not moved | testers, before a minor release with protocol or storage changes |
| **Stable release** `vX.Y.Z` | a GitHub Release built from `main`; binaries for all targets, `SHA256SUMS`, container images `X.Y.Z`, `X.Y`, `X` and `latest` | everyone |
| **`main` branch** | the code of the latest stable release; changes only through release pull requests from `dev` (or a maintenance branch) | the installer and the documentation site |

Pin a version (`install.sh --version vX.Y.Z`, image tag `X.Y.Z`) in
production, or follow `X.Y` to receive patch releases of one minor line.

## Supported versions

| Line | Support | Until |
| --- | --- | --- |
| **current minor** (1.10.x) | bug fixes and security fixes | the next minor release |
| **previous minor** (1.9.x) | security fixes and fixes for data loss only | **90 days** after the next minor release — for 1.9: 2027-03-21 |
| older 1.x (≤ 1.8) | none — upgrade, which is drop-in within 1.x | — |
| < 1.0 | none | — |

Fixes are released as patch releases of the supported lines. "Security
fix" means a vulnerability within the scope of
[SECURITY.md](https://github.com/ferrixd/ferrixd/blob/main/SECURITY.md).
The table on [SECURITY.md](https://github.com/ferrixd/ferrixd/blob/main/SECURITY.md#supported-versions)
is updated with every minor release.

## Backports

- **Fix forward first.** Every fix lands on `dev` (with a regression
  test) and ships in the next release of the current line.
- **What is backported** to the previous minor line: fixes for security
  issues, data loss or corruption, and crashes or hangs reachable from the
  network. Not backported: features, refactors, performance work,
  behaviour changes, documentation-only changes.
- **How.** A maintenance branch `release/1.Y` is created from the `v1.Y.Z`
  tag when the first backport is needed. The fix is cherry-picked
  (`git cherry-pick -x`), the regression test must pass on that branch, and
  the patch release `v1.Y.(Z+1)` is cut from it through a pull request.
- A backport that would need a behaviour change or a new configuration key
  is not done; the advisory recommends upgrading instead.

## Incompatible changes

- **Covered surfaces** — configuration schema, client protocol (commands,
  numerics, the advertised capability set), CLI, plugin ABI, S2S wire
  protocol — do not change incompatibly within 1.x. An incompatible change
  waits for 2.0.
- **Deprecation before removal.** A covered feature that is to go away is
  first marked **Deprecated** in [Feature Maturity](/reference/maturity) and
  the changelog, with its replacement. It keeps working for at least **one
  minor release and 90 days**; it is removed in the next major release.
  A deprecated configuration key must make `ferrixd check` warn.
- **Exceptions**, each announced in the changelog:
  - `draft/` IRCv3 capabilities follow their specifications; a ratified name
    is offered alongside the draft name for one minor release (the alias
    window in the [capability reference](/reference/capabilities#draft-specifications-and-ratification));
  - **Experimental** features may change incompatibly in a minor release;
  - security fixes may change behaviour when there is no compatible fix;
    the changelog says so in its *Upgrading from* section.
- **Behaviour changes** that are compatible but noticeable (stricter
  validation, a changed default for new installations) are listed under
  *Upgrading from X.Y* in the changelog of the minor release that makes
  them, never in a patch release unless they are security fixes.

## Release checklist

For every stable release (patch releases skip the items marked *minor*):

**Scope**

- [ ] Every issue of the milestone is closed or moved to another milestone.
- [ ] *minor:* [Feature Maturity](/reference/maturity) reviewed and its
      "Last reviewed" line updated.
- [ ] *minor:* [Known Limitations](/guide/known-limitations) reviewed:
      resolved items removed, new ones added.
- [ ] *minor:* [Security Reviews](/internals/security-reviews) log updated
      if a review took place.
- [ ] *minor:* the supported-versions tables here and in `SECURITY.md`
      updated.

**Content**

- [ ] `CHANGELOG.md`: a dated section for the version, with *Upgrading from*
      for any noticeable change, and the compare links at the bottom.
- [ ] Version bumped everywhere: `[workspace.package] version` and the
      internal `ferrix-protocol` dependency in `Cargo.toml`, `Cargo.lock`
      (`cargo check`), `web/package.json` and `web/package-lock.json`, the
      README, and the version pins in the installation and deployment guides.
- [ ] Docs updated for every user-visible change; the capability matrix
      test passes.

**Gates**

- [ ] `cargo fmt --all --check`
- [ ] `cargo clippy --workspace --all-targets --all-features -- -D warnings`
- [ ] `cargo test --workspace --all-features`
- [ ] `cargo deny check`
- [ ] `cd web && npm ci && npm run typecheck && npm test && npm run build`
- [ ] `cd docs && npm ci && npm run build`
- [ ] The release binary and container image report the new version
      (`ferrixd --version`).
- [ ] The release pull request's CI is green; review comments are addressed.

**Publish**

- [ ] The release pull request (`dev` → `main`) is merged by a maintainer.
- [ ] `gh release create vX.Y.Z --title "ferrixd vX.Y.Z" --notes-file …`
      (or the UI) — publishing starts `release.yml`.
- [ ] Prepared security advisories are published, naming the fixed version.
- [ ] Check the release: all 13 archives and `SHA256SUMS` are attached, the
      installer installs the new version, and `ghcr.io/ferrixd/ferrixd:X.Y.Z`
      runs.
- [ ] The milestone is closed.

## LTS evaluation

Whether to designate a long-term-support line was evaluated for 1.10 and
**rejected for now**; the reasoning is recorded in
[ADR 0006](/adr/0006-no-lts-line-yet). In short: within 1.x every upgrade
is drop-in, the project has one maintainer, and a maintained LTS branch
would split the time available for fixes. The 90-day security window for
the previous minor line covers the gap between minor releases. The
decision is revisited when one of the conditions in the ADR is met.
