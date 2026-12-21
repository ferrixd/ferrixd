# ADR 0001: Record architecture decisions

- **Status:** Accepted
- **Date:** 2026-12-21
- **Related:** [#116](https://github.com/ferrixd/ferrixd/issues/116)

## Context

ferrixd grew from a single-node IRC daemon to a federated server with a
web client, uploads, calls and a plugin host within a few months
(1.0 in July 2026, 1.9 in December 2026). The reasons for the core
choices — SQLite, the concurrency model, the plugin interpreter, the
federation model — were spread across commit messages, the changelog and
code comments. New contributors, reviewers and operators had no single
place to learn why a choice was made, and no way to tell a deliberate
trade-off from an accident.

## Decision

Significant architecture decisions are recorded as ADRs in `docs/adr/`,
one Markdown file per decision, numbered sequentially, using the
[template](/adr/template). They are published with the documentation
site. The process (when to write one, how to supersede one) is described
on the [ADR index](/adr/).

The existing core decisions are recorded retroactively (ADRs 0002–0005).

## Alternatives considered

| Option | Pros | Cons |
| --- | --- | --- |
| Keep decisions in commit messages and the changelog | no extra process | hard to find, scattered, no record of alternatives |
| A wiki outside the repository | easy to edit | not versioned with the code, not reviewed in pull requests |
| ADRs in the repository (chosen) | versioned and reviewed with the code, published with the docs | needs discipline to keep writing them |

## Consequences

- A pull request that changes one of the recorded decisions must add a
  superseding ADR; reviewers check for it (see the
  [pull request template](https://github.com/ferrixd/ferrixd/blob/main/.github/PULL_REQUEST_TEMPLATE.md)).
- Retroactive ADRs describe the decision as implemented, which may differ
  from what was originally planned; where they do, the ADR says so.
