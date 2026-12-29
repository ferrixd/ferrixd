---
layout: home

hero:
  name: ferrixd
  text: The Ferrous IRC Daemon
  tagline: >-
    An IRC server written from scratch in memory-safe Rust — TLS-first,
    with extensive IRCv3 support and federation over mutual TLS.
  image:
    src: /logo.svg
    alt: The ferrixd logo, a tile of the periodic table for iron
    width: 192
    height: 192
  actions:
    - theme: brand
      text: Quick Start
      link: /guide/quick-start
    - theme: alt
      text: Install
      link: /guide/installation
    - theme: alt
      text: What is ferrixd?
      link: /guide/what-is-ferrixd

entries:
  - title: I want to run a server
    details: From one binary to a hardened installation with backups, monitoring and updates.
    links:
      - text: Quick Start
        link: /guide/quick-start
      - text: Production Deployment
        link: /guide/deployment
  - title: I already run one
    details: Accounts, channels and moderation, links to other servers, and every setting.
    links:
      - text: Operators & Moderation
        link: /guide/operators
      - text: Configuration File
        link: /reference/config
  - title: I chat on a ferrixd server
    details: The web client with calls and file uploads, and how other IRC clients get along with it.
    links:
      - text: Web Client
        link: /guide/web-client
      - text: Client Compatibility
        link: /reference/client-compatibility
  - title: I write software for it
    details: Clients and bots against the protocol, plugins in Rust, Go or AssemblyScript, or ferrixd itself.
    links:
      - text: Developing Plugins
        link: /guide/plugin-development
      - text: IRC Commands
        link: /reference/commands
      - text: Building & Testing
        link: /internals/development

features:
  - title: Memory-safe Rust
    details: >-
      unsafe code is forbidden in ferrixd's own crates. The zero-copy
      parser lives in its own fuzzed crate, designed to reject malformed
      input without panicking; no panic!/unwrap in the data path, enforced
      by CI lints.
  - title: TLS-first
    details: >-
      TLS is the primary transport, with IRC-over-WebSockets (ws/wss) and
      WEBIRC gateways alongside it; plaintext must be explicitly enabled and
      is loopback-only unless you insist. SASL PLAIN, EXTERNAL, and
      SCRAM-SHA-256 and passkeys over Argon2id-hashed accounts.
  - title: Extensive IRCv3 support
    details: >-
      41 negotiable capabilities — 19 ratified specifications, 14 drafts or
      proposals and vendor extensions — including server-time, batch,
      labeled-response, draft/chathistory and draft/multiline, checked by
      the irctest conformance suite in CI. See the capability matrix.
  - title: Federated over a link tree
    details: >-
      Server links form a loop-free tree — mutual-TLS certificate pinning,
      origin checks on routed frames (network-wide frames such as bans
      and account sync are trusted from authenticated links), deterministic nick-collision
      resolution, and clean netsplit handling across multi-hop links.
  - title: Web client included
    details: >-
      One HTTPS port serves an installable, mobile-first web client, IRC
      over WebSocket and file uploads encrypted in the browser (stored
      locally or in S3) — plus a loopback admin
      dashboard — with passkey login, profiles and voice messages.
      Voice/video calls with optional post-quantum E2EE media are opt-in;
      end-to-end encrypted chat messages are an experiment.
  - title: History that survives restarts
    details: >-
      Server-side chathistory with msgid continuity and full-text search,
      written behind delivery to SQLite, with a documented loss window on
      crashes. Channels can be
      registered; their topic, modes, and founder come back after a restart.
  - title: Sandboxed WASM plugins
    details: >-
      Moderation, bots and automation as .wasm plugins run by a pure-Rust
      interpreter under fuel and memory budgets — a runaway plugin traps and
      fails open instead of blocking the server. No ambient authority: every
      action is a grant.
  - title: Designed for hostile networks
    details: >-
      Bounded SendQ, token-bucket rate limits, per-IP throttling, ping
      timeouts, K/D/G-lines, HMAC host cloaking, post-quantum TLS on every
      endpoint, and a config parser that rejects unknown keys — a typo is an
      error, not a silent misconfiguration.
  - title: Dense by design
    details: >-
      Benchmarked at ~100k mostly idle plaintext connections on one 8-core
      host (~13.8 KB each; TLS costs more) — one async task per connection,
      a fixed worker-thread count, and sharded state instead of a global
      lock.
  - title: One static binary
    details: >-
      Prebuilt for Linux (static musl), macOS, Windows, FreeBSD, and
      Android/Termux, plus a multi-arch container image, with a
      checksum-verifying one-line installer. Config generation, cert
      minting, ACME, password hashing and a control CLI are built in.
---

<IrcTerminal />

<FxStats />

<div class="fx-home-outro">

## Thirty-five years old, and still the right shape

IRC is a simple federated chat protocol: plain text over a socket, readable
with `openssl s_client`. **ferrixd** is a new server for it, written in
memory-safe Rust, tracking the IRCv3 specifications, and documenting what it
does and does not guarantee — see [Feature Maturity](/reference/maturity)
and [Known Limitations](/guide/known-limitations).

Element 26, oxidised into software.

```sh
curl -fsSL https://raw.githubusercontent.com/ferrixd/ferrixd/main/scripts/install.sh | sh
ferrixd gen-config && ferrixd check && ferrixd
```

</div>

<style>
.fx-home-outro {
  max-width: 960px;
  margin: 0 auto;
  padding: 48px 24px 24px;
}
.fx-home-outro h2 {
  border-top: none;
  font-size: 26px;
  letter-spacing: -0.02em;
}
</style>
