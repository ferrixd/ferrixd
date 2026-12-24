# Architecture

How ferrixd is put together, and why. This page is for contributors and
for operators who want to reason about the system they run.

## Design tenets

The implementation follows a written technical plan; four decisions from it
shape everything:

1. **Single-node first.** The single-server experience was built and
   hardened before federation, so the design isn't chained to legacy
   netsplit semantics. S2S arrived last, as a layer — not as the
   foundation everything else must appease.
2. **Integrated services.** Accounts, SASL, and channel registration are
   part of the daemon. The traditional pseudo-server services model
   (NickServ as a fake linked server) is a fragile artifact of history,
   not a requirement.
3. **Sharded state + mailboxes**, not one big lock and not one big actor.
   Shared state lives in concurrent maps; each connection owns a private
   outbound mailbox. The dispatcher is the single authorization
   chokepoint.
4. **Adversarial testing from day one.** The parsers are fuzzed; an
   end-to-end integration suite drives real connections; clippy lints
   promoting `panic!`/`unwrap` to errors gate CI.

## Component overview

::: diagram The components of the server process, from the listeners at the top to storage at the bottom.

```text
  IRC clients            Browsers (web client, dashboard)        Linked servers
  TLS :6697 / ws(s)      HTTPS :8443 ─ /, /irc, /upload          mTLS link_bind
       │                         │            │                       │
┌──────┼─────────────────────────┼────────────┼───────────────────────┼──────┐
│      ▼                         ▼            ▼                       ▼      │
│  listener ─ tls/pqtls ─ codec   httpd ─ web ─ websocket      link ─ s2s/ts6│
│      │                                 │      filehost ─────────► upload   │
│      ▼                                 ▼         │               store (dir│
│  connection (reader task) ─► command dispatch ◄──┘               or S3)    │
│      ▲                            │   │   │                                │
│  writer task ◄─ mailbox ◄ deliver │   │   └─► plugin (wasmi) ─► bot, HTTP  │
│                                   ▼   ▼                                    │
│                 state::Server (registries)   history ─► persist ─► SQLite  │
│                 accounts · channels · bans   search (FTS5)      chanreg ─┘ │
│                 calls · e2ee · webpush ─────────────────► TURN/SFU, push   │
│                                                                            │
│  ops: metrics (/metrics) · control (ferrixd ctl socket) · admin (API)      │
│       backup · overrides · logctl · acme · dnsbl                           │
└────────────────────────────────────────────────────────────────────────────┘
                              ferrixd process
```

:::

Everything runs in **one process** on one tokio runtime, plus a dedicated
OS thread for the history writer (`ferrixd-persist`). Password hashing
(Argon2id) runs through a bounded gate (`authlimit`) outside the async
scheduling, so a login flood cannot starve message handling. External systems are optional:
SQLite is embedded; the upload store, SMTP, ACME, DNSBL, TURN, the SFU and
Web Push services are used only when configured.

## Workspace layout

```text
ferrixd/
├── crates/
│   ├── ferrix-protocol/   # zero-copy IRC/IRCv3 message model, parser, encoder
│   └── ferrixd/           # the daemon
├── web/                   # web client + admin dashboard (TypeScript, bQuery, Vite)
├── examples/plugins/      # example plugins and the template for new ones
├── ci/                    # what CI runs besides unit tests, IRCv3 draft-spec pins
├── docs/                  # this documentation (VitePress)
├── fuzz/                  # cargo-fuzz targets, one per parser (nightly)
├── loadtest/              # density + message-latency load generator (excluded crate)
├── monitoring/            # Grafana dashboard, Prometheus alert rules
├── scripts/               # install/update/uninstall (sh + PowerShell)
└── .github/workflows/     # CI, docs, spec-watch + release build matrix
```

### Crates and their responsibilities

| Crate / package | Kind | Responsibility | Depends on |
| --- | --- | --- | --- |
| `ferrix-protocol` | library crate (workspace) | the IRC/IRCv3 message model: zero-copy parser, tag escaping, encoder, length budgets — no I/O, no async | `smallvec`, `memchr`, `thiserror` only |
| `ferrixd` | binary + library crate (workspace) | the daemon: everything else on this page | `ferrix-protocol`, tokio, rustls/ring, rusqlite, wasmi, dashmap, parking_lot, … |
| `web/` | npm package (TypeScript, bQuery, Vite) | the web client and the admin dashboard, built to static files that `ferrixd` serves | the server's HTTP and IRC interfaces only — no shared code |
| `fuzz/` | excluded crate (nightly) | `cargo-fuzz` targets for every parser of network input | `ferrix-protocol`, `ferrixd` |
| `loadtest/` | excluded crate | density and traffic load generator | talks IRC to a running server; no code dependency |
| `examples/plugins/` | WASM crates | example plugins (`word-filter`, `greeter`, `llm-assistant`) and the project template | the [Plugin ABI](/reference/plugin-abi) only |

The Rust library APIs of both workspace crates are internal; only the
daemon's external interfaces (below) are covered by the stability promise.

### `ferrix-protocol`: the parser in a padded cell

The wire parser is the security-critical hot path: it faces every byte an
attacker can send. It therefore lives in its **own dependency-light
crate**, where it can be fuzzed and reviewed in isolation:

- **Zero-copy** — parsing borrows from the input buffer instead of copying
  it.
- **Total by design** — malformed frames return `Result::Err` rather than
  panicking. The fuzz harness (`cargo +nightly fuzz run parse_message`)
  checks this; CI runs it on every build.
- **Budgeted** — tags and body (512 B) have separate length budgets, per
  IRCv3: the parser's own ceiling for tags is the 8,191-byte IRCv3 total,
  and the daemon holds client input to the 4,094-byte client limit
  (`[limits] max_tag_bytes`).

### `ferrixd`: the daemon

Module map (all under `crates/ferrixd/src/`):

| Area          | Modules                                                                                                         |
| ------------- | --------------------------------------------------------------------------------------------------------------- |
| Boot & I/O    | `cli`, `config`, `tls` (+ `acme`, `pqtls`: hybrid post-quantum key exchange), `codec`, `listener`, `proxy` (client addresses behind a proxy), `rdns` (host names), `connection`, `websocket` |
| Core model    | `state` (registries), `session` (per-connection), `command` (dispatch + handlers, with `command/` submodules for accounts, calls, RFC 2812 and search), `casemap`, `wire`, `numeric` |
| IRCv3         | `cap`, `deliver` (per-recipient tagging), `metadata`; batches and multiline messages are in `command` and `state` |
| Identity      | `account` (Argon2), `sasl`, `scram`, `passkey` (WebAuthn, `ACCOUNT TOKEN`), `verify` + `mail` (e-mail verification, SMTP), `authlimit` (login throttling), `nickhold`, `cloak`, `mask` (glob matching) |
| Moderation    | `bans` (K-, G- and D-lines), `oper` (operator classes, server notices), `dnsbl`                                  |
| Durability    | `history`, `persist` (SQLite write-behind), `search` (FTS5), `chanreg`                                          |
| Web           | `httpd` (the HTTP(S) server), `web` (client, `/irc`, `/config.json`), `filehost` (uploads, local/S3; end-to-end encrypted container by default), `admin` (dashboard API) |
| Real-time     | `calls` (1:1 and channel calls, SFU tokens, TURN credentials), `e2ee` (key directory)                            |
| Federation    | `s2s` (protocol), `link` (transport), `ts6` (TS6 bridge), `service` (RFC 2812 services)                          |
| Extensibility | `plugin` (WASM host), `pluginpkg` (manifests), `bot` (bot pseudo-clients), `netclient` (shared outbound TLS for SMTP, ACME, S3 and plugin HTTP) |
| Ops           | `metrics`, `control` (`ferrixd ctl` socket), `backup` (online backup, `verify-backup`), `overrides` (runtime switches), `logctl`, `update` (update check), `reporting`, `background` (their timing) |

### Component dependencies

Inside `ferrixd`, dependencies point downwards; nothing below depends on
anything above it:

```text
 cli / main ──────────────► config, listener, link, httpd, control, metrics
     │
 listener, websocket, httpd/web ──► connection ──► command (+ command/*)
                                                     │
          ┌──────────────┬──────────────┬────────────┼──────────────┐
          ▼              ▼              ▼            ▼              ▼
   account/sasl/   history/persist/  calls/e2ee/   plugin/bot    s2s/link/ts6
   scram/passkey   search/chanreg    webpush       pluginpkg     (federation)
          │              │              │            │              │
          └──────────────┴──────┬───────┴────────────┴──────────────┘
                                ▼
                 state (Server, ClientEntry, ChannelEntry)
                                │
                                ▼
           deliver, cap, wire, numeric, casemap, mask, cloak
                                │
                                ▼
                       ferrix-protocol (parser)
```

`state` is the hub: handlers mutate it, and `link` turns local changes into
S2S frames and remote frames back into calls on `state`. `persist` and
`chanreg` are reached only through `history` and `state`, so no handler
talks to SQLite directly (`chanreg` is called through `state` helpers such as
`persist_registered`).

## Concurrency model

The shape: **one async task per connection** (tokio, fixed worker-thread
count), **sharded shared state**, and **message-passing for output**.

```text
                    ┌───────────────────────────────────────────────┐
                    │                Arc<Server>                    │
                    │  DashMap<folded nick → ClientEntry>           │
                    │  DashMap<folded chan → ChannelEntry>          │
                    │  history · accounts · bans · links · plugins  │
                    └───────┬──────────────────────────┬────────────┘
             lock, mutate,  │                          │
             snapshot, drop │                          │
   ┌────────────────────────┴───┐          ┌───────────┴────────────────┐
   │ conn A                     │          │ conn B                     │
   │ reader task ── dispatch    │          │ reader task ── dispatch    │
   │ writer task ◄─ mailbox ◄───┼──────────┼─► mailbox ─► writer task   │
   └────────────────────────────┘          └────────────────────────────┘
```

- **Reader task**: decodes lines, holds back those above the rate limit
  (token bucket), dispatches commands. It also `select!`s on a kill signal so `KILL`/K-lines can
  terminate a connection from outside.
- **Writer task**: drains the connection's **bounded** mailbox (the SendQ,
  `sendq_lines` deep) to the socket. A client that won't read gets
  disconnected when its queue fills — backpressure never propagates into
  the sender's task.
- **Registries** are `DashMap`s keyed by **case-folded** names. Channel
  members are keyed by **client id**, not nick — nick changes re-key
  nothing.
- **Delivery** is "snapshot under lock, send after unlock": fan-out
  collects recipients' mailbox handles while holding a channel lock, drops
  the lock, then sends. Sends are non-blocking (bounded queue, drop-on-
  overflow), so no lock is ever held across I/O.

### Locking discipline

Mutexes are `parking_lot` (non-reentrant), and the rules are strict:

- Hold at most **one channel lock** at a time.
- A channel lock may be held while pushing to a member's *mailbox*, but
  **never** while locking another client's data.
- The only permitted nesting is `ChannelData → ClientData` — never the
  reverse.
- Reply helpers lock the calling session's own client entry, so handlers
  must not call them while already holding that lock.

These rules are what let many connections proceed in parallel without a
global lock. They are enforced by review and tests, not by the type
system.

## Per-recipient delivery

IRCv3 makes every recipient different: one has `server-time`, another has
`account-tag`, a third negotiated nothing. ferrixd renders messages **per
capability set** at delivery time (`deliver`), so each client gets exactly
the tags it negotiated — and the tag bytes for capabilities nobody asked
for are never even serialized.

## Message flow: from client to persistence

What happens to one `PRIVMSG #chan :hi` from a TLS client, with the
module responsible for each step:

```text
socket bytes ─► codec (length budgets) ─► ferrix-protocol parse (zero-copy)
  ─► dispatch (auth chokepoint) ─► plugin veto? ─► history record (msgid)
  ─► channel fan-out (snapshot members) ─► per-recipient tagging
  ─► bounded mailboxes ─► writer tasks ─► sockets
  ├─► S2S: SCMSG to each link routing members (dedup, loop-free)
  └─► persistence queue ─► writer thread ─► SQLite commit (later)
```

1. **Read** (`connection`, `codec`): the reader task reads TLS records,
   splits lines and enforces `max_line_bytes`/`max_tag_bytes`; the token
   bucket charges the command.
2. **Parse** (`ferrix-protocol`): a borrowed `Message` with tags, source,
   verb and parameters, or an error — never a panic.
3. **Dispatch** (`command`): registration state, privileges, channel
   membership, `+m`/`+n`/bans and rate limits are checked in one place.
4. **Filter** (`plugin`): each loaded plugin's message hook can veto or
   rewrite the text, under its fuel budget; a trap fails open.
5. **Record** (`history`): the message gets its `msgid` and `time`, goes
   into the in-memory ring of its target, and is queued for persistence.
6. **Deliver** (`state`, `deliver`): members are snapshotted under the
   channel lock; after the lock is released each recipient gets a line
   rendered for its capability set, pushed to its bounded mailbox. The
   writer task of each connection sends it.
7. **Federate** (`link`, `s2s`): one `SCMSG` per link behind which the
   channel has members; the receiving servers deliver and record it
   themselves.
8. **Persist** (`persist`): the writer thread commits the queued message in
   its next batch. This is the point at which it is durable. It runs on
   its own thread from step 5 on, independently of steps 6–7 (this order
   is the ordinary-message path; kept `TAGMSG`s and multiline batches are
   delivered first and recorded after): the commit
   may come before or after the recipients have the message, and delivery
   never waits for it. See [Persistence & Durability](/guide/persistence).
9. **Notify** (`webpush`): DM recipients, and mentioned users who are
   current members of the channel with a live session (for example a
   backgrounded web client), get an encrypted Web Push notification if
   their account is subscribed. Users with no live session are not found
   by the mention scan.

Registration changes (`REGISTER`, `ACCOUNT …`, channel registration) take a
different path at step 8: `chanreg` writes them synchronously before the
command answers (a failed channel- or account-registration write, or a
failed E2EE device-key write, is only logged; see
[Persistence & Durability](/guide/persistence#shutdown-and-crash-behaviour)).

## State management

- **Ephemeral state lives in `state::Server`**: clients, channels, bans,
  monitors, links, calls — `DashMap` registries keyed by case-folded names
  and client ids, with a `parking_lot` mutex per entry (see
  [ADR 0003](/adr/0003-partitioned-state)).
- **Durable state lives in SQLite** and is loaded at startup: history rows
  into the rings, registrations and accounts into their registries. The
  registration record is the source of truth; a registered channel is
  re-seeded from it whenever it is created.
- **Configuration** is an immutable snapshot replaced on `REHASH`; runtime
  switches (`overrides`) are layered on top and can be persisted to a JSON
  file.
- **Remote state** (users and channel members on other servers) is keyed
  by network UID: remote members are part of the channels, remote users have a
  registry of their own next to the local clients. It is rebuilt from
  bursts after every link-up.

## Interfaces

The external interfaces of the daemon — the surfaces covered by the
[stability promise](/internals/roadmap#stability-promise-1-x):

| Interface | Used by | Defined in | Reference |
| --- | --- | --- | --- |
| IRC client protocol over TCP/TLS and WebSocket | IRC clients, the web client | `command`, `cap`, `websocket` | [Commands](/reference/commands), [Capabilities](/reference/capabilities) |
| HTTP: `/`, `/config.json`, `/irc`, `/upload`, `/files/…` | the web client, upload clients | `httpd`, `web`, `filehost` | [Web Client](/guide/web-client), [Uploads](/guide/uploads) |
| Admin API (`/api/…` on the `[admin]` listener) | the admin dashboard | `admin` | [Web Client & Admin](/guide/web-client) |
| Control socket (`ferrixd ctl`) | operators, scripts | `control` | [CLI](/reference/cli) |
| S2S link protocol (native and TS6) | other servers | `s2s`, `link`, `ts6` | [S2S Protocol](/reference/s2s-protocol) |
| Plugin ABI (WASM imports/exports) | plugins | `plugin`, `pluginpkg` | [Plugin ABI](/reference/plugin-abi), [policy](/reference/plugin-compatibility) |
| Configuration file, CLI, `/metrics`, logs | operators | `config`, `cli`, `metrics` | [Config](/reference/config), [Metrics](/reference/metrics) |

**Server ↔ web client.** The web client is a static bundle with no
server-side rendering. It reads `/config.json`, speaks plain IRC (with the
capabilities above) over `/irc`, uploads over HTTPS and decrypts files in
the browser. Everything it can do, a third-party IRC client can do over
the same interfaces; the client gets no private API. The admin dashboard
uses the separate admin API, authenticated with operator credentials.

**Server ↔ plugins.** A plugin is a WASM module loaded from
`[plugins] dir`. The host calls its exported hooks with event data written
into the plugin's memory; the plugin calls host imports in the `ferrix`
namespace. Actions (messages, kicks, modes, HTTP, …) check the plugin's
grants; **query imports** such as `channel_members` and `user_info` need
no grant and return server state beyond the hook payload, and any message
hook can veto or rewrite (`set_text`) the message without a grant.
Plugins share no memory with the server.

## Density

- One **task**, not one thread, per connection; the runtime multiplexes
  over a fixed worker pool.
- Sharded maps — contention is per-entry, not global.
- Zero-copy parsing and per-recipient rendering only for negotiated tags.
- Bounded queues everywhere — memory per connection is a budget, not a
  hope. Measured: **~13.8 KB per connection** at ~100k mostly idle
  **plaintext** connections (~1.38 GB RSS) on an 8-core host with the load
  generator on the same machine, scaling linearly from 10k. TLS adds on the
  order of tens of KB per connection and has not been benchmarked at that
  scale yet ([Known Limitations](/guide/known-limitations#performance-and-benchmarks)).
  The generator and methodology are in
  [`loadtest/`](https://github.com/ferrixd/ferrixd/tree/main/loadtest).

## Where federation slots in

S2S (`s2s` + `link`) is a peer of the client layer, not its foundation:
remote users have their own registry (keyed by network UID), channel
membership spans servers transparently, and the delivery path treats "a
link that routes members" as one more recipient with deduplication. The
[S2S protocol](/reference/s2s-protocol) page covers the wire side;
[Security Model](/internals/security) covers its trust invariants.
