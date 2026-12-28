---
keywords: [channel modes, user modes, ISUPPORT, 005]
---

# Modes & ISUPPORT

## Channel modes

Advertised as `CHANMODES=beI,k,l,CMWacimnpqst` (list, param-when-set-and-unset,
param-when-set, flags). Up to **6** mode changes per `MODE` command
(`MODES=6`).

### Member modes (`PREFIX=(ov)@+`)

| Mode | Prefix | Meaning |
| --- | --- | --- |
| `o` | `@` | channel operator — topic under `+t`, modes, `KICK`, `INVITE` under `+i`, channel `METADATA` |
| `v` | `+` | voice — may speak under `+m` and `+M` |

### Flag modes

| Mode | Default | Meaning |
| --- | --- | --- |
| `i` | off | invite-only; join requires `INVITE` or matching `+I` |
| `a` | off | anonymous (RFC 2811) — **`&` channels only**; other members see every message, typing notice, reaction, redaction, join, part, kick, topic and mode change as from `anonymous!anonymous@anonymous.` (nicks in `+o`/`+v` are masked too, and no invite-notify is sent), and `NAMES`/`WHO` show only yourself. The nick `anonymous` is reserved |
| `C` | off | no CTCP: a `PRIVMSG` to the channel that starts with `\x01` is refused with `404`, except `ACTION` (`/me`); a CTCP `NOTICE` is dropped silently, as nothing answers a `NOTICE`. Applies to everyone, to `@#channel` messages, and to a multi-line message if any of its lines is a CTCP |
| `c` | off | no colors: a `PRIVMSG` or `NOTICE` with a color code (`\x03` or `\x04`) is refused with `404`, whole multi-line messages and `@#channel` messages included. Applies to everyone; bold, italic and other formatting is allowed. The server cannot see colors inside an [encrypted message](/guide/encryption#end-to-end-encryption-of-messages) <Maturity since="1.17" /> |
| `E` | off | only end-to-end encrypted messages: anything else is refused with `404`. Set it only where [`[e2ee]`](/reference/config#e2ee-optional) is enabled: elsewhere clients cannot encrypt, so nobody can write. Since 1.17 |
| `M` | off | only `+o`/`+v` and people with an account may speak; everyone else can join and read, and gets `404`. Counts for `PRIVMSG`, `NOTICE` (dropped silently), `TAGMSG` and [channel calls](/guide/calls-e2ee), and from the login on <Maturity since="1.17" /> |
| `W` | off | no [link previews](/guide/link-previews) in this channel <Maturity since="1.17" /> |
| `m` | off | moderated; only `+o`/`+v` may speak |
| `n` | **on** | no external messages (must be a member to send) |
| `p` | off | private (RFC 2811) — listed in `LIST` but with its topic withheld from non-members; hidden from non-members' `WHOIS`/`NAMES`/`WHO`; `NAMES` symbol `*` |
| `q` | off | quiet (RFC 2811) — members are not told about each other's `JOIN`/`PART`/`QUIT`/`NICK`/`KICK`, and `NAMES`/`WHO` show only yourself. **IRC operators only** (the RFC reserves it for servers) |
| `s` | off | secret; hidden from `LIST` for non-members |
| `t` | **on** | topic changes restricted to channel operators |

New channels start `+nt`; modeless (`+`) channels are fixed at `+t`.

### Channel types (`CHANTYPES`)

Which prefixes a server accepts is `server.chantypes` (default `#&`):

| Prefix | Kind | Behaviour |
| --- | --- | --- |
| `#` | network | propagated to every linked server |
| `&` | server-local | never crosses an S2S link — not in bursts, not relayed, and a peer's frame naming one is dropped. Two servers may each have their own `&ops` |
| `+` | modeless | no channel operators (the creator is not opped) and no mode changes (`ERR_NOCHANMODES` 477); only the implicit `+t`, so the topic cannot be changed. Opt-in: add `+` to `chantypes` |

RFC 2811 *safe* channels (`!`, with `+r` reop and the `O` creator status)
are not implemented: they exist to survive netsplits that ferrixd's
TS-based netjoin already resolves.

### Parameter modes

| Mode | Parameter | Meaning |
| --- | --- | --- |
| `k` | key | join requires `JOIN #chan <key>` |
| `l` | limit | join refused (`471`) once the channel has that many members, those on linked servers included. An `INVITE` from a channel operator lifts it for one join; one from a member without `@` does not. A ban and the key still apply |

### List modes

Each list holds at most **100** entries (`MAXLIST=b:100,e:100,I:100`);
querying without a parameter returns the list (`367/368`, `348/349`,
`346/347`). An entry too many is refused with `478`.

| Mode | List | Effect |
| --- | --- | --- |
| `b` | bans | matching users cannot join, and members who match cannot speak unless voiced or opped. With `~m:`, they can join |
| `e` | ban exceptions | overrides `+b`; with `~m:`, only as far as speaking goes |
| `I` | invite exceptions | may join through `+i` without an `INVITE` |

**Mask forms** accepted in all three lists:

- `nick!user@host` glob (`*`, `?`) — bare hosts and addresses
  (anything with a `.`, `:` or `/`) normalize to `*!*@host`,
  bare nicks to `nick!*@*`; the host may be an address range such as
  `203.0.113.0/24`;
- `~a:<glob>` — **account extban**: matches the sender's logged-in account
  name instead of the hostmask. [Guide](/guide/channels#account-extbans-a);
- `~m:<mask>` — **mute**, in `+b` and `+e` only: `+b` silences who matches,
  but lets them join; `+e` exempts them from being silenced. `<mask>` is one
  of the forms above, `~m:~a:<glob>` included. [Guide](/guide/channels#mutes-m);
- `~t:<minutes>:<mask>` — an **end** <Maturity since="1.17" />: the server removes the
  entry after that time (at most 5,270,400 minutes, ten years). `<mask>` is one of the
  forms above. `~time:` works, too. The list shows when it ends, in UTC:
  `~t:2027-01-31T18:00:00Z:<mask>`. You can also set it like that. Anything else gives
  `696`. [Guide](/guide/channels#bans-that-end-t).

An entry can have [278 bytes](/reference/limits#names-content), with its end; a longer
one gives `696`, too.

## User modes

| Mode | Set by | Meaning |
| --- | --- | --- |
| `i` | user | invisible: hidden from `WHO` and `NAMES` of people who share no channel with the user, also on other servers |
| `s` | operator | receives [server notices](/guide/operators#server-notices); takes topics as a parameter |
| `w` | user | receives `WALLOPS` |
| `B` | user | bot (IRCv3 bot-mode): shown in `WHOIS` (`RPL_WHOISBOT`, 335) and `WHO` flags, and tags the bot's messages with a bare `@bot` — advertised as `BOT=B` |
| `R` | user | private messages, notices and calls only from people with an account; others get `486`. IRC operators, services and plugin bots still reach you, and calls that you make work as before. You can write to a guest, but they cannot answer <Maturity since="1.17" /> |
| `o` | server | IRC operator — granted only by `OPER`; a user may remove it (`-o`) but never set it |

## Names <Maturity since="1.17" /> {#names}

A client with the capability `draft/named-modes` can use names instead of letters. This
is an [open IRCv3 proposal](https://github.com/ircv3/ircv3-specifications/pull/484), so
it can still change.

| Channel mode | Name |
| --- | --- |
| `o` | `op` |
| `v` | `voice` |
| `b` | `ban` |
| `e` | `banex` |
| `I` | `invex` |
| `k` | `key` |
| `l` | `limit` |
| `C` | `noctcp` |
| `c` | `obsidianirc/nocolor` |
| `E` | `ferrix.chat/encrypted` |
| `M` | `obsidianirc/regonlyspeak` |
| `W` | `ferrix.chat/nolinkpreviews` |
| `a` | `ferrix.chat/anonymous` |
| `i` | `inviteonly` |
| `m` | `moderated` |
| `n` | `noextmsg` |
| `p` | `private` |
| `q` | `ferrix.chat/quiet` |
| `s` | `secret` |
| `t` | `topiclock` |

| User mode | Name |
| --- | --- |
| `i` | `invisible` |
| `o` | `oper` |
| `s` | `snomask` |
| `w` | `wallops` |
| `B` | `bot` |
| `R` | `obsidianirc/regonlymsg` |

The client gets both lists after `ISUPPORT`, with the letters (numerics `964` and `965`).

| Command | What it does |
| --- | --- |
| `PROP #chan` | show the modes that are set (`961`, `960`), without the key and the lists |
| `PROP #chan ban` | show a list (`963`, `962`) |
| `PROP #chan +moderated -key +ban=*!*@bad.example` | change modes, up to 6 (`MAXMODES`) |
| `PROP <your nick>`, `PROP <your nick> +invisible` | the same for your own modes |

`PROP` does the same as `MODE`: you need the same rights and get the same errors. An
unknown name gives `472`, or `501` for a user mode. Mode changes reach clients with the
capability as `PROP`, also from the [history](/reference/chathistory). All others, and
linked servers, get `MODE`. You may leave out `ferrix.chat/` when you type a name.

### Names of other servers

The Obby project has [names](https://github.com/obbyworld/extensions/blob/3881001943935b961d40026ee5304b1edf1e443b/named-modes.md)
for the modes of its server, such as `obsidianirc/nocolor`. ferrixd uses a name only for
a mode that does the same: `obsidianirc/regonlyspeak`, `obsidianirc/nocolor` and
`obsidianirc/regonlymsg`. `obsidianirc/noctcp` is `noctcp` here, the name from the
proposal. `+obsidianirc/timedban=60:<mask>` is a short way to write
`+ban=~t:60:<mask>`; it is shown and listed as `ban`. ferrixd does not have the others:

| Mode | In ferrixd |
| --- | --- |
| `isregistered` | no mode; the channel's registration is shown by `CHANNEL` |
| `history` | set for the whole server, in [`[persistence]`](/reference/config#persistence-optional) |
| `floodprot`, `floodprot-profile`, `censor`, `stripcolor` | not planned; a [plugin](/guide/plugins) can do this |
| `nonotice`, `noinvite`, `noknock`, `nokick`, `nonickchange`, `operonly`, `delayjoin`, `delayjoin-rejoinhide`, `link`, `issecure`, `secureonlymsg`, `privdeaf` | not planned; open an issue if you need one |

## ISUPPORT (005) tokens

What ferrixd advertises at registration, and what each token promises:

| Token | Value | Meaning |
| --- | --- | --- |
| `NETWORK` | from config | network name |
| `CASEMAPPING` | `ascii` \| `rfc1459` | how nicks/channels case-fold |
| `CHANTYPES` | `server.chantypes` (default `#&`) | accepted channel prefixes — see [Channel types](#channel-types-chantypes) |
| `CHANMODES` | `beI,k,l,CMWacimnpqst` | mode classes as above |
| `PREFIX` | `(ov)@+` | member modes and their prefixes |
| `MODES` | `6` | max mode changes per `MODE` |
| `MAXMODES` | `6` | the same for `PROP` ([names](#names)) |
| `EXCEPTS` | `e` | ban exceptions supported |
| `INVEX` | `I` | invite exceptions supported |
| `ACCOUNTEXTBAN` | `a` | which extban matches accounts (IRCv3 account-extban) |
| `EXTBAN` | `~,amt` | extended bans: `~a:<account>`, honoured in `+b`/`+e`/`+I`, the mute `~m:<mask>`, in `+b`/`+e`, and the end `~t:<minutes>:<mask>`, in all three |
| `MAXLIST` | `b:100,e:100,I:100` | list-mode caps |
| `NICKLEN` | `30` | max nick length |
| `CHANNELLEN` | `50` | max channel-name length |
| `TOPICLEN` | `390` | maximum topic length in bytes; a longer one is cut |
| `KICKLEN` | `300` | maximum kick-reason length in bytes; a longer one is cut |
| `AWAYLEN` | `200` | maximum away-reason length in bytes; a longer one is cut |
| `NAMELEN` | `150` | longest realname |
| `CHANLIMIT` | `<chantypes>:<max_channels>` | per-client channel cap (config) |
| `MAXCHANNELS` | `<max_channels>` | legacy spelling of the same |
| `TARGMAX` | `JOIN:,KICK:4,LIST:,NAMES:10,NOTICE:1,PART:,PRIVMSG:1,TAGMSG:1,WHOIS:` | targets per command; a command without a number takes as many as fit in the line. `KICK` and `NAMES` ignore further targets |
| `MONITOR` | `100` | MONITOR list capacity |
| `WATCH` | `100` | legacy `WATCH` presence-list capacity (accepted as a `MONITOR` alias) |
| `SILENCE` | `32` | server-side ignore-list capacity |
| `WHOX` | — | `WHO` field selection (354) supported |
| `CHATHISTORY` | `100` | max messages per CHATHISTORY request |
| `MSGREFTYPES` | `timestamp,msgid` | selector types CHATHISTORY accepts |
| `SAFELIST` | — | `LIST` won't get you flooded off |
| `ELIST` | `CMNTU` | `LIST` filters: creation age, masks, negated masks, topic age, user counts |
| `KNOCK` | — | `KNOCK` on invite-only channels supported |
| `STATUSMSG` | `@+` | `PRIVMSG @#chan` / `+#chan` reach only prefixed members |
| `UTF8ONLY` | — | the server expects UTF-8 |
| `BOT` | `B` | user mode letter that marks a bot (IRCv3 bot-mode) |
| `soju.im/FILEHOST` | URL | where to [upload files](/guide/uploads), with `[filehost]` |
| `ferrix.chat/E2EE` | `optional` \| `required` | whether messages may or must be [end-to-end encrypted](/guide/encryption#end-to-end-encryption-of-messages), with `[e2ee]` |
| `obby.world/FILEHOST` | URL | the same address, for [Obby](/guide/uploads#obby) |
| `ferrix.chat/FILEHOST-E2EE` | `required` \| `optional` | whether uploads must be end-to-end encrypted |
| `ferrix.chat/MULTILINE-COST` | `0.1` | what a line of a `draft/multiline` batch counts in the inbound flood limit (a command counts 1) |
| `VAPID` | public key | the key pushes are signed with, with `[webpush]` |
| `draft/ACCOUNTREQUIRED` | — | nobody can connect without [an account](/guide/accounts#only-with-an-account); only with `[account_registration] required` |
| `draft/ICON` | from config | network icon URL, when `server.icon` is set (IRCv3 `draft/network-icon`) |

::: info Advertised vs. enforced
The server holds to every length it advertises. A topic, kick reason or
away reason that is too long is cut, between two characters; a nick or
channel name that is too long is refused. In addition, a line may not have
more than 512 bytes without its tags.
User names are cut to 10 characters. No ISUPPORT token says so: `USERLEN`
is not sent.

A character that cannot stand in a token is escaped as `\xHH`, for example
the space in `NETWORK=Example\x20Net`.
:::
