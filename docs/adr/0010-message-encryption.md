# ADR 0010: Messages are encrypted with MLS, one group per sending device

- **Status:** Proposed
- **Date:** 2026-12-25
- **Related:** [#259](https://github.com/ferrixd/ferrixd/issues/259),
  [specification](/internals/message-encryption),
  [Encryption & Trust Model](/guide/encryption),
  [ADR 0005](/adr/0005-federation-model)

## Context

The server, linked servers and everybody with a copy of the database can read
all messages. Links to encrypted files contain the key, so these files are
readable for the same people. The experimental key directory (since 1.4) had no
client.

Encryption between devices has to fit what ferrixd is:

- **Servers have no common order of events.** After a split, two halves of a
  channel go on separately ([ADR 0005](/adr/0005-federation-model)).
- **People have several devices**, some of which are offline for weeks.
- **The client is a web page.** There is no native code, and a line of IRC with
  its tags holds about 4 kB.
- **The IRCv3 work on encryption is not finished.** Nothing there can be
  followed yet.

## Decision

- **Protocol: MLS (RFC 9420)**, with the ciphersuite
  `MLS_256_XWING_AES256GCM_SHA512_Ed25519`: X-Wing (ML-KEM-768 and X25519) for
  key agreement, AES-256-GCM, SHA-512, Ed25519.
- **One group per sending device and conversation.** The device that writes makes
  a group of all devices that may read, sends each a Welcome, and is the only one
  that speaks in it. The group never changes: when a device comes or goes, after
  one day, or after 100 messages, the sender makes a new group with fresh keys.
- **Direct messages and channels work the same way.** There is no second protocol
  for two people.
- **The server is a post office.** It keeps public keys (the directory), and
  Welcomes until a device fetches them (the mailbox, 30 days). It checks sizes
  and rights, not contents.
- **One long-term key per account**, which every approved device has. It signs the
  key of each device. People compare one number per person, not one per device.
- **The first key seen is trusted**; a later change stops sending until the user
  accepts it.
- **New devices see no older messages.** Older ones stay on the devices that read
  them.
- **Encryption is never taken back silently.** A conversation that was encrypted
  once stays so until the user turns it off.
- **Library: [`ts-mls`](https://github.com/LukaJCB/ts-mls)** 2.0.1, with the
  `@hpke` and `@noble` packages it builds on. Versions are pinned exactly, and
  the code is loaded only where the server offers encryption.

## Alternatives considered

| Option | Pros | Cons |
| --- | --- | --- |
| Signal's Double Ratchet with X3DH or PQXDH, and sender keys for channels | long proven for two people | two protocols; no maintained, reviewed implementation for browsers under a licence that fits; post-quantum versions are newer still |
| Olm and Megolm (vodozemac, as in Matrix) | reviewed implementation, made for federation | WebAssembly build is part of a Matrix SDK; Megolm does not recover after a compromise by itself; no post-quantum key agreement |
| One MLS group per channel, as the RFC intends | one Welcome per member; later changes are cheap | all servers must agree on one order of commits. ferrixd has none across a split: two halves would continue in groups that cannot be joined again |
| OpenMLS compiled to WebAssembly | Rust, several reviews | much larger download, own bindings to maintain, `wasm-unsafe-eval` in the content security policy |
| Wait for IRCv3 | one format for all clients | no date and no draft to build on. The directory and the tags are vendor extensions and can be replaced later |
| Text encryption with a shared password | simple | no forward secrecy, no removal of members, no identities |

## Consequences

- **A netsplit does no harm.** Each sender goes on with its own group; there is
  nothing to merge.
- **The first message to a large channel is expensive**: every sender sends the
  keys to every device, about 4 kB each. The web client stops at 80 devices.
  Large public channels stay unencrypted, where encryption would mean little.
- **Forward secrecy** comes from keys that are deleted after use, and **recovery**
  from the new group with new keys at the latest one day later. The time in which a
  stolen key still opens something is
  [written down](/internals/message-encryption#how-long-a-stolen-key-helps).
- **`ts-mls` has had no independent audit** that we know of, and version 2.0.1 was
  a few days old when it was chosen. It is a risk. The tests here cover our use of
  it, not the library as a whole. An update needs a look at its changes, and the
  published test vectors have to hold.
- **The composition is ours**: credentials, approval, the handling of groups. It has
  not been reviewed by a cryptographer. The feature is therefore experimental and off
  by default ([Security Reviews](/internals/security-reviews)).
- **The server delivers the web client.** A malicious one can deliver a client that
  sends the keys away. Encryption in a web page protects against someone who reads
  the database or the traffic, and against linked servers; not against an operator
  who attacks their own users actively.
- The wire format has a version number (`1:`). A later format can exist next to it.
