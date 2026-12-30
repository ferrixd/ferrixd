---
keywords: [kline, gline, dline, ban, moderation, OPER, privileges, snomask, samode, reverse DNS]
---

# Operators & Moderation

Two tiers of authority exist in ferrixd:

- **Channel operators** (`+o` in a channel) moderate their channel: topic,
  modes, kicks, invites, bans. Covered in [Channels](/guide/channels).
- **IRC operators** (*opers*, user mode `+o`) run the server: they can
  disconnect users, ban hosts and IPs network-entry-wide, change hosts,
  broadcast, and hot-reload the config.

This page is about the second tier.

## Becoming an oper

Opers are declared in the config:

```toml
[[operators]]
name = "admin"
password_hash = "$argon2id$…"    # ferrixd hash-password
```

At runtime:

```text
OPER admin s3cret
```

Success returns `381 RPL_YOUREOPER` and sets user mode `+o`. A wrong password
gets `464 ERR_PASSWDMISMATCH`, and so does a name that does not exist. A
connection that does not match the block's `hosts` gets
`491 ERR_NOOPERHOST`. Every attempt is logged (`oper.up` / `oper.failed`).
Like accounts, operator blocks are Argon2id-verified in constant time and
reloadable via `REHASH`.

Restrict each block to the places its human actually connects from:

```toml
[[operators]]
name = "admin"
password_hash = "$argon2id$…"
hosts = ["*!*@203.0.113.0/24", "*!*@*.office.example.org"]
```

A host name in `hosts` needs [`[dns]`](#host-names); an address or a range
always works.

An oper can drop the flag with `MODE <nick> -o` (it cannot be set that way —
only `OPER` grants it).

What opers are exempt from: the per-client channel cap (`max_channels`).
What they are *not* exempt from: flood control and SendQ — a misbehaving
oper connection is still a misbehaving connection.

## Operator classes

<Maturity since="1.16" />

An operator may do everything, unless the block names a class:

```toml
[[operator_classes]]
name = "helper"
privileges = ["kill", "kline", "inspect"]

[[operators]]
name = "sam"
password_hash = "$argon2id$…"
class = "helper"
```

| Privilege | Allows |
| --- | --- |
| `kill` | `KILL` |
| `kline`, `gline`, `dline` | setting and removing that kind of ban |
| `chghost` | `CHGHOST` |
| `wallops` | `WALLOPS`, `GLOBOPS` and announcements from the dashboard |
| `rehash` | `REHASH`, renewing certificates, the log level and runtime switches |
| `die` | `DIE`, `RESTART` |
| `link` | `CONNECT`, `SQUIT` |
| `accounts` | changing other people's accounts and channel registrations |
| `override` | joining past a channel's bans and `+i`; `SAMODE`, `SAJOIN` |
| `inspect` | seeing real addresses, hidden channels (also in the dashboard) and users, `STATS` on bans and operators, and [server notices](#server-notices) |
| `dashboard` | logging in to the [admin dashboard](/guide/web-client#admin-dashboard), where the other privileges apply as well |

A command that is not allowed answers `723 ERR_NOPRIVS` with the missing
privilege. After a `REHASH`, the new privileges apply to operators who are
logged in already. `ferrixd ctl` on the server itself is not limited: whoever
may open its socket may do everything.

## The moderation toolbox

| Command | Scope | Effect |
| --- | --- | --- |
| `KILL <nick> :<reason>` | one user | immediate disconnect, network-wide (propagated over S2S) |
| `KLINE [<duration>] <mask> :<reason>` | host mask | ban at registration + kill current matches |
| `UNKLINE <mask>` | host mask | lift a K-line |
| `GLINE` / `UNGLINE` | host mask | network-wide ban: applied like a K-Line on every linked server |
| `DLINE [<duration>] <ip-mask> :<reason>` | IP mask | ban **at connect**, before TLS/registration + kill current matches |
| `UNDLINE <ip-mask>` | IP mask | lift a D-line |
| `CHGHOST <nick> [<user>] <host>` | one user | change displayed user@host |
| `SAMODE <channel> <modes>` | channel | change modes without being channel operator |
| `SAJOIN <channel>` | channel | join past bans, `+i`, `+k` and `+l` |
| `WALLOPS :<text>` | all `+w` users | operator broadcast |
| `GLOBOPS :<text>` | all `+w` users | the same broadcast, marked `[GLOBOPS]` |
| `REHASH` | server | hot-reload config subset + TLS certificate/key |
| `CONNECT <name>` | S2S link | bring up a configured peer link at runtime |
| `SQUIT <server> [:reason]` | S2S link | disconnect a directly-linked peer (and its subtree) |
| `DIE` / `RESTART` | server | graceful shutdown / graceful re-exec of the same binary |

Most of these are also available without an IRC client: through
[`ferrixd ctl`](/reference/cli#ferrixd-ctl) on the server itself (`kill`,
`bans add|del`, `rehash`, `connect`, `squit`, …) and through the
[admin dashboard](/guide/web-client#admin-dashboard).

### K-lines: banning by mask

```text
KLINE *!*@*.bad.example :Spam network
```

Masks are `nick!user@host` globs (`*` and `?`), and the host may be an
address range: `KLINE *!*@203.0.113.0/24` or `*!*@2001:db8::/32`. K-lines are
enforced when a connection registers, and adding one immediately kills
already-connected matches. A mask with a host name matches only if
[`[dns]`](#host-names) is on. Startup K-lines live in the config:

```toml
[[bans]]
mask = "*!*@203.0.113.0/24"
reason = "Banned network"
```

::: tip K-lines see the real host
With [cloaking](#host-cloaking) enabled, users display a cloak — but K-line
matching runs against the **real** hostname/IP, which the server keeps
internally. You ban what's actually there, not the cloak.
:::

### D-lines: banning by IP, before the handshake

```text
DLINE 203.0.113.0/24 :DDoS source
```

A D-line takes an address, a range or a glob (`203.0.113.*`).

D-lines are checked at TCP accept time — before the TLS handshake, before
registration. This makes them the cheapest way to shed an abusive source:
no handshake CPU is spent on banned IPs. Behind a proxy that sends the PROXY
protocol, the address in its header counts.

### How long, and how wide

```text
KLINE 1d12h *!*@203.0.113.7 :Flooding
STATS k
UNKLINE *!*@203.0.113.7
```

- **A duration** before the mask ends the ban by itself: a number of minutes
  (`90`), or numbers with `s`, `m`, `h`, `d` or `w`. Without one, the ban
  stays until somebody removes it.
- **With `[persistence]`**, bans set at runtime are back after a restart.
  Bans in the configuration file live there only.
- **One entry per mask**: setting a ban again replaces its reason and its end.
- **Bans that are too wide are refused**: a mask that matches everybody, more
  than half of the users (from five on), or yourself. `KLINE -force <mask>`
  sets it anyway.
- **A G-line** goes to every linked server, with its end. Servers older than
  1.16 do not know the end; they lift the ban when the server it was set on
  tells them. If the link is down at that moment, they keep it: lift it with
  `UNGLINE`.
- `STATS k`, `STATS g` and `STATS d` list each kind with who set it and when
  it ends.

### DNS blocklists

Known open proxies and drones can be refused before they ever register by
querying DNS blocklists such as [DroneBL](https://dronebl.org/docs/howtouse)
at connect time:

```toml
[dnsbl]
cache_ttl_secs = 3600
max_inflight = 256

[[dnsbl.lists]]
zone = "dnsbl.dronebl.org"
action = "ban"            # reject | mark | ban
ban_secs = 86400
reason = "Your address ({ip}) is listed in {zone}"

[[dnsbl.lists]]
zone = "rbl.efnetrbl.org"
codes = [1, 2, 3]         # only these 127.0.0.<code> answers count
action = "mark"           # admit, but show opers the listing in WHOIS (320)
```

All lists are queried in parallel while the client is still connecting;
each lookup is bounded by its `timeout_ms` (default 1500), and a slow or
failing list counts as *not listed*. The checks never become the weakest
link: beyond `max_inflight` concurrent checks a connection is admitted
unchecked rather than queued, and results are cached per address. Loopback,
private, link-local and CGNAT addresses, and your WEBIRC gateways, are never
looked up. Both IPv4 and IPv6 (nibble format) are supported.

Lookups, hits and timeouts are counted per zone in
[`/metrics`](/reference/metrics#labelled-counters).

### KILL

```text
KILL mallory :Ban evasion
```

Disconnects the user wherever they are — including on a linked server (the
kill propagates over S2S with proper origin checks).

### Stepping in in a channel

```text
SAMODE #forge +o alice
SAJOIN #forge
```

Both need the `override` privilege, and both are public: the channel gets a
notice that names the operator and the change.

## Host names

<Maturity since="1.16" />

ferrixd knows its clients by address. To see and ban host names, too:

```toml
[dns]
resolve_clients = true
```

The name of an address counts only if it resolves back to that address;
otherwise anybody with a reverse zone could claim any name. The lookup runs
while a client connects and never keeps it out: without an answer within
`timeout_ms`, it is known by its address. K-lines and `hosts` match both, the
name and the address. With [cloaking](#host-cloaking), others see the cloak
as before.

## Host cloaking

With a cloak key configured, ferrixd replaces user hostnames with an
HMAC-derived cloak at registration:

```toml
[server]
cloak_key = "a-long-random-secret"
```

- Anonymous users get a cloak derived from `HMAC(cloak_key, real-host)` —
  stable per host, so channel bans on a cloak still work, but unlinkable to
  the real address without the key.
- Authenticated users are cloaked as `account.<network>` (e.g.
  `alice.ferrixnet`) — identity-based, stable across networks and IPs.

Because the cloak is an HMAC, nobody without `cloak_key` can compute
someone else's cloak. Keep `cloak_key` secret and consistent across all
linked servers. Opers can still see and act on real hosts (K-lines match
real hosts; `WHOIS` shows `338 RPL_WHOISACTUALLY` to privileged queries),
and `CHGHOST` can override a displayed host manually.

## REHASH

```text
REHASH
```

Reloads from the config file the server was started with, **without
dropping connections**, and answers `382 RPL_REHASHING`. So does the signal
`SIGHUP`. A file with an error changes nothing: the running configuration
stays.

Only an account that is no longer in `[[accounts]]` ends something: whoever is logged in to
it is logged out, and disconnected if the server
[requires an account](/guide/accounts#only-with-an-account).
Someone who is still connecting is logged out when that is done, so gets in as a guest at
most. This is about the users of this server: on linked servers, take the account out of
their configuration too, and reload them.

What it reloads:

| Reloaded | Not reloaded (restart required) |
| --- | --- |
| `[[accounts]]`, `[[operators]]`, `[[operator_classes]]`, `[[bans]]` (K-lines) | listeners (`tls_bind`, `plain_bind`, `link_bind`, `ws_bind`, `wss_bind`) |
| `[[webirc]]`, `[[services]]`, `[proxy]`, `[dns]` | `[limits]`, except `nick_changes` and its window |
| `server.motd`, `server.password`, `server.admin_*` | `[persistence]`, `[metrics]` |
| `[tls]` certificate/key, `post_quantum` and `hsts_max_age_secs`, `[tls.acme]` | `[web]`, `[admin]`, `[control]`, `[filehost.storage]` |
| `[account_registration]`, `[passkeys]`, `[nicks]`, `[dnsbl]`, `[multiclient]` | `[plugins]` — except `grants`, which are re-applied to the running plugins, and the settings of single plugins, for the [next time they are loaded](/guide/plugins#without-a-restart) |
| `[calls]`, `[e2ee]`, `[webpush]`, `[filehost]` limits and `encryption`, `[updates]`, `[reporting]` | `sid`, `cloak_key`, `casemapping` |
| `[[links]]` definitions (for `CONNECT`, the existing dial loops and the peers the inbound link listener accepts — a newly added outbound peer gets no dial loop: `CONNECT` it, or restart) | |

Runtime switches set with `ferrixd ctl set` or the dashboard
(`registration`, `calls`, `e2ee`, `multiclient`) win over the file across a
`REHASH`; `ferrixd ctl set <switch> default` hands control back to the file.
The same reload is available as `ferrixd ctl rehash`, and
`ferrixd ctl reload-certs` reloads only the certificate.

Self-registered (persisted) accounts are re-applied on top of the config
accounts after a rehash, so a `REHASH` never wipes runtime registrations.

## Server notices

<Maturity since="1.16" />

`MODE <nick> +s` sends you what happens on the server you are connected to,
by topic:

```text
MODE sam +s                    # every topic
MODE sam +s connect,ban        # exactly these
MODE sam +s +flood,-connect    # a change
MODE sam -s                    # nothing
```

| Topic | Tells you about |
| --- | --- |
| `connect` | clients that connect and disconnect |
| `ban` | bans that are set, removed or end, and clients they refuse |
| `kill` | `KILL` |
| `oper` | `OPER`, successful or not, and changes of the configuration |
| `link` | server links |
| `flood` | clients disconnected for flooding |
| `override` | `SAMODE` and `SAJOIN` |
| `account` | registered accounts and channels |
| `plugin` | what plugins do on the network, such as a K-line |

They arrive as `NOTICE`s that begin with `*** <topic>:` and can contain real
addresses. They need the `inspect` privilege and end with `+o`.

## Oper visibility

- `WHOIS` on an oper shows the operator numeric (`313 RPL_WHOISOPERATOR`).
- `WALLOPS` reaches users with `+w` set (`MODE <nick> +w`).
- Failed and successful `OPER` attempts are logged with the connection's
  tracing span — see [Observability](/guide/observability).

## Recommended practice

1. **One `[[operators]]` block per human**, named after the human — shared
   oper passwords defeat the audit trail. Give helpers a
   [class](#operator-classes) with what they need.
2. **Use `password_hash`, never `password`**, in any config that leaves your
   machine.
3. **Prefer D-lines for volumetric abuse** (cheapest rejection), K-lines for
   targeted bans, channel bans for channel problems.
4. **`REHASH` after every config edit** you expect to be live — and remember
   the not-reloaded column above.
