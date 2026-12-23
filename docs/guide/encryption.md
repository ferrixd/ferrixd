# Encryption & Trust Model

ferrixd encrypts in several layers, and each layer protects against a
different party. This page says, for each kind of data, **who can read
it** — in particular what the operator of the server can see — so that
"TLS", "end-to-end encrypted" and "zero-knowledge" are not mistaken for
more than they are.

::: warning The one-sentence summary
Chat messages are protected **in transit**, not **from the server**: the
server, its operator and anyone with its database can read every message,
direct messages included. End-to-end encryption covers **call media** (when
enabled for the call) and the **contents of uploaded files** — but the key of
an encrypted file travels inside a chat message, so it is hidden from the
upload store, not from the chat server.
:::

## Who is who

| Party | Examples |
| --- | --- |
| **Network observer** | Wi-Fi, ISP, anyone between a client and the server, or between two servers |
| **Server operator** | whoever runs the ferrixd process, or can read its memory, its SQLite database, its logs or its backups |
| **Linked server operator** | the operator of another server on the same network |
| **Upload store** | the directory or S3 bucket behind `[filehost]`, and whoever administers or backs it up |
| **Media relays** | TURN servers and the LiveKit-compatible SFU used for calls |
| **Push service** | the browser vendor's Web Push service (Google, Mozilla, Apple, …) |

## Scope of protection

::: warning "Protected by TLS" assumes a TLS connection
The *network observer* column describes clients on the TLS listener,
`wss://` and HTTPS. A client on the plaintext listener (`plain_bind`) or
on plain `ws://` (`ws_bind`) sends everything in the clear — messages,
passwords at `PLAIN` login, call signalling. Both are loopback-only by
default, so only processes on the same host (or a TLS-terminating proxy
in front of them) can use them. With `allow_plain_nonlocal = true` they
are reachable over the network and give no protection against an
observer. See [TLS](/guide/tls).
:::

| Data | Network observer | Upload store / relays / push service | Server operator (and linked servers) | Status |
| --- | --- | --- | --- | --- |
| Chat messages (channels and DMs), live | protected by TLS | — | **readable** | Stable |
| Message history | — | — | **readable** (plaintext in SQLite) | Stable |
| Message search index | — | — | **readable** (plaintext in SQLite) | Beta |
| Encrypted file uploads (default) | protected by TLS | **ciphertext only** for the content (name, type and exact size hidden); the index records the uploader's account and the upload time | **readable**: the link with its key is in the chat message | Beta |
| Plain uploads (`encryption = "optional"`) | protected by TLS | **readable** | **readable** | Beta |
| Avatars | protected by TLS | ciphertext | **readable**: the link is in the account profile, and avatars are public | Stable |
| Call media, `e2ee` used for the call | protected (DTLS-SRTP) | **not readable** (SFU and TURN forward encrypted frames) | **not readable**, unless the server substitutes keys and participants do not compare the safety code | Beta |
| Call media without E2EE | protected (DTLS-SRTP) | **readable by the SFU** (TURN sees only SRTP) | readable if the operator runs the SFU | Beta |
| Call signalling (who calls whom, SDP, ICE candidates) | protected by TLS | — | **readable** | Beta |
| Web Push notifications | protected by TLS | ciphertext only (RFC 8291); length and timing visible | **readable** (the server builds the payload) | Beta |
| Messages encrypted by clients with the key directory (`ferrix-e2ee:` prefix) | protected by TLS | — | ciphertext only — **if** a client implements it; the first-party web client does not | Experimental |
| Server-to-server traffic | protected by mutual TLS with pinned certificates | — | every linked server decrypts and re-encrypts each frame | Stable |
| Passwords | protected by TLS | — | stored as Argon2id hashes or SCRAM keys; the plaintext passes through the server at `PLAIN` login | Stable |

"Readable" means the data is available in plaintext to that party as part of
normal operation; it says nothing about whether the operator chooses to look.
The status column refers to [Feature Maturity](/reference/maturity).

## Transport encryption

- **Clients ↔ server.** TLS (rustls) on the client listener, the
  WebSocket listener (`wss://`) and the HTTPS listener of the web client,
  uploads and the dashboard. The plaintext listener is loopback-only
  unless `allow_plain_nonlocal = true`.
- **Post-quantum key exchange.** Every TLS endpoint prefers hybrid
  ML-KEM + ECDHE groups and can require them (`[tls] post_quantum =
  "require"`) — see [TLS](/guide/tls#post-quantum-key-exchange). A session
  that negotiated a hybrid group is protected against recording now and
  decrypting with a future quantum computer. The default policy falls back
  to classical ECDHE when a peer offers no hybrid group, and
  `post_quantum = "off"` disables them; those sessions do not get this
  protection — use `"require"` to rule them out. It does not
  change who can read messages at the endpoints.
- **Server ↔ server.** Mutual TLS with pinned certificate fingerprints and a
  shared password; no plaintext link mode. TLS ends at each server: a
  message crossing three servers is decrypted on each of them.
- **TLS terminates at the server.** Transport encryption protects data
  between two machines. Once a message arrives, ferrixd processes it as
  plaintext: it must, to route, filter, log, store and search it.

## Encrypted file storage

With the default `[filehost] encryption = "required"`, the web client
encrypts every file, voice message and avatar in the browser (AES-256-GCM,
a fresh random key per file, file name and type inside the ciphertext,
Padmé padding) and uploads only ciphertext. The key is put in the link's
`#fragment`, which browsers never send to the file host.

- **What this protects:** the upload directory or bucket and its backups
  hold no key, no file name, no type and no content. The upload index
  (by default `index.db` inside the upload directory for local storage;
  `[filehost] index` sets another path, and S3 needs one) stores, in
  plaintext, the **uploader's account**, the upload time and the padded
  ciphertext size. For an encrypted upload the stored name is always
  `encrypted` — the server replaces whatever name the request carried —
  and the type is the fixed type of the encrypted format. A leaked upload
  store therefore shows who uploaded how much and when, but not what.
- **What it does not protect:** the link, key included, is sent as a chat
  message. Anyone who can read that message — the chat server, its
  history database and backups, linked servers, every channel member —
  can open the file. Hiding files from the chat server's operator would
  need end-to-end encrypted messages, which the web client does not have
  yet.
- The server cannot check that an upload is really encrypted; it only
  checks the container framing. A third-party client is trusted to
  encrypt. Details: [File Uploads → End-to-end encryption](/guide/uploads#end-to-end-encryption).

The SQLite database (history, accounts, registrations) is **not encrypted
at rest**. Use disk or volume encryption if that matters.

## Media of calls

WebRTC always encrypts media in transit (DTLS-SRTP). That protects media
from the network, but an SFU terminates SRTP and sees the media.

End-to-end encryption of call media is controlled by `[calls] e2ee`
(`off`, `optional` — the default, `required`). When a call uses it, every
pair of participants agrees keys with a hybrid of ECDH P-384 and
ML-KEM-1024, and frames are encrypted in the browser with AES-GCM before
WebRTC sees them; the SFU and TURN relays forward frames they cannot
decrypt. Limits:

- the server distributes the participants' public keys and could
  substitute its own (a man in the middle). The **safety code** in the call
  header detects that only if participants compare it out of band;
- it needs WebRTC encoded transforms (current Chrome, Edge, Safari,
  Firefox); encrypted mesh and 1:1 video is limited to VP8;
- under `optional`, a 1:1 call falls back to transport encryption only when
  one side cannot encrypt; `required` refuses such calls.

Details: [Calls & E2EE → End-to-end encrypted media](/guide/calls-e2ee#end-to-end-encrypted-media).

## End-to-end encryption of messages

**Not provided by ferrixd's own clients today.** What exists:

- an **experimental** key directory (`ferrix.chat/e2ee`, `[e2ee] enabled`)
  that stores and hands out public prekey bundles, Signal-style. The server
  is a blind broker; key verification and the ratchet are the client's
  job. Messages encrypted by such a client are ordinary `PRIVMSG`s whose
  text starts with `ferrix-e2ee:`; history stores them encrypted and search
  never returns them;
- **no** first-party client uses it, and its wire format may change to
  follow the IRCv3 end-to-end encryption work.

See [Calls & E2EE → Key directory](/guide/calls-e2ee#end-to-end-encryption-key-directory)
and the [roadmap](/internals/roadmap#horizon).

## What the operator can see

Even where content is end-to-end encrypted, the server needs metadata to
work. A server operator can see, and in part stores:

- **connections:** IP addresses and real host names (cloaking hides them
  from other users, not from the operator), TLS parameters, connection
  times, `WEBIRC` gateway data;
- **identities:** nicks, account names, e-mail addresses given for
  verification, certificate fingerprints, passkey public keys, profiles;
- **social graph:** channel memberships, who sends direct messages to whom
  and when, invites, `MONITOR` lists;
- **content:** all channel and direct messages, their history and search
  index, topics, `METADATA` values, upload links (and thus upload keys);
- **calls:** who calls whom, when and for how long, participants of channel
  calls, signalling (including ICE candidates with IP addresses unless
  `relay_only` is used);
- **uploads:** who uploaded how many bytes when (sizes padded for encrypted
  uploads);
- **push:** Web Push endpoints of each account's browsers;
- **plugins:** whatever the operator's plugins see — channel messages, and
  direct messages if `[plugins] expose_private_messages` is on.

Operators of **linked servers** see the same for everything that is routed
through or to their server: messages to channels with members there, direct
messages to their users, and the network-wide user and account state
(accounts and the key directory are synced across links).

## What the server sends to others about itself

By default nothing. Two optional features make requests on the server's own
account; neither ever sends messages, names, addresses of users or channels:

- the [update check](/guide/updates#update-check) (`[updates]`) fetches a
  public file. The request is identical from every server. Like any request
  it shows the host's IP address to the web server that has the file: GitHub
  Pages, unless you use a mirror;
- [reporting](/guide/reporting) (`[reporting]`) sends an anonymous heartbeat,
  a public listing, or both, to a service you name. The two use separate
  random identities, but both come from the same IP address, which the
  service can see.

## Experimental and evolving parts

| Part | Status | Why |
| --- | --- | --- |
| `ferrix.chat/e2ee` key directory | Experimental | no first-party client; wire format may change with IRCv3 |
| End-to-end encrypted call media | Beta | browser support varies; key authenticity relies on a manually compared safety code |
| Web Push | Beta | `draft/webpush` follows an unmerged upstream proposal |
| Encrypted uploads | Beta | the format (`FXE1`) is documented and versioned |

See also: [Security Model](/internals/security) for the defences of the
server itself, and [Known Limitations](/guide/known-limitations#encryption-and-privacy).
