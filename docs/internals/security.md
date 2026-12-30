# Security Model

ferrixd assumes it will be attacked — by hostile bytes, hostile clients,
hostile networks, and occasionally hostile plugins. This page maps the
defenses layer by layer. They are design measures, not guarantees: what has
been reviewed, and how, is in [Security Reviews](/internals/security-reviews).


## Memory safety

- `unsafe_code = "forbid"` — for every crate of the workspace, checked by
  the compiler: ferrixd's own code has no `unsafe` blocks. Dependencies
  (rustls, ring, tokio, SQLite, …) do; they are checked against known
  advisories with `cargo-deny`.
- **No `panic!`/`unwrap`/`expect` in the data path** — clippy lints
  promoted to errors in CI. A malformed input is an `Err`, not an abort.
- Everything that parses input from the network is **fuzzed** (`cargo-fuzz`):
  client lines, frames of server links and of the TS6 bridge, HTTP requests,
  WebSocket frames, SCRAM and passkey data. CI runs each target for 40 seconds
  on every build.
- The parser for client lines lives in an isolated crate with separate tag and
  body length budgets, so a pathological frame is rejected by explicit bounds
  checks.

## Transport security

What each encryption layer protects, and what the server operator can
still see, is summarised in [Encryption & Trust Model](/guide/encryption).

- **TLS-first**: the primary listener is TLS; the plaintext listener is
  loopback-only unless explicitly overridden
  ([details](/guide/tls#plaintext-and-why-it-is-caged)).
- **Handshake budget** (`handshake_timeout_secs`) — slow-handshake
  connection-slot exhaustion doesn't work.
- **Post-quantum key exchange**: every TLS endpoint prefers the hybrid
  groups `SecP384r1MLKEM1024`, `SecP256r1MLKEM768` and `X25519MLKEM768`
  (ML-KEM + ECDHE, per BSI TR-02102); `[tls] post_quantum = "require"`
  refuses classical-only peers ([details](/guide/tls#post-quantum-key-exchange)).
- **End-to-end encrypted calls** agree their media keys with a hybrid of
  ECDH P-384 and ML-KEM-1024 between each pair of participants, so the server
  never holds them and recorded media stays secret as long as either half
  holds; the safety code exposes a server swapping keys
  ([details](/guide/calls-e2ee#end-to-end-encrypted-media)).
- **S2S links** are mutual TLS with **pinned certificate fingerprints** on
  both sides plus a shared secret compared in **constant time** — no CA
  trust, no plaintext link mode.

## Credential handling

| Secret              | Storage                                                           | Verification                               |
| ------------------- | ----------------------------------------------------------------- | ------------------------------------------ |
| Account passwords   | Argon2id PHC hashes                                               | constant-time                              |
| Operator passwords  | Argon2id PHC hashes                                               | constant-time                              |
| SCRAM credentials   | derived keys only (salt, 4096 iterations, stored key, server key) | challenge–response; plaintext never stored |
| Link passwords      | config                                                            | constant-time comparison                   |
| Client certificates | SHA-256 fingerprint allow-lists                                   | exact match                                |

Passwords never appear in logs. `ferrixd hash-password` exists so
plaintext never needs to touch a production config.

## Uploads (zero knowledge)

- By default (`[filehost] encryption = "required"`) the server accepts
  only uploads framed as encrypted containers (the `FXE1` prefix and a
  minimum length). It cannot verify that the body really is encrypted:
  the web client encrypts with AES-256-GCM under a fresh random key per
  file, with name, type and exact size inside the ciphertext
  (Padmé-padded), and a third-party client using the format is trusted
  to do the same.
- The key lives in the link fragment, which browsers never transmit to
  the file host, so for encrypted uploads the upload store, its index and
  their backups never hold a key, a file name, a type or content. With
  `encryption = "optional"`, plain uploads have none of this protection:
  their content is stored as is, and the index keeps a sanitized client
  file name and the MIME type. The link itself, key
  included, is part of the chat message (and of message history) and,
  for avatars, of the persisted account profile (`METADATA`).
- The server discards the client file name of an encrypted upload
  (stored as `encrypted`); encrypted files are served as opaque
  `attachment` downloads with `nosniff` and a sandboxing CSP. A browser
  tab navigating to one gets the static viewer page instead — only while
  the web client (`[web] client`) is served with its matching bundle,
  `view.html` included; otherwise it downloads the ciphertext.
- Decrypted content reaches the page only as `blob:` URLs of raster image,
  audio or video types; every other type (HTML, SVG, …) is a download, so
  a malicious encrypted file cannot run script in the server's origin.
- The link (with its key) is part of a chat message. It is hidden from the
  server only in an [encrypted conversation](/internals/message-encryption).

## Web Push

- Push payloads are encrypted for the subscribing browser (RFC 8291,
  `aes128gcm`, fresh ephemeral key and salt per push); push services only
  relay ciphertext. Requests are signed with the server's VAPID key
  (RFC 8292), which never leaves the server.
- Registered endpoints are untrusted URLs: only `https://`, at most 1024
  bytes, and at push time every resolved address must be public; the
  connection goes to the checked address, so endpoints cannot be used to
  reach loopback, private or link-local services (SSRF). Concurrency (32)
  and a per-account rate bound the outbound traffic.
- Web Push is opt-in in the web client, per browser.

## Central login

- The provider and the directory are asked over TLS only, and their certificate
  has to be valid for their name. A `ca_file` replaces the public authorities.
- A token counts only if it was issued for this server (`audience` or `scope`, one
  of them is required). Otherwise the operator of any other application of the
  provider could log in here with the tokens of its users.
- An account has either local credentials or the central login. Neither an equal
  name there nor a password set here gets somebody into the other kind.
- A directory accepts an empty password as an anonymous login. ferrixd refuses it
  before it asks. Names are escaped in `bind_dn`, and only ASCII names are sent.
- A password is sent to the directory only if the account belongs to the central
  login or does not exist, so passwords of local accounts stay here.
- Tokens, passwords and the client secret are neither stored nor logged.

## Passkeys

- Passkey logins (SASL `WEBAUTHN`) verify an ES256/ES384/EdDSA/RS256
  signature over a single-use, 5-minute challenge, the origin, the RP ID
  hash, the user-presence and (by default) user-verification flags, and a
  sign counter that must increase (a cloned authenticator is refused).
  Only public keys are stored.
- Upload tokens (`ACCOUNT TOKEN`) are 256-bit random, expire after 12 hours,
  at most 8 are live per account (a new one replaces the oldest), and they
  are revoked when the account is dropped, its password changes, a passkey
  or certificate is removed, or `ACCOUNT TOKEN REVOKE` is sent (which ends
  the tokens of the server it is sent to only: upload tokens are not
  synced between linked servers); each is bound to the
  account's creation time, so it never authenticates a later account
  registered under the same name.
- `TOKEN GENERATE FILEHOST` gives out a narrower token: it is good for
  uploads only, for 15 minutes, and at most 32 are live per account. What
  ends an `ACCOUNT TOKEN` ends it too. No other part of the web server
  takes it.
- Passkey origins are compared as browsers serialize them (lower-case, no
  default port); `[passkeys] origins` with a path are refused at load.

## DoS controls

Every per-client resource is bounded, and every bound has a defined
consequence. Those that disconnect clients under load have a metric:

| Control             | Bound                                    | Consequence                 | Metric                                |
| ------------------- | ---------------------------------------- | --------------------------- | ------------------------------------- |
| Inbound rate        | token bucket: `recv_burst` / `recv_rate` | further commands wait       | —                                     |
| Waiting input       | `recv_queue` lines, 256 KiB              | disconnect `Excess Flood`   | `ferrixd_flood_disconnects_total`     |
| Outbound queue      | `sendq_lines`                            | disconnect `SendQ exceeded` | `ferrixd_sendq_drops_total`           |
| Registration        | `registration_timeout_secs`              | disconnect                  | `ferrixd_registration_timeouts_total` |
| TLS handshake       | `handshake_timeout_secs`                 | abort                       | —                                     |
| Idle                | `ping_interval_secs` ×2                  | disconnect `Ping timeout`   | —                                     |
| Per-source connections (IPv4 address, IPv6 /64) | `max_clients_per_ip` | refuse | —                         |
| Failed logins (SASL, OPER, VERIFY, admin; web uploads in separate windows) | 10 per tracked source per 10 min (shared by those paths); while the table of 100,000 sources is full, untracked sources share one window of 1,000 — they are not refused one by one at ten, and other untracked sources can use it up; per connection 3 for SASL/OPER, 5 for VERIFY | refuse the source; SASL/OPER close the connection, VERIFY refuses further codes. A check still running counts until it passes: with ten checks from one source in progress (all admitted), a further request gets a temporary refusal (HTTP 429) | — |
| Channels per client | `max_channels`                           | `405`                       | —                                     |
| History memory      | `history_len` × `history_max_targets`    | LRU eviction                | —                                     |
| Frame length        | `max_line_bytes`                         | disconnect                  | —                                     |
| SASL buffer         | 8 KiB                                    | `ERR_SASLTOOLONG`           | —                                     |
| Link mailbox        | 4,096 frames                             | link dropped                | —                                     |

Two structural properties matter as much as the numbers:

- **No lock is held across I/O.** Delivery snapshots recipients, drops
  locks, then sends to bounded queues — a slow client can only hurt
  itself.
- **The write-behind history queue** keeps disk latency out of the message
  path entirely.

D-lines reject banned IPs **at TCP accept**, before any TLS work — the
cheapest possible rejection for volumetric abuse.

DNS blocklists (`[dnsbl]`) add reputation-based refusal at connect time; they
are bounded by per-list timeouts and an in-flight cap and fail open, so an
unreachable list cannot stall admission.

## Configuration as a defense

Config parsing is **fail-closed**: unknown keys are startup errors, so a
mistyped setting name is reported instead of silently ignored (a valid key
with a wrong value is still the operator's responsibility). `ferrixd check` validates config and TLS material offline.

## Identity & spoofing resistance

- **Host cloaks are HMAC-based** — not forgeable without `cloak_key`, stable
  per host (or per account), and K-lines match the *real* host regardless.
- **Account extbans** (`~a:`) bind moderation to authenticated identity
  rather than spoofable masks.
- **S2S origin enforcement**: the first link to announce a SID owns its
  route; every inbound frame is validated against the announcing link. A
  compromised or misconfigured peer cannot inject state for servers it
  doesn't route, cannot spoof your own SID, and collisions resolve
  deterministically. Forged frames are dropped and logged.

## Plugin containment

Plugins are **untrusted code by contract**
([ABI](/reference/plugin-abi)):

- pure-Rust interpreter (no JIT — `MemoryDenyWriteExecute` stays on);
- no ambient authority — a plugin can only call the `ferrix` host imports,
  and every active action (messages, kicks, modes, K-/G-lines, links, HTTP,
  bots) is refused unless the operator granted it to that plugin. Not
  gated: a message hook can **block** a message or **rewrite** it
  (`ferrix.set_text`), and query imports (`channel_members`, `user_info`,
  …) read server state — any loaded plugin can do these, so load only
  plugins you trust with message content;
- deterministic **fuel budget** for the plugin's own instructions in each
  call — infinite loops trap; host work after the call (the periodic
  key-value flush to `state_dir`) is outside the budget;
- **fail-open** — a plugin trap degrades to "no filtering" rather than an
  outage; hooks still run synchronously, so a plugin's fuel budget bounds the
  delay its own code can add to an event ([ADR 0004](/adr/0004-wasmi-plugin-runtime)).

## Reviews

Which reviews the code has had — automated, internal AI-assisted, or
external — and their limits are recorded in
[Security Reviews](/internals/security-reviews). No independent external
audit has taken place yet.

## Reporting

If you believe you've found a security issue, please use
[GitHub's private vulnerability reporting](https://github.com/ferrixd/ferrixd/security)
rather than a public issue.
