# Security Reviews

This page records which security reviews ferrixd has had, of which kind,
for which versions, and with which limits — so that "audited" is never
read as more than it was.

::: warning No independent external audit yet
As of 1.16.0, **no independent third party has audited ferrixd**. All
reviews listed here were done by the project itself, with AI-assisted
tooling, or by automated services. An external assessment is
[prepared](/internals/security-assessment), but not commissioned.
:::

## Kinds of review

| Kind | Who / what | Independent of the authors? | Ongoing? |
| --- | --- | --- | --- |
| **Automated checks in CI** | compiler and lints, tests, fuzzing, dependency audit, conformance suite (below) | no — they check what the project chose to check | every push and pull request |
| **Internal review, AI-assisted** | the maintainer directing Claude Code sessions to audit the code base, then reviewing and merging the fixes | no | per release, when scheduled |
| **Automated AI code review** | CodeRabbit (and Codacy) comments on pull requests, triaged by the maintainer | partly — a third-party tool, but no human auditor and no audit scope | on pull requests |
| **External independent audit** | a security firm or independent researchers with a defined scope and a report | yes | none so far ([prepared](/internals/security-assessment)) |
| **Vulnerability reports** | anyone, through [private reporting](https://github.com/ferrixd/ferrixd/security/advisories/new) | yes | open at all times — see [SECURITY.md](https://github.com/ferrixd/ferrixd/blob/main/SECURITY.md) |

## Review log

| When | Version reviewed | Kind | Scope | Outcome | Evidence |
| --- | --- | --- | --- | --- | --- |
| 2026-07 (1.0.0) | 1.0.0 | design hardening, CI checks | parser, connection limits, TLS-first transport, S2S origin checks | design rules enforced by lints and tests; no separate review report | [CHANGELOG 1.0.0 → Security](https://github.com/ferrixd/ferrixd/blob/main/CHANGELOG.md#100--2026-07-16) |
| 2026-12-10 | `dev` between 1.7.1 and 1.8.0 | internal, AI-assisted — **five rounds** | whole project: server (SASL/SCRAM, throttling, history visibility, channels, bans, S2S listener), HTTP server, uploads, admin dashboard, control socket, web client | fixes with regression tests, shipped in 1.8.0 | commits [7f498b1](https://github.com/ferrixd/ferrixd/commit/7f498b1), [d1ae350](https://github.com/ferrixd/ferrixd/commit/d1ae350), [bbe6de4](https://github.com/ferrixd/ferrixd/commit/bbe6de4), [44a7d84](https://github.com/ferrixd/ferrixd/commit/44a7d84), [e5d9569](https://github.com/ferrixd/ferrixd/commit/e5d9569); [CHANGELOG 1.8.0 → Security](https://github.com/ferrixd/ferrixd/blob/main/CHANGELOG.md#180--2026-12-12) |
| 2026-12-10 … 12 | the 1.8.0 release branch | automated AI code review, eleven rounds | the full diff of the release pull request | findings checked one by one; valid ones fixed before release | [pull request #94](https://github.com/ferrixd/ferrixd/pull/94) |
| 2026-12-16 | 1.9.1 | automated AI code review (CodeRabbit, Codacy) | the release diff (multiline messages in history and over S2S) | findings addressed in follow-up commits | [pull request #108](https://github.com/ferrixd/ferrixd/pull/108) |
| 2026-12-23 | 1.15.0 (`dev`) | internal, AI-assisted | whole project, looking for bugs, missing features and gaps: server, links, plugins, web client, the plugin and SDK repositories | six security findings and about 90 other issues; fixed in 1.16.0 with regression tests | [CHANGELOG 1.16.0 → Security](https://github.com/ferrixd/ferrixd/blob/main/CHANGELOG.md#1160--2026-12-24), issues [#169](https://github.com/ferrixd/ferrixd/issues/169) to [#250](https://github.com/ferrixd/ferrixd/issues/250) |

Issues fixed from round 1 of the December audit were prepared as private
GitHub security advisories to be published with 1.8.0. Published
advisories are listed at
[github.com/ferrixd/ferrixd/security/advisories](https://github.com/ferrixd/ferrixd/security/advisories).

## Continuous automated checks

Run by [`ci.yml`](https://github.com/ferrixd/ferrixd/blob/main/.github/workflows/ci.yml)
on every push and pull request:

| Check | What it establishes | What it does not |
| --- | --- | --- |
| `unsafe_code = "forbid"` (compiler) | no `unsafe` in ferrixd's own crates | dependencies may use `unsafe` (rustls, ring, tokio, SQLite via `rusqlite`, …) |
| clippy with `unwrap_used`, `expect_used`, `panic`, `todo` denied | no explicit panics outside tests | panics from indexing, arithmetic overflow in debug, or dependencies are not excluded by lints |
| `cargo test` (unit and integration suites) | the tested behaviour, including regression tests for every audit fix | untested paths |
| `cargo-deny` | known advisories (RustSec), licences, banned and duplicate crates | unknown vulnerabilities in dependencies |
| fuzz smoke runs (7 targets, 40 s each: client lines, S2S and TS6 frames, HTTP, WebSocket, SCRAM, WebAuthn) | the parsers survive a short fuzzing run on every change; what they find is kept as the start of the next run | long-running fuzzing |
| irctest conformance | protocol behaviour against an external suite, with a list of expected failures | security properties as such |
| web client tests (incl. accessibility checks) | tested UI behaviour | browser security of the deployed client |

## Methodological limits

Anyone relying on these reviews should know their limits:

- **Not independent.** Internal and AI-assisted reviews were directed by
  the same maintainer who wrote or directed the code. Blind spots are
  shared between the code and its review.
- **AI-assisted review** finds many classes of bugs quickly (missing
  checks, races, injection into protocol lines) but can miss issues that
  need deep domain knowledge or a threat model nobody described to it, and
  can report false positives. Every finding was checked by hand; findings
  judged invalid were not fixed.
- **No formal scope or threat model document** existed for the December
  rounds beyond the [Security Model](/internals/security) and
  [SECURITY.md](https://github.com/ferrixd/ferrixd/blob/main/SECURITY.md)
  scope; there are no separate review reports beyond the commit messages,
  the changelog and the pull request discussions linked above.
- **Cryptography** (post-quantum TLS via rustls, the call E2EE scheme,
  [encrypted messages](/internals/message-encryption), the upload container,
  Web Push encryption) has not been reviewed by a
  cryptographer. The schemes use standard primitives, but their
  composition is project-specific.
- **Point in time.** A review covers the code at that version. Code
  changed since is covered only by CI and by later reviews.

## Future assessments

| Item | Status |
| --- | --- |
| Independent external security assessment | [prepared](/internals/security-assessment): scope, documents, candidates, publication; not commissioned |
| Longer fuzzing (hours per target, before a release) | not yet planned |
| Review of [message encryption](/internals/message-encryption) by a cryptographer: the design, the web client's code (`web/src/e2ee/`) and its use of `ts-mls` | needed before it is more than experimental; not commissioned |
| Review of the call E2EE and upload encryption design by a cryptographer | not yet planned |

New reviews are added to the log above when they are completed, with the
version, scope, kind and a link to the evidence (report, commits or pull
request). See the [release policy](/internals/release-policy#release-checklist)
for when this page is updated.
