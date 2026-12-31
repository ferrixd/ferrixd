---
maturity: stable
since: '1.0'
keywords: [links, S2S, peers, netsplit]
---

# Federation (S2S)

ferrixd servers link into a **federated network**: users on different servers share
channels, exchange messages and WHOIS, and see consistent state — topics,
modes, kicks, away status, accounts — network-wide. Links are multi-hop
(tree topology, **enforced**: a link that would close a cycle is refused),
survive server restarts via automatic reconnect, and clean up after
themselves on netsplit.

The protocol is ferrixd-native — modern, minimal, and documented in the
[S2S protocol reference](/reference/s2s-protocol). To federate with an
existing charybdis-family network (solanum, …), mark a link with
`protocol = "ts6"` — see [Bridging to TS6 IRCds](#bridging-to-ts6-ircds)
below.

## Topology model and terms

A ferrixd network is a **spanning tree** of servers: every pair of
servers is connected by **exactly one path** of active links. This is the
only topology ferrixd runs; it is enforced, not just recommended. The
documentation uses these words with these meanings:

| Term | Meaning in ferrixd |
| --- | --- |
| **link** | one authenticated mutual-TLS connection between two directly connected servers (a `[[links]]` block on each side) |
| **tree** / **link tree** | the network's topology: servers connected by links without any cycle, so there is one path between any two servers |
| **multi-hop** | servers that are not directly linked reach each other *through* intermediate servers on that path (`A — B — C`: A reaches C via B) |
| **hub** | a server with more than one link; everything behind it splits off if it goes down |
| **leaf** | a server with exactly one link |
| **standby link** | a configured link that would close a cycle; it is refused while the tree already connects both ends, and keeps re-dialling so it can take over after a split |
| **mesh** | *not* a federation topology in ferrixd. Servers never form a full or partial mesh of active links. The word appears only for **calls** ("mesh calls": peer-to-peer media between participants' browsers, see [Calls](/guide/calls-e2ee)) |

### Supported and refused topologies

::: diagram Links form a tree of any shape. The link that would close a cycle is refused.

```text
Two servers            Chain (multi-hop)        Star (hub and leaves)
                                                        B
 A ──── B              A ──── B ──── C                  │
                                                  C ─── A ─── D
                                                        │
                                                        E

Tree (any shape)                 Cycle — refused while the tree is up
                                         A
 A ──── B ──── C                       ╱   ╲
        │                             B ─── C      third link: ERROR
        D ──── E                                   "… already reachable …",
                                                   retried every 30 s
```

:::

All tree shapes work, with any depth. A link that would make a cycle is
refused at the handshake — it is configured but not active.

### Routing

Every server knows the whole tree: each server introduction (`SSERVER`)
names its uplink. A frame is sent to every link **except the one it arrived
on**, which reaches every server exactly once (spanning-tree flooding);
channel traffic is sent only to links behind which the channel has members,
once per link. Each hop is an ordered TLS stream and there is one path, so
frames from one server arrive everywhere in the order they were sent. Frames
from different servers have no common order.

### Reconnect behaviour

- The side with a `connect` address **dials**; it retries about 30 s
  after each attempt ends until the link is up, and re-dials after any
  drop. The other side only accepts. Exception: a link added with `REHASH`
  and brought up with `CONNECT` gets one attempt and no dial loop — if it
  drops later, it is not re-dialled until the next restart (or another
  `CONNECT`).
- `connect` takes a name or an address with a port. A name is resolved for
  each attempt, so a peer may change its address. An attempt that gets no
  answer is given up: after 10 seconds for finding and reaching the peer, and
  10 more for each handshake.
- A peer that vanished without a word (power cut, broken route) is noticed
  after about two minutes: the server asks after 60 quiet seconds and ends the
  link if nothing comes for another 60.
- A link that drops splits off every server that was reachable only
  through it (see [Netsplits](#netsplits)). On reconnect both sides
  **burst** their full state again; nothing is replayed from before the
  split except what each server's own history recorded.
- `SQUIT` stops the auto-dial loop **on the server where it is run**:
  the loop exits when it sees the mark. A later `CONNECT` clears the mark
  but makes a single attempt and does not restart the loop, so if that
  link drops again it is not re-dialled automatically (a restart starts
  the loop again). `SQUIT` does not stop the other side: if the peer
  dials, it re-dials after its reconnect delay and is accepted. The mark
  is set only while the link is up — once the link has closed, `SQUIT`
  finds no direct link and sets nothing. To keep a link down, run `SQUIT`
  **on the dialling side while the link is up**, or remove the link from
  the dialling side's configuration and `REHASH`.
- A standby link is refused while another path exists. After a split it is
  accepted on its next attempt, which starts about 30 s after the previous
  one ended. An attempt that hangs is given up within half a minute. Automatic
  takeover
  needs a running dial loop: a standby added later with `REHASH` and tried
  once with `CONNECT` is not retried after a split until a restart starts
  its loop.

### Redundancy and availability limits

- **No redundant active paths.** Because the topology is a tree, every hub
  on the path between two servers is a single point of failure for them.
  Standby links shorten the outage after a split; they do not prevent it.
- **Recovery takes a reconnect.** Users behind a failed hub see a netsplit
  (`*.net *.split`), and channel state is rebuilt from the bursts when the
  tree is whole again.
- **Each server keeps its own state.** History, registrations and accounts
  are stored per server (accounts and the key directory are synced while
  linked). A server that is down cannot be replaced by another one with the
  same identity automatically; there is no failover or shared storage.
- **Calls with an SFU** need every server to use the same SFU deployment.

The design decision and its alternatives are recorded in
[ADR 0005](/adr/0005-federation-model).

## Trust model

A link is authorized by **two independent factors**:

1. **Pinned TLS certificate fingerprint.** Each side pins the other's
   certificate SHA-256 in its config. No CA involved — trust is explicit
   and per-peer.
2. **Shared link password**, compared in constant time during the
   handshake.

Both must match, over mutual TLS, before a single state frame is accepted.
There is no plaintext link mode.

## Linking two servers, step by step

Assume `irc1.example.org` (SID `A01`) and `irc2.example.org` (SID `B02`).

### 1. Give each server an identity

Each server needs a network-unique **SID** and (on at least one side) a
link listener:

```toml
# irc1 — will accept the link
[server]
name = "irc1.example.org"
sid = "A01"
link_bind = "0.0.0.0:6666"
```

```toml
# irc2 — will dial out
[server]
name = "irc2.example.org"
sid = "B02"
```

::: warning Same network, same rules
`casemapping`, and `cloak_key` if you use cloaking, must be identical on
all linked servers — they define network-wide semantics.
:::

### 2. Exchange certificate fingerprints

On each server, print the fingerprint of its **own** TLS certificate:

```sh
ferrixd fingerprint /etc/ferrixd/cert.pem
```

Servers present their regular `[tls]` certificate on links; a stable
self-signed pair from `ferrixd gen-cert` is perfectly fine here, because
validation is by pinned fingerprint, not CA.

### 3. Configure the peers

```toml
# irc1 — accept-only: no `connect`
[[links]]
name = "irc2.example.org"
fingerprint = "<irc2's cert sha256, lowercase hex>"
password = "shared-link-secret"
```

```toml
# irc2 — dials irc1
[[links]]
name = "irc1.example.org"
connect = "irc1.example.org:6666"
fingerprint = "<irc1's cert sha256>"
password = "shared-link-secret"
```

`name` must match the peer's advertised `server.name` — a mismatch aborts
the handshake.

### 4. Restart and watch

Restart both servers to start the config-driven auto-dial loops. The
dialing side retries every 30 seconds until the link is up, and re-dials
automatically after any drop. In the logs you'll see the handshake, then
the **burst**.

### Managing links at runtime

You don't have to restart to touch a link once the server is running:

- **`CONNECT <name>`** dials a configured peer immediately (one attempt).
  Use it to bring up a link you just added — `REHASH` first so the new
  `[[links]]` block is loaded and the TLS client configuration is refreshed,
  then `CONNECT <name>`.
- **`SQUIT <server> [:reason]`** disconnects a directly-linked peer, by
  server name or SID. The peer and everything reachable through it split
  off through the normal netsplit path. A `SQUIT` also stops this server's
  boot-time auto-dial loop for that peer. `CONNECT` clears the mark but
  makes one attempt and does not restart the loop: if that link drops, it
  is not re-dialled until the next restart. The mark is local and is set
  only while the link is up: if the peer dials this server, it re-dials
  after its reconnect delay and is accepted, and a `SQUIT` issued after
  the link already closed (for example because the other side ran
  `SQUIT` first) sets no mark. To keep the link down, run `SQUIT` on the
  dialling side while the link is up, or remove the link from the
  dialling side's configuration and `REHASH`.

Both are operator commands (`481 ERR_NOPRIVILEGES` without the flag;
`402 ERR_NOSUCHSERVER` for an unknown name). `REHASH` refreshes the stored
`[[links]]` definitions and rebuilds the TLS client configuration, so
`CONNECT` sees edits and uses updated certificates. The auto-dial loops
pick up refreshed definitions **and the reloaded certificate** on their
next reconnect attempt, and stop for links removed from the config;
`REHASH` does not start a loop for a newly added link — use `CONNECT` to
dial it.

The inbound link listener (`link_bind`) looks each connecting peer up in
the **current** `[[links]]` definitions, so `REHASH` governs who may link
in, too: a peer added to the file and `REHASH`ed can connect in straight
away, and one removed — or whose fingerprint or password changed — is
matched against the new settings on its next attempt. A `REHASH` does not
drop links that are already up; `SQUIT` a removed peer to disconnect it.

## Updating a linked network

Servers of different 1.x releases work together, so update one at a time.
[Server Compatibility](/reference/server-compatibility#rolling-updates)
has the tested combinations and what differs until the last one is updated.

## Rotating a link certificate

A link trusts exactly the pinned fingerprint, so a certificate change on
one server must be matched by the other's `[[links]]` block. Two
procedures exist; keep them apart.

### Planned rotation: overlapping pins

The peer that rotates (say *irc2*) mints its new certificate **in
advance** and tells the other operator its fingerprint. On *irc1*, add the
successor pin next to the current one, with an explicit end of the
transition:

```toml
[[links]]
name = "irc2.example.org"
fingerprint = "<irc2's current cert sha256>"
next_fingerprint = "<irc2's new cert sha256>"
rotation_ends = 2026-12-31T00:00:00Z   # UTC; a quoted string works too
password = "shared-link-secret"
```

and `REHASH`. The three phases:

| Phase | New handshakes accepted with |
| --- | --- |
| before (no `next_fingerprint`) | the current pin only |
| until `rotation_ends` | the current **or** the successor pin |
| from `rotation_ends` on | the successor pin only — the old one is refused, even though the file still names it |

Any other certificate is refused in every phase. *irc2* swaps to the new
certificate whenever it suits it inside the window (`REHASH` or
`reload-certs`; the next handshake presents it). Links that are already
up are not cut when the window ends — the pins govern *new* handshakes.
Afterwards, tidy up at leisure: `fingerprint = "<new>"`, drop
`next_fingerprint` and `rotation_ends`, `REHASH`. A handshake on the
successor pin is logged as `link.pin_rotation`; one on an expired pin is
refused with a log line naming the link.

Each `[[links]]` block is validated as a unit before anything is applied:
`next_fingerprint` without `rotation_ends` (or the reverse), a malformed
pin, a successor equal to the current pin, or a pin shared by two links
makes the whole `REHASH` fail, and the last valid configuration — every
pin in it — stays in force.

### Emergency revocation: a compromised key

Do **not** use a rotation window for a key you no longer trust — it keeps
the old pin valid until `rotation_ends`. Instead:

1. Replace the pin outright: set `fingerprint` to the peer's new
   certificate (or remove the `[[links]]` block until you have one), with
   no `next_fingerprint` **and no `rotation_ends`** (a deadline without a
   successor fails validation, and the old configuration would stay in
   force), and `REHASH`. From now on no new handshake with
   the compromised certificate succeeds.
2. **End the existing connection**, which a `REHASH` deliberately leaves
   up: `SQUIT <server> :key compromised` as an operator, or
   `ferrixd ctl squit <server> key compromised`. Check `ferrixd ctl links`
   that it is gone.
3. Rotate the shared `password` as well if the peer's host was
   compromised, not just its key.

## What happens at link-up

On a successful handshake, each side bursts its state to the other:

1. **Users** — every local (and known remote) user with nick, user, host,
   account, and away status.
2. **Channels** — memberships with op/voice prefixes, topics (with setter
   and timestamp), non-default modes, and the full ban/exception/invite
   lists.

From then on, deltas flow in both directions and are **forwarded loop-free**
along the link tree, so any tree of N servers converges — you can chain
`A — B — C` and users on A and C share channels through B.

### Loop prevention

Topologies are trees, and ferrixd **enforces** that. Servers propagate the
network topology to each other (each server introduction carries the SID,
name, and uplink), so every server knows every other server and how it is
reached. A handshake or introduction naming a server that is already in the
network — by SID or by name — would close a cycle and is refused:

```text
ERROR :Server irc3.example.org (C03) is already reachable via B02 — link would create a loop
```

If you configure redundant links (say `A — B`, `B — C`, *and* `C — A`), the
first two to come up win; the third is refused and keeps retrying every 30
seconds, so it acts as a warm standby: after a real split it is the first to
re-close the gap. The network never runs with an active cycle.

## Bridging to TS6 IRCds

A link can speak **TS6** — the S2S protocol of the charybdis family
(tested with solanum) — instead of the native protocol. Mark it in the
config; everything else (fingerprint pinning, password, connect/accept) is
identical:

```toml
[[links]]
name = "irc.solanum.example"
connect = "irc.solanum.example:7001"
fingerprint = "<solanum cert sha256, lowercase hex>"
password = "shared-link-secret"
protocol = "ts6"
```

On the solanum side this is a regular `connect {}` block:

```text
connect "irc.ferrixd.example" {
    host = "192.0.2.10";
    port = 7001;
    send_password = "shared-link-secret";
    accept_password = "shared-link-secret";
    fingerprint = "<ferrixd cert sha256, lowercase hex>";
    class = "server";
    flags = ssl, topicburst;
};
```

with `certfp_method = sha256` in its `general {}` block (the fingerprint
is then the same one ferrixd prints). Set `burst_away = yes` there too:
without it solanum does not say who was already away when the link came up. ferrixd performs the TS6 handshake
(`PASS … TS 6`, `CAPAB`, `SERVER`, `SVINFO`), then translates at the edge:

- users cross as `EUID` (nick, host, account, realname), channels as
  `SJOIN` with `@`/`+` prefixes plus `TMODE`/`BMASK`/`TB` for modes, lists and topics —
  the channel timestamp is carried and resolved in both directions;
- messages, away state, account logins and logouts, kicks, kills,
  operator broadcasts (`WALLOPS`/`OPERWALL`/`GLOBOPS`), host changes
  (`CHGHOST`), invitations, nick-collision `SAVE`s, and netsplits translate
  in both directions;
- ferrixd UIDs are not TS6-shaped, so the bridge maintains a per-link
  **UID alias table** — TS6 peers see well-formed nine-character IDs under
  the correct SID, and replies to those aliases map back transparently.

The rest of your ferrix network needs no changes: state arriving from the
TS6 side is re-announced to other links in the native protocol, multi-hop
routing and loop prevention included.

### Services on the TS6 side {#services-on-the-ts6-side}

<Maturity level="beta" since="1.18" />

Services such as Atheme can log your users in to their accounts, as they do on
their own network. You have to name them on the link:

```toml
[[links]]
name = "irc.solanum.example"
# … as above
protocol = "ts6"
services = ["services.example.org"]   # the server name of Atheme
```

Then somebody on your server writes `/msg NickServ IDENTIFY alice …` and is
logged in, with everything an ordinary login brings: numerics 900 and 901,
`account-notify`, `account-tag`, `WHOIS`, `~a:` bans and `+R`.

**The accounts have other names on your side.** `alice` of the services is
`alice@services.example.org` here. So nobody can register `alice` with the
services to become your user `alice`. For the services, one of your accounts is
`+alice`. As they do not know it, Atheme has the TS6 servers show that user as
logged out; on your side the user stays logged in. Bans on accounts (`~a:`) are
translated the same way; `~a:*` is for everybody with an account. Others with
wildcards mean only the accounts of your network once they are on the TS6 side, and
only those of the services if they were set there (`$a:al*`). One set there for
yours (`$a:+al*`) is not taken over: ban the single accounts instead. In the same
way, one of yours for the services that begins with a wildcard (`~a:*@services.example.org`)
is not sent, as it would be for everybody there.

| Question | Answer |
| --- | --- |
| Who may log users in and out | only servers in `services`, and only over this link |
| Somebody logged in to an account of yours | keeps that login. What the services say about them is ignored |
| What a login of the services does not give | anything your network keeps for an account: channel registration, a profile, passkeys, upload tokens, push messages, keys for encryption, staying online with `always_on` |
| When the services are away | the users stay logged in until they log out or disconnect |
| Taking a server out of `services` | after a `REHASH` it can do no more to the users of this server. Who is logged in stays so. Other servers of your network decide for their own users: take it out there, too, or on the server with the TS6 link |
| Putting one in | `REHASH`, then link again (`SQUIT` and `CONNECT`) |

**If your network has several servers**, those without the bridge have to agree,
too. Put `services` in their link towards the bridge:

```toml
[[links]]
name = "hub.ferrixd.example"          # the server with the TS6 link
services = ["services.example.org"]
```

A server that does not have it, or is older than 1.18, ignores the logins for its
own users.

::: warning What you trust
Everybody who controls a server in `services` can log your guests in and out. The
servers between it and you, TS6 and ferrixd alike, pass its messages on, and could
forge them. Set it
only if you trust them all.
:::

::: warning Scope
TS6 has no equivalent for a few ferrix frames, which are therefore dropped
at the bridge: `TAGMSG` (client-only tags), `REDACT`
(draft/message-redaction), `RENAME` (draft/channel-rename), `SETNAME`, and
network bans (`GLINE`). Relayed messages also lose their origin `msgid` and
`server-time` across the bridge — the far side mints its own. Use the bridge
to connect a ferrix network to a TS6 network you also operate — one
authenticated bridge link, tree topology as always — not to join an
untrusted network. Your `sid` must be TS6-shaped
(`[0-9][A-Z0-9][A-Z0-9]`, e.g. `1AA`) for the bridge to start, and
`casemapping` should be `rfc1459`.

What crosses the bridge in each direction, which servers are supported and
the remaining limits are listed in
[Server Compatibility](/reference/server-compatibility#ts6-servers).
:::

## Life on a linked network

Everything just works, with attribution preserved:

- `PRIVMSG`/`NOTICE` to users and channels on any server (fan-out is
  deduplicated per server link).
- `WHO`/`WHOX` and `WHOIS` for remote users (`WHOIS` shows which server
  they're on).
- `JOIN`/`PART`/`KICK`/`TOPIC`/`MODE`/`AWAY`/account changes propagate.
- `KILL` by an oper reaches users on any server.
- `NAMES` shows remote members alongside local ones.

### Nick collisions

Nick uniqueness is enforced without synchronized clocks:

- A nick already held **anywhere** on the network is simply refused locally
  (`433`).
- A genuine simultaneous collision (two users grab the same nick during a
  split, then the servers link) is resolved **deterministically**: the
  smaller network UID wins, the loser is killed. Both sides compute the
  same answer independently — no timestamp negotiation, no desync.

Channels carry their creation timestamp; when a split heals, the **older**
channel wins and the younger side loses its modes, member status and ban
lists (as in TS6). A channel that existed before the split has the same age
on both sides, so what the halves changed meanwhile is **merged**: everyone
keeps their status, a mode set on either side is set, ban lists are joined,
the topic set last wins, and of two different keys or limits the greater
one stays. A mode or ban *removed* on one side during the split therefore
comes back when the other side still has it. The full rules are in the
[S2S protocol](/reference/s2s-protocol#channel-timestamps-netjoin-conflicts).
These timestamps, and `server-time` tags, come from each server's
wall clock, so run NTP on every server: skew never makes two servers
disagree about the result, but a server with a clock far in the past can
win channel conflicts it should lose. The protocol also defines a Lamport
logical clock field, which the current release does not use for ordering
(see [ADR 0005](/adr/0005-federation-model)).

### Netsplits

When a link drops — `SQUIT`, crash, network partition — each side:

1. determines every server that was reachable **only** through the dead
   link (the whole subtree, in multi-hop topologies);
2. removes those servers' users from all channels;
3. announces the departures locally with the classic quit reason
   `*.net *.split`.

When the link returns (auto-reconnect), a fresh burst restores the shared
state. `crates/ferrixd/tests/federation.rs` checks this on every change: it
runs three and four linked servers, cuts and restores links at random while
users join, part, change nicks, modes, bans and topics, and compares the
complete user and channel state of all servers afterwards. Channel history
is per-server, so `CHATHISTORY` can backfill what a
split hid from you if your server hosted the channel members that kept
talking.

## Security properties worth knowing

These are enforced per-frame, not assumed:

- **Origin authorization.** The first peer to announce a SID owns its
  route. Every subsequent state frame is validated against the link it
  arrived on — a peer cannot speak for servers it doesn't route, cannot
  spoof your own SID back at you, and forged frames are dropped and logged.
  The same checks apply on TS6 bridge links.
- **Cycle refusal.** A handshake or server introduction that names an
  already-known SID or server name is answered with `ERROR` and the link is
  dropped — the network cannot be tricked (or misconfigured) into a
  message-duplicating loop.
- **Constant-time password check**, pinned certificate, and a 16 KiB frame
  budget on link lines.
- **Bounded link mailbox** (4096 frames) — a stalled peer cannot balloon
  local memory.

## Operational checklist

- [ ] Unique `sid` per server; stable — changing it is a rejoin.
- [ ] `casemapping` (and `cloak_key`, if used) identical network-wide.
- [ ] Fingerprints re-pinned whenever a peer rotates its TLS certificate
      (planned: [overlapping pins](#planned-rotation-overlapping-pins);
      compromise: [revoke and `SQUIT`](#emergency-revocation-a-compromised-key)).
- [ ] `link_bind` firewalled to peer addresses — it speaks only the link
      protocol, but there's no reason to expose it.
- [ ] Distinct `password` per link pair.
- [ ] Watch `ferrixd_remote_users` on both sides after linking — a successful
      burst shows the remote population immediately.
