# S2S Protocol

The ferrixd server-to-server link protocol — modern, minimal, and distinct
from TS6. (Links to TS6 IRCds are possible through the [TS6
bridge](/guide/federation#bridging-to-ts6-ircds), which translates between
this protocol and TS6 at the edge of the network.) Operational guide:
[Federation](/guide/federation).

## Transport

- **Mutual TLS.** The dialing side verifies the peer's certificate against
  the pinned SHA-256 fingerprint from `[[links]]` before speaking; each
  server presents its own `[tls]` certificate.
- **Line-oriented**, reusing the IRC message grammar (same parser, same
  escaping), with a dedicated frame budget of **16,384 bytes** per line.
- **Bounded mailbox** — each link's outbound queue holds 4096 frames; a
  peer that stops reading is disconnected rather than ballooning memory.
- **Keepalive** — since 1.16, a server that hears nothing from a peer for 60
  seconds sends `PING`, and closes the link if nothing comes for another 60.
  Any line counts as a sign of life, and every version answers `PING`.
- **Reconnect** — the dialing side retries every 30 seconds, forever. A host
  name is resolved for each attempt; resolving and connecting may take 10
  seconds together, then the TLS and the link handshake 10 seconds each.

## Handshake

Both sides send, immediately upon connect:

```text
PASS <shared-secret>
SERVER <name> <sid> :<description>
```

Each side validates: the `PASS` token (constant-time comparison), and that
`SERVER <name>` matches the peer name configured for this link. Any
mismatch aborts with `ERROR`. Finally, **loop prevention**: if the peer's
SID or name is already present in the network (our own identity, another
direct link, or a server reachable through one), the link would close a
cycle and is refused with `ERROR :Server … already exists`. After the
handshake, both sides **burst** (below), then exchange deltas.
`PING`/`PONG` keep the link verified.

## Ordering and conflict resolution

- **Per-origin order.** The network is a tree, so there is one path between
  two servers, and each hop is an ordered TLS stream: frames from one
  server arrive everywhere in the order it sent them. There is no global
  order across servers.
- **Lamport field (reserved).** `s2s::Lamport` implements a Lamport logical
  clock (incremented on send with `tick`, merged on receive with
  `observe`), and `UID` carries a `<lamport>` parameter. The current
  implementation sends `0` there and ignores the received value; no
  conflict rule depends on it. Receivers must accept any value.
- **Nick collisions** are resolved by network UID (the smaller UID wins),
  which both sides compute identically — no clock involved. Whoever finds
  the loser on their side sends its `KILL` on every link (since 1.17; before,
  only towards the loser's server), as another server may see no collision.
  What the loser did before its own server heard of it still counts and is
  passed on in the name of that server, except its joins.
- **Crossing changes** of a topic or mode are settled by one side of the link,
  [see below](#crossing-changes) (since 1.17).
- **Channel conflicts** use the channel creation timestamp carried by
  `SJOIN`/`SMODE` (Unix seconds, from the creating server's wall clock): the
  older channel wins a netjoin, as in TS6. Servers should run NTP.

See [ADR 0005](/adr/0005-federation-model) for the reasoning.

## Message kinds

Users are identified by network-unique **UIDs** (`<sid>` + local id);
channel-membership and mode arguments always use UIDs, never nicks.

### Session / topology

| Frame | Meaning |
| --- | --- |
| `PASS <token>` | handshake secret |
| `SERVER <name> <sid> :<desc>` | identity announcement (handshake only) |
| `SSERVER <name> <sid> <uplink> :<desc>` | introduce a server elsewhere in the network (`uplink` = its tree parent's SID); an introduction of an already-known SID or name is a detected cycle → `ERROR`, link drop |
| `PING <token>` / `PONG <token>` | liveness. The `PING` with the sender's SID ends its burst. Since 1.17 that one has the message tag `topic-ts`, which says that the sender goes by the age of a topic's channel. Older servers ignore the tag |
| `SQUIT <sid> :<reason>` | a server (subtree) is leaving the network; forwarded so every server splits the same subtree |
| `ERROR :<reason>` | fatal link error, connection closes |

### Users

| Frame | Meaning |
| --- | --- |
| `UID <sid> <uid> <lamport> <nick> <user> <host> <account> :<realname>` | introduce a user (`account` is `*` when logged out) |
| `NICK <uid> <newnick>` | nick change |
| `QUIT <uid> :<reason>` | user left |
| `SAWAY <uid> [:<reason>]` | away set/cleared |
| `SACCOUNT <uid> <account\|*>` | login/logout |
| `SSU <sid> <uid> <account\|*>` | the services server `sid` logs a user of another server in or out (since 1.18). It goes only towards the server of that user. That server acts on it if the name of the server `sid` is in the [`services`](/reference/config#links-optional-repeatable) of the link it came over and, for a login, the account ends in `@` and one of these names (`*` is a logout); then it sends `SACCOUNT` itself. Older servers ignore it |
| `SSETNAME <uid> :<realname>` | realname change (`setname`) |
| `SCHGHOST <uid> <host> [<user>]` | displayed-host change (`chghost`), with a new user name if one is given (since 1.12, from a TS6 `SIGNON`; older servers ignore it) |
| `KILL <uid> :<reason>` | forced disconnect (routed toward the user's server) |

### Channels

| Frame | Meaning |
| --- | --- |
| `SJOIN <channel> <uid> <flags> <ts>` | membership (`flags`: `o`, `v`, `ov`, or `-`); `ts` is the sender's channel-creation time |
| `SPART <channel> <uid> :<reason>` | leave |
| `SKICK <channel> <source> <target> :<reason>` | kick, attributed |
| `STOPIC <channel> <source> <setby> <setat> :<text>` | topic with provenance. Since 1.17 it has the message tag `ts` with the creation timestamp of the sender's channel, `@ts=<ts> STOPIC …`: the topic of a *younger* channel is ignored, [as its modes are](#emptied-channels). Older servers ignore the tag |
| `SMODE <channel> <source> <ts> <flags> [args…]` | mode change (o/v args are UIDs); modes from a *younger* view of the channel are ignored. List entries with an end carry it in the mask: `~t:2027-01-31T18:00:00Z:<mask>`. Of two ends for one mask the later one stays. With the source `*`, one more argument, `*`, says that [nobody has set](#emptied-channels) the `n` and `t` in it |
| `SUMODE <uid> <flags>` | user modes: `+o`, `+i`, `+B`, `+R` (private messages from accounts only), and `+S`, which no client can see or set: the user is the bot of a plugin of its server. Unknown letters are ignored. A server from before 1.17 passes `+S` on, but forgets it, so the bot's own server says it again, towards each server that an `SSERVER` announces. During a burst it may come before the `UID` it is about |
| `SKNOCK <source> <channel> :<mask>` | a knock on an invite-only channel, delivered to that channel's ops on every server |
| `SINVITE <source> <target> <channel>` | cross-server invitation, routed toward the target's server, which records the pending invite and notifies the target |
| `SRENAME <source> <old> <new> :<reason>` | channel rename (draft/channel-rename): every server moves the channel, its history and registration to the new name and resyncs local members |

### Messages

| Frame | Meaning |
| --- | --- |
| `SMSG <source> <target> <P\|N> <msgid\|*> <time_ms\|*> <tags\|*> :<text>` | direct message relay (`P`RIVMSG / `N`OTICE); carries the origin's msgid, send time and client-only tags so every server shows the same message identity (`*` = absent → the receiver mints; the 4- and 6-param legacy forms are still parsed) |
| `SCMSG <source> <channel> <P\|N> <msgid\|*> <time_ms\|*> <tags\|*> :<text>` | channel message relay; a STATUSMSG target keeps its `@`/`+` sigil |
| `SMULTI +<msgid> <source> <target> <P\|N> <time_ms> <tags\|*>` … `SMULTI -<msgid> <source> <target>` (1.9.1+) | wraps the `SMSG`/`SCMSG` lines of a `draft/multiline` batch. `<msgid>` is the batch's msgid, `<tags>` its client-only tags; each line inside carries the msgid `<msgid>` (the first) or `<msgid>/<n>` (`<n>` counting from 0, a trailing `c` for a `draft/multiline-concat` line). The lines are the batch's text cut at line feeds and, for a line too long for one frame, into pieces of at most `max(64, 510 − len(":<source> <COMMAND> <target> :"))` bytes (at least 64: a source and target that leave less get pieces past the frame limit, not a flood of tiny ones), cut between UTF-8 characters; they follow from the stored message, whatever pieces the client sent (unless a plugin rewrote a piece of a continued line to another length). A 1.9.1+ receiver collects the lines and delivers them as one `draft/multiline` batch under `<msgid>`, records one history message and relays the frames on; an unfinished batch is delivered after 30 s or when its link drops (one at a time, each waiting for room on the links it goes out on); a batch is from the user its `<source>` named at the start, and is delivered and passed on under the nick they have at its end (from 1.17; if they are gone by then and somebody else has the nick, it is dropped); and at most 256 are open at once: a receiver collecting 256 ignores the next `SMULTI +`, and that batch's lines then reach it as from an older server — each delivered, recorded and passed on as a message of its own (a valid batch, not dropped). A receiver drops a batch it collects past the limits a valid sender stays in (`MULTILINE_MAX_LINES` plus its bytes over 64-byte pieces, twice `MULTILINE_MAX_BYTES`); lines a plugin grew past them, at the origin or on a server on the way, are sent on without `SMULTI`, one by one under their line msgids. Older servers ignore `SMULTI` and show the lines one by one; a server's `SREDACT` of the batch is followed by one per line msgid (remembered for the last 4096 batches it sent or received, else derived from the stored message), which those servers match and 1.9.1 servers apply to lines they stored one by one, telling no client otherwise. Every server passes the lines on under the origin's line msgids, while a server's stored message may differ from the origin's (a plugin there or on the way rewrote or dropped a line): so the origin, when an `SREDACT` from elsewhere removes one of its channel batches, sends one per line msgid too, with source `*`, on every link |
| `STAGMSG <source> <target> :<tags>`, or `STAGMSG <source> <target> <tags> :<msgid> <time_ms>` (1.8+) | tags-only message (`TAGMSG`) — typing/react/reply reach members on other servers; the second form carries the origin's msgid and time, so a persistent one is kept under the same id on every server it reaches through 1.8+ servers only (an older server reads the tags and drops the rest, so a server behind it mints its own id). `<msgid>` is 1–64 ASCII graphic bytes without `;`, `<time_ms>` an unsigned 64-bit count of milliseconds; if either does not parse, the receiver mints its own id and time |
| `SREDACT <source> <target> <msgid> :<reason>` | message redaction (draft/message-redaction): flooded; every server deletes the message from its history and tells capable local clients (of an encrypted direct message, every user of the recipient's account). Since 1.17 the line of an encrypted direct message has the message tag `sealed` with the recipient's account, `@sealed=<account> SREDACT …`: a server that no longer has the message could not tell, and somebody else may have the nick by then. Older servers ignore the tag |

### Services

| Frame | Meaning |
| --- | --- |
| `SVC <sid> <name> <type> :<info>` | an RFC 2812 service with distribution `*` registered on server `sid`; accepted only from the link routing `sid`, refused (not forwarded) if the name is taken. Burst after users. Added in 1.4 — older peers ignore the verb |
| `SVCQUIT <name>` | the service left; a netsplit forgets every service behind the split |

### Accounts

| Frame | Meaning |
| --- | --- |
| `SACCT <account> <updated_ms> :<fields>` | a self-registered account was created or changed; `fields` is a `key=value;…` list (IRCv3 tag escaping) carrying the Argon2id hash, SCRAM credential, certificate fingerprints, e-mail, verification state and pending code *hash* — and, since 1.6, the account's passkeys (`pk`: public keys, sign counters and names, never a private key), its WebAuthn user handle (`uh`) and its profile (`pf`: the `draft/metadata-2` profile keys as JSON). Unknown fields are ignored, so a 1.5 peer keeps the rest of the record and simply does not learn passkeys or profiles. Since 1.16, `rs` is the time (epoch ms) of the last password reset, merged as the later of both sides: a receiver that did not know of it logs out the account's sessions, also after a split. Since 1.17, `id` is a random number that an account gets when it is registered, from 2<sup>62</sup> to 2<sup>63</sup> − 1 (any other value is ignored): two records with different ones are of two accounts that happen to have the same name. If one of them has none (an account made before 1.17, or a record from an older server), the time of the registration (`cr`) decides. A 1.6 sender adds the marker `x=1`; a record without it comes from an older peer, and the receiver keeps its own passkeys, user handle and profile for that account instead of clearing them. Since 1.18, `ex` is `1` for an account of the [central login](/guide/accounts#central-login) and `0` for others; a record of the same account without it leaves that as the receiver has it. A record is never stored over a newer one, also in the database. Last writer wins by `updated_ms`; of two different accounts with the same `updated_ms`, the one registered later, then the one with the higher `id`. Logins to the other one are logged out. Config-seeded accounts are never overwritten. Burst to every new peer. Added in 1.4 |
| `SACCTDEL <account> <updated_ms> [<cr> [<id>]]` | the account was dropped; ignored if the receiver holds a newer copy. Since 1.17 it says which account: when it was registered (`cr`) and its `id`, if it has one, compared as for `SACCT`. A receiver that holds another account of that name ignores it. Without them (older servers) the name and the time decide. Every server deletes its own channel registrations, read markers and DM history for it and logs out its local sessions |
| `SKEY <account> <device> <updated_ms> :<record\|*>` | an E2EE key-directory device was published, had a prekey consumed, or (`*`) was removed; `record` is the device's JSON bundle. Last writer wins by `updated_ms`; removals are kept as tombstones so an older record cannot revive a device. Devices and tombstones are burst to every new peer. Added in 1.4 |
| `SKMAIL <id> <time_ms> <account> :<account/device> …` | an encryption handshake from `account` for these devices; its content follows in `SKDATA`. If the devices do not fit one line, there are several `SKMAIL` with the same `id` before the first `SKDATA`. Every server passes it on once and keeps it for 30 days. Added in 1.17 |
| `SKDATA <id> <+\|.> :<piece>` | a piece of that handshake; `.` marks the last. Added in 1.17 |
| `SKACK <account/device> :<id> …` | the device has fetched these handshakes: they no longer wait for it, and every server deletes those that wait for no other device. Added in 1.17 |
| `SKEPT <msgid> <time_ms> <source> <account> <target> <flags> :<ciphertext>` | an encrypted direct message from `account` for the account `target`, to which nobody is logged in. Every server keeps it in its history, delivers it to whoever has logged in to `target` meanwhile, and passes it on once. `flags`: `n` a `NOTICE`, `b` from a bot, `-` neither. A server that is not linked at that moment does not get it later. Added in 1.17 |

Since 1.17, `SKEY` leaves out one-time prekeys of encrypting clients that are too large
for a link line; other servers hand out the signed prekey only. A server before 1.17
ignores `SKMAIL`, `SKDATA`, `SKACK` and `SKEPT` and does not pass them on: encrypted messages work only
between servers with a path of 1.17 or later between them.

### Calls {#calls}

Channel calls (`ferrix.chat/calls`) are replicated so members on every
server see and join them; each server is authoritative for its own
participants. Added in 1.5 — older peers ignore the verbs (their users do
not see calls of other servers).

| Frame | Meaning |
| --- | --- |
| `SCALL <id> <channel> :<json>` | a channel call exists (started, or burst): media, mode, `e2ee`, who started it and when, and capacity. Its ban decisions follow it in the burst as one `SCALLMOD` record each (source: the server's SID, target `*`), so the call's ban list never has to fit in one line. Participants travel separately as `SCALLP`, in a burst too. If two servers started calls in the same channel, every server keeps the older one (start time, then id) and ends the other with `replaced` |
| `SCALLEND <id> :<reason>` | a moderator ended the call (`ended`); calls ending because they emptied are ended by each server on its own |
| `SCALLP <id> <uid> + :<json>` | a participant of the sender's server joined or changed (flags, screen sharing, public key, join time). If the same identity joined on two servers, the later join wins |
| `SCALLP <id> <uid> - :<reason>` | that participant left (`left`, `kicked`, `banned`, `moved`, `lost`, …) |
| `SCALLMOD <id> <src-uid\|sid> <action> <target-uid\|*> <key> <at-ms> :<reason>` | a moderator asks the target's server to `MUTE`, `UNMUTE`, `KICK` or `BAN` its participant (`BAN`/`UNBAN` with target `*` update the call's ban list everywhere); the target's server checks the call and applies it. The participant acted on is chosen the same way on every server: a `BAN` acts on the seat holding `<key>` (the banned identity); `KICK`, `MUTE` and `UNMUTE` act only on the seat of `<target-uid>`, on the server that holds it. Actions are uppercase and matched exactly, e.g. `SCALLMOD g1aa 1AAAAAAAA BAN * a:erin 1700000000000 :spam`. `<at-ms>` is when the moderator decided: every server records a ban decision with that same time, so per identity the latest decision wins (a ban over an unban at the same time), whatever order the frames arrive in. A call's ban list holds at most 1.5 MiB of decisions (each server lets its own moderators record 6 KiB, so 256 servers' full lists fit). Past that the oldest decisions (by `<at-ms>`, then identity) drop out and are logged (`calls.ban_limit`), and a decision not newer than the newest one dropped is ignored, so a lifted ban's older copy cannot come back. A server's burst sends that floor first, as `SCALLMOD <id> <sid> FLOOR * <key> <at-ms> :` (from a server source only): the receiver raises its own floor to it and drops every decision not newer. Every server keeps the network's newest decisions, the same set whatever order the records arrive in and across splits; past the cap the oldest bans lapse on every server alike. Decision times above 2<sup>53</sup> ms are rejected. A server source (its SID) carries replicated ban decisions in a burst, and its server removes a local participant whom such a ban (still) covers |
| `SCALLINV <src-uid> <target-uid> <id>` | `CALL INVITE` of a member of another server, routed to the target's server, which rings the target |

1:1 call frames and mesh signalling are ordinary `STAGMSG`s. A link line
may be up to 16 KiB long (a client's whole tag budget fits), unlike client
lines — but only when every hop is a 1.5 server on a native link: a 1.4
server in between ignores the `SCALL*` verbs and keeps the old line limit,
and the TS6 bridge does not carry channel-call frames. On a netsplit each server removes the participants behind the split
(reason `split`).

### Nick holds

| Frame | Meaning |
| --- | --- |
| `SNICKHOLD <nick> <secs> <account\|*>` | RFC 2811 nick delay hint: a user left by ping timeout, hold the nick network-wide (each receiver caps `secs` at its own `nicks.delay_secs`, and ignores it when that is `0`). Netsplit holds need no frame — every server sees the split. Added in 1.4 |

### Network-wide operator actions

| Frame | Meaning |
| --- | --- |
| `SWALLOPS <source> :<text>` | operator broadcast, fanned out to `+w` users on every server |
| `SBAN <+\|-> <mask> <setby> :<reason>` | network ban (G-Line) add/remove, applied as a local K-Line everywhere. On a 1.8+ server, a removal with the reason `by-setter` ends only the G-Line `<setby>` set on the mask, and any other removal ends every G-Line on it (local K-Lines stay). A server before 1.8 removes every ban on the mask for any `SBAN -`, its local K-Lines included |
| `SBANEND <mask> <setby> <unix-seconds>` | when the G-Line that `<setby>` has just set on `<mask>` ends; follows its `SBAN +`. Every server ends it then by itself, and the server it was set on also sends `SBAN -` with the reason `by-setter`, for peers that ignore this frame. Added in 1.16 |

Like `KILL`, these are trusted network-wide (every link is mutually
authenticated); they are flooded to all links rather than routed.

## Burst

Immediately after the handshake, each side sends the other its view of the
network:

1. the **topology** — every other server it knows (`SSERVER`), parents
   before children, so each `uplink` and each user's SID below is already
   introduced;
2. every local user (`UID`, plus `SAWAY` and `SUMODE` where set);
3. every remote user it routes for **other** links (excluding the peer's
   own users, avoiding echo);
4. per channel: memberships with prefixes (`SJOIN`, carrying the channel's
   timestamp), the topic (`STOPIC` with source `*`), the modes (`SMODE` with
   source `*`; since 1.12 it also names the default modes that are switched
   off, such as `-n`, because the peer creates the channel with them on),
   the ban/exception/invite lists chunked six masks per `SMODE`, and
   any outstanding invitations (`SINVITE` with source `*`);
5. a closing `PING` as the **end-of-burst** marker, so the peer can tell
   when it has the complete picture.

## Channel timestamps (netjoin conflicts)

When both sides independently created the same channel, the **older channel
wins** (the TS6 rule). `SJOIN`/`SMODE` therefore carry the sender's
channel-creation timestamp:

- the peer's channel is **older** → we adopt its timestamp and wipe our
  modes, every member's status and (since 1.12) our ban, exception and
  invite lists and pending invitations (for the winner, our channel never
  existed); local members see the resulting `MODE` deltas;
- the peer's channel is **younger** → we keep ours; the joining members
  arrive with no status and the peer's burst modes are ignored;
- equal (or `0`, i.e. unknown — a legacy peer) → the views are merged.

The equal case is the normal one after a netsplit: both halves kept the
channel, and its timestamp, and may have changed it since. Both sides apply
the same rules to what the other bursts, so they arrive at the same state
whichever burst is processed first (since 1.12; before, each half took the
other's value, and the two swapped topics, keys and limits):

| State | Rule |
| --- | --- |
| Members and their status | both halves' |
| Mode flags | a flag set on either half is set |
| Key (`+k`) | the greater one, compared byte by byte |
| Limit (`+l`) | the larger one |
| Ban, exception and invite lists | both halves' entries, up to 100 per list |
| Topic | the one set last; for the same second, the greater text, then the greater setter |

Two limits to this. A list holds 100 entries: if the halves together have
more, each keeps its own and takes the other's only up to that number, so the
lists can differ until someone removes entries. And `+n`/`+t` count as set
only once somebody has set them or a burst has carried them: the `+nt` a
server has just given a new channel gives way to a peer's `-n`/`-t`.

The two halves may have had channels of different age. The modes and the status
of members of the younger one are void then, but not its topic: the one set last
stays. The servers behind the one that gives up its channel see no burst, so it
restates its topic to them.

When a server settles on a value that is not the one the peer sent,
it restates it (`STOPIC`/`SMODE` with source `*`) to that peer and to its
other links, so a peer from before 1.12, which takes whatever it is sent,
ends up with it too. Since 1.17 it also restates a topic it takes for a channel
that has other members: the peer may have dropped the channel since its burst.

A burst can also be about a channel that is gone by the time it arrives: all
its members on that side lost a nick collision, so that side drops it as soon
as it reads the other's burst. The receiver therefore ignores the topic, modes,
lists and invitations of a burst for a channel that has no member from that
link (since 1.17). TS6 servers are excepted, as they can keep an empty channel.

The other side may only learn of such a collision after it has merged the
burst: a user changes the nick on a third server while the two are linking. If a
`NICK` or `KILL` from the peer removes a user before the peer has confirmed
the burst (`PONG` for the `PING` at its end), the server therefore restates the
channels of that user that still have members (since 1.17).

A server that recreates a channel from a registration it holds (registered
channels are kept per server) restates the saved topic and modes the same
way right after the first `SJOIN`. If that `SJOIN` gives operator status to an
account that is neither the founder nor on the access list with `OP`, the
server takes it back with an `SMODE` in its own name (since 1.16). A burst is
taken as it is.

### Channels that become empty {#emptied-channels}

A server drops a channel when the last member leaves. Somebody on another
server may have joined it just before hearing of that. Since 1.17:

- A server remembers what a dropped channel was like for two minutes. If an
  `SJOIN` with the timestamp of that channel arrives after the burst, the
  channel was never empty: the server restores it and restates it on every
  link (`STOPIC`/`SMODE` with source `*`). A topic or mode change for that
  channel that arrived in between counts, too, but not the status of a member.
- A new channel of the same name gets a later timestamp than the dropped one,
  even within the same second. So it is the younger one if the old one lives on.
- A server that finds its own channel to be the younger one, outside a burst,
  by an `SJOIN` or an `SMODE`, gives it up. If it has dropped the older channel,
  it restores that as above. Otherwise it starts over with `+nt`, as the older
  channel did, and restates that to the peer, which may have dropped its own by
  then.
- A server that gets an `SJOIN` for a younger channel than its own, outside a
  burst, restates its own to the peer, for the same reason. It passes the
  `SJOIN` on with the timestamp of the older channel and without status.
- `+n` and `+t` that nobody has set are restated with one more argument than the
  modes take, a `*`: `SMODE #channel * <ts> +nt *`. Such an `n` or `t` changes
  nothing where the channel exists: somebody there may have cleared it. A server
  before 1.17 does not know the argument and sets them.
- The topic goes with its channel. A server that gives up a younger channel by an
  `SJOIN`, `SMODE` or `STOPIC` gives up its topic, and one that gets an `STOPIC`
  of a younger channel ignores it and restates its own topic to the peer.
- This rule for topics holds on a link once the peer has said `topic-ts` and has
  read the burst. A server before 1.17 does not go by it and keeps its topic. On
  a link to one, the topic set last stays, as after a netsplit, whatever an
  `STOPIC` from there says of its age. If a topic is given up because of another
  link, servers that do not go by the rule (TS6 servers, too) are told what the
  topic is now by an `STOPIC` in the name of the server.

## Crossing changes

If a setting is changed on both ends of a link before either has read the
other's change, each server applies the other's last, and the two have
swapped. Since 1.17, servers notice and settle this:

1. After an `STOPIC` or `SMODE`, a server sends `PING settings:<n>`. The change
   is on its way until the `PONG` with that number arrives. Only one such
   question is open per link at a time; it covers all changes before it. While
   the link's queue is more than half full, the question waits for the next
   change or `PONG`; until then, more changes count as crossed than were.
2. If a change of the same setting (the topic, a flag, the key, the limit, one
   list entry, one member's status) to another value arrives in the meantime,
   the two have crossed. The same goes for any change by a user of the peer
   that arrives before the peer has read the whole burst, that is, before the
   `PONG` for the `PING` at its end.
3. One server of the link then sends what it has now, as an `STOPIC` or `SMODE`
   in its own name. So the change from the other server stands. It is the
   server on whose side the **smallest SID of the whole network** is: the
   server with that SID, or the one that reaches it without this link. The
   other server does nothing.

What is settled thus only travels away from the server with the smallest SID.
With a rule for each link by itself, two servers linked through a third could
correct each other for ever.

An older server only has to answer `PING`, which all of them do. If the older
one is the one that would settle, crossing changes on that link are not
settled. TS6 links are not covered.

## Routing & security invariants

Enforced on every inbound frame:

- **Route ownership.** The first link to announce a SID owns the route to
  it. A server's own SID is never accepted from a peer.
- **Tree enforcement.** Registering a link claims its SID's route
  atomically; a handshake or `SSERVER` introduction whose SID or name is
  already owned elsewhere is refused (`ERROR`) — the network never runs
  with an active cycle.
- **Origin authorization.** Every user-scoped frame must arrive on the
  link that owns the originating SID's route — a peer cannot speak for
  users or servers it does not route. Violations are dropped and logged.
- **Loop-free forwarding.** Authorized frames are re-forwarded to every
  *other* link (spanning-tree flooding), so multi-hop topologies converge
  without duplicate delivery; channel fan-out is deduplicated per link.
- **UID collisions** resolve deterministically: the smaller network UID
  wins; the loser's server receives a `KILL` for its user.
- **Server-local channels stay local.** No frame naming a `&` channel
  (RFC 2811) is ever serialised for a link — membership, messages, modes,
  topics, kicks, invites, knocks, renames and redactions alike — and such a
  frame arriving from a peer is dropped and logged. Two servers may each
  host an unrelated `&ops`.

## Netsplit semantics

On link loss (transport EOF, `ERROR`, or `SQUIT`): every SID reachable
only through that link is removed transitively; all its users are quit
locally with reason `*.net *.split`; channel memberships are cleaned up
and empty channels disappear. A later reconnect triggers a fresh burst —
state re-converges from scratch rather than trusting a stale delta stream.
