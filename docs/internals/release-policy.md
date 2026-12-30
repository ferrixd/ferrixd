# Release & Support Policy

ferrixd moves fast — twenty-seven releases between July and December 2026.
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
| **Maintenance release** `v1.Y.Z` | a patch release of an older line, built from `release/1.Y`; binaries, `SHA256SUMS` and images `X.Y.Z` and `X.Y` only — `X`, `latest` and the installer's *latest* release stay on the newest line | operators on an older line inside its support window |
| **`main` branch** | the code of the latest stable release; changes only through release pull requests from `dev` | the installer and the documentation site |

Pin a version (`install.sh --version vX.Y.Z`, image tag `X.Y.Z`) in
production, or follow `X.Y` to receive patch releases of one minor line.

## Supported versions

| Line | Support | Until |
| --- | --- | --- |
| **current minor** (1.18.x) | bug fixes and security fixes | the next minor release |
| **superseded minor lines** (1.17.x, 1.16.x, 1.15.x, 1.14.x, 1.13.x, 1.12.x, 1.11.x, 1.10.x, 1.9.x) | security fixes and fixes for data loss only | **90 days** after the release of their successor — for 1.17: 2027-03-31, for 1.16: 2027-03-29, for 1.15: 2027-03-24, for 1.14 and 1.13: 2027-03-23, for 1.12, 1.11 and 1.10: 2027-03-22, for 1.9: 2027-03-21 |
| older 1.x (≤ 1.8) | none — upgrade, which is drop-in within 1.x | — |
| < 1.0 | none | — |

Every minor line keeps its full 90-day window after its *successor* is
released, even if further minor releases follow inside that window: if
1.11 and 1.12 both ship within 90 days of 1.10, then 1.9 (until its date
above), 1.10 (90 days after 1.11) and 1.11 (90 days after 1.12) all
receive security fixes until their windows end. At the current cadence
that can be more than two lines at once; the windows do not shorten.

Fixes are released as patch releases of the supported lines. "Security
fix" means a vulnerability within the scope of
[SECURITY.md](https://github.com/ferrixd/ferrixd/blob/main/SECURITY.md).
The table on [SECURITY.md](https://github.com/ferrixd/ferrixd/blob/main/SECURITY.md#supported-versions)
is updated with every minor release.

## Backports

- **Fix forward first.** Every fix lands on `dev` (with a regression
  test) and ships in the next release of the current line.
- **What is backported** to each superseded line inside its window: fixes for security
  issues, data loss or corruption, and crashes or hangs reachable from the
  network. Not backported: features, refactors, performance work,
  behaviour changes, documentation-only changes.
- **How.** A maintenance branch `release/1.Y` is created from the `v1.Y.Z`
  tag when the first backport is needed. The fix is cherry-picked
  (`git cherry-pick -x`), the regression test must pass on that branch, and
  the patch release `v1.Y.(Z+1)` is cut from it through a pull request
  into `release/1.Y` — see [Maintenance releases](#maintenance-releases).
  `main` is not touched and stays on the newest line.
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
      if a review took place, and open rows of the
      [assessment tracking](/internals/security-assessment#tracking-of-recommendations)
      reviewed.
- [ ] *minor:* the supported-versions tables here and in `SECURITY.md`
      updated.
- [ ] *minor:* the previous release added to the upgrade and federation
      jobs in `ci.yml` and `reliability.yml` and to the reference databases
      (`tests/upgrade.rs`), and the matrices in
      [Server Compatibility](/reference/server-compatibility) and
      [IRC Conformance](/reference/conformance) updated from this build's
      results.

**Content**

- [ ] `CHANGELOG.md`: a dated section for the version, with *Upgrading from*
      for any noticeable change, and the compare links at the bottom.
- [ ] Version bumped everywhere: `[workspace.package] version` and the
      internal `ferrix-protocol` dependency in `Cargo.toml`, `Cargo.lock`
      (`cargo check`), `web/package.json` and `web/package-lock.json`, the
      README, and the version pins in the installation and deployment guides.
- [ ] New configuration keys listed under *Keys by version* in the
      [configuration reference](/reference/config#keys-by-version).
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
- [ ] The documentation shows the new version, and
      `https://ferrixd.github.io/ferrixd/releases.json` lists it.
- [ ] The milestone is closed.

## Maintenance releases

A patch release of a superseded line `1.Y` while `main` is on a newer
line:

1. Create `release/1.Y` from the last tag of the line if it does not exist
   yet: `git switch -c release/1.Y v1.Y.Z && git push -u origin release/1.Y`.
   **Before the first maintenance release from it**, bring the image-tag
   rules of `.github/workflows/release.yml` from `main` onto the branch
   (`flavor: latest=false` and the `target_commitish == 'main'` conditions)
   and check them in the pull request. A release runs the workflow of its
   tagged commit, not the one on `main`: a branch made from a tag older
   than 1.10.0 still has the old rules and would move `1` and `latest`.
2. Open a pull request into `release/1.Y` with the cherry-picked fixes
   (`git cherry-pick -x`), the version bumped to `1.Y.(Z+1)` and a
   `CHANGELOG.md` section for it. Run the gates above on that branch.
3. After the merge, publish from the branch, **not** as the latest release:

   ```sh
   gh release create v1.Y.(Z+1) --target release/1.Y --latest=false \
     --title "ferrixd v1.Y.(Z+1)" --notes-file …
   ```

   `--latest=false` keeps GitHub's *latest* release — which
   `install.sh` and the `releases/latest/download/…` URLs use — on the
   newest line. `release.yml` publishes the images `1.Y.(Z+1)` and `1.Y`
   only; it moves `1` and `latest` only for releases whose target is
   `main`.
4. Bring the changelog entry forward: add the `1.Y.(Z+1)` section to
   `CHANGELOG.md` on `dev` through a normal pull request, so the history on
   `main` lists every release.
5. Start `docs.yml` on `main` (`gh workflow run docs.yml --ref main`), so
   that the documentation of the line and the update manifest include the
   release. A branch made from 1.13 or later does this by itself.

`main` changes only through release pull requests from `dev`; it never
receives a maintenance branch.

## LTS evaluation

Whether to designate a long-term-support line was evaluated for 1.10 and
**rejected for now**; the reasoning is recorded in
[ADR 0006](/adr/0006-no-lts-line-yet). In short: within 1.x every upgrade
is drop-in, the project has one maintainer, and a maintained LTS branch
would split the time available for fixes. The 90-day security window
after each line's successor covers the gap between minor releases. The
decision is revisited when one of the conditions in the ADR is met.
