# ADR 0007: Update check against a static manifest

- **Status:** Accepted
- **Date:** 2026-12-22
- **Related:** [#153](https://github.com/ferrixd/ferrixd/issues/153),
  [Updates](/guide/updates), [ADR 0008](/adr/0008-reporting-protocol)

## Context

Releases are frequent and a superseded minor line gets security fixes for
only 90 days, so operators need to hear about releases. A server that
contacts a third party on its own is a privacy and trust question, though.

## Decision

- **Source.** A static `releases.json`, generated from the changelog and the
  tags and published with the documentation. The URL is configurable.
- **Request.** One plain `GET` with constant headers. No version, not even
  in the User-Agent; the comparison happens on the server. No
  `If-None-Match`: a validator would be a cookie in all but name, and the
  file is a few kilobytes.
- **Interval.** 5 to 60 seconds after the start, then every 24 hours ±10 %.
  Bounded to 1–720 hours.
- **Caching.** The last result is kept in memory only. A restart checks
  again.
- **Failure.** 10 seconds timeout, 256 KiB limit. Failures are logged at
  `debug` and retried after 1, 2, 4… hours up to the interval. The task is
  separate: nothing waits for it.
- **Validation.** Known schema number, strict semantic versions, plausible
  dates. No free text from the manifest is shown. Anything malformed is
  discarded as a whole.
- **Default.** Off when the `[updates]` section is absent, on in the
  configuration that `gen-config` writes. An upgraded server therefore makes
  no new connection, and a new operator sees the section and the comment
  above it before the first start.
- **Operators.** Told in-band once per release and after `OPER`, because
  that is where they are. It can be turned off.
- **Signing.** The manifest is not signed separately; HTTPS authenticates
  the host. Nothing is installed from it, so the worst a forged manifest can
  do is announce a release that does not exist or hide one. This has to be
  revisited before anything ever acts on the manifest.

## Alternatives considered

| Option | Pros | Cons |
| --- | --- | --- |
| GitHub Releases API | no file to maintain | 60 requests per hour and address, shared behind NAT; large answers; no support dates or ABI |
| Static manifest with the docs (chosen) | cacheable, easy to mirror, carries support dates | must be regenerated with each release (done by the pipeline) |
| On by default everywhere | reaches most servers | an upgrade would start contacting a third party nobody configured |
| Off everywhere, documentation only | no surprise at all | the operators who most need it never find it |
| Signed manifest | independent of the host | a key to manage and rotate, for a notice |

## Consequences

- Servers configured before 1.13 are not informed until their operator adds
  the section; the upgrade notes say so.
- The pipeline must publish the manifest with every release, also for
  maintenance releases of older lines.
