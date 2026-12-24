---
maturity: experimental
since: '1.13'
---

# Reporting Protocol

Version 1 of the protocol between ferrixd and a directory service. For
operators: [Directory & Heartbeat Reports](/guide/reporting). Why it is
built this way: [ADR 0008](/adr/0008-reporting-protocol).

"Must" and "should" below apply to anyone who runs a service.

## Requests

HTTPS with a valid certificate (plain HTTP only to a loopback address).
Relative to the configured `url`:

| Request | Meaning |
| --- | --- |
| `POST /v1/heartbeat` | the instance is alive |
| `PUT /v1/listing` | create or renew the listing of this identity |
| `DELETE /v1/listing` | remove it (empty body) |

| Header | Value |
| --- | --- |
| `Ferrixd-Key` | the identity's Ed25519 public key (32 bytes, base64) |
| `Ferrixd-Timestamp` | Unix seconds |
| `Ferrixd-Signature` | Ed25519 signature (base64) over the text below |
| `Authorization` | `Bearer <token>`, only if the operator configured one |

The signed text, joined by single newlines without a trailing one:

```text
ferrixd-report-v1
<METHOD>
<path, including a base path of the service>
<timestamp>
<SHA-256 of the body, lowercase hex>
```

Any `2xx` answer means accepted; the body is ignored, but it has to be
complete and at most 16 KiB. An empty `204` is best. Everything else counts
as a failure, and the server retries after about 1, 2, 4… minutes up to its
interval. Redirects are not followed.

## Identity

The `instance` field is the first 16 bytes of the SHA-256 of the public key,
in lowercase hex. Heartbeat and listing use different keys, so a service
cannot connect them by it, and must not try to by other means (such as the
IP address).

## Bodies

JSON. A service must ignore fields it does not know.

```json
{
  "protocol": 1,
  "instance": "9f2c0d6b1e5a47c3b8d90a7e4f1c2b36",
  "version": "1.16.0",
  "plugin_abi": 5,
  "os": "linux",
  "uptime": "7-29d",
  "users": "10-49",
  "channels": "10-49",
  "features": ["federation", "persistence"]
}
```

```json
{
  "protocol": 1,
  "instance": "41d7a90c5be2f86310ce4b7d2a9f5e08",
  "name": "ExampleNet",
  "description": "A friendly server about examples.",
  "address": "irc.example.org:6697",
  "tls": true,
  "website": "https://example.org",
  "contact": null,
  "tags": ["community", "english"]
}
```

The ranges of `users`, `channels` and `uptime` are listed in the
[guide](/guide/reporting#heartbeat).

## Checks a service must make

1. `Ferrixd-Timestamp` is within 5 minutes of its own clock, and newer than
   the last one accepted from this key (no replays).
2. The signature verifies, and `instance` in the body matches the key. A
   `DELETE` has no body: `Ferrixd-Key` alone says whose listing it is.
3. The body is at most 16 KiB and its fields keep the documented limits
   ([listing limits](/reference/config#reporting-listing)). All text is
   untrusted: escape it, and do not turn `contact` into a link unchecked.
4. Requests are rate limited per source address and per key. Keys are free
   to make, so a count of keys is not a count of servers; statistics should
   also limit new keys per source network.

## Verifying a listing

A listing must not be shown before its address is verified, and must be
verified again at least daily, and when `address` changes. The service
connects to `address` (with TLS if `tls` is true, sending the host name as
SNI) and sends, without registering:

```text
LISTING CHALLENGE <nonce>
```

with a fresh random nonce of 16 to 64 letters and digits. The server
answers

```text
:<server> LISTING PROOF <instance> <public key> <signature>
```

The key must be the one the listing was sent with, and the signature must
verify over

```text
ferrixd-listing-proof-v1
<nonce>
<address, exactly as in the listing>
```

A server that does not advertise itself does not know the command.

The service connects to an address somebody else chose. It must resolve the
name itself, refuse private, loopback, link-local and other non-public
addresses, connect to the address it checked, and use short timeouts.

## Expiry and retention

- A listing must be removed 8 days after its last accepted `PUT` (the
  longest interval is 7 days, plus jitter), and at once on `DELETE`.
- An identity whose heartbeat stops should count as inactive after 8 days,
  and should be deleted after 90.
- Source IP addresses should be used for rate limiting only and deleted
  within 7 days. Published statistics should not show groups of fewer than
  5 instances.

Whether listings are reviewed by a person first, and how abuse is handled,
is up to each service. It should say so publicly.

## Threat model

| Threat | Answer |
| --- | --- |
| Somebody lists another person's server | the address must sign a fresh nonce with the listing's key |
| Somebody changes or removes a foreign listing | every request is signed by its key |
| Replayed requests | timestamp in the signature, checked by the service |
| Invented heartbeats inflate the statistics | not prevented, only made more expensive: rate limits, and optionally tokens |
| The service, or somebody who breaks into it, identifies anonymous instances | ranges instead of counts, separate random identities, no names; the IP address remains visible to it |
| The service attacks the server through its answer | only the status is used, at most 16 KiB are read, 10 s timeout |
| The service is used to scan internal networks | it refuses non-public addresses |
| The server is used as a signing oracle | the signed text has a fixed prefix, and the nonce is only letters and digits |
| A listed server's proof is relayed by a man in the middle | the proof names the configured address, so it is useless for another one |

## Versioning

The version is in the path, in `protocol` and in the signed text. New
optional fields may be added to version 1. Anything else (a new meaning, a
new signature format) is a new version with a new path, and a service should
keep accepting version 1 for as long as a ferrixd release that speaks it is
[supported](/internals/release-policy).

## Running your own service

Implement the three requests, the checks and the listing verification, and
give operators the URL for `[reporting] url`. The repository
[ferrixd/ferrixd-connection-service](https://github.com/ferrixd/ferrixd-connection-service)
is the place for the reference implementation. For a test, any HTTP server
that answers `204` on loopback will do; ferrixd's own
[tests](https://github.com/ferrixd/ferrixd/blob/main/crates/ferrixd/tests/outbound.rs)
contain a small one that verifies the signatures.
