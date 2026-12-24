# External Security Assessment

ferrixd has had [no independent external audit](/internals/security-reviews).
This page prepares one: who is responsible, what is to be assessed, what an
assessor needs, who could do it, and what happens with the result. It is
written for the assessor, for a funder, and for users who want to know where
this stands.

::: info Status
Prepared, not commissioned. No organisation has been contacted, no money has
been applied for, and no date is set. These steps are the maintainer's
decision and are listed under [Next steps](#next-steps).
:::

## Responsibilities and contacts

| Role | Who | Responsible for |
| --- | --- | --- |
| Commissioning, scope, budget | the maintainer, [@josunlp](https://github.com/josunlp) | choosing the assessor, signing, accepting the report |
| Technical contact | the maintainer | questions during the assessment, triage of findings, fixes |
| Assessor | to be chosen | method, findings, severity, the report |
| Confidential channel | a [private security advisory](https://github.com/ferrixd/ferrixd/security/advisories/new) on GitHub, to which the assessor is added as collaborator | findings before their publication |

The project has one maintainer, so there is no second person to stand in or
to review the fixes. An assessor should plan for that, and the fixes should
be part of the contract as a retest.

During an assessment the times of
[SECURITY.md](https://github.com/ferrixd/ferrixd/blob/main/SECURITY.md)
apply to every finding: acknowledged within 72 hours, assessed within 7 days.

## Version

**1.13.0** is the proposed version, at the commit of its release tag:

- it is the release meant for production use, and its line gets fixes for at
  least 90 days after 1.14;
- its release archives carry build provenance, so the assessed source and
  what users download can be connected: run `gh attestation verify` on the
  `.tar.gz` or `.zip`, not on the binary inside.

If the assessment starts later than that window, take the release that is
current then. The version is fixed when the work starts, does not move while
it runs, and is named in the report. Fixes are checked in a retest against
the release that contains them.

## Scope

By priority; an assessor with less time starts at the top.

| No. | Component | Question | Code | Lines |
| --- | --- | --- | --- | ---: |
| 1 | Unauthenticated network input: IRC parser, registration, TLS, WebSocket, HTTP server | crash, hang, unbounded memory, request smuggling | `crates/ferrix-protocol`, `connection.rs`, `websocket.rs`, `httpd.rs`, `web.rs` | 3,800 |
| 2 | Authentication: SASL, SCRAM, passkeys, login tokens, `OPER`, throttling | bypass, enumeration, brute force | `account.rs`, `sasl.rs`, `scram.rs`, `passkey.rs` | 5,000 |
| 3 | Authorisation and visibility: channels, history, search, metadata, operator rights | reading or changing what is not yours | `state.rs`, `command.rs`, `history.rs`, `search.rs` | 26,800 |
| 4 | Federation: native links and the TS6 bridge | what a hostile or broken linked server can do beyond [what it is trusted with](/internals/security) | `link.rs`, `s2s.rs`, `ts6.rs` | 7,100 |
| 5 | Uploads and their encryption format, web client | stored XSS, key leaks, flaws in the `FXE1` container | `filehost.rs`, `web/src` | 19,600 |
| 6 | Call encryption | key agreement (ECDH P-384 + ML-KEM-1024), key rotation, safety code | `web/src/calls` | 3,500 |
| 7 | Plugin sandbox | escape, capability bypass, exhaustion | `plugin.rs` | 3,800 |
| 8 | Admin dashboard and control socket | session handling, CSRF, privilege | `admin.rs`, `control.rs`, `web/src/admin` | 4,800 |

*Lines* counts the named files with their unit tests and comments, as a
measure of effort. Item 5 is all of `web/src`, so it includes the browser
part of items 6 and 8.

Items 5 and 6 need a cryptographer.

**Out of scope:** what SECURITY.md
[excludes](https://github.com/ferrixd/ferrixd/blob/main/SECURITY.md#what-is-not-in-scope),
the inner workings of dependencies (rustls, ring, SQLite, wasmi, LiveKit),
the experimental key directory, denial of service by sheer traffic, and the
infrastructure of GitHub.

**Method wanted:** source code review with full knowledge, supported by
dynamic tests against a server the assessor runs. There is no production
system to test; public servers of other operators must not be touched.

## Documentation for the assessor

| Question | Document |
| --- | --- |
| How is it built? Which component does what? | [Architecture](/internals/architecture) |
| Trust boundaries, cryptography, DoS controls | [Security Model](/internals/security) |
| What does the operator see, what is end-to-end encrypted? | [Encryption & Trust Model](/guide/encryption) |
| Every bound the server enforces | [Limits & Defaults](/reference/limits) |
| Threat model of links, and the wire format | [S2S Protocol](/reference/s2s-protocol), [Federation](/guide/federation) |
| Threat model of reports to a directory service | [Reporting Protocol](/reference/reporting-protocol#threat-model) |
| Plugin interface and capabilities | [Plugin ABI](/reference/plugin-abi) |
| Encrypted uploads | [File Uploads](/guide/uploads#end-to-end-encryption) |
| Encrypted calls | [Calls & E2EE](/guide/calls-e2ee#end-to-end-encrypted-media) |
| Earlier reviews and their limits, automated checks | [Security Reviews](/internals/security-reviews) |
| Known weaknesses and missing features | [Known Limitations](/guide/known-limitations) |
| What is tested together | [Test Matrix](/internals/test-matrix) |
| Why it is the way it is | [Decision records](/adr/) |
| Build, tests, fuzzing | [Building & Testing](/internals/development) |

A server to attack, with every listener on loopback, from the release tag:

```sh
cargo build --release -p ferrixd
cargo test --workspace --all-features     # must be green before you start
./target/release/ferrixd run --dev        # stays in the foreground
```

Each parser that reads from the network has a fuzz target (needs `cargo-fuzz`):

```sh
cargo +nightly fuzz list
cargo +nightly fuzz run s2s_frame fuzz/corpus/s2s_frame fuzz/seeds/s2s_frame
```

Gaps we know of: the fuzz targets have run for minutes, not days, and the
encryption of uploads and calls has a format
description but no formal analysis.

## Possible assessors

Looked up on 2026-12-22 by web search. The organisations' own pages could
**not** be opened from the environment this was written in, so check every
statement before relying on it. No prices are given because none were found.
Nobody here has been asked, and the order is not a ranking.

| Organisation | Relevant published work | To consider |
| --- | --- | --- |
| [Radically Open Security](https://www.radicallyopensecurity.com/) (NL, non-profit) | [sudo-rs](https://rust-digger.code-maven.com/src/sudo-rs-0.2.3/docs/audit/audit-report-sudo-rs.pdf) (Rust), [Servo](https://servo.org/blog/2025/02/26/servo-security-report/) (Rust), [Galène](https://galene.org/NGICore%20Galene%20penetration%20test%20report%202025%201.0.pdf) (WebRTC server) | audits projects funded by NLnet; closest match of subject and funding |
| [X41 D-Sec](https://x41-dsec.de/) (DE) | [Hickory DNS](https://www.x41-dsec.de/security/research/job/news/2025/03/10/hickory-review-2025/) (Rust network server), [rust-vmm](https://ostif.org/wp-content/uploads/2023/11/X41-rustvmm-final_release.pdf) (Rust) | Rust network services; often commissioned through OSTIF |
| [Cure53](https://cure53.de/) (DE) | [rustls](https://cure53.de/pentest-report_rustls.pdf) (with ring and webpki), [Lightway in Rust](https://cure53.de/pentest-report_expressvpn-lightway_2024.pdf) | knows our TLS stack; web and cryptography |
| [Trail of Bits](https://github.com/trailofbits/publications) (US) | [curl's HTTP/3 code](https://curl.se/docs/audits.html), Go's cryptography | broad and deep; publishes many reports |

**Requirements for the choice**, in this order:

1. independent: no involvement in ferrixd's development, no stake in the
   result;
2. published source code reviews of network software in Rust;
3. agrees **before** the start that the full report is published;
4. names the people doing the work and the days spent;
5. includes a retest;
6. for scope items 5 and 6, a named cryptographer.

### Funding

| Way | What was found | Fit |
| --- | --- | --- |
| [NLnet, Restack](https://nlnet.nl/restack/) | grants of €5,000–50,000; the current call closes on **3 January 2027, 12:00 CET**. Grantees of the earlier NGI Zero funds could get an audit by Radically Open Security; whether Restack offers it is not confirmed | good: open internet infrastructure, European; funds development, with the audit as an addition |
| [Sovereign Tech Resilience](https://sovereign.tech/programs/bug-resilience) | open to applications from open-source infrastructure projects; audits run through OSTIF at no cost to the project, for a limited number of participants | possible, but aimed at widely used infrastructure, which ferrixd is not yet |
| [OSTIF](https://ostif.org/) | organises audits (scope, bids, supervision) paid by foundations and companies; no public application form was found | as organiser, once there is a funder |
| Donations, or an operator who depends on ferrixd | — | realistic for a small scope (items 1 and 2) |

## Publication

1. The assessor sends findings through the confidential channel as they are
   made, critical ones at once.
2. Vulnerabilities are fixed on every
   [supported line](/internals/release-policy#supported-versions) and
   published as security advisories that credit the assessor. The default
   embargo is 90 days from the report of a finding, shorter if the fix is
   out, and it ends at once if the problem is being exploited.
3. The **complete report** is published when the fixes are released, at the
   latest 90 days after its delivery. If something is still open then, the
   report appears without the details needed to exploit it, and says so.
4. The project may correct facts in the draft and add a response of its own.
   It has no say in findings or severities.
5. Report, response and date go into the log of
   [Security Reviews](/internals/security-reviews#review-log), the changelog
   and SECURITY.md. An unfavourable result is published the same way.

The wording afterwards: "Version X was assessed by Y in month Z, scope: …",
with a link to the report. Never just "audited".

## Tracking of recommendations

Every finding and every recommendation gets a number (`SA<year>-<n>`) and a
row here, whatever is decided about it:

| Field | Values |
| --- | --- |
| Severity | as rated by the assessor; a different view of ours is a comment |
| Tracked in | an advisory while confidential, afterwards an issue with the label [`security`](https://github.com/ferrixd/ferrixd/labels/security) and a milestone |
| Decision | fix, reduce, accept (with the reason), or not applicable (with the reason) |
| Target | critical and high: a patch release as soon as possible, at most 30 days; medium: 90 days; low and informational: decided within 90 days |
| Closed by | the pull request with its regression test, and the release |
| Confirmed | by the assessor's retest, or "not retested" |

Open rows are reviewed with every minor release (it is in the
[release checklist](/internals/release-policy#release-checklist)). Accepted
risks also appear under [Known Limitations](/guide/known-limitations).

| Number | Finding | Severity | Decision | Tracked in | Closed by | Confirmed |
| --- | --- | --- | --- | --- | --- | --- |
| — | none yet: no assessment has taken place | | | | | |

## Next steps

- [ ] The maintainer confirms responsibilities, version and scope.
- [ ] Decide on funding. The NLnet call above closes on 3 January 2027.
- [ ] Ask at least two organisations for an offer, with a link to this page.
- [ ] Run the fuzz targets for some days before the assessment, so that
      paid time is not spent on what a machine finds.
- [ ] Commission it, fix the version, and announce the period here.
