# ADR 0008: Opt-in reporting with signed, separate identities

- **Status:** Accepted
- **Date:** 2026-12-22
- **Related:** [#152](https://github.com/ferrixd/ferrixd/issues/152),
  [guide](/guide/reporting), [protocol and threat model](/reference/reporting-protocol)

## Context

Two wishes need a central service: a public list of servers, and numbers on
how ferrixd is used. They pull in opposite directions. A listing is public
and names the server; statistics should be anonymous. The service is a
separate project, so the protocol has to be fixed independently of it.

## Decision

- **One section, two switches.** `[reporting.heartbeat]` and
  `[reporting.listing]`, both off, and no built-in URL.
- **Two identities.** One Ed25519 key each, random, made with the first
  report. A shared ID would turn the anonymous heartbeat of a listed server
  into a named one.
- **Signed requests, optional token.** The signature makes an identity
  unforgeable without any registration. A service that wants to admit only
  known servers can hand out tokens on top.
- **Ranges, not counts**, for users, channels and uptime.
- **Verification over IRC.** The service connects to the advertised address
  and has a nonce signed. This proves control of exactly what is advertised,
  needs no additional open port, no DNS record and no web server.
- **Listings expire** unless renewed. A server that is gone, or whose
  operator only removed the configuration, disappears without a request.
- **Preview.** `ctl reporting preview` uses the same code that builds the
  request, so it cannot differ from it.

Left to each service: moderation before publishing, abuse handling, the form
of public statistics. The protocol only sets limits (retention, minimum
group size, no joining of the two identities).

## Alternatives considered

| Option | Pros | Cons |
| --- | --- | --- |
| One identity for both | simpler | de-anonymises the heartbeat |
| Bearer token only | no cryptography in the client | needs registration before the first report; the token is all an attacker needs |
| DNS TXT or `/.well-known/` file as proof | common | many servers have neither at hand; proves the name, not the IRC port |
| Exact counts | better statistics | exact counts over time are a fingerprint |

## Consequences

- The project has to run or endorse a service before the feature is useful;
  until then the documentation says that there is none.
- The number of identities is an upper bound that can be inflated. Published
  statistics have to say so.
- The formats are public interface: changes need a new protocol version.
