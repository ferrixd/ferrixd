# ADR 0006: No long-term-support line for 1.x yet

- **Status:** Accepted
- **Date:** 2026-12-21
- **Related:** [#146](https://github.com/ferrixd/ferrixd/issues/146),
  [Release & Support Policy](/internals/release-policy)

## Context

[#146](https://github.com/ferrixd/ferrixd/issues/146) asked to evaluate an
LTS branch: a minor line that receives security and critical fixes for a
long period (typically 12–24 months) while new minor releases continue.
Facts at 1.10.0:

- sixteen releases in five months; minor releases every few days to weeks
  during December 2026;
- every 1.x upgrade is drop-in for the covered surfaces (configuration,
  client protocol, CLI, plugin ABI, S2S), and mixed-version 1.x networks
  interoperate;
- one maintainer (`CODEOWNERS`), with AI-assisted development;
- no known distribution packages or deployments that require a frozen line;
- no independent security audit yet ([#128](https://github.com/ferrixd/ferrixd/issues/128)).

## Decision

No LTS line is designated for now. Support is: the current minor line
(bug and security fixes) and the previous minor line (security and
data-loss fixes for 90 days after its successor), as described in the
[policy](/internals/release-policy#supported-versions).

The decision is revisited — and a 1.x minor line may be designated LTS
with 12 months of security fixes — when any of these holds:

1. a second maintainer shares release work;
2. a distribution or a significant deployment asks for a frozen line;
3. minor releases slow to a cadence of a month or more;
4. an external security assessment has been completed for a release that
   could serve as the base.

## Alternatives considered

| Option | Pros | Cons |
| --- | --- | --- |
| Designate 1.10 as LTS now | predictable for cautious operators | backports to a line that diverges by many releases a month; one maintainer's time split; the base has had no external audit |
| Support every minor line for 6–12 months | simple to state | at the current cadence, many parallel lines |
| Only the latest release is supported | least work | operators would have to upgrade within days to keep security fixes |
| Current + previous minor for 90 days (chosen) | a fixed window to upgrade; bounded backport work | no long freeze for operators who want one |

## Consequences

- Operators who want stability pin a minor line (`X.Y` image tag) and
  upgrade within 90 days of each minor release.
- Backports go to at most two lines at a time, through `release/1.Y`
  branches created on demand.
- The supported-versions table must be updated with every minor release;
  it is part of the release checklist.
