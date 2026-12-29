# Message Encryption <Maturity level="experimental" since="1.17" />

This page specifies end-to-end encrypted messages: what goes over the wire, what
each side has to check, and which attacks it is meant to stop. It is for authors of
clients and for reviewers. For users there is
[Encryption & Trust Model](/guide/encryption#end-to-end-encryption-of-messages);
the reasons for the design are in [ADR 0010](/adr/0010-message-encryption).

::: warning Not reviewed by a cryptographer
The parts are standard (MLS, X-Wing, Ed25519). How they are put together here is not,
and nobody independent has checked it. The format may still change. See
[Security Reviews](/internals/security-reviews).
:::

## Overview

1. Each **account** has one long-term key. Each **device** has a key of its own, signed
   by the account key.
2. Each device publishes its key and a supply of **key packages** in the
   [key directory](/guide/calls-e2ee#end-to-end-encryption-key-directory).
3. To write, a device makes an **MLS group** of all devices that may read and sends them
   the Welcome through the **mailbox** (`KEYS SEND`).
4. The message itself is an ordinary `PRIVMSG` with the ciphertext in a tag. History,
   links between servers and multi-device delivery work as for any message.

`base64url` below is without padding. Account and channel names are folded as the
server folds them (`CASEMAPPING`).

## Messages

| Part | Value |
| --- | --- |
| Tag | `+ferrix.chat/e2ee=1:<base64url>`: version 1, then an `MLSMessage` with a `PrivateMessage` |
| Text | whatever the client sends; the server replaces it with `[Encrypted message: this client cannot show it]` |
| Length | at most 4000 characters in the tag; longer texts are several messages |

The server removes all other client-only tags that say something about the content, such
as `+draft/reply`. They belong into the plaintext, which is a JSON object in UTF-8:

| Field | Meaning |
| --- | --- |
| `to` | **required.** The channel, or the two accounts of a direct conversation in ascending order |
| `text` | the text |
| `action` | `true` for `/me` |
| `reply` | the `msgid` it answers, or that a reaction belongs to |
| `voice` | duration and waveform, as in `+ferrix.chat/voice` |
| `react`, `unreact` | a reaction set or taken back; needs `reply` |

The object is followed by spaces up to a multiple of 160 bytes, at least one. This hides the
exact length. A reaction is a `TAGMSG` with the same tag, and `+draft/persist` to
keep it in the history.

**The reader must check** that:

- the message is an application message of epoch 1, sent by leaf 0 of its group;
- the account in the sender's credential is the `account` tag of the message;
- `to` is the conversation the message arrived in. Otherwise a server could show a message
  somewhere else. After a channel was renamed, its former names count, too;
- it has not been read before: a copy with another `msgid` is not a new message.

## Identities

The **account key** is an Ed25519 key. All approved devices of the account have it. The
**device key** is the MLS signature key and never leaves the device.

The MLS credential is `basic`. Its identity is a JSON object:

| Field | Meaning |
| --- | --- |
| `account`, `device` | the folded account and the device's name in the directory |
| `key` | public account key, base64url |
| `cert` | Ed25519 signature by the account key (below) |
| `pending` | `true` for a device nobody has approved; then `key` is the device key and `cert` is `none` |

`statement(a, b, …)` is each part with its length in front as a 16-bit big-endian number. The
certificate signs `statement("ferrix-e2ee device 1", account, device, device key)`.
Whoever adds a device to a group, or joins one, checks the certificate. A device that is
`pending` never gets a message; it only gets the note that approves it.

### Safety number

`SHA-512(statement("ferrix-e2ee safety 1", account₁, key₁, account₂, key₂))`, with the accounts in
ascending order. The first 60 bytes give 12 groups: each five bytes, as a big-endian number,
modulo 100 000, with five digits.

### Approving a device

A new device has no account key. It publishes `pending_<device key>` as its identity key and
shows a code:

1. The code is base32 (`ABCDEFGHJKMNPQRSTVWXYZ0123456789`) of 15 bytes: the first 10 of
   `SHA-256(statement("ferrix-e2ee device code 1", device key as base64url))`, then 5 random
   ones.
2. The user types it on an approved device. That device compares the first 16 characters with
   the key in the directory, so a server cannot put another device in its place.
3. It sends the new device the account key in an MLS group of these two, with
   `HMAC-SHA-256(code, statement("ferrix-e2ee approve 1", account key, device key))`. The code is
   as shown, in groups of four with spaces.
4. The new device checks the code. So it accepts the account key only from somebody who has
   seen its screen. After three wrong ones it shows a new code.

An account's first device makes the account key. If all devices are lost, the user starts over
with a new key, and everybody they write to is told.

## Keys and groups

| Field of the bundle | Content |
| --- | --- |
| `identity_key` | the account key, or `pending_…` |
| `signed_prekey` | an MLS `KeyPackage` that may be used more than once ("last resort") |
| `prekeys` | key packages for one use |
| `signature` | the device's certificate, or its public key while it waits for approval. It shows the server that the device changed. It does not sign the packages: these carry MLS's own signatures. A client **must** check these signatures and the credential in each package before it uses one |

- **Ciphersuite**: `MLS_256_XWING_AES256GCM_SHA512_Ed25519` only.
- The sender makes the group, adds all readers with **one commit**, and never commits again.
  The group's `ratchet_tree` is in the Welcome. Nobody else speaks in the group.
- Readers are the approved devices of the people in the conversation, and the sender's own other
  devices. For a channel these are the members logged in to an account.
- A device package that is invalid, expired or signed wrongly excludes that device only.
- **A new group** is made when the set of devices changes, after one day, and after 100
  messages.
- The last-resort package is replaced daily; its private key is deleted two days later. A
  package is valid for 40 days.

### Letters

What `KEYS SEND` carries is base64url of `01 ‖ length of the Welcome (32 bits, big-endian) ‖ Welcome ‖
MLSMessage`. The message at the end is optional. With one, the group is used once and the message is
a **note** between devices, a JSON object:

| `note` | Meaning |
| --- | --- |
| `approve` | `key` (the secret account key), `mac`, and `sync` |
| `sync` | what an account's devices tell each other: accepted keys (`pins`), device names, encrypted conversations (`places`). Taken only from the own account |
| `renew` | the sender could not open group `group`; its owner makes a new one |

A letter can come more than once: the server keeps it until the device has acknowledged it, and a
linked server that was away may bring it again. A reader ignores a letter whose key package is used
up or whose group it knows, also the group of a note it has read. It acknowledges a letter only when
the keys in it are stored.

### Test vectors

[message-encryption-vectors.json](https://ferrixd.github.io/ferrixd/message-encryption-vectors.json)
has credentials, a safety number, an approval code, and a session: a key package with its private
keys, a letter, and three messages to open one after the other. `private_keys` is three MLS byte
vectors (init key, encryption key, signature key) and then the key package.
`web/test/e2ee-vectors.test.ts` shows how to use them, and fails if the format changes.

## Commands

The commands are in [Key directory](/guide/calls-e2ee#end-to-end-encryption-key-directory), the frames
between servers in the [S2S protocol](/reference/s2s-protocol#accounts).

## Threat model

**Protected**: the text of messages, replies and reactions, voice messages, and the links with the
keys of uploaded files.

| Attacker | What they get |
| --- | --- |
| Somebody with the database, its backups, the search index, the logs, or the push service | no content. They see who wrote to whom, when, and the length in steps of 160 bytes |
| The operator, or a linked server, who only watches | the same |
| A server that hands out **wrong keys** | an account that was written to before: the web client stops and says so. At the first contact: success, unless the two compare the safety number |
| A server that **adds a device** to an account | nothing: the device has no certificate |
| A server that **replays, reorders, moves or drops** messages | copies and moved messages are marked and not shown as new. Dropped ones cannot be noticed |
| A server that claims **not to support encryption** | nothing: conversations that were encrypted send nothing until the user decides |
| A server that puts somebody in a **channel's member list** | that account's devices can read from then on. The list "Who can read" shows them. The membership of a channel is what the server says it is |
| Somebody who **leaves or is removed** from a channel | nothing that is written after the sender's client has learned of it |
| A **stolen device** | see below |
| Whoever delivers the **web client** | everything, if they change it: see [ADR 0010](/adr/0010-message-encryption#consequences) |

**Not protected**: who talks to whom and when, membership, topics, channel names, typing notices,
profiles, which message a deletion belongs to, and the number of devices. The names users give their
devices are encrypted. Keys for [encrypted calls](/guide/calls-e2ee#end-to-end-encrypted-media) are not yet
signed with these identities, so calls still need their own safety code.

### How long a stolen key helps

| Stolen | Opens older messages | Opens later messages |
| --- | --- | --- |
| Keys of a device's groups | no: a message's key is deleted when it was used. Keys of messages that have not arrived yet are kept for up to 45 days | until the sender's next group: one day at most, while the sender writes |
| The key of a last-resort package | the groups made with it: it lives up to three days | no |
| The key of a one-time package | only the one group made with it, and only until the device has fetched it | no |
| The **account key** | no | yes: the thief can sign a device. It shows up in the device list. Starting over with a new key ends it |
| The whole browser profile | yes: the web client keeps the last 20 000 decrypted messages on the device, to show and search them. They are encrypted with a key the browser does not export, which does not stop malware running as the user | as above |

**Between linked servers** only the last-resort package is handed out, since two servers could give the
same one-time package to two people. There the second row applies to the first message of every group.

## What is not there

- **Older messages on a new device.** They would need a backup with a key of its own.
- **More than 80 devices** in a conversation.
- **Mentions while the app is closed**: the server cannot see them. Direct messages do cause a push,
  without their text.
- **A review** by somebody independent.
