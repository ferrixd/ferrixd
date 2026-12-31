# IRC Commands

Every client command ferrixd handles. Unknown commands receive
`421 ERR_UNKNOWNCOMMAND`; commands other than the registration set sent
before registration receive `451 ERR_NOTREGISTERED`.

Legend: **○** available pre-registration · **⚙** requires IRC operator ·
**@** requires channel operator (context-dependent).

## Which commands you can use

A client with the capabilities `batch` and `obsidianirc/cmdslist`
(<Maturity since="1.17" />) is told which of these commands its user can use now.
After the welcome it gets the whole list, later only what changed:

```irc
:irc.example.org BATCH +abc obsidianirc/cmdslist
@batch=abc :irc.example.org CMDSLIST +account +admin +away …
:irc.example.org BATCH -abc
```

- `+` adds a command, `-` takes it away. Names are in lower case.
- Commands of features that are off are missing: `CALL` without
  [`[calls]`](/reference/config#calls-optional), for example. So is what only
  works while connecting, such as `PASS`.
- Operator commands are listed for operators whose
  [class](/guide/operators#operator-classes) allows them.
- Changes come when an operator status, the configuration (`REHASH`) or a
  runtime setting changes the list.
- The list says nothing about channel rights: `KICK` is listed for everyone.

## Connection & registration

| Command | Who | Description |
| --- | --- | --- |
| `CAP LS 302` / `REQ` / `END` / `LIST` | ○ | capability negotiation; `REQ` is all-or-nothing — one unknown token NAKs the whole request |
| `AUTHENTICATE <mech\|payload\|*>` | ○ | SASL (`PLAIN`, `EXTERNAL`, `SCRAM-SHA-256`, `WEBAUTHN` with [passkeys](/guide/accounts#passkeys-webauthn), and `OAUTHBEARER` with a [central login](/guide/accounts#central-login)); 400-byte chunking; `*` aborts. A registered `sasl` client may re-run it to switch/add an account (SASL 3.2 reauth); a failed attempt keeps the current login |
| `PASS <password>` | ○ | connection password; required before registration completes when `[server].password` is configured (464 otherwise) |
| `WEBIRC <password> <gateway> <host> <ip> [opts]` | ○ | trusted gateway spoofs a client's host/IP; must be the connection's first command, from an allow-listed source, with a matching secret ([`[[webirc]]`](/reference/config#webirc-optional-repeatable)) |
| `NICK <nick>` | ○ | set/change nick (≤ 30 chars; refused if held anywhere on the network); 5 changes in 20 seconds, then `438` ([`nick_changes`](/reference/config#limits-optional)) |
| `USER <user> 0 * :<realname>` | ○ | complete registration; `<user>` is cut to 10 characters, spaces, `@`, `!`, `*` and other special characters are dropped |
| `PING <token>` / `PONG` | ○ | keepalive (client `PONG` answers the server's idle ping) |
| `QUIT [:<reason>]` | ○ | disconnect gracefully |
| `SERVICE <name> * <distribution> <type> * :<info>` | ○ | register as an RFC 2812 **service** instead of `NICK`/`USER`; needs a matching [`[[services]]`](/reference/config#services-optional-repeatable) entry and its password sent with `PASS` first (464 + disconnect otherwise). Replies 383/002/004. See [Services](#services) |
| `LISTING CHALLENGE <nonce>` | ○ | only with [`[reporting.listing]`](/guide/reporting#listing) enabled, otherwise unknown: a directory service verifies that this server owns its listed address; the answer is `LISTING PROOF <instance> <key> <signature>` |

## Messaging

| Command | Who | Description |
| --- | --- | --- |
| `PRIVMSG <target> :<text>` | | message a channel or user; single target per command (`TARGMAX=PRIVMSG:1`); recorded in history; may be vetoed by a [plugin](/guide/plugins) (`FAIL PRIVMSG MSG_BLOCKED`). `486`: the user takes [private messages only from people with an account](/reference/modes#user-modes) (`+R`) |
| `NOTICE <target> :<text>` | | as PRIVMSG, but never generates automatic replies (`486` is told here, too) |
| `TAGMSG <target>` | | client-tags-only message (reactions, typing indicators) — requires `message-tags`; whoever may not speak in a channel (`+m`, `+n`, bans, mutes) may not send these either (404); may be vetoed by a [plugin](/guide/plugins) (`FAIL TAGMSG MSG_BLOCKED`) |
| `BATCH +<ref> <type>` … `BATCH -<ref>` | | client-initiated batches; `draft/multiline` batches are accepted (≤ 100 lines) |
| `AWAY [:<reason>]` | ○ | set/clear away state (`away-notify` broadcasts to common channels; propagated over S2S); with `draft/pre-away`, accepted before registration completes |
| `SETNAME :<realname>` | | change realname live (`setname` cap; propagated over S2S); at most `NAMELEN` (150) characters, else `FAIL SETNAME INVALID_REALNAME`; 5 changes per minute, then `FAIL SETNAME CANNOT_CHANGE_REALNAME`. `USER` cuts a longer realname to `NAMELEN` |

STATUSMSG: `PRIVMSG`/`NOTICE`/`TAGMSG` to `@#chan` or `+#chan` deliver only to
members holding at least that prefix (advertised as `STATUSMSG=@+`).
Status-targeted messages are not recorded in the shared channel history.

## Channels

| Command | Who | Description |
| --- | --- | --- |
| `JOIN <#chan>[,<#chan>…] [key…]` | | join; enforces `+k`/`+b`/`+i`/`+l` and `max_channels`; plugin `on_join` may veto (`FAIL JOIN JOIN_BLOCKED`) |
| `PART <#chan>[,…] [:<reason>]` | | leave |
| `TOPIC <#chan> [:<text>]` | @ | get, or set (op-only while `+t` — the default) |
| `MODE <#chan> [modes…]` | @ | query or change channel modes — full table in [Modes & ISUPPORT](/reference/modes); ≤ 6 changes per command |
| `PROP <#chan> [<list> \| <+\|-><name>[=<value>]…]` | @ | the same with [names](/reference/modes#names), e.g. `PROP #chan +moderated` |
| `KICK <#chan> <nick>[,<nick>…] [:<reason>]` | @ | remove up to 4 members (`TARGMAX=KICK:4`); also `<#chan>,<#chan> <nick>,<nick>` in pairs |
| `INVITE [<nick> <#chan>]` | @ | invite (op-only when `+i`); lifts `+i` for the next join, and the member limit `+l` if an op invites; `invite-notify` informs other ops; works cross-server; with no arguments lists your pending invitations (336/337) |
| `KNOCK <#chan>` | | ask the ops of an invite-only channel for an invitation (710 to ops, 711 to you) |
| `NAMES <#chan>[,<#chan>…]` | | member list of up to 10 channels, ended by one `366` that repeats the list, with prefixes (`multi-prefix`, `userhost-in-names` honored); `@` symbol marks a secret channel |
| `LIST [filters]` | | channel directory; `+s` channels hidden from non-members; `SAFELIST`; ELIST filters: `>n`/`<n` member counts, `C<n`/`C>n` creation age, `T<n`/`T>n` topic age (minutes), name masks and `!mask`; several names or filters are separated by commas. A long list is sent as fast as you read it |
| `REGISTER <#chan>` | @ | register the channel to your account (founder, persisted topic/modes, auto-op) — [details](/guide/channels#channel-registration) |
| `CHANNEL <#chan> ACCESS [LIST]` / `ACCESS ADD <account> <OP\|VOICE>` / `ACCESS DEL <account>` | | who gets `+o` or `+v` when joining your registered channel (founder; operators with `accounts`) — [details](/guide/channels#sharing-and-handing-over) |
| `CHANNEL <#chan> BOT [LIST]` / `BOT ASK <nick> [:<why>]` / `BOT ADD <nick>` / `BOT DEL <nick>` / `BOT DENY <nick> [:<reason>]` | | the bots of the channel: members list them and ask, channel operators decide — [details](/guide/channel-bots) |
| `CHANNEL <#chan> TRANSFER <account>` | | make another account the founder |
| `CHANNEL <#chan> DROP`, `UNREGISTER <#chan>` | | end the registration |

## Queries

| Command | Who | Description |
| --- | --- | --- |
| `WHO <mask> [%fields]` | | classic (352) or WHOX (354) with field selection; mask-based and network-wide |
| `WHOIS <nick>` | | user details incl. account (330), idle (317), operator (313), secure connection (671, naming the TLS key exchange group, e.g. `post-quantum key exchange X25519MLKEM768`), profile fields — display name, pronouns, status, homepage, location, time zone — (320), actual host for privileged viewers (338); works cross-server |
| `WHOWAS <nick> [count]` | | recently-departed identities (314/369); fed by disconnects and nick changes |
| `USERHOST <nick>…` | | up to 5 nicks, short form |
| `ISON <nick>…` | | presence poll |
| `MONITOR +/-/C/L/S <nicks>` | | server-side presence notifications (730/731); ≤ 100 entries; presence is **network-wide** (a nick on a linked server counts as online); with `extended-monitor`, watchers also receive AWAY/ACCOUNT/SETNAME/CHGHOST for monitored nicks |
| `WATCH [+nick\|-nick\|C\|L\|S]…` | | the legacy spelling of MONITOR (600–607); shares the same watch list and its limit of 100 entries (`512` when full) |
| `SILENCE [+mask\|-mask]` | | personal server-side ignore list (≤ 32 masks, `SILENCE=32`): private messages, tag messages and invitations from a matching mask are dropped, local or remote, and stay out of your history and search |
| `MAP` | | the network as a tree of servers (015/017) |
| `LUSERS` | | population statistics incl. operators (252) and unknown connections (253) |
| `MOTD` | | message of the day |
| `VERSION` / `TIME` / `ADMIN` / `INFO` | | server metadata; `ADMIN` answers what `[server] admin_*` says |
| `ISUPPORT` | | the `RPL_ISUPPORT` (005) list again; with `draft/extended-isupport` also before registration, and in a `draft/isupport` batch when `batch` is negotiated too |
| `LINKS` | | the servers of the network with uplinks and hop counts (364/365) |
| `STATS u\|o\|k\|g\|d` | | uptime is public; operators (`o`), K-, G- and D-lines need the `inspect` privilege |
| `HELP [topic]`, `HELPOP [topic]` | | command index, or usage for one command (704/705/706) |
| `TRACE [<server\|nick>]` | | this server's connections and links (200–209, 262). IRC operators see every connection (205 users, 203 unregistered); others see only operators (204), services (207) and links (206). A remote target answers with the next hop (200 `RPL_TRACELINK`); unknown → 402 |
| `SERVLIST [<mask> [<type>]]` | | the services visible from here (234/235) |
| `SQUERY <service> :<text>` | | message a service (408 if there is none) |

## History & metadata

| Command | Who | Description |
| --- | --- | --- |
| `SEARCH <attrs>` | | full-text search over your channels and conversations (`soju.im/search`; needs `[persistence]`) — attributes `in`, `from`, `after`, `before`, `text`, `limit`; results in a `soju.im/search` batch — [guide](/guide/history#searching-history) |
| `CALL ICE` | | STUN/TURN servers (with short-lived TURN credentials) for calls (`ferrix.chat/calls`) — [guide](/guide/calls-e2ee#ice-servers-call-ice) |
| `CALL INFO\|PRIVACY …` | | what the server supports for calls; who may ring you — [guide](/guide/calls-e2ee#who-may-call-you-call-privacy) |
| `CALL START\|JOIN\|LEAVE\|STATE\|LIST\|WHO\|INVITE …` | | channel calls — [guide](/guide/calls-e2ee#channel-calls) |
| `CALL MUTE\|UNMUTE\|KICK\|BAN\|UNBAN\|END …` | | moderate a channel call (`moderate_level`) — [guide](/guide/calls-e2ee#channel-calls) |
| `WEBPUSH REGISTER <endpoint> <keys>` / `WEBPUSH UNREGISTER <endpoint>` | | register or remove a Web Push subscription for the logged-in account (`draft/webpush`, `soju.im/webpush`) — [guide](/guide/web-push#protocol) |
| `KEYS PUBLISH\|PREKEYS\|DEVICES\|FETCH\|REMOVE\|DATA\|TO\|SEND\|MAIL\|ACK …` | | the E2EE key directory and mailbox (`ferrix.chat/e2ee`) — [guide](/guide/calls-e2ee#end-to-end-encryption-key-directory) |
| `CHATHISTORY <sub> …` | | `LATEST` / `BEFORE` / `AFTER` / `AROUND` / `BETWEEN` / `TARGETS` — full grammar in the [CHATHISTORY reference](/reference/chathistory); with `draft/event-playback`, JOIN/PART/QUIT/NICK/KICK/TOPIC/MODE events are replayed too |
| `METADATA <target> GET\|LIST\|SET\|CLEAR\|SUB\|UNSUB\|SUBS\|SYNC …` | | key-value store on users and channels, with subscriptions (`draft/metadata-3`, `draft/metadata-2`) — [below](#metadata) |
| `MARKREAD <target> [timestamp=…]` | | get or set your read marker (`draft/read-marker`); markers only move forward and sync to every connection of the same account |
| `REDACT <target> <msgid> [:<reason>]` | | delete a sent message from history (`draft/message-redaction`); channel ops may redact anything, everyone else only their own (sent from the same account, or without one from the same `nick!user@host`); federated over S2S |
| `RENAME <#old> <#new> [:<reason>]` | | rename a channel in place (`draft/channel-rename`, op-only); members, modes, topic, history, registration and read markers follow; non-supporting members get a PART/JOIN resync; the channel type (its prefix) cannot change (`CANNOT_RENAME`) |

### WHOIS in batches

A client with [`obby.world/whois`](/reference/capabilities) and `batch` gets the
reply to `WHOIS`, up to and including `318`, in one batch per user:

```text
:irc.example.org BATCH +a obby.world/whois alice
@batch=a :irc.example.org 311 alice alice ~alice host.example * :Alice
@batch=a;obby.world/since=2026-12-26T10:00:00.000Z :irc.example.org BATCH +b obby.world/whois-session 1 2
@batch=b :irc.example.org 378 alice alice :is connecting from ~alice@192.0.2.10 192.0.2.10
@batch=b :irc.example.org 671 alice alice :is using a secure connection
@batch=b :irc.example.org 317 alice alice 12 1798279200 :seconds idle, signon time
@batch=a :irc.example.org BATCH -b
…
@batch=a :irc.example.org 318 alice alice :End of /WHOIS list
:irc.example.org BATCH -a
```

- Each connection of the user has a batch of its own: its number, how many there
  are, and since when it is connected. Inside are its address (`378`), its
  encryption (`671`), the fingerprint of its client certificate (`276`) and its
  idle time (`317`). `PING` and `PONG`, which clients send by themselves, do not
  count for it.
- Only the user and operators with the [`inspect` privilege](/guide/operators#operator-classes)
  see the connections. Everyone else gets one `671` and `317` for the user, and
  `320 … :is connected from 2 sessions` if there are several. To hide that number,
  set [`[multiclient] whois_sessions = false`](/reference/config#multiclient-optional).
- The connection that asks has the tag `ferrix.chat/this-connection`.
- The connections of a user on another server are not shown.

### Metadata

`<target>` is a channel, a nick, or `*` for yourself. You can change your own
keys and, as a channel operator, those of the channel.

| Command | Answer |
| --- | --- |
| `METADATA <target> GET <key>…` | one line per key, in order: `761` with the value, or `766` if it is not set |
| `METADATA <target> LIST` | a `761` per key |
| `METADATA <target> SET <key> [:<value>]` | the new state: `761`, or `766` once removed |
| `METADATA <target> CLEAR` | a `766` per removed key |
| `METADATA * SUB <key>…` / `UNSUB <key>…` | `770` / `771` |
| `METADATA * SUBS` | your subscriptions (`772`) |
| `METADATA <target> SYNC` | your subscribed keys of a user, or of a channel and the people in it; `*ALL` is everything you see |

`GET`, `LIST`, `CLEAR` and `SYNC` answer in a `metadata` batch, `SUBS` in a
`metadata-subs` batch. You **see** the channels you are in, the people there
and the users you `MONITOR`: when a key you subscribed to changes on one of
them, you get its `761` or `766` unasked. In quiet (`+q`) and anonymous (`+a`)
channels people see nothing of each other. To outsiders, a secret, private or
invite-only channel answers `INVALID_TARGET`.

With `draft/metadata-3` and `batch`, metadata also comes by itself: your own
keys in the registration burst; what `SYNC` would answer after you join a
channel, and with every `730` for a user you monitor. If that is too much for
your connection's queue, and after every `SUB` that adds a key, you get
`774 <target> <seconds>` instead: send `SYNC` for that target when it suits
you. A device that joins a user who is online already
([multiclient](/guide/accounts#several-devices-one-user-multiclient)) gets `774 *ALL` for the user's subscriptions,
and so does a client once a new link has brought users with a profile into its
channels. ferrixd accepts `METADATA *` before registration, too
(`before-connect`); others see those keys when the registration is complete.

The [limits](/reference/limits#metadata-draft-metadata-3) are 20 keys per
target, 32 bytes per key, 300 bytes per value and 20 subscriptions; the
[profile keys](/guide/accounts#profiles) have limits of their own.

**`draft/metadata-2`** stays for clients that do not know the new version. For
a client that negotiated both, `draft/metadata-3` applies. `CAP LIST` shows
both then, and the old one applies once the client gives up the new one. What
differs with the old one:

- Changes and `SYNC` rows are `METADATA <target> <key> * :<value>` messages,
  not numerics, and you hear of your own changes, too.
- Nothing is sent before registration, there is no `774` and no `*ALL`, and
  the automatic lines at `JOIN` and `730` are not in a batch.
- Errors are called `KEY_INVALID`, `VALUE_INVALID` and `SUBCOMMAND_INVALID`,
  and are `FAIL` where the new version warns (`WARN`) about one key of
  several. Removing a key that is not set fails with `KEY_NOT_SET`.
- `WHOIS` shows the profile as text (`320`) instead of `760`.

## Accounts

| Command | Who | Description |
| --- | --- | --- |
| `REGISTER <acct\|*> <email\|*> <password>` | ○ | self-register an account (`draft/account-registration`, also before registration completes); persisted when `[persistence]` is on, synced network-wide; with e-mail verification on, answers `REGISTER VERIFICATION_REQUIRED` — [details](/guide/accounts#self-registration-register) |
| `VERIFY <account> <code>` | ○ | complete a registration (and log in) or confirm an `ACCOUNT EMAIL` change — [details](/guide/accounts#e-mail-verification-verify) |
| `ACCOUNT INFO\|PASSWORD\|CERT\|EMAIL\|DROP …` | | manage your self-registered account; `ACCOUNT SET <account> …` for operators — [details](/guide/accounts#managing-your-account-account) |
| `ACCOUNT PASSKEY CHALLENGE\|DATA\|ADD\|LIST\|DEL\|RENAME …` | | enrol and manage passkeys (WebAuthn) — [details](/guide/accounts#passkeys-webauthn) |
| `ACCOUNT LOGINTOKEN [REVOKE <token\|*>]` | | a 30-day "stay logged in" token, used as the SASL `PLAIN` password — [details](/guide/accounts#staying-logged-in-account-logintoken) |
| `ACCOUNT RESET <account> [<code> <new password>]` | ○ | forgotten password: have a code sent to the account's address, then set a new password with it — [details](/guide/accounts#forgotten-password) |
| `ACCOUNT TOKEN` | | a 12-hour bearer token for the HTTP endpoints (uploads) for sessions logged in without a password — [details](/guide/accounts#upload-tokens-account-token) |
| `TOKEN GENERATE FILEHOST` | | a 15-minute bearer token for uploads only, for clients such as Obby — [details](/guide/uploads#obby) |
| `OPER <name> <password>` | | authenticate as an IRC operator; the block's optional `hosts` list gates by hostmask/IP (491), then the password is checked (464/381). An unknown name answers 464, too |

*(Both spellings of `REGISTER` — channel and account — are distinguished by
the first parameter: `#`-prefixed = channel registration.)*

## Operator commands

All require the oper flag; without it: `481 ERR_NOPRIVILEGES`. With an
[operator class](/guide/operators#operator-classes) that does not allow the
command: `723 ERR_NOPRIVS`. Guide: [Operators & Moderation](/guide/operators).

`<duration>` is a number of minutes or such as `1d12h`
([details](/guide/operators#how-long-and-how-wide)).

| Command | Description |
| --- | --- |
| `KILL <nick>[,<nick>] :<reason>` | forcibly disconnect users — local or on any linked server; server names are refused (483) |
| `KLINE [-force] [<duration>] <mask> :<reason>` / `UNKLINE <mask>` | host-mask ban at registration (+ kills current matches), this server only |
| `GLINE [-force] [<duration>] <mask> :<reason>` / `UNGLINE <mask>` | network-wide ban: applied like a K-Line on every linked server |
| `DLINE [-force] [<duration>] <address, range or glob> :<reason>` / `UNDLINE <ip-mask>` | IP ban at TCP accept — cheapest rejection, pre-TLS |
| `CHGHOST <nick> [<user>] <host>` | change a user's displayed user@host (`chghost` cap broadcast; propagated over S2S). The host takes letters, digits and `.-_:/`, at most 63 characters |
| `SAMODE <channel> <modes> [<args>]` | change a channel's modes without being its operator; the channel is told |
| `SAJOIN <channel>` | join an existing channel past bans, `+i`, `+k` and `+l`; the channel is told |
| `WALLOPS :<text>` | broadcast to all `+w` users, network-wide |
| `GLOBOPS :<text>` (`OPERWALL`) | the same broadcast, marked `[GLOBOPS]` |
| `REHASH` | hot-reload the reloadable configuration (accounts, operators and their classes, bans, MOTD, link definitions, most feature sections, plugin grants) and the TLS certificate/key — no restart, no dropped connections (382). Full list: [What `REHASH` reloads](/reference/config#what-rehash-reloads) |
| `CONNECT <name>` | bring up a configured S2S link at runtime (one attempt); `402 ERR_NOSUCHSERVER` if the name is not a configured `[[links]]` peer |
| `SQUIT <server> [:reason]` | disconnect a directly-linked peer (by name or SID); the peer and the subtree behind it split off; `402` if not directly linked |
| `DIE` | graceful shutdown of this server (announced via WALLOPS) |
| `RESTART` | graceful shutdown (persistence drained, as for `DIE`), then the server re-executes the same binary with the same arguments — on Unix via `exec`, so the PID and any supervisor tracking stay intact. Listeners are closed before the re-exec |

## Standard replies (`FAIL`)

With the `standard-replies` capability, errors outside the numeric system
arrive as `FAIL <command> <code> [context] :<description>`; without the
cap, the same content falls back to a server `NOTICE`. Commands whose
specification requires standard replies (`BATCH`, `CHATHISTORY`,
`MARKREAD`, `METADATA`, `REDACT`, `REGISTER`, `RENAME`, `SEARCH`,
`TOKEN`, `VERIFY`, `WEBPUSH`) always answer with `FAIL`, cap or not. So does any
command that is not valid UTF-8 (`INVALID_UTF8`). The other codes ferrixd emits:

| Command | Codes |
| --- | --- |
| `CHANNEL` | `NEED_MORE_PARAMS`, `NOT_REGISTERED`, `FOUNDER_REQUIRED`, `NO_SUCH_ACCOUNT`, `INVALID_LEVEL`, `ACCESS_FULL`, `NOT_LISTED`, `UNKNOWN_SUBCOMMAND`; for `BOT`: `NOT_ON_CHANNEL`, `OPERATOR_REQUIRED`, `BOT_NOT_OFFERED`, `BOT_NOT_THERE`, `BOT_ALREADY_THERE`, `BOT_ALREADY_REQUESTED`, `BOT_REQUEST_DENIED`, `BOT_NOT_REQUESTED`, `BOT_OFFLINE`, `BOT_NOT_ADDED`, `BOT_NOT_REMOVED` |
| `BATCH` | `INVALID_REFTAG`, `UNKNOWN_TYPE`, `TIMEOUT` (client-batch: the batch's lines are dropped); `MULTILINE_INVALID_TARGET`, `MULTILINE_INVALID`, `MULTILINE_MAX_LINES`, `MULTILINE_MAX_BYTES` |
| `CHATHISTORY` | `NEED_MORE_PARAMS`, `INVALID_TARGET`, `INVALID_PARAMS` |
| `SETNAME` | `INVALID_REALNAME`, `CANNOT_CHANGE_REALNAME` |
| `LISTING` | `INVALID_CHALLENGE` |
| `JOIN`, `PART`, `KICK`, `INVITE`, `MODE` | `JOIN_BLOCKED`, `PART_BLOCKED`, `KICK_BLOCKED`, `INVITE_BLOCKED`, `MODE_BLOCKED` (plugin veto) |
| `KNOCK` | `CANNOT_KNOCK` (no channel operator can be reached) |
| `PRIVMSG`/`NOTICE` | `MSG_BLOCKED` (plugin veto); `ENCRYPTION_REQUIRED` (direct messages with `[e2ee] policy = "required"`) |
| `TOPIC` | `TOPIC_BLOCKED` (plugin veto) |
| `METADATA` | `INVALID_PARAMS`, `INVALID_TARGET`, `INVALID_KEY`, `INVALID_VALUE`, `KEY_NO_PERMISSION`, `LIMIT_REACHED`, `TOO_MANY_SUBS`, `TEMPORARILY_UNAVAILABLE`; [other names](#metadata) for `draft/metadata-2` |
| `MARKREAD` | `NEED_MORE_PARAMS`, `INVALID_PARAMS` |
| `REDACT` | `NEED_MORE_PARAMS`, `INVALID_TARGET`, `UNKNOWN_MSGID`, `REDACT_FORBIDDEN` |
| `RENAME` | `NEED_MORE_PARAMS`, `CANNOT_RENAME`, `CHANNEL_NAME_IN_USE` |
| `*` | `ACCOUNT_REQUIRED` (the connection ends: `[account_registration] required`) |
| `REGISTER` | `NEED_MORE_PARAMS`, `COMPLETE_CONNECTION_REQUIRED`, `BAD_ACCOUNT_NAME`, `WEAK_PASSWORD`, `ACCOUNT_EXISTS`, `ALREADY_AUTHENTICATED`, `INVALID_EMAIL`, `TEMPORARILY_UNAVAILABLE`, `ACCOUNT_REQUIRED`, `INVALID_CHANNEL`, `CHANOPRIVSNEEDED`, `ALREADY_REGISTERED` |
| `VERIFY` | `NEED_MORE_PARAMS`, `INVALID_CODE`, `TEMPORARILY_UNAVAILABLE`; `DELIVERY_FAILED` <Maturity since="1.17" /> (not an answer: the code could not be sent, after `REGISTER` the account does not exist any more; without the cap a `NOTICE`) |
| `SEARCH` | `NEED_MORE_PARAMS`, `INVALID_PARAMS`, `INTERNAL_ERROR` |
| `TOKEN` | `UNKNOWN_COMMAND`, `UNKNOWN_SERVICE`, `ACCOUNT_REQUIRED`, `INTERNAL_ERROR` |
| `TAGMSG` | `MSG_BLOCKED` (plugin veto); `ENCRYPTION_REQUIRED`; `INVALID_CALL`, `CALL_NOT_ALLOWED`, `CALL_UNAVAILABLE`, `CALL_ENDED`, `NO_SUCH_CALL`, `CALL_LIMIT`, `ACCOUNT_REQUIRED`, `RATE_LIMITED` (call signalling) |
| `CALL` | `INVALID_PARAMS`, `ACCOUNT_REQUIRED`, `NOT_ON_CHANNEL`, `NO_SUCH_CALL`, `CALL_NOT_ALLOWED`, `NOT_PERMITTED`, `ALREADY_ACTIVE`, `CALL_FULL`, `BANNED_FROM_CALL`, `NOT_IN_CALL`, `ALREADY_IN_CALL`, `USER_NOT_ON_CHANNEL`, `CALL_UNAVAILABLE`, `MUTED`, `CALL_LIMIT`, `RATE_LIMITED`, `SFU_UNAVAILABLE`, `E2EE_REQUIRED`, `RELAY_UNAVAILABLE` (`ICE`, or a mesh `START`/`JOIN`, under `relay_only` without TURN) |
| `WEBPUSH` | `INVALID_PARAMS`, `ACCOUNT_REQUIRED`, `MAX_REGISTRATIONS`, `INTERNAL_ERROR` |
| `KEYS` | `INVALID_PARAMS`, `ACCOUNT_REQUIRED`, `INVALID_BUNDLE`, `INVALID_DATA`, `TOO_MANY_RECIPIENTS`, `NOTHING_TO_SEND`, `TOO_MANY_DEVICES`, `TOO_MANY_PREKEYS`, `NO_SUCH_DEVICE`, `RATE_LIMITED` |
| `ACCOUNT` | `NEED_MORE_PARAMS`, `INVALID_PARAMS`, `UNKNOWN_SUBCOMMAND`, `ACCOUNT_REQUIRED`, `ACCOUNT_READONLY`, `NO_SUCH_ACCOUNT`, `INVALID_PASSWORD`, `WEAK_PASSWORD`, `RESET_UNAVAILABLE`, `INVALID_CODE`, `NO_CERTIFICATE`, `INVALID_CERT`, `CERT_IN_USE`, `TOO_MANY_CERTS`, `NO_SUCH_CERT`, `INVALID_EMAIL`, `TEMPORARILY_UNAVAILABLE`; passkeys: `PASSKEYS_DISABLED`, `PASSKEY_NO_CHALLENGE`, `PASSKEY_INVALID`, `PASSKEY_IN_USE`, `PASSKEY_TOO_LONG`, `TOO_MANY_PASSKEYS`, `NO_SUCH_PASSKEY` |

## Services

An RFC 2812 service is a connection that registers with `SERVICE` instead
of `NICK`/`USER` — the clean way to attach an external helper (a
NickServ-style bot, a stats responder) without giving it a user identity:

```text
PASS <service password>
SERVICE stats * * 0 0 :Network statistics
```

- It claims its name in the nick namespace (nobody can `NICK` to it) but is
  invisible to `WHO`, joins no channels, and may only use `PRIVMSG`,
  `NOTICE`, `SQUERY`, `SERVLIST` and the informational queries; anything
  else answers `481`.
- Users reach it with `SQUERY stats :<text>`; it receives
  `:<nick>!<user>@<host> SQUERY stats :<text>` and answers with
  `PRIVMSG`/`NOTICE`.
- A distribution of `*` announces the service to the whole network
  (S2S `SVC`/`SVCQUIT`); a query from another server arrives as a
  `PRIVMSG`. Any narrower distribution keeps the service on its own server.

## Not implemented

`SUMMON` and `USERS` answer `445`/`446` (RFC 2812 allows servers to disable
them). S2S links are still *defined* through `[[links]]` in the
[configuration](/reference/config#links-optional-repeatable); operators
bring them up and down at runtime with `CONNECT`/`SQUIT` (above).
