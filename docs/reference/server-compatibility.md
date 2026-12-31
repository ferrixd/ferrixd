# Server Compatibility

Which servers can form one network with ferrixd, how that is tested, and
what does not work between them. For setting up links see
[Federation](/guide/federation).

## How it is tested

[`ci/federation/interop.py`](https://github.com/ferrixd/ferrixd/blob/main/ci/federation/interop.py)
starts chains of three real servers. For each partner P there are two:
*this build – P – this build* and *P – this build – P*, so both dial, accept
and relay for others. On every chain it checks:

| Check | What has to hold |
| --- | --- |
| link | both links come up, and every server knows the other two |
| burst | users, accounts, operators, away messages, channels, status, modes, keys, limits, topics and ban, exception and invite lists that existed before the link are the same everywhere |
| live | joins, parts, kicks, modes, topics, nick changes, away changes and invitations from every server arrive on all of them |
| messages | channel messages, notices, direct messages and `@#channel` messages arrive between all servers, from the right sender |
| partition | a link is cut, both sides change the same channel, the link returns, and all servers agree again |
| features | reactions, redactions and realname changes are seen exactly by those who can see them, and so are channel renames (in *this build – P – this build*); with solanum, mutes and `+C` set on either side hold on the other; every line of a multi-line message arrives, as one message or several; the network still agrees afterwards |

What a server believes is read over IRC (`NAMES`, `MODE`, `TOPIC`,
`WHOIS`), as a user would see it.

## ferrixd releases

**Every 1.x release links with every other 1.x release.** The S2S protocol
is covered by the [stability promise](/internals/roadmap#stability-promise-1-x),
and frames a server does not know are ignored. Supported combinations are
those of two [supported releases](/internals/release-policy#supported-versions);
older ones work but get no fixes.

Result for 1.18 linked with the last release of each earlier line:

| Linked with | link | burst | live | messages | partition | features |
| --- | --- | --- | --- | --- | --- | --- |
| 1.17.1 | ✅ | ✅ | ✅ | ✅ | ✅ | ✅ |
| 1.16.1 | ✅ | ✅ | ✅ | ✅ | ✅ | ✅ |
| 1.15.0 | ✅ | ✅ | ✅ | ✅ | ✅ | ✅ |
| 1.14.0 | ✅ | ✅ | ✅ | ✅ | ✅ | ✅ |
| 1.13.0 | ✅ | ✅ | ✅ | ✅ | ✅ | ✅ |
| 1.12.0 | ✅ | ✅ | ✅ | ✅ | ✅ | ✅ |
| 1.11.0 | ✅ | ✅ | ✅ | ✅ | ✅ | ✅ |
| 1.10.0 | ✅ | ✅ | ✅ | ✅ | ✅ | ✅ |
| 1.9.1 | ✅ | ✅ | ✅ | ✅ | ✅ | ✅ |
| 1.8.2 | ✅ | ✅ | ✅ | ✅ | ✅ | ✅ |
| 1.7.1 | ✅ | ✅ | ✅ | ✅ | ✅ | ✅ |
| 1.6.0 | ✅ | ✅ | ✅ | ✅ | ✅ | ✅ |
| 1.5.0 | ✅ | ✅ | ✅ | ✅ | ✅ | ✅ |
| 1.4.1 | ✅ | ✅ | ✅ | ✅ | ✅ | ✅ |
| 1.3.1 | ✅ | ✅ | ✅ | ✅ | ✅ | ✅ |
| 1.2.0 | ✅ | ✅ | ✅ | ✅ | ✅ | ✅ |
| 1.1.0 | ✅ | ✅ | ✅ | ✅ | ✅ | ✅ |
| 1.0.0 | ✅ | ✅ | ✅ | ✅ | ✅ | ✅ |

CI repeats this on every push with 1.0.0, 1.9.1, 1.10.0, 1.11.0, 1.12.0, 1.13.0,
1.14.0, 1.15.0, 1.16.1 and 1.17.1, and
weekly with all of them. Only pairs that include the current build are
tested, not two older releases with each other.

### Features that need a newer server

A feature works between two users if every server **on the path between
them** knows it. A server in between that does not know a frame drops it.

| Feature | Needs | Behind an older server |
| --- | --- | --- |
| Messages, reactions, redactions, channel renames, realname changes, bans | 1.0 | — |
| Account registrations, bot pseudo-clients, key directory, held nicks | 1.4 | accounts registered elsewhere are unknown there; plugin bots are not visible |
| Channel calls across servers | 1.5 | the call stays on its side |
| Multi-line messages as one message | 1.9.1 | every line arrives as a message of its own |
| Agreement after a netsplit in all cases | 1.12 | see below |
| Mutes (`+b ~m:`) and no CTCP (`+C`) | 1.15 | users of an older server are not held to them. It passes both on, but does not remember `+C`: a server that links to it later is not told |
| Speaking with an account only (`+M`) | 1.17 | users of an older server are not held to it. It passes the mode on, but does not remember it: a server that links to it later is not told |
| No color codes (`+c`) | 1.17 | users of an older server are not held to it. It passes the mode on, but does not remember it: a server that links to it later is not told |
| Private messages from people with an account only (`+R`) | 1.17 on the server of whoever sets it | its guests get a notice instead of `486`, and calls from them count as unavailable. |
| Bans, mutes and exceptions with an end (`~t:`) | 1.17 | users of an older server are not held to them. It passes them on and keeps them until a newer server lifts them at their end |
| Member limit over the whole network, invitations that lift it | 1.15 | an older server counts its own users only, and an invitation does not lift the limit for its users |
| The end of a G-Line | 1.16 | the ban stays until the server it was set on lifts it over the link |
| A password reset ends all sessions | 1.16 | the new password arrives; sessions there stay logged in |
| [Services](/guide/federation#services-on-the-ts6-side) behind a TS6 link log users in | 1.18 | its users cannot be logged in by them, nor can users behind it |
| An account belongs to the [central login](/guide/accounts#central-login) | 1.18 | it does not know that: if the account still has a password, that works there |

### Rolling updates

Update one server at a time: stop it, replace the binary, start it. Its
users reconnect, its links re-dial, and each link bursts the full state.
The order does not matter for compatibility. Updating **hubs first** gives
the leaves new features, and the 1.12 netsplit rules, sooner.

While releases before 1.12 are still linked:

- **A netsplit can leave them disagreeing.** Two directly linked servers
  older than 1.12 that set different topics or keys during a split still
  swap them. Next to a 1.12 server both take its result.
- **A removed `+n` or `+t` is not in their burst**, so a server that links
  later has the default back, and may pass it on. Remove the mode again once
  all servers run 1.12.
- **A user name changed by a login on a TS6 server** does not reach them;
  they show the old one until they relink.
- **The losing side of a channel conflict keeps its bans** on a server
  older than 1.12.
- **`CONNECT` does not exist in 1.0.** Such a server only re-dials by
  itself, about every 30 s.

None of this damages anything for good: a wrong setting is corrected by
setting it again, the rest ends when the last old server has been updated.

## TS6 servers

A link with [`protocol = "ts6"`](/guide/federation#bridging-to-ts6-ircds)
connects a ferrixd network to a TS6 one.

| Server | Status | Basis |
| --- | --- | --- |
| **solanum** (commit [`62bd42a`](https://github.com/solanum-ircd/solanum/tree/62bd42a18d9b72fecce0bc7140467cb9ee1ed0fe)) | supported, the reference implementation | the checks above against the real server, on every push |
| **charybdis 4.1** | expected to work, not tested | solanum's end-of-life predecessor; the bridge's frames were compared with its source |
| ratbox, ircd-hybrid and other TS6 descendants | not supported | their protocol has diverged; no `EUID` |

solanum publishes no releases, so a commit is pinned
([`ci/ts6/build-solanum.sh`](https://github.com/ferrixd/ferrixd/blob/main/ci/ts6/build-solanum.sh)).
Services are tested with **Atheme 7.2.12** behind that solanum
([`ci/ts6/build-atheme.sh`](https://github.com/ferrixd/ferrixd/blob/main/ci/ts6/build-atheme.sh)):
registering, logging in and logging out, by users one, two and three servers away.

### What crosses the bridge

| Feature | ferrixd → TS6 | TS6 → ferrixd | Notes |
| --- | --- | --- | --- |
| Users: nick, user, host, realname | ✅ | ✅ | user names are cut to 10 characters and hosts to 63; characters TS6 refuses are replaced |
| User modes | `+i`, `+o` | `+i`, `+o` | others mean something different on each side. Our `+R` holds for TS6 users, too: they get a notice. solanum treats an operator of another server as one without a privilege set |
| Accounts (login and logout) | ✅ | ✅ | with [`services`](/guide/federation#services-on-the-ts6-side) on the link, their names differ on the two sides |
| Services log users in and out | — | ✅ | since 1.18, for the servers in `services`: Atheme's NickServ, with a message to it. SASL is not passed on |
| Away, nick changes, host changes, quits, kills | ✅ | ✅ | solanum tells who is away at link-up only with `burst_away = yes` |
| Channels, `@`/`+` status, creation time | ✅ | ✅ | `#` channels only |
| Channel modes `+imnpst`, `+k`, `+l` | ✅ | ✅ | keys of up to 23 characters |
| No CTCP (`+C`) | ✅ | ✅ | solanum applies it only with its `extensions/chm_noctcp` module loaded |
| Mutes | ✅ | ✅ | `+b ~m:mask` here is `+q mask` there; `+e ~m:mask` does not cross, as solanum has no exception from quiets alone |
| Other channel modes | ❌ | ❌ | not enforced on the other side (our `+M` and `+c`, solanum's `+r`, `+z`, `+f`, `+j`, …) |
| Ban, exception and invite lists | ✅ | ✅ | the account ban `~a:name` is `$a:name` there, which solanum applies only with its `extensions/extb_account` module loaded; other extended bans do not cross. An entry with an end (`~t:`) is an ordinary one there, and we lift it at its end. If the servers are not linked at that time, it stays on the TS6 server and comes back from there without an end |
| Topics with setter and time | ✅ | ✅ | solanum cuts them to 390 bytes |
| `PRIVMSG`, `NOTICE`, `@#channel` | ✅ | ✅ | the far side gives them its own `msgid` and time |
| Invitations, kicks, parts | ✅ | ✅ | |
| `KNOCK` | ❌ for solanum | ❌ | sent only to a TS6 server that announces the `KNOCK` capability, which solanum does not |
| `WALLOPS`, `OPERWALL` | ✅ | ✅ | an `OPERWALL` reaches our `+w` users |
| Netsplits, reconnects, servers behind the peer | ✅ | ✅ | |
| Multi-line messages | as single lines | — | |
| Reactions and other `TAGMSG`, `REDACT`, `RENAME`, `SETNAME` | ❌ | — | |
| Network bans (`GLINE`, `KLINE`) | ❌ | ❌ | ban on both sides |

### Limits of the bridge

- **Nick collisions may cost both users their connection.** ferrixd decides
  collisions by UID, TS6 by nick timestamps; ferrixd has none to send.
- **A renamed channel splits.** `RENAME` does not cross: members on the TS6
  side stay in the old channel.
- **Services on the TS6 side** log users of the ferrixd side in only if the
  link [names them](/guide/federation#services-on-the-ts6-side). They cannot
  change nicks, set host names or register channels on the ferrixd side.
- **`casemapping` must be `rfc1459`** on the ferrixd network, as TS6 servers
  use it. With another one, two nicks or channels can be the same on one
  side only.
- **Run NTP.** solanum refuses a link when the clocks differ by more than
  its `ts_max_delta`.
- **One bridge per TS6 network**, as links form a tree.
