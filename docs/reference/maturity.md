# Feature Maturity

ferrixd implements a lot, quickly: 1.0 shipped in July 2026 and most of
the platform features arrived in December 2026. *Implemented* is not the
same as *proven in production*. This page gives every major feature a
maturity status, separately from whether it exists.

**Last reviewed:** 1.17.0 (2026-12-29). The status is reviewed for every
minor release as part of the
[release checklist](/internals/release-policy#release-checklist).

## Categories

| Status | Meaning | What you can rely on |
| --- | --- | --- |
| <Maturity level="stable" /> | intended for regular production use | covered by the [1.x stability promise](/internals/roadmap#stability-promise-1-x); changes only backwards-compatibly (except `draft/` names, which follow their specification); eligible fixes are backported to supported lines under the [backport policy](/internals/release-policy#backports) |
| <Maturity level="beta" /> | implemented, tested and documented; more real-world experience needed | configuration and wire format follow the stability promise (except `draft/` names); behaviour may still be refined in minor releases, always with a changelog entry; expect rough edges |
| <Maturity level="experimental" /> | may change or be limited at any time | off by default; **excluded** from the stability promise — its wire format, configuration or behaviour may change incompatibly in a minor release; not recommended for production |
| <Maturity level="deprecated" /> | scheduled for removal | still works; the changelog names the replacement and the release that removes it (at least one minor release later) |
| <Maturity level="planned" /> | not yet implemented | nothing — see the [roadmap](/internals/roadmap#horizon) and the linked issue |

## Criteria

A feature is classified by the **highest** category whose criteria it meets
in full.

| Criterion | Stable | Beta | Experimental |
| --- | --- | --- | --- |
| Integration tests drive the feature through the real server | required | required | recommended |
| Documented in the guide and reference | required | required | required, with a warning |
| Shipped in releases for at least **3 months** without an incompatible change | required | — | — |
| No open known limitation that risks data loss or a security property | required | known limitations documented | — |
| Interoperability with independent clients or servers checked (where relevant) | required | — | — |
| Enabled by default, or safe to enable without special care | — | — | no — must be opted into |

A loss window that is part of the documented design — such as the
write-behind window of [persistence](/guide/persistence), bounded and
observable through `ferrixd ctl drain --wait` and the persistence metrics —
does not count as an open limitation for the Stable criterion. A defect that
loses data outside the documented behaviour does.

A feature moves up only in a minor release, with a changelog entry. A move
down (for example after a serious limitation is found) can happen in any
release and is announced in the changelog.

The **specification status** of a protocol extension (stable, draft,
vendor) is a different axis: it is listed in the
[capability matrix](/reference/capabilities#capability-matrix). A feature can
be stable in ferrixd while it follows a `draft/` specification — the
behaviour is solid, but the name and details follow upstream.

## Classification

### Core server

| Feature | Status | Since | Notes |
| --- | --- | --- | --- |
| Client protocol (RFC 1459/2812 core, `WHO`/`WHOX`, `MONITOR`, channel modes) | Stable | 1.0 | |
| Remaining RFC 2811/2812 surface (`&`/`+` channels, `+p/+q/+a`, services, `TRACE`, `RESTART`) | Beta | 1.4 | |
| TLS-first transport, `REHASH` certificate reload | Stable | 1.0 / 1.1 | |
| Post-quantum hybrid TLS key exchange | Beta | 1.6 | the ML-KEM-1024 group is implemented in ferrixd (`pqtls.rs`); client support varies |
| IRC over WebSockets (`ws://`, `wss://`) | Stable | 1.1 | |
| SASL `PLAIN`, `EXTERNAL`, `SCRAM-SHA-256`; operator accounts | Stable | 1.0 | |
| Self-registration (`REGISTER`), account self-service | Stable | 1.0 / 1.4 | |
| E-mail verification (`VERIFY`, SMTP) | Beta | 1.4 | |
| [Password reset by e-mail](/guide/accounts#forgotten-password) (`ACCOUNT RESET`) | Beta | 1.16 | ends all sessions only on servers from 1.16 on |
| Passkeys (SASL `WEBAUTHN`) and login tokens | Beta | 1.6 / 1.8 | |
| [Central login](/guide/accounts#central-login) with OAuth 2.0 (SASL `OAUTHBEARER`) or LDAP | Beta | 1.18 | tested with a simulated provider and directory |
| Mutes (`+b ~m:`), no CTCP (`+C`) | Beta | 1.15 | needs 1.15 on [every server](/reference/server-compatibility) of a network |
| Speaking with an account only (`+M`) | Beta | 1.17 | needs 1.17 on [every server](/reference/server-compatibility) of a network |
| No color codes (`+c`) | Beta | 1.17 | needs 1.17 on [every server](/reference/server-compatibility) of a network |
| Private messages from people with an account only (`+R`) | Beta | 1.17 | — |
| [Bans, mutes and exceptions with an end](/guide/channels#bans-that-end-t) (`~t:`) | Beta | 1.17 | needs 1.17 on [every server](/reference/server-compatibility) of a network |
| [Accounts required](/guide/accounts) (`[account_registration] required`) | Beta | 1.17 | |
| Modes with names (`draft/named-modes`), command list (`obsidianirc/cmdslist`), `WHOIS` per connection (`obby.world/whois`) | Beta | 1.17 | follow a draft and other projects' extensions |
| Account profiles (`draft/metadata-3` keys) | Beta | 1.6 | |
| Multiclient / always-on sessions, nick protection | Beta | 1.4 | |
| Channel registration | Stable | 1.0 | |
| Access lists, transfer and drop of registered channels (`CHANNEL`) | Beta | 1.16 | |
| Bans, K/D/G-lines, cloaking, flood and connection limits | Stable | 1.0 | |
| Bans that end and survive a restart | Beta | 1.16 | an older server does not know [the end of a G-Line](/reference/server-compatibility#features-that-need-a-newer-server) |
| [Operator classes](/guide/operators#operator-classes), server notices, `SAMODE`, `SAJOIN` | Beta | 1.16 | |
| [Client addresses from a proxy](/guide/deployment#behind-a-proxy), host names of clients | Beta | 1.16 | |
| DNSBL checks | Beta | 1.4 | |
| WEBIRC, bot mode | Stable | 1.1 | |

### History and persistence

| Feature | Status | Since | Notes |
| --- | --- | --- | --- |
| In-memory history and `CHATHISTORY` | Stable | 1.0 | follows the `draft/chathistory` spec |
| SQLite persistence (write-behind) | Stable | 1.0 | [durability window](/guide/persistence) by design |
| Multi-line messages stored as one message | Beta | 1.9.1 | changed in December 2026 |
| Message search (`soju.im/search`) | Beta | 1.4 | [measured](/internals/benchmarks#sqlite-archive) up to 10 million messages |
| Redaction, channel rename, read markers, event playback | Beta | 1.0 | draft specifications, reworked up to 1.8 |
| Online backup (`ctl backup`) and `verify-backup` | Beta | 1.5 | [restore drill](/internals/benchmarks#backup-and-restore) on every build since 1.11 |

### Federation

| Feature | Status | Since | Notes |
| --- | --- | --- | --- |
| Native S2S links (tree, pinned mutual TLS, bursts, netsplits) | Stable | 1.0 | [topology limits](/guide/federation#redundancy-and-availability-limits) |
| Live link management (`CONNECT`, `SQUIT`), certificate rotation with two pins | Stable / Beta | 1.1 / 1.5 | rotation: Beta |
| Mixed-version 1.x networks | Beta | 1.0 | tested with every minor line since 1.12: [matrix](/reference/server-compatibility#ferrixd-releases) |
| TS6 bridge (charybdis/solanum) | Beta | 1.1 | tested against solanum since 1.12; some features do not cross: [matrix](/reference/server-compatibility#ts6-servers) |

### Web, uploads and calls

| Feature | Status | Since | Notes |
| --- | --- | --- | --- |
| Web client | Beta | 1.4, reworked 1.14 | tested in [three engines](/reference/browser-compatibility), not on physical phones |
| Admin dashboard | Beta | 1.4, rebuilt 1.8 | |
| File uploads (`soju.im/FILEHOST`), local or S3 | Beta | 1.4 | |
| [Link previews](/guide/link-previews) | Beta | 1.17 | off by default |
| [Uploads for Obby](/guide/uploads#obby) (`obby.world/FILEHOST`) | Beta | 1.17 | follows the client, which differs from its own description |
| End-to-end encrypted uploads | Beta | 1.7 | [scope](/guide/encryption#encrypted-file-storage) |
| Web Push (`draft/webpush`) | Beta | 1.7 | follows an unmerged upstream proposal |
| Voice and video calls — 1:1, channel (mesh or SFU), across links, screen sharing | Beta | 1.4–1.6 | quality [measured](/reference/media-quality) on emulated networks only |
| End-to-end encrypted call media | Beta | 1.5, post-quantum 1.6 | [limits](/guide/encryption#media-of-calls) |
| End-to-end encrypted messages, key directory (`ferrix.chat/e2ee`) | Experimental | 1.17 / 1.4 | off by default; not reviewed independently; wire format may change |

### Extensibility and operations

| Feature | Status | Since | Notes |
| --- | --- | --- | --- |
| WASM plugins: veto hooks, rewriting, key-value state, grants for notices/messages/kick/mode/topic/kline (ABI v1–v3) | Stable | 1.0–1.3 | |
| Plugin ABI v4: manifests, network grants (`gline`, `connect`, `squit`), HTTP client, bot pseudo-clients | Beta | 1.4 | [compatibility policy](/reference/plugin-compatibility) since 1.15 |
| Plugin ABI v5: hooks for tag messages and the state of the bot | Beta | 1.16 | |
| Plugin ABI v6: commands and steps of bots | Beta | 1.17 | |
| [Loading, replacing and unloading plugins at runtime](/guide/plugins#without-a-restart) | Beta | 1.18 | |
| [Commands](/guide/bot-commands) and [steps](/guide/bot-steps) of bots, [bots in channels](/guide/channel-bots) | Beta | 1.17 | follow extensions of the Obby project |
| [Plugin development guide and template](/guide/plugin-development), [catalog](/reference/plugin-catalog) | Beta | 1.15 | the SDK is a separate project with its own releases |
| Prometheus metrics, tracing, JSON logs | Stable / Beta | 1.0 / 1.4 | JSON logs: Beta |
| Control socket (`ferrixd ctl`), runtime switches, drain | Beta | 1.4–1.5 | |
| Built-in ACME client | Beta | 1.4 | `dns-01` and accounts linked to a CA since 1.16, tested with a simulated CA only |
| [Update check](/guide/updates) | Beta | 1.13 | |
| [Reporting to a directory service](/guide/reporting) | Experimental | 1.13 | off by default; no public service exists yet, and the [protocol](/reference/reporting-protocol) may change with the first one |
| [Dashboard and alert rules](/guide/monitoring) | Beta | 1.13 | |
| Prebuilt binaries and container images | Stable | 1.0 | most archives are [used on their platform](/guide/installation) before a release is published |

### Deprecated

None at 1.17.0.

### Planned

| Feature | Tracking |
| --- | --- |
| For [end-to-end encrypted messages](/guide/encryption#end-to-end-encryption-of-messages): an independent review, older messages on new devices, the IRCv3 format | [roadmap](/internals/roadmap#horizon) |
| Ratified IRCv3 names as drafts graduate | [capabilities](/reference/capabilities#draft-specifications-and-ratification) |

Known limitations of each area are collected in
[Known Limitations](/guide/known-limitations).
