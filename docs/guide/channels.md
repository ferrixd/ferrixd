# Channels

Channels in ferrixd behave the way IRC veterans expect — `#`-prefixed,
op/voice prefixes, the classic mode set — with two modern additions:
**account extbans** and **channel registration** with persistence. The RFC
2811 channel types are there too: server-local `&` channels (on by default)
and modeless `+` channels (opt-in via `server.chantypes`).

## Basics

```text
JOIN #forge
TOPIC #forge :welcome to the forge
NAMES #forge
PART #forge :goodbye
```

New channels are created on first join; the first member gets `+o` (not in a
[registered channel](#channel-registration) that was empty). Channels
default to `+nt` (no external messages, topic locked to ops). A client can
be in at most `max_channels` channels (default 50; opers exempt).

Names are case-folded with the network's `casemapping` (`ascii` or
`rfc1459`), max length 50.

## Channel modes

Set and query with `MODE`:

```text
MODE #forge +m           # moderated
MODE #forge +k hunter2   # key (password) required to join
MODE #forge +l 100       # member limit
MODE #forge +o alice     # give ops
MODE #forge -o+v alice   # …swap for voice
```

| Mode | Type | Meaning |
| --- | --- | --- |
| `o` | member | channel operator (`@` prefix) |
| `v` | member | voice — may speak under `+m` and `+M` (`+` prefix) |
| `i` | flag | invite-only — join requires `INVITE` or a `+I` match |
| `a` | flag | anonymous — `&` channels only; everyone appears as `anonymous` |
| `C` | flag | no CTCP, except `/me` |
| `M` | flag | only people with an account, `+o` or `+v` may speak |
| `c` | flag | no messages with color codes |
| `W` | flag | no [link previews](/guide/link-previews) |
| `m` | flag | moderated — only `+o`/`+v` may speak |
| `n` | flag | no external messages (default on) |
| `p` | flag | private — listed, but topic and members hidden from non-members |
| `q` | flag | quiet — no join/part/quit/nick notices between members (opers only) |
| `s` | flag | secret — hidden from `LIST` and `WHOIS` of non-members |
| `t` | flag | topic settable by ops only (default on) |
| `k` | param | join key |
| `l` | param | member limit, over all linked servers |
| `b` | list | ban list |
| `e` | list | ban exceptions |
| `I` | list | invite exceptions (bypass `+i`) |

Up to 6 mode changes are accepted per `MODE` command (`MODES=6`). The
machine-readable summary clients get is
`CHANMODES=beI,k,l,CMWacimnpqst` — see [Modes & ISUPPORT](/reference/modes).

### Against spam from guests

`MODE #forge +M` lets everybody join and read, but only people with an account
speak. Voice lifts it for a guest: `MODE #forge +v guest`. The web client tells
who is refused to log in. All servers of a network need 1.17 for it: users of
an [older one](/reference/server-compatibility#features-that-need-a-newer-server)
are not held to it.

## Private messages from people with an account only

`MODE <your nick> +R` refuses private messages, notices and calls from people without
an account, on linked servers too. They are told why. IRC operators, services and
plugin bots still reach you. In the web client, type `/mode <your nick> +R`. The mode
lasts until you disconnect.

## Local and modeless channels

```text
JOIN &ops        # exists only on this server; never linked
JOIN +lobby      # no ops, no modes (needs "+" in server.chantypes)
```

A `&` channel is a perfectly ordinary channel on the server you are
connected to, but it never crosses a server link: users on other servers
cannot see or join it, and two servers can each have an unrelated `&ops`.
That makes it the natural home for oper rooms and the anonymous (`+a`)
mode. A `+` channel has no operators at all — nobody is opped on creation
and every mode change is refused — so it suits open lobbies where nobody
should hold power.

## Bans, exceptions, invite lists

The three list modes share syntax and a 100-entries-per-list cap:

```text
MODE #forge +b *!*@*.spam.example     # ban a host mask
MODE #forge +e *!*@friend.example     # …but exempt this one
MODE #forge +I *!*@*.trusted.example  # may join through +i
MODE #forge +b                        # view the ban list (367/368)
```

Masks are `nick!user@host` globs. Bare words are normalized: a bare host
becomes `*!*@host`, a bare nick becomes `nick!*@*`. The host may be an address
range (`*!*@203.0.113.0/24`, `*!*@2001:db8::/32`). Channel lists compare with
the host everybody sees, so on a server with
[cloaking](/guide/operators#host-cloaking) an address or a range matches
nobody: ban the cloak or the account there.

A change that needs a parameter and has none (`MODE #forge +k`) answers `696`,
and an entry for a full list answers `478`.

### Account extbans: `~a:`

A mask starting with `~a:` matches the user's **logged-in account** instead
of their mask:

```text
MODE #forge +b ~a:mallory      # ban the account, not the hostname
MODE #forge +e ~a:alice        # exempt alice regardless of where she connects
MODE #forge +I ~a:staff*       # any account matching staff* joins through +i
```

Account extbans survive IP changes, cloaks, and nick changes — they follow
the identity. They work in all three lists (`+b`/`+e`/`+I`). The support is
advertised to clients as `EXTBAN=~,amt` in `RPL_ISUPPORT` (005).

### Mutes: `~m:`

`~m:` before any other mask silences who matches it, without keeping them
out:

```text
MODE #forge +b ~m:mallory      # may join and read, but not speak
MODE #forge +b ~m:~a:mallory   # the same, by account
MODE #forge +e ~m:~a:alice     # alice is never silenced by a ban or a mute
MODE #forge -b ~m:mallory      # lift it
```

A muted user gets `404` for messages, typing notices and reactions, and only
listens in a channel call. Voice (`+v`) lifts the mute, and so does a plain
`+e` exception. `+e ~m:` exempts from being silenced only: someone who is
banned still cannot join.

### Bans that end: `~t:`

`~t:<minutes>:` before a mask gives a ban, mute or exception an end:

```text
MODE #forge +b ~t:60:mallory         # banned for an hour
MODE #forge +b ~t:10:~m:~a:mallory   # silent for ten minutes, by account
MODE #forge -b mallory               # lift it before
```

The server removes the entry at its end and tells the channel with a `MODE`. This
works on linked servers, and after a restart in a
[registered channel](#channel-registration). The list shows the end as a time in UTC:
`~t:2027-01-31T18:00:00Z:mallory!*@*`.

A mask is in the list only once. Setting it again with another end, or with none,
replaces the entry. If servers were apart and have different ends for a mask, the later
one stays.

Whoever was kicked does not come back by themselves when the ban ends. The web client asks
for how long when you ban or mute somebody on their profile card. Its commands take a time,
too: `/ban mallory 2h`, `/mute mallory 30m`.

All servers of a network need 1.17 for this: users of an
[older one](/reference/server-compatibility#features-that-need-a-newer-server) are not
held to such an entry.

### Enforcement

- Bans are enforced on `JOIN` (banned users can't join unless a `+e`
  exception matches).
- A user matching `+I` may join an invite-only channel without an `INVITE`.
- `INVITE` from a channel op bypasses `+i` and the member limit (`+l`) for the
  invitee's next join, not a ban or the key. Without `+i` any member may
  invite, but that does not lift `+l`. With the `invite-notify` capability,
  other members see who invited whom.

## Moderation inside a channel

```text
KICK #forge mallory :Enough
MODE #forge +b ~a:mallory
TOPIC #forge :New topic
```

One `KICK` can name up to four users (`KICK #forge a,b,c,d :Enough`).
`KICK`, topic changes under `+t`, mode changes, and `INVITE` into a `+i`
channel all require channel-operator status. Everything propagates across
[federation links](/guide/federation) with the acting user attributed.

## Channel registration

A logged-in channel operator can register the channel to their account:

```text
REGISTER #forge
```

Registration records the caller's account as the channel **founder** and —
with `[persistence]` enabled — persists the channel's topic, modes, key, limit,
creation time and its `+b`, `+e` and `+I` lists to SQLite. From then on:

- the channel's topic, modes and lists are **restored after a server
  restart**, even if the channel was empty. They hold for the first to join an
  empty channel too: only the founder and accounts with `OP` access get past
  its bans, `+i`, `+k` and `+l`, and IRC operators past bans and `+i`;
- its **history is kept** while the channel is empty and across restarts.
  An unregistered channel's history ends with the channel: it leaves
  memory when the channel empties. Its rows on disk are queued for
  deletion when the name is created again and stay in SQLite until the
  writer commits that deletion (if the disk keeps failing, the writer may
  give up and leave them); the new channel never reads them. Even a
  registered channel's history can leave memory during a run when
  `history_max_targets` evicts it for other conversations: its rows stay
  on disk, but `CHATHISTORY` cannot reach them until a restart loads them
  again (joining does not). What a restart loads back is bounded by
  `[persistence] load_limit` and the history limits: a quiet channel's
  rows can stay in SQLite yet not be replayed when other conversations
  have filled the load since. Retention deletes every row whose id is
  at or below the newest id minus `[persistence] retain_messages`
  (default 100,000), at startup (before applying `load_limit`) and while
  running. Ids are not reused, so this is not "the newest 100,000 rows": with
  deleted rows in between, fewer remain (a row with id 1 goes once the
  newest id reaches 100,001), and a quiet registered channel's oldest rows
  can be removed for good, not only left out of the replay;
- the founder is **auto-opped** on join — identity-based, via their account.
  Joining the empty channel first makes nobody an operator: only the founder
  and accounts with `OP` access get `+o`. An IRC operator can help out with
  `SAMODE`.

Requirements: you must be logged in (any [SASL mechanism](/guide/accounts))
and hold `+o` in the channel. Failure cases arrive as `standard-replies`
(`FAIL REGISTER ACCOUNT_REQUIRED`, `FAIL REGISTER CHANOPRIVSNEEDED`, …).

### Sharing and handing over

<Maturity since="1.16" />

The founder does this without the help of an operator:

```text
CHANNEL #forge ACCESS ADD bob OP       # bob gets +o when joining
CHANNEL #forge ACCESS ADD carol VOICE  # carol gets +v
CHANNEL #forge ACCESS                  # who is on the list
CHANNEL #forge ACCESS DEL bob
CHANNEL #forge TRANSFER alice          # alice is the founder from now on
UNREGISTER #forge                      # end the registration
```

The list holds up to 100 accounts and decides at the next join; it does not
change the status somebody has now. After `UNREGISTER` (or
`CHANNEL #forge DROP`) the channel is an ordinary one: it lives as long as
somebody is in it. Registrations are kept by each server for itself, so do
this on the server where the channel was registered. That server also keeps
operator status to the founder and the access list when somebody joins the
empty channel on another server: it takes the `+o` that their server gave them
back at once. While the two servers are not linked it cannot, and the
operators the channel got meanwhile stay.

::: tip Registration + extbans = services, without services
Founder auto-op, account bans (`~a:`), and persisted modes cover most of
what ChanServ historically did — with no second daemon, no services split,
and no password-over-PRIVMSG folklore.
:::

## Listing and visibility

- `LIST` shows channels with their member counts and topics; `+s` channels
  are hidden unless you're a member. `SAFELIST` is advertised — the server
  won't flood you off for listing.
- `NAMES` shows prefixes; with `multi-prefix`, all of them
  (`@+nick`); with `userhost-in-names`, full `nick!user@host`.
- `WHO #forge` supports classic replies and `WHOX` (`WHO #forge %tcuihsnfar`)
  for field-selected queries, network-wide.

## History

Channels get server-side history automatically — `CHATHISTORY LATEST #forge
* 50` replays into a batch, membership required. Retention and persistence
are the operator's call: [Message History](/guide/history).
