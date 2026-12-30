<!-- markdownlint-disable MD033 MD036 MD041 -->
<div align="center">

<img src="docs/public/logo.svg" alt="ferrixd — Fe, element 26" width="120">

# ferrixd

**The Ferrous IRC Daemon**

An IRC server written from scratch in memory-safe Rust —<br>
TLS-first, with extensive IRCv3 support and federation over mutual TLS.

[![CI](https://github.com/ferrixd/ferrixd/actions/workflows/ci.yml/badge.svg)](https://github.com/ferrixd/ferrixd/actions/workflows/ci.yml)
![Rust](https://img.shields.io/badge/rust-stable-d4581e?logo=rust&logoColor=white)
![unsafe_code](https://img.shields.io/badge/unsafe__code-forbid-1b1815)
![IRCv3](https://img.shields.io/badge/IRCv3-41_capabilities-d4581e)
[![irctest](https://img.shields.io/badge/irctest-results_per_release-d4581e)](https://ferrixd.github.io/ferrixd/reference/conformance)
![License](https://img.shields.io/badge/license-MIT_%2F_Apache--2.0-1b1815)

**[📖 Documentation](https://ferrixd.github.io/ferrixd/)** ·
[Quick Start](https://ferrixd.github.io/ferrixd/guide/quick-start) ·
[Installation](https://ferrixd.github.io/ferrixd/guide/installation) ·
[Configuration](https://ferrixd.github.io/ferrixd/guide/configuration) ·
[Web Client](https://ferrixd.github.io/ferrixd/guide/web-client) ·
[Federation](https://ferrixd.github.io/ferrixd/guide/federation) ·
[CLI](https://ferrixd.github.io/ferrixd/reference/cli)

</div>

IRC is a simple federated chat protocol: plain text over a socket,
readable with `openssl s_client`. **ferrixd** is a new implementation of
it, written with a few priorities: memory safety (no `unsafe` code in its
own crates), careful handling of hostile input, close tracking of the
IRCv3 specifications, and documentation that says what is and is not
guaranteed — for example
[when a message is durable](https://ferrixd.github.io/ferrixd/guide/persistence).

**Version 1.18.0** is the current release of the 1.x line, which has been
stable since 1.0 (July 2026). 1.18 brings
[logins checked by a central service](https://ferrixd.github.io/ferrixd/guide/accounts#central-login)
(OAuth 2.0 or an LDAP directory),
[plugins that are loaded and replaced without a restart](https://ferrixd.github.io/ferrixd/guide/plugins#without-a-restart),
[logins by services behind a TS6 link](https://ferrixd.github.io/ferrixd/guide/federation#services-on-the-ts6-side),
and a history that keeps what a message replies to.
The 1.x line includes:

- the IRC core with **41 negotiable IRCv3 capabilities**, server-side
  **message history** with SQLite persistence, **search**, accounts with
  SASL and **passkeys**, channel registration and moderation tools;
- **federation** over pinned mutual-TLS links in a loop-free tree, and a
  **TS6 bridge** to charybdis-family servers;
- a sandboxed **WASM plugin host** (`wasmi`, fuel- and memory-bounded);
- a first-party **web client** and **admin dashboard**, **file uploads**
  encrypted in the browser, **Web Push**, and **voice and video calls**
  with optional end-to-end encrypted media;
- **post-quantum hybrid TLS** key exchange (ML-KEM + ECDHE) on every
  endpoint, built-in ACME, a control socket (`ferrixd ctl`) with online
  backups, Prometheus metrics and JSON logs.

Much of this is recent: most platform features arrived in December 2026
and are marked **Beta**. Before you rely on a feature, check:

- [Feature Maturity](https://ferrixd.github.io/ferrixd/reference/maturity) —
  Stable, Beta or Experimental, per feature;
- [Known Limitations](https://ferrixd.github.io/ferrixd/guide/known-limitations) —
  every known gap in one place;
- [Encryption & Trust Model](https://ferrixd.github.io/ferrixd/guide/encryption) —
  what is end-to-end encrypted (call media), what is encrypted before
  storage but readable by the chat server, which sees the keys in the
  links (uploads), and what the server operator can read (chat messages,
  unless a conversation is encrypted, which is experimental);
- [Security Reviews](https://ferrixd.github.io/ferrixd/internals/security-reviews) —
  internal and AI-assisted reviews so far; no independent audit yet.

The [documentation](https://ferrixd.github.io/ferrixd/) (source in
[`docs/`](docs/), deployed via GitHub Pages) covers installation, the full
configuration and command reference, operators, federation, and the plugin API
in depth — this README is the short tour; the [CHANGELOG](CHANGELOG.md) has
the history of every release.

## Highlights

<table>
<tr>
<td width="33%" valign="top">
<b>🦀 Memory-safe Rust</b><br>
<code>unsafe_code = "forbid"</code> in ferrixd's own crates (dependencies
such as rustls and SQLite are not covered). The zero-copy parser lives in its
own crate, is fuzzed in CI and is designed to reject malformed input
without panicking.
(<a href="https://ferrixd.github.io/ferrixd/internals/security#memory-safety">details</a>)
</td>
<td width="33%" valign="top">
<b>🔐 TLS-first</b><br>
TLS is the primary transport; plaintext is loopback-only unless explicitly
allowed. SASL <code>PLAIN</code>, <code>EXTERNAL</code>,
<code>SCRAM-SHA-256</code> and passkeys over Argon2id-hashed accounts.
(<a href="https://ferrixd.github.io/ferrixd/guide/encryption">what TLS does and does not protect</a>)
</td>
<td width="33%" valign="top">
<b>📡 Extensive IRCv3 support</b><br>
41 negotiable capabilities — 19 ratified, 14 drafts or proposals, and
vendor extensions — from <code>server-time</code> to
<code>draft/chathistory</code>, checked with irctest in CI
(<a href="https://ferrixd.github.io/ferrixd/reference/conformance">results per release</a>).
(<a href="https://ferrixd.github.io/ferrixd/reference/capabilities#capability-matrix">capability matrix</a>)
</td>
</tr>
<tr>
<td valign="top">
<b>🕸️ Federated over a link tree</b><br>
Mutual-TLS certificate pinning, origin checks on every frame,
deterministic nick-collision resolution, and clean netsplits across
multi-hop, loop-free link trees.
(<a href="https://ferrixd.github.io/ferrixd/guide/federation#topology-model-and-terms">topology</a>)
</td>
<td valign="top">
<b>🧱 History that survives restarts</b><br>
Server-side chathistory with msgid continuity, persisted to SQLite by a
background writer — with a documented loss window on crashes. Registered channels keep
topic, modes and founder.
(<a href="https://ferrixd.github.io/ferrixd/guide/persistence">durability</a>)
</td>
<td valign="top">
<b>🧩 Sandboxed WASM plugins</b><br>
Hooks run in a pure-Rust interpreter under a per-call fuel budget and a
memory cap — a runaway plugin traps (and fails open) instead of blocking
the server. Actions need explicit grants.
(<a href="https://ferrixd.github.io/ferrixd/adr/0004-wasmi-plugin-runtime">design</a>)
</td>
</tr>
<tr>
<td valign="top">
<b>🛡️ Designed for hostile networks</b><br>
Bounded SendQ, token-bucket rate limits, per-IP throttling, login
throttling, ping timeouts, K/D/G-lines, HMAC host cloaking, and a config
parser that rejects unknown keys.
(<a href="https://ferrixd.github.io/ferrixd/reference/limits">limits</a>)
</td>
<td valign="top">
<b>⚡ Dense by design</b><br>
Benchmarked at ~100k mostly idle <em>plaintext</em> connections on one
8-core host (~13.8 KB each); TLS costs more and is not yet benchmarked at
that scale. One async task per connection, sharded state.
(<a href="loadtest/">method</a>)
</td>
<td valign="top">
<b>📦 One static binary</b><br>
Prebuilt for Linux (static musl), macOS, Windows, FreeBSD, and Android/Termux,
with a checksum-verifying one-line installer.
</td>
</tr>
</table>

## Feature tour

### Core IRC

`NICK`/`USER` registration, `JOIN`/`PART`/`PRIVMSG`/`NOTICE`/`TAGMSG`/`QUIT`,
`NAMES`, `TOPIC`, `LIST`, `AWAY`, `PING`/`PONG`, `MOTD`/`LUSERS`, and consistent
case mapping. `WHO` supports mask queries (globs against nick, user, host,
and realname) and **WHOX** field selectors; `WHO`/`WHOIS` resolve users
anywhere on the network. **`MONITOR`** provides presence notifications for up
to 100 targets. Channel modes `+i/+k/+l/+m/+n/+s/+p/+t`, `+C` (no CTCP),
`+M` (only people with an account speak), `+c` (no colors), `+E` (encrypted
messages only), `+W` (no link previews), `+q` (quiet) and `+a` (anonymous), member status `+o/+v`, and the lists `+b/+e/+I`.

*Docs: [Channels](https://ferrixd.github.io/ferrixd/guide/channels)*

### Accounts & authentication

SASL `PLAIN`, `EXTERNAL`, `SCRAM-SHA-256` (challenge/response, stored
keys) and **`WEBAUTHN` — passwordless login with passkeys**; passwords are
Argon2id-hashed and verified in constant time. Account-bound **profiles**
(display name, pronouns, status, bio, avatar, time zone, …) follow a user
to every device and linked server. Users can
self-register with `REGISTER` (`draft/account-registration`), optionally
confirmed by an e-mail code (`VERIFY`), and manage their account themselves
(`ACCOUNT PASSWORD|CERT|EMAIL|DROP`, `ACCOUNT RESET` for a forgotten password). A server
can be only for people with an account, and a central service can check who gets in:
tokens of an OAuth 2.0 provider (`OAUTHBEARER`), or passwords of an LDAP directory. Accounts are persisted in SQLite,
synced across the network, and survive restarts and `REHASH`. With
**multiclient**, several devices share one user — optionally always-on, like
a bouncer — and account names can be reserved as nicks.

*Docs: [Accounts & SASL](https://ferrixd.github.io/ferrixd/guide/accounts)*

### Moderation & operators

`KICK`, `INVITE` (with `invite-notify` and `+i` bypass), channel ban,
exception, and invite-exemption lists (`+b/+e/+I`: glob masks, accounts with
`~a:`, mutes with `~m:`, and with `~t:` an end), IRC operators (`OPER`) with **operator classes** that
limit what each may do, `KILL`, `SAMODE`/`SAJOIN`, `CHGHOST`, **HMAC host
cloaking**, and server bans (`KLINE`/`GLINE` at registration, `DLINE` by IP at
connect) that can end by themselves and survive a restart. `REHASH` reloads
accounts, operators, bans, the TLS certificate and most settings from disk
without dropping connections.

*Docs: [Operators & Moderation](https://ferrixd.github.io/ferrixd/guide/operators)*

### History & modern UX

- Server-side message history: `draft/chathistory`
  (`LATEST`/`BEFORE`/`AFTER`/`AROUND`/`BETWEEN`/`TARGETS`) replayed in a
  `batch`, `msgid` tags on live and replayed messages, and DM history —
  **SQLite write-behind persistence** keeps history (and its msgids) across
  restarts.
- `draft/multiline` batches, `draft/metadata-3`
  (`METADATA` on users and channels, with subscriptions), and
  `standard-replies` (`FAIL`/`NOTE`).
- **Channel registration** — `REGISTER #channel` records a founder account;
  topic and modes are persisted and restored on restart, and the founder is
  auto-opped on join. The founder can give others access and hand the channel
  over (`CHANNEL`).
- **Message search** (`soju.im/search`) over an SQLite full-text index.

*Docs: [Message History](https://ferrixd.github.io/ferrixd/guide/history)*

### Web client, uploads & calls

One HTTPS port (`[web]`) serves a mobile-first, installable **web client**
(TypeScript on bQuery — history, read markers, replies, reactions, uploads,
voice messages with waveform player, profiles with avatars, passkey login,
light/dark, EN/DE), **IRC over WebSocket** at `/irc`, and
**file uploads** (`soju.im/FILEHOST`) to a local directory or any S3-compatible
store with quotas and retention — **end-to-end encrypted by default**:
files, voice messages and avatars are encrypted in the browser
(AES-256-GCM, key only in the link's `#fragment`), so the upload store
holds only ciphertext. The link, key included, travels in a chat message,
which the server can read unless the
conversation is encrypted — see
[Encryption & Trust Model](https://ferrixd.github.io/ferrixd/guide/encryption).
**Voice and video calls** — 1:1 across
several devices and in channels, through a peer-to-peer mesh or a
LiveKit-compatible SFU, with screen sharing (including the shared app's
or window's sound), moderation and end-to-end
encrypted media (post-quantum hybrid: ML-KEM-1024 + ECDH P-384) — work across linked servers and are built into the web
client. **Experimental** and off by default: the web client can encrypt
[direct messages and channels end to end](https://ferrixd.github.io/ferrixd/guide/encryption#end-to-end-encryption-of-messages),
with keys from the server's key directory. The server can send
[previews of links](https://ferrixd.github.io/ferrixd/guide/link-previews), if you switch
them on.

*Docs: [Web Client & Admin](https://ferrixd.github.io/ferrixd/guide/web-client) ·
[File Uploads](https://ferrixd.github.io/ferrixd/guide/uploads) ·
[Calls & E2EE](https://ferrixd.github.io/ferrixd/guide/calls-e2ee)*

### Federation (S2S)

Authenticated server-to-server links that form a **loop-free tree**
(one path between any two servers — see
[topology](https://ferrixd.github.io/ferrixd/guide/federation#topology-model-and-terms)):
mutual-TLS **certificate-fingerprint pinning** (rotated through an overlap
of two pins, `next_fingerprint` + `rotation_ends`) + `PASS`/`SERVER`
handshake. On link-up, servers **burst** their full state to each other —
users (with away status), channel members with `@`/`+` prefixes, topics,
modes, and ban lists. After that, everything propagates live:

- cross-server `PRIVMSG`/`NOTICE` (channels and DMs, recorded into
  chathistory), plus network-wide `WHOIS` and `WHO`;
- `JOIN`/`PART`/`KICK`/`MODE`/`TOPIC`/`AWAY`/account changes on cross-server
  channels, with message fan-out deduplicated per peer and forwarded loop-free
  along the link tree;
- **multi-hop routing** — indirect servers are reached through intermediate
  links (A—B—C chains work), with the topology propagated network-wide and
  **loop prevention** enforcing the link tree: a link or introduction that
  would close a cycle is refused with `ERROR :Server … already exists`;
- a **TS6 bridge** — set `protocol = "ts6"` on a link to federate with
  charybdis-family IRCds (solanum, …): users, channels (prefixes, modes,
  topics), messages, away/account state, and netsplits translate in both
  directions at the edge, while ferrix links keep the native protocol;
- **netsplit handling** — `QUIT`/`SQUIT`/link-drop clean up a peer's users and
  channel memberships and announce it locally;
- **nick-collision handling** — a nick held on a linked server is refused
  locally, and a genuine simultaneous collision is resolved deterministically
  (the smaller network UID wins — no synchronized clocks required).

*Docs: [Federation (S2S)](https://ferrixd.github.io/ferrixd/guide/federation)*

### WASM plugin host

Sandboxed `.wasm` plugins run in the pure-Rust
[`wasmi`](https://docs.rs/wasmi) interpreter — no JIT, no `cmake`. Veto hooks
cover messages (channel and, if the operator opts in, private), joins, parts,
kicks, modes, invites, nick and topic changes — including events relayed over
S2S; observe-only hooks cover connects, quits, away and account changes, plus a
periodic timer. A plugin can rewrite message text, keep bounded key-value
state, and — only with a per-plugin grant — act: send notices and messages,
kick, set modes and topics, K-/G-line, `CONNECT`/`SQUIT`, call allowlisted
HTTP APIs or run a bot pseudo-client with its own
[commands](https://ferrixd.github.io/ferrixd/guide/bot-commands). Each call runs under a bounded *fuel*
and memory budget, so a runaway plugin traps instead of wedging the server
(a trapping plugin fails open). They can be loaded, replaced and unloaded while
the server runs. Plugins have no ambient authority — only the
host functions the operator grants. Manifests are checked at load, and network
actions leave an audit trail. A plugin built for one 1.x release
[works with every later one](https://ferrixd.github.io/ferrixd/reference/plugin-compatibility).
Start from the [template](examples/plugins/template/), or pick one from the
[catalog](https://ferrixd.github.io/ferrixd/reference/plugin-catalog).

*Docs: [WASM Plugins](https://ferrixd.github.io/ferrixd/guide/plugins) ·
[Developing Plugins](https://ferrixd.github.io/ferrixd/guide/plugin-development)*

### Hardening

- `unsafe_code = "forbid"` across the workspace's own crates (dependencies
  are reviewed with `cargo-deny`, not by this lint).
- **Post-quantum TLS** on every endpoint: hybrid ML-KEM + ECDHE
  (`SecP384r1MLKEM1024`, `SecP256r1MLKEM768`, `X25519MLKEM768`) as BSI
  TR-02102 recommends, preferred by default and enforceable with
  `post_quantum = "require"`. End-to-end encrypted calls agree their keys
  with ML-KEM-1024 + ECDH P-384 as well.
- No `panic!`/`unwrap`/`expect` in the data path — enforced as clippy lints
  promoted to errors in CI. This is designed to minimise runtime panics; it
  does not exclude every panic (indexing, dependencies).
- The parser lives in its own dependency-light crate
  ([`ferrix-protocol`](crates/ferrix-protocol/)) so it can be fuzzed and
  reviewed in isolation; it is designed to return errors rather than panic
  on malformed input (checked by a fuzz run in CI), and client message
  tags (4094 B, the IRCv3 client limit) and body (512 B) have separate length
  budgets.
- DoS controls: bounded SendQ and input queue, per-connection rate limiting,
  per-IP connection throttling, and server-initiated ping timeout.

### Performance & observability

Benchmarked at **~100k mostly idle plaintext connections** on one 8-core
host at **~1.38 GB RSS (~13.8 KB/connection)**, with the load generator on
the same machine, scaling linearly from 10k with a fixed worker-thread count
(one async task per connection, not one OS thread). TLS adds on the order of
tens of KB per connection and has not been benchmarked at that scale; see
[`loadtest/`](loadtest/) for the generator, methodology and conditions, and
[Known Limitations](https://ferrixd.github.io/ferrixd/guide/known-limitations#performance-and-benchmarks)
for what the numbers do not show. The load generator also has a
`traffic` mode that measures p50/p95/p99 end-to-end delivery latency under
active message load (many small channels, one large channel, slow receivers,
reconnect storms with history replay). A Prometheus
`/metrics` endpoint, per-connection tracing spans and **JSON logs** cover
operations; `ferrixd ctl` (online backup with a stated recovery point,
graceful drain with `--wait`, runtime switches), `ferrixd verify-backup` (an
isolated restore test) and the loopback **admin dashboard** cover administration. Certificates
reload when they change, or come from the built-in **ACME** client.

*Docs: [Observability](https://ferrixd.github.io/ferrixd/guide/observability)*

## IRCv3 capabilities

`sasl=PLAIN,EXTERNAL,SCRAM-SHA-256` · `message-tags` · `server-time` ·
`echo-message` · `account-tag` · `account-notify` · `away-notify` ·
`extended-join` · `chghost` · `setname` · `multi-prefix` ·
`userhost-in-names` · `cap-notify` · `invite-notify` · `batch` ·
`labeled-response` · `standard-replies` · `extended-monitor` ·
`no-implicit-names` · `draft/chathistory` · `draft/metadata-3` · `draft/metadata-2` ·
`draft/multiline` · `draft/account-registration` · `draft/read-marker` ·
`draft/event-playback` · `draft/message-redaction` ·
`draft/channel-rename` · `draft/pre-away` · `draft/extended-isupport` ·
`draft/oper-tag` · `draft/named-modes` · `draft/bot-cmds` · `draft/bot-tools` ·
`obby.world/channel-bots` · `obby.world/whois` · `obsidianirc/cmdslist` ·
`soju.im/search` · `draft/webpush` (also as `soju.im/webpush`) ·
`ferrix.chat/calls` · `ferrix.chat/e2ee`

Plus `sts` (strict transport security): advertised per connection when a policy
is configured, but never `REQ`able — so it is not counted above. The
last four are offered only when their feature is enabled.

Beyond the negotiable set, ferrixd also implements the IRCv3 server features that
are **not** capabilities: **bot-mode** (`ISUPPORT BOT=B`, umode `+B`, `RPL_WHOISBOT`,
the WHO `B` flag, and a bare `@bot` message tag), **WEBIRC** (trusted gateways may
rewrite a client's apparent host/IP), **UTF8ONLY** (the whole wire protocol is
UTF-8-validated, so non-UTF-8 content is never relayed), **`draft/ICON`**
(network-icon), **`soju.im/FILEHOST`** (uploads), and **IRC over WebSockets** (`ws://`/`wss://`, negotiating the
`text.ircv3.net` and `binary.ircv3.net` subprotocols).

## Installing

Every release ships prebuilt binaries for **Linux**
(x86_64/aarch64/i686/armv7/armv6, fully static musl), **macOS** (Apple Silicon +
Intel), **Windows** (x64/ARM64/x86), **FreeBSD** (x86_64/i686), and
**Android/Termux** (aarch64), built by
[`release.yml`](.github/workflows/release.yml). The installer verifies every
download against the release's SHA-256 checksum.

Linux · macOS · FreeBSD · Android (Termux):

```sh
# install — re-run any time; also serves as "switch to latest"
curl -fsSL https://raw.githubusercontent.com/ferrixd/ferrixd/main/scripts/install.sh | sh

# update (updates in place, prints old -> new version)
curl -fsSL https://raw.githubusercontent.com/ferrixd/ferrixd/main/scripts/install.sh | sh -s -- update

# uninstall (config + database stay)
curl -fsSL https://raw.githubusercontent.com/ferrixd/ferrixd/main/scripts/install.sh | sh -s -- uninstall
```

Windows (PowerShell):

```powershell
# install
irm https://raw.githubusercontent.com/ferrixd/ferrixd/main/scripts/install.ps1 | iex

# update / uninstall
& ([scriptblock]::Create((irm https://raw.githubusercontent.com/ferrixd/ferrixd/main/scripts/install.ps1))) update
& ([scriptblock]::Create((irm https://raw.githubusercontent.com/ferrixd/ferrixd/main/scripts/install.ps1))) uninstall
```

Defaults: binaries land in `/usr/local/bin` (as root) or `~/.local/bin`
(as user) — `$PREFIX/bin` on Termux, `%LOCALAPPDATA%\Programs\ferrixd` on
Windows (added to the user `PATH`). Pin a version with
`sh -s -- install --version v1.18.0` (PowerShell: `... install v1.18.0`);
override the directory with `--dir`/`-Dir` or `$FERRIXD_INSTALL_DIR`.

Cutting a release: bump `version` in `Cargo.toml`, then publish a GitHub Release
tagged `vX.Y.Z` (e.g. `gh release create vX.Y.Z`) — the workflow refuses a
release whose tag disagrees with the crate version.

*Docs: [Installation](https://ferrixd.github.io/ferrixd/guide/installation)*

## Running it (development)

The fastest path needs no config file at all:

```sh
# Zero-config local server: self-signed TLS on :6697, plaintext on :6667.
cargo run -p ferrixd -- run --dev

# Connect with a TLS client (self-signed → skip verification):
openssl s_client -connect localhost:6697 -quiet 2>/dev/null
#   then type, e.g.:  PING :hello    → server replies:  PONG ...
# …or, since --dev also opens a loopback plaintext port:
nc 127.0.0.1 6667
```

For a real deployment, scaffold and validate a config first:

```sh
ferrixd gen-config            # writes ./ferrixd.toml
ferrixd check                 # validates it, prints what it starts
ferrixd                       # runs with ./ferrixd.toml (or -c <path>)
```

See [`ferrixd.example.toml`](ferrixd.example.toml) for every knob, or the
guides on [configuration](https://ferrixd.github.io/ferrixd/guide/configuration),
[TLS certificates](https://ferrixd.github.io/ferrixd/guide/tls), and
[production deployment](https://ferrixd.github.io/ferrixd/guide/deployment).

## Running it (Docker)

The repo ships a multi-stage `Dockerfile`: a static musl build in `rust:alpine`
dropped into a small Alpine runtime image that runs as a non-root user. `docker
stop` (SIGTERM) triggers the same graceful shutdown as Ctrl-C.

```sh
docker build -t ferrixd .

# Scaffold a config into the current directory, then edit it.
# (--user: the container writes into the bind mount as *you*, not uid 10001.)
docker run --rm --user "$(id -u):$(id -g)" -v "$PWD":/etc/ferrixd ferrixd gen-config

# Validate it, then run:
docker run --rm -v "$PWD/ferrixd.toml":/etc/ferrixd/ferrixd.toml:ro ferrixd check
docker run -d --name ferrixd -p 6697:6697 \
    -v "$PWD/ferrixd.toml":/etc/ferrixd/ferrixd.toml:ro \
    -v ferrixd-data:/var/lib/ferrixd \
    ferrixd

# …or the same via compose (ports, volumes, healthcheck included):
docker compose up -d
```

Prebuilt multi-arch images (amd64/arm64, with the web client bundled at
`/usr/share/ferrixd/web`) are published for every release:
`docker pull ghcr.io/ferrixd/ferrixd:latest` (or a version tag such as
`1.18.0`). Map `8443` as well when you enable the `[web]` listener.

Paths inside the container: the config is expected at `/etc/ferrixd/ferrixd.toml`
(the image's workdir, so the default `./ferrixd.toml` resolves there), and
durable state belongs on the `/var/lib/ferrixd` volume — set
`[persistence] path = "/var/lib/ferrixd/ferrixd.db"` to survive container
recreation. Real TLS certificates are extra read-only mounts referenced from
the config; `self_signed_dev = true` needs none. Every utility subcommand works
through the same entrypoint, e.g. `docker run --rm -it ferrixd hash-password`
(`-it` because the prompt is interactive) or `docker run --rm ferrixd --help`.

## Command-line interface

The single `ferrixd` binary is self-sufficient — no side scripts, no `openssl`.
Run `ferrixd --help` (or `ferrixd <cmd> --help`) for full details.

| Command                                | What it does                                                               |
| -------------------------------------- | -------------------------------------------------------------------------- |
| `ferrixd [run]`                        | Run the server (default). `run --dev` = zero-config local server.          |
| `ferrixd check`                        | Validate the config **and** its TLS material, then print a summary.        |
| `ferrixd gen-config`                   | Write a starter `ferrixd.toml`.                                            |
| `ferrixd gen-cert -H irc.example.test` | Mint a self-signed cert + key (PEM), print the fingerprint.                |
| `ferrixd hash-password [--toml]`       | Read a password (no echo) → Argon2id hash; `--toml` adds the `scram` line. |
| `ferrixd fingerprint cert.pem`         | SHA-256 fingerprint for `[[links]]` / SASL EXTERNAL.                       |
| `ferrixd ctl <command>`                | Administer a running server (status, backup, drain, …) via `[control]`.    |
| `ferrixd verify-backup <file>`         | Restore a backup in isolation and check it.                                |
| `ferrixd plugin inspect x.wasm`        | Show a plugin's manifest, hooks, imports and required grants.              |
| `ferrixd completions <shell>`          | Emit a completion script (bash/zsh/fish/…).                                |

Global flags (valid before any subcommand): `-c/--config <PATH>`,
`--log <FILTER>` (overrides `RUST_LOG`), `--log-format full|compact|pretty|json`, and
`--color auto|always|never`.

*Docs: [CLI Reference](https://ferrixd.github.io/ferrixd/reference/cli)*

## Workspace layout

```bash
ferrixd/
├── crates/
│   ├── ferrix-protocol/   # zero-copy IRC/IRCv3 message model, parser, encoder
│   └── ferrixd/           # the daemon (modules: docs/internals/architecture.md)
├── web/                   # web client + admin dashboard (TypeScript, bQuery, Vite)
├── examples/plugins/      # example plugins and the template for new ones
├── ci/                    # what CI runs besides unit tests, IRCv3 draft-spec pins
├── docs/                  # documentation site (VitePress → GitHub Pages)
├── fuzz/                  # cargo-fuzz targets for everything that parses input (nightly)
├── loadtest/              # density + message-latency load generator (excluded crate)
├── monitoring/            # Grafana dashboard, Prometheus alert rules
├── scripts/               # one-line install/update/uninstall (sh + PowerShell)
└── .github/workflows/     # CI (fmt, clippy, test, cargo-deny) + release builds
```

## Testing

```sh
cargo test                     # unit + integration tests (incl. S2S federation e2e)
cargo clippy --all-targets -- -D warnings
cargo fmt --check

# The web client (Node 24):
cd web && npm ci && npm test && npm run build && cd ..

# Fuzzing (requires nightly + cargo-fuzz):
cargo install cargo-fuzz
cargo +nightly fuzz run parse_message
```

## Stability

**1.0.0 is the first stable release.** Within the 1.x series, the
configuration schema, the client-facing protocol (commands, numerics, the
advertised capability set), the CLI, the plugin ABI, and the S2S wire protocol
are covered by semantic versioning — servers of different 1.x versions are
designed to interoperate on a link, and CI links every build with earlier
releases ([results](https://ferrixd.github.io/ferrixd/reference/server-compatibility)). Draft IRCv3 capabilities track their upstream
specifications and may change with them, and **experimental** features may
change in a minor release. The Rust library APIs are *not* covered: the
daemon is the product.

Stable is a property of the interfaces, not a statement that every feature
is production-proven: see
[Feature Maturity](https://ferrixd.github.io/ferrixd/reference/maturity).
Which versions receive fixes, and for how long, is set by the
[release & support policy](https://ferrixd.github.io/ferrixd/internals/release-policy).

See the [CHANGELOG](CHANGELOG.md) for what shipped, and
[the roadmap](https://ferrixd.github.io/ferrixd/internals/roadmap) for what
may come next.

## License

Dual-licensed under either of

- MIT ([LICENSE-MIT](LICENSE-MIT) · <https://opensource.org/licenses/MIT>)
- Apache-2.0 ([LICENSE-APACHE](LICENSE-APACHE) ·
  <https://www.apache.org/licenses/LICENSE-2.0>)

at your option. Unless you state otherwise, any contribution you intentionally
submit for inclusion shall be dual-licensed as above, without additional terms.

Contributions are welcome — see [CONTRIBUTING.md](CONTRIBUTING.md). Security
issues go through [SECURITY.md](SECURITY.md), not the public issue tracker.

---

<div align="center">
<sub><b>ferrixd</b> — the Ferrous IRC Daemon ·
<a href="https://ferrixd.github.io/ferrixd/">documentation</a> ·
<a href="https://github.com/ferrixd/ferrixd/issues">issues</a></sub>
</div>
