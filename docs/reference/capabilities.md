---
keywords: [IRCv3, draft/metadata-3, draft/multiline]
---

# IRCv3 Capabilities

ferrixd implements **41 negotiable capabilities**. 37 of them are always
advertised in `CAP LS 302`; the other four — `soju.im/search`,
`draft/webpush`, `ferrix.chat/calls` and `ferrix.chat/e2ee` — only when
their feature is enabled (search is on by default whenever `[persistence]`
is configured). `draft/webpush` is also advertised under the soju vendor
name `soju.im/webpush` (an alias, not counted).
`sts` is advertised as well when a policy is configured, but it is not
negotiable and not counted. They are implemented
against the [IRCv3 specifications](https://ircv3.net/ircv3.html); the
[capability matrix](#capability-matrix) gives each one's specification status. Negotiation
notes:

- `CAP REQ` is **all-or-nothing**: if any requested token is unknown, the
  entire request is NAK'd.
- Replies stay within the 512-byte line limit: `CAP LS 302` continues
  over several lines (`CAP * LS * :…`, the last without `*`); a client
  without 302 gets one line, without vendor aliases if it must. `CAP LIST`
  continues the same way for 302 clients. ISUPPORT (`005`) lines are split
  by size as well; a single token too long for any line (for example an
  oversized `draft/ICON` URL) is left out and logged.
- `cap-notify` clients are informed via `CAP NEW`/`CAP DEL` if the
  advertised set ever changes.
- `sasl` carries a value (`sasl=PLAIN,EXTERNAL,SCRAM-SHA-256`), and so does
  `sts` when `[server].sts` is configured: plaintext connections see
  `sts=port=<tls-port>`, TLS connections see `sts=duration=<secs>[,preload]`.
  `sts` cannot be `REQ`ed — it is advisory only.

## Capability matrix

Every capability ferrixd negotiates, with the standardisation status of
its specification and the scope of the implementation. Spec status:

| Status | Meaning |
| --- | --- |
| `stable` | a ratified IRCv3 specification; the name will not change |
| `draft` | an IRCv3 draft (`draft/` prefix): implemented against the current draft text, tracked in [`ci/ircv3-drafts.toml`](https://github.com/ferrixd/ferrixd/blob/main/ci/ircv3-drafts.toml); it may change, and is excluded from the 1.x stability promise |
| `proposed` | implemented from an open upstream proposal that is not yet merged as a draft |
| `vendor` | a vendor-specific extension (`vendor.example/name`), not an IRCv3 specification — `soju.im/*` from the soju bouncer, `ferrix.chat/*` defined by ferrixd, `draft/bot-*` from the Obby project in spite of its prefix |

The *maturity* of the features behind these capabilities (stable, beta,
experimental) is a separate question, answered in
[Feature Maturity](/reference/maturity).

| Capability | Spec status | Specification | Offered | Implementation scope & limitations |
| --- | --- | --- | --- | --- |
| `sasl` | stable | [ircv3.net](https://ircv3.net/specs/extensions/sasl-3.2) | always | authentication during registration and re-authentication later (SASL 3.2); mechanisms `PLAIN`, `EXTERNAL`, `SCRAM-SHA-256`, `WEBAUTHN` (passkeys) while `[passkeys]` is enabled, and `OAUTHBEARER` with a [central login](/guide/accounts#central-login); an unknown mechanism gets `908 RPL_SASLMECHS` with the list — [guide](/guide/accounts#passkeys-webauthn) |
| `message-tags` | stable | [ircv3.net](https://ircv3.net/specs/extensions/message-tags) | always | send/receive message tags, incl. client-only `+tags` and `TAGMSG` |
| `server-time` | stable | [ircv3.net](https://ircv3.net/specs/extensions/server-time) | always | `time=` tag (millisecond UTC) on all relayed messages — essential for history |
| `echo-message` | stable | [ircv3.net](https://ircv3.net/specs/extensions/echo-message) | always | your own messages echoed back with their final tags (`msgid`, `time`) |
| `account-tag` | stable | [ircv3.net](https://ircv3.net/specs/extensions/account-tag) | always | `account=` tag on everything a logged-in user sends, users on linked servers included |
| `away-notify` | stable | [ircv3.net](https://ircv3.net/specs/extensions/away-notify) | always | `AWAY` changes broadcast to common channels |
| `extended-join` | stable | [ircv3.net](https://ircv3.net/specs/extensions/extended-join) | always | `JOIN` carries account name and realname |
| `chghost` | stable | [ircv3.net](https://ircv3.net/specs/extensions/chghost) | always | in-place `user@host` changes instead of quit/rejoin fakery |
| `setname` | stable | [ircv3.net](https://ircv3.net/specs/extensions/setname) | always | live realname changes via `SETNAME`, at most `NAMELEN` characters (`FAIL SETNAME INVALID_REALNAME` / `CANNOT_CHANGE_REALNAME`) |
| `multi-prefix` | stable | [ircv3.net](https://ircv3.net/specs/extensions/multi-prefix) | always | all prefixes in `NAMES`/`WHO` (`@+nick`) |
| `userhost-in-names` | stable | [ircv3.net](https://ircv3.net/specs/extensions/userhost-in-names) | always | `NAMES` entries as full `nick!user@host` |
| `cap-notify` | stable | [ircv3.net](https://ircv3.net/specs/extensions/capability-negotiation#cap-notify) | always | `CAP NEW`/`DEL` on capability changes |
| `invite-notify` | stable | [ircv3.net](https://ircv3.net/specs/extensions/invite-notify) | always | channel ops see `INVITE`s issued by others |
| `batch` | stable | [ircv3.net](https://ircv3.net/specs/extensions/batch) | always | grouped message delivery: `chathistory`, `labeled-response`, `netsplit` (the QUITs of a split, `*.net *.split`) and `netjoin` (the JOINs of a peer's burst, `*.net *.join`), `metadata`/`metadata-subs`, `draft/isupport`, `draft/multiline` |
| `labeled-response` | stable | [ircv3.net](https://ircv3.net/specs/extensions/labeled-response) | always | `label=` tag echoed on all responses to a labeled command — including the `echo-message` echo itself, and on the `BATCH` reference when the handler frames its own batch (CHATHISTORY). A command with no response gets a labeled `ACK` |
| `standard-replies` | stable | [ircv3.net](https://ircv3.net/specs/extensions/standard-replies) | always | machine-readable `FAIL`/`WARN`/`NOTE` — [codes ferrixd emits](/reference/commands#standard-replies-fail) |
| `account-notify` | stable | [ircv3.net](https://ircv3.net/specs/extensions/account-notify) | always | login/logout of channel members broadcast as `ACCOUNT` |
| `extended-monitor` | stable | [ircv3.net](https://ircv3.net/specs/extensions/extended-monitor) | always | `MONITOR` watchers also receive `AWAY`/`ACCOUNT`/`SETNAME`/`CHGHOST` for monitored nicks (each gated on the matching cap) |
| `no-implicit-names` | stable | [ircv3.net](https://ircv3.net/specs/extensions/no-implicit-names) | always | suppress the automatic `NAMES` reply on `JOIN` (explicit `NAMES` still answers) — faster joins for clients that don't need member lists |
| `sts` | stable | [ircv3.net](https://ircv3.net/specs/extensions/sts) | `[server].sts` configured (never `REQ`able) | strict transport security policy (`[server].sts` config); advertised per connection, never `REQ`able |
| `draft/chathistory` | draft | [draft spec](https://github.com/ircv3/ircv3-specifications/blob/master/extensions/chathistory.md) | always | server-side history replay; the batch start carries `draft/chathistory-end` (a message tag, so only with `message-tags`) when no further page exists; it can be missing when a page exactly fills the limit, and `AROUND` never carries it. The reactions to a message follow it with the tag `draft/chathistory-context` (<Maturity since="1.17" />, with `message-tags`) — [reference](/reference/chathistory) |
| `draft/metadata-3` | proposed | [open proposal](https://github.com/ircv3/ircv3-specifications/pull/613) | always | key-value metadata on users and channels via `METADATA`, before registration too: subscriptions (`SUB`/`UNSUB`/`SUBS`), `SYNC` of one target or of everything visible (`*ALL`), changes as `761`/`766` to those who share a channel with the user or `MONITOR` them, and automatic synchronization at `JOIN` and `730`; needs `batch`. Value `before-connect,max-subs=20` (custom keys: at most 20 per target and 300 bytes each; profile keys have their own limits) — [commands](/reference/commands#metadata) |
| `draft/metadata-2` | draft | [draft spec](https://github.com/ircv3/ircv3-specifications/blob/master/extensions/metadata.md) | always | the previous version, for clients that do not know the new one: changes and `SYNC` as `METADATA` messages, value `max-subs=20`. A client that negotiates both gets `draft/metadata-3` — [differences](/reference/commands#metadata) |
| `draft/multiline` | draft | [draft spec](https://github.com/ircv3/ircv3-specifications/blob/master/extensions/multiline.md) | always | multi-line messages in a batch; the cap's value carries the limits (`max-bytes=4096,max-lines=100`, line feeds between lines count), which are enforced (`FAIL BATCH MULTILINE_MAX_LINES/MULTILINE_MAX_BYTES`), as are one target and one command per batch. Client batches follow the client-batch framework (`FAIL BATCH INVALID_REFTAG/UNKNOWN_TYPE/TIMEOUT`, 30 s). Capable recipients receive a real batch; everyone else gets the lines as individual messages (the spec's fallback) |
| `draft/account-registration` | draft | [draft spec](https://github.com/ircv3/ircv3-specifications/blob/master/extensions/account-registration.md) | always | account self-registration via `REGISTER` / `VERIFY`; value `custom-account-name,max-password-length=256`, then `min-password-length` with `[account_registration] min_password_length` (`8`; a key of ferrixd, not of the draft), plus `before-connect` when `[account_registration] before_connect` is on and `email-required` when `[account_registration] verification` is on. With `[account_registration] required`, `ISUPPORT draft/ACCOUNTREQUIRED` is sent and a connection without a login ends with `FAIL * ACCOUNT_REQUIRED` |
| `draft/read-marker` | draft | [draft spec](https://github.com/ircv3/ircv3-specifications/blob/master/extensions/read-marker.md) | always | per-account read markers via `MARKREAD`, synced across a user's connections |
| `draft/event-playback` | draft | [draft spec](https://github.com/ircv3/ircv3-specifications/blob/master/extensions/chathistory.md) | always | `CHATHISTORY` also replays JOIN/PART/QUIT/NICK/KICK/TOPIC/MODE events |
| `draft/message-redaction` | draft | [draft spec](https://github.com/ircv3/ircv3-specifications/blob/master/extensions/message-redaction.md) | always | delete sent messages from history via `REDACT` (author or channel op), federated over S2S |
| `draft/channel-rename` | draft | [draft spec](https://github.com/ircv3/ircv3-specifications/blob/master/extensions/channel-rename.md) | always | rename channels in place via `RENAME`; non-supporting members get a PART/JOIN resync |
| `draft/pre-away` | draft | [draft spec](https://github.com/ircv3/ircv3-specifications/blob/master/extensions/pre-away.md) | always | set `AWAY` before registration completes (bouncers, multi-connection clients) |
| `draft/extended-isupport` | draft | [draft spec](https://github.com/ircv3/ircv3-specifications/blob/master/extensions/extended-isupport.md) | always | receive `RPL_ISUPPORT` during CAP negotiation, before `RPL_WELCOME`, and on request with the `ISUPPORT` command (also before registration); with `batch`, every 005 comes in a `draft/isupport` batch |
| `draft/oper-tag` | draft | [draft spec](https://github.com/ircv3/ircv3-specifications/blob/master/extensions/oper-tag.md) | always | a bare `draft/oper` tag on the messages an IRC operator sends and on their channel `JOIN`s (users on linked servers included; not on `WALLOPS`, and not in anonymous `+a` channels), visible to every client that negotiated the cap |
| `draft/named-modes` | proposed | [open proposal](https://github.com/ircv3/ircv3-specifications/pull/484) | always | modes have names: a client gets the list of them, `PROP` to read and change them, and mode changes as `PROP` instead of `MODE` — [names](/reference/modes#names) |
| `draft/webpush` | proposed | [open proposal](https://github.com/ircv3/ircv3-specifications/pulls?q=webpush) | `[webpush] enabled = true` | Web Push subscriptions via `WEBPUSH REGISTER`/`UNREGISTER`; direct messages and mentions are pushed, encrypted for the browser (RFC 8291), to a closed tab. Also offered as `soju.im/webpush`; the VAPID key is in `ISUPPORT VAPID` — [guide](/guide/web-push). Offered only with `[webpush] enabled = true` |
| `soju.im/search` | vendor | [soju docs](https://codeberg.org/emersion/soju/src/branch/master/doc/ext/search.md) | `[persistence]` with `search = true` (default on) | server-side full-text message search via `SEARCH` — [guide](/guide/history#searching-history). Offered only when `[persistence]` is configured with `search = true` (the default); otherwise neither advertised nor grantable |
| `draft/bot-cmds` | vendor | [Obby project](https://github.com/obbyworld/extensions/blob/3881001943935b961d40026ee5304b1edf1e443b/bot-tools-and-workflow.md) | always | commands of bots: a client asks for them, completes them and calls them with checked options, all in tags of `TAGMSG`. A list too long for one message comes in a `draft/bot-cmds` batch, for clients that also have `batch` and `message-tags`; the other tags need `message-tags` only. The name says draft, but no IRCv3 draft exists — [guide](/guide/bot-commands) |
| `draft/bot-tools` | vendor | [Obby project](https://github.com/obbyworld/extensions/blob/3881001943935b961d40026ee5304b1edf1e443b/bot-tools-and-workflow.md) | always | bots show the steps of their work, and users stop them or allow a step, all in the tag `+draft/bot-tools`. Only clients with this capability get that tag; others get the rest of the message. The steps are never kept in the history. The batches `draft/bot-tools-workflow` and `draft/bot-tools-content-stream` go to clients that also have `batch` and `message-tags` — [guide](/guide/bot-steps) |
| `obby.world/channel-bots` | vendor | [Obby project](https://github.com/obbyworld/extensions/blob/3881001943935b961d40026ee5304b1edf1e443b/channel-bots.md) | always | the server says which bots the client's channels have, with their commands, in a batch `obby.world/bot-list`, and again when something changes. Needs `batch` and `message-tags` — [guide](/guide/channel-bots) |
| `ferrix.chat/calls` | vendor | [ferrixd docs](/guide/calls-e2ee#calls) | `[calls] enabled = true` | voice/video calls: 1:1 signalling over `TAGMSG` and channel calls via `CALL`, across linked servers, with screen sharing and end-to-end encrypted media (advertised as `ferrix.chat/calls=version=2`) — [guide](/guide/calls-e2ee#calls). Offered only with `[calls] enabled = true` |
| `ferrix.chat/e2ee` | vendor | [ferrixd docs](/guide/calls-e2ee#end-to-end-encryption-key-directory) | `[e2ee] enabled = true` | **experimental**: end-to-end encrypted messages, with a key directory and mailbox via `KEYS` — [guide](/guide/calls-e2ee#end-to-end-encryption-key-directory). Offered only with `[e2ee] enabled = true` |
| `obsidianirc/cmdslist` | vendor | [Obby IRC extensions](https://github.com/obbyworld/extensions/blob/3881001943935b961d40026ee5304b1edf1e443b/cmdslist.md) | always | the commands the user can use now, as `CMDSLIST +join +part …` in a batch after the welcome, then only what changes: with an operator status, a `REHASH` or a runtime setting. Needs `batch` — [details](/reference/commands#which-commands-you-can-use) |
| `obby.world/whois` | vendor | [Obby IRC extensions](https://github.com/obbyworld/extensions/blob/3881001943935b961d40026ee5304b1edf1e443b/whois-batch.md) | always | the reply to `WHOIS` as one batch per user, with a nested `obby.world/whois-session` batch for each connection. Only the user and operators with `inspect` get the connections; others get their number. Needs `batch` — [details](/reference/commands#whois-in-batches) |

Counted as **41**: every row except `sts`. The matrix is checked
against the implementation by a unit test (`cap::tests::capability_matrix_matches_the_implementation`):
a capability added to the code without a row here, a row for a capability the
server does not implement, a spec status that contradicts the name, or a
wrong count in this page or the README fails CI.

### What the matrix does not cover

- Draft **tags**, **batch types** and **ISUPPORT tokens** (`+draft/react`,
  `draft/multiline-concat`, `draft/isupport`, `draft/ICON`, …) are tracked
  in `ci/ircv3-drafts.toml` alongside the capabilities they belong to.
- Conformance is tested with [irctest](https://github.com/progval/irctest)
  in CI, and the results are published [per release](/reference/conformance).
  A passing capability negotiation does not mean every client renders the
  feature; see [Client Compatibility](/reference/client-compatibility).

## Server features that are not capabilities

Some IRCv3 server features are advertised through `ISUPPORT` or user modes
rather than `CAP`, so clients never `REQ` them:

| Feature | Advertised as | Notes |
| --- | --- | --- |
| File uploads | `ISUPPORT soju.im/FILEHOST=<url>` | the HTTPS upload endpoint when `[filehost]` is enabled — [guide](/guide/uploads) |
| Encrypted messages | `ISUPPORT ferrix.chat/E2EE=required\|optional`, tag `+ferrix.chat/e2ee` | whether messages may or must be end-to-end encrypted, and their ciphertext — [specification](/internals/message-encryption) |
| File uploads for Obby | `ISUPPORT obby.world/FILEHOST=<url>` | the same endpoint under the name Obby looks for, with tokens from `TOKEN GENERATE FILEHOST` — [guide](/guide/uploads#obby) |
| Link previews | tags `obsidianirc/link-preview-*` on a `TAGMSG` | vendor extension of the [Obby project](https://github.com/obbyworld/extensions/blob/3881001943935b961d40026ee5304b1edf1e443b/link-preview.md), for clients with `message-tags`, when `[link_previews]` is enabled — [guide](/guide/link-previews) |
| Encrypted uploads | `ISUPPORT ferrix.chat/FILEHOST-E2EE=required\|optional` | whether uploads must be end-to-end encrypted client-side (`application/vnd.ferrix.encrypted`) — [guide](/guide/uploads#end-to-end-encryption) |
| Multiline flood cost | `ISUPPORT ferrix.chat/MULTILINE-COST=0.1` | what one line of an open `draft/multiline` batch (within its `max-lines`/`max-bytes`) costs in the inbound flood limit, where a command costs 1; clients may pace batch lines by it |
| Web Push key | `ISUPPORT VAPID=<base64url>` | the server's VAPID public key (P-256), for `PushManager.subscribe`; present while Web Push is offered — [guide](/guide/web-push) |
| Account bans | `ISUPPORT EXTBAN=~,amt ACCOUNTEXTBAN=a` | `MODE #chan +b ~a:<account>` bans (or with `+e`/`+I` excepts/invites) by account name (IRCv3 account-extban) |
| Realname length | `ISUPPORT NAMELEN=150` | the longest realname `USER` keeps and `SETNAME` accepts |
| Bot mode | `ISUPPORT BOT=B`, umode `+B` | a user sets `MODE <nick> +B` to declare itself a bot; shown in `WHOIS` (`RPL_WHOISBOT`, 335), the `WHO` flags, and a bare `@bot` message tag on its messages (for `message-tags` clients), also on the start of a `draft/multiline` batch and in [history](/reference/chathistory#storage-semantics). Synced across S2S links |
| UTF8ONLY | `ISUPPORT UTF8ONLY` | the wire protocol is UTF-8-validated at parse time, so non-UTF-8 content is never relayed |
| Network icon | `ISUPPORT draft/ICON=<url>` | set via `[server].icon`; a URL (ideally HTTPS, square) to the network's icon, with an optional `{size}` template |
| WEBIRC | `WEBIRC` command | trusted gateways (`[[webirc]]`) rewrite a client's apparent host/IP after a constant-time password check and a source-address allow-list |
| WebSockets | `ws://` / `wss://` listeners | `ws_bind`/`wss_bind`; negotiates the `text.ircv3.net` and `binary.ircv3.net` subprotocols, one IRC line per WebSocket message |
| Profiles | metadata keys | `display-name`, `pronouns`, `status`, `bio`, `homepage`, `location`, `timezone`, `avatar`, `color` are saved on the logged-in account and restored at every login — [guide](/guide/accounts#profiles) |
| Voice messages | client tag `+ferrix.chat/voice` | `<milliseconds>.<waveform>` (48 base-32 bar heights) on a `PRIVMSG` whose text is the audio file's URL; relayed like any client tag, so other clients see a plain link |

## A note on tagged delivery

Tags are attached **per recipient**: each client receives exactly the tags
its negotiated capability set entitles it to. A `server-time`-only client
sees `time=`; a client with `message-tags` + `account-tag` also sees
`account=` and `msgid=`; a tagless legacy client sees a bare classic line.
No client ever pays (in bytes or parsing) for a capability it didn't ask
for.

## Example negotiation

```text
» CAP LS 302
« :irc.example.org CAP * LS * :sasl=PLAIN,EXTERNAL,SCRAM-SHA-256 message-tags server-time echo-message account-tag away-notify extended-join chghost setname multi-prefix …
« :irc.example.org CAP * LS :… batch draft/chathistory standard-replies draft/metadata-3=before-connect,max-subs=20 draft/metadata-2=max-subs=20 labeled-response draft/multiline draft/account-registration account-notify
» CAP REQ :sasl server-time message-tags batch labeled-response
« :irc.example.org CAP * ACK :sasl server-time message-tags batch labeled-response
» AUTHENTICATE SCRAM-SHA-256
  …
» CAP END
```

## Compatibility

Clients that negotiate nothing get a well-behaved RFC 1459 server — every
modern capability-negotiated behavior is opt-in via CAP.

### Draft specifications and ratification

Draft capabilities, ISUPPORT tokens and tags (`draft/` prefix) follow their
upstream specifications and are excluded from the stability promise. They
are tracked systematically:

- [`ci/ircv3-drafts.toml`](https://github.com/ferrixd/ferrixd/blob/main/ci/ircv3-drafts.toml)
  lists every draft ferrixd implements with its spec file in
  [ircv3-specifications](https://github.com/ircv3/ircv3-specifications) and
  the upstream commit it was last checked against. A unit test fails when a
  `draft/` capability is added without an entry.
- A weekly workflow (`spec-watch`) compares each pin with upstream and opens
  — or refreshes — one tracking issue when a spec changed, moved, or no
  longer uses its `draft/` name (a likely ratification).

When a draft is **ratified**:

1. The ratified name is added to `cap::RATIFIED`. For an **alias window of
   one minor release** ferrixd advertises both names in `CAP LS`, accepts
   either in `CAP REQ` (the `ACK` echoes the name you asked for) and lists
   both in `CAP LIST`. Clients can switch at their own pace.
2. The changelog announces the new name and the release that drops the
   alias; the next minor release advertises only the ratified name.
3. Server-to-server frames never carry capability names, so mixed-version
   networks are unaffected.

### Live capability changes

Capabilities can appear or disappear while you are connected — a runtime
switch (`ferrixd ctl set calls on`, the admin dashboard) or a `REHASH` that
enables or disables a feature. Connections that negotiated `cap-notify`
(implied by `CAP LS 302`) receive `CAP <nick> NEW :<caps>` and
`CAP <nick> DEL :<caps>`; a deleted capability is switched off for every
connection that had it.
