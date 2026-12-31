# Limits & Defaults

Every bound in the system, in one place. **Config-adjustable** limits live
in `[limits]` (see the [configuration reference](/reference/config));
**fixed** limits are protocol constants or deliberate hard bounds.
Functional gaps and known weaknesses (rather than numeric bounds) are
collected in [Known Limitations](/guide/known-limitations).

## Wire & parsing

| Limit | Value | Adjustable | Notes |
| --- | --- | --- | --- |
| Client message-tags budget | 4,094 B | `max_tag_bytes` | the IRCv3 client limit, separate from the body; longer input gets `417 ERR_INPUTTOOLONG` |
| Message-body budget | 512 B | `max_body_bytes` | classic RFC 1459 line |
| Fatal frame length | 8,704 B | `max_line_bytes` | longer frames drop the connection; must be ≥ tags + body |
| S2S link frame | 16,384 B | fixed | separate budget for server links |
| UTF-8 | required | — | `UTF8ONLY` advertised; non-UTF-8 input is refused with `FAIL <cmd> INVALID_UTF8` and never relayed |

## Connection lifecycle

| Limit | Default | Adjustable | Consequence when hit |
| --- | --- | --- | --- |
| TLS handshake time | 15 s | `handshake_timeout_secs` | connection aborted |
| Registration time | 30 s | `registration_timeout_secs` | disconnect (`Registration timeout`) |
| Idle ping interval | 120 s | `ping_interval_secs` | server PINGs; second miss disconnects (`Ping timeout`) |
| Connections per source | 10 | `max_clients_per_ip` | further connections refused; an IPv6 /64 counts as one source |
| Password reset codes | 5 per source and 3 per account per hour; valid for 1 hour; void for a source after its 5th wrong code, and for all after 100 | fixed | `FAIL ACCOUNT TEMPORARILY_UNAVAILABLE` for the source; an account that had its three gets no further mail |
| Failed logins | 10 per source per 10 min; 3 per connection for SASL and `OPER` | fixed | the source (IPv4 address, IPv6 /64) is refused for the rest of the window — a check still running counts until it passes, so while ten checks from one source are in progress (all admitted), a further request from it gets a temporary refusal (HTTP 429) without any having failed. While the table of sources (100,000) is full, new sources share one window of 1,000 instead of getting their own ten. The windows are shared by SASL, `OPER`, `VERIFY`, `ACCOUNT PASSWORD`, `ACCOUNT RESET` and the admin dashboard; web uploads count in separate windows of the same size (behind a reverse proxy that is not in [`[proxy]`](/reference/config#proxy-optional) they all come from the proxy's address, and must not lock IRC logins out). SASL and `OPER` close the connection after its third failure; `VERIFY` refuses further codes on a connection after five wrong ones, without closing it |
| HTTP connections (web, admin) | 64 per source (64 + `max_clients_per_ip` on a web listener with `irc = true`), 8,192 per listener | fixed | further connections are closed at once |

## Flood & queue controls

| Limit | Default | Adjustable | Consequence when hit |
| --- | --- | --- | --- |
| Inbound burst | 20 commands | `recv_burst` | further commands wait |
| Inbound sustained rate | 10 commands/s | `recv_rate` | further commands wait |
| Waiting input | 256 lines, 256 KiB | `recv_queue` (lines) | disconnect (`Excess Flood`) |
| Nick changes | 5 in 20 s | `nick_changes`, `nick_change_window_secs` | `438` until the window has passed |
| Outbound SendQ | 2,048 lines | `sendq_lines` | disconnect (`SendQ exceeded`). Long answers (`LIST`, `WHO`, `NAMES`, `WHOIS`, `STATS`, …) are sent as fast as the client reads and do not overflow it; a client that takes none of it for 60 s is disconnected |
| S2S link mailbox | 4,096 frames | fixed | link dropped (`link.sendq_exceeded`; the peer resynchronises when it relinks). A burst is written ahead of the mailbox and never counts against it; lines forwarded from another peer (its netjoin) wait for room for 64 lines on each slower link in turn, up to 10 s per link, instead of overflowing a slower but healthy link. A TS6 `SJOIN` instead waits, up to 10 s in all, until every other link has room for every member it forwards, holds that room on all of them at once, and only then lets its members join here; a link still without room after 10 s is stalled, and the `SJOIN` is applied and relayed anyway, through ordinary sends on that link. A waiting producer holds no slots meanwhile, so the link's other lines still fit. A timeout alone never closes a link: a line sent into its full queue does. A dropped link's writer gets 5 s to flush, then the connection is closed (`link.writer_stalled`) |

## Names & content

| Limit | Value | Adjustable | Notes |
| --- | --- | --- | --- |
| Nick length | 30 | fixed | `NICKLEN` — enforced |
| User-name length | 10 | fixed | cut |
| Displayed host | 63 | fixed | `CHGHOST` and resolved names |
| Channel-name length | 50 | fixed | `CHANNELLEN` — enforced |
| Topic length | 390 | fixed | `TOPICLEN` — enforced (truncated) |
| Kick-reason length | 300 | fixed | `KICKLEN` — enforced (truncated) |
| Away-reason length | 200 | fixed | `AWAYLEN` — enforced (truncated) |
| Targets per PRIVMSG/NOTICE/TAGMSG | 1 | fixed | `TARGMAX` |
| Users per KICK | 4 | fixed | `TARGMAX=KICK:4` — further ones are ignored |
| Channels per NAMES | 10 | fixed | `TARGMAX=NAMES:10` — further ones are ignored |
| Mode changes per MODE | 6 | fixed | `MODES=6` |
| Ban/exception/invite entries | 100 per list | fixed | `MAXLIST`; `478` beyond |
| Length of a ban, exception or invite entry | 278 B, with its `~t:` end | fixed | `696` beyond, so that a line with it always fits. Less in a channel whose name takes more than 50 bytes; `RENAME` to one that leaves no room for an entry fails with `CANNOT_RENAME`. Entries from other servers are kept, and a longer one can be removed |
| Access list of a registered channel | 100 accounts | fixed | `FAIL CHANNEL ACCESS_FULL` |
| Channels per client | 50 | `max_channels` | `CHANLIMIT`; opers exempt |
| MONITOR entries | 100 | fixed | `ERR_MONLISTFULL` beyond |
| SILENCE entries | 32 | fixed | `SILENCE=32`; `ERR_SILELISTFULL` beyond |
| Metadata subscriptions | 20 keys | fixed | `FAIL METADATA TOO_MANY_SUBS` beyond |
| Commands of a bot | 64, with 16 options each and 24 KiB in total for a plugin's bot; 64 messages and 32 KiB for a batch from any other | fixed | the list is refused (`FAIL BATCH BOT_CMDS_INVALID`) |
| Steps of a bot | for a plugin's bot, 32 workflows at a time, each with 64 steps and 256 reports; 64 messages and 32 KiB for a batch from any other | fixed | the report is dropped (see the log), the batch refused (`FAIL BATCH BOT_TOOLS_INVALID`) |
| Request for a bot in a channel | 200 characters; kept for 7 days, a refusal for 24 hours | fixed | the text is cut; asking again gives `FAIL CHANNEL BOT_ALREADY_REQUESTED` or `BOT_REQUEST_DENIED` |
| Multiline batch | 100 lines / 4096 bytes | fixed | advertised as the `draft/multiline` cap value; exceeding either kills the batch with `FAIL BATCH MULTILINE_MAX_LINES`/`MULTILINE_MAX_BYTES` |

## Metadata (`draft/metadata-3`)

| Limit | Value |
| --- | --- |
| Keys per target | 20 (`FAIL METADATA LIMIT_REACHED` beyond); a user's profile keys do not count (a channel's do) |
| Key length | 32 |
| Value length | 300 |

Profile keys (saved on the account) have their own, tighter value limits —
`bio` 300, `avatar` and `homepage` 256, `status` 128, `display-name`,
`location` and `timezone` 64, `pronouns` 32, `color` 7 characters — and
refuse control characters (`FAIL METADATA INVALID_VALUE`); see
[Profiles](/guide/accounts#profiles).

## SASL & accounts

| Limit | Value | Notes |
| --- | --- | --- |
| New password | 8 characters to 256 bytes | the minimum is `[account_registration] min_password_length`; `FAIL … WEAK_PASSWORD` |
| Read markers | 1,000 per account or guest | setting one more drops the oldest |
| SASL message | 8,192 B of base64; 16,384 B with `OAUTHBEARER` | `904` beyond |
| AUTHENTICATE line | 400 B | per spec; `905 ERR_SASLTOOLONG` beyond |
| Password hashing | Argon2id | constant-time verify |
| Password checks at once | 2 × CPUs (at least 4) | as many more wait (at most 5 s); any beyond that are refused at once as busy ("try again"), which does not count as a failed login. Bounds the memory (~19 MiB per check) and the threads a login flood can take |
| SCRAM iterations | 4,096 | PBKDF2, stored-key scheme |
| Passkeys per account | 10 | `FAIL ACCOUNT TOO_MANY_PASSKEYS` beyond, also when the account record with one more would not fit one 16 KiB `SACCT` link line |
| Passkey name | 64 characters | longer names are truncated; `RENAME` fails with `FAIL ACCOUNT PASSKEY_TOO_LONG` when the account record with the new name would not fit one 16 KiB `SACCT` link line |
| Passkey challenge | 5 minutes, single use | enrolment (`ACCOUNT PASSKEY CHALLENGE`) and SASL `WEBAUTHN` |
| Passkey enrolment data | 16,384 B | sum of `ACCOUNT PASSKEY DATA` chunks; `FAIL ACCOUNT PASSKEY_TOO_LONG` beyond |
| Login tokens (`ACCOUNT LOGINTOKEN`) | 30 days; 10 per account | stored as SHA-256 hashes on the account, synced to linked servers |
| Tokens for uploads only (`TOKEN GENERATE FILEHOST`) | 15 minutes; 256 live per account | kept like upload tokens; one more drops the oldest |
| Upload tokens (`ACCOUNT TOKEN`) | 12 hours; 8 live per account, 100,000 per server | kept in memory as SHA-256 hashes; a restart revokes them |

## History

| Limit | Default | Adjustable | Notes |
| --- | --- | --- | --- |
| Messages per target (RAM) | 500 | `history_len` | ring buffer |
| Distinct targets (RAM) | 50,000 | `history_max_targets` | LRU batch eviction |
| Messages per CHATHISTORY request | 100 max, 50 default | fixed | `CHATHISTORY=100` |
| Rows on disk | 100,000 | `[persistence] retain_messages` (`0` = keep all) | an ID window; pruned at startup in one statement (all of it at once), and while running in steps of 2,000 once it is a tenth of the window (at most 10,000 rows) past it |
| Startup load | 5,000 rows | `load_limit` | `[persistence]` |
| Write batching | 256 inserts/txn | fixed | write-behind thread |
| Shutdown flush grace | 2 s | fixed | then the writer is aborted |

## Outbound requests of the server itself

None is made unless configured; see [Updates](/guide/updates),
[Reporting](/guide/reporting) and [Link Previews](/guide/link-previews).

| Limit | Value | Adjustable |
| --- | --- | --- |
| Update check | every 24 h; 10 s timeout, 256 KiB answer | `[updates] interval_hours` (1–720) |
| Reports | every 6 h; 10 s timeout, 16 KiB answer | `[reporting] interval_hours` (1–168) |
| Link previews | 1 MiB of a page, 5 MiB of a picture; 8 s per request, 25 s in all; 3 redirects; 4 at once, 64 waiting; 1,000 kept | fixed |
| Link previews per user | 6 a minute | `[link_previews] per_minute` |
| Retry after a failure | from 1 h (update check) or 1 min (reports), doubling up to the interval | fixed |

## Plugins & links

| Limit | Default | Adjustable | Notes |
| --- | --- | --- | --- |
| Plugin fuel per call | 5,000,000 instructions | `[plugins].fuel` | trap on exhaustion (fail-open) |
| Plugin linear memory | 16 MiB | `[plugins].max_memory` | `memory.grow` beyond it fails |
| Plugin key-value store | 256 keys / 64 KiB per plugin | fixed | optionally persisted to `state_dir` |
| Plugin actions | 4 per hook call, 120 per minute | fixed | granted actions beyond the budget are refused and logged |
| Plugin log line | 4,096 B | fixed | truncated |
| Plugin store writes | every second | fixed | and once more when the server stops |
| Link reconnect delay | 30 s | fixed | dial-side retry; resolving and connecting have 10 s, the TLS and link handshake 10 s each |
| Quiet link | `PING` after 60 s, closed after 60 s more | fixed | the link is down and dialled again |
| Dropped channels remembered | 120 s; 4 per name, 1,024 or 4 MiB in all | fixed | only while servers are linked. Somebody on another server may have joined just before the last member left: the channel then comes back as it was. After that, or when newer ones take its place, the channel is gone for good on this server |
| Topic and mode changes a peer has not confirmed | 4,096 per link | fixed | the oldest are forgotten: if one of those crossed a change from the peer, the two servers can disagree until the next change or relink |
| Inbound link TLS handshake | 10 s; 64 at once | fixed | until a peer has shown a pinned certificate; excess connections are closed at once |

## Web, uploads, calls & E2EE

All of these are off by default; values are the defaults when enabled.

| Limit | Default | Adjustable | Notes |
| --- | --- | --- | --- |
| Upload size | 25 MiB | `[filehost] max_bytes` | larger uploads are refused (413); for encrypted uploads this counts the whole container: Padmé padding (up to ~12 % of the file) plus the encrypted name/type header, IV and tag; the web client uploads and opens encrypted files of at most 128 MiB, whatever `max_bytes` allows |
| Upload quota | 500 MiB per account | `[filehost] quota_bytes` | `0` = unlimited |
| Upload rate | 60 per account per hour | `[filehost] uploads_per_hour` | `0` = unlimited |
| Upload retention | 30 days | `[filehost] retention_days` | `0` = keep forever |
| Voice message length | 300 s | `[filehost] voice_max_secs` | plain Ogg/Opus uploads only — the server cannot read encrypted ones; the web client stops recordings at 10 min |
| Upload encryption | required | `[filehost] encryption` | `optional` also accepts plain files (415 otherwise) |
| Call offers | 5 per user per minute | `[calls] offers_per_minute` | `FAIL TAGMSG RATE_LIMITED` |
| Call duration | 4 h | `[calls] max_duration_secs` | the server hangs up |
| Call ban decisions (local) | 6 KiB per call per server | fixed | counts only identities this server's moderators added (not replicated ones); `FAIL CALL CALL_LIMIT` for a new identity past it; changing a recorded decision takes no more of it, and fails only when no later decision time is left (the decision or the eviction floor is already at the latest time peers accept). A new decision on a full merged list is recorded just after the newest decision it pushes out, so it never evicts itself |
| Call ban decisions (merged) | 1.5 MiB per call | fixed | room for 256 servers' full lists; past it the oldest decisions drop out on every server alike (`calls.ban_limit`), and nothing as old comes back |
| E2EE devices | 10 per account | `[e2ee] max_devices` | `FAIL KEYS TOO_MANY_DEVICES` |
| One-time prekeys | 100 per device | `[e2ee] max_prekeys` | `FAIL KEYS TOO_MANY_PREKEYS` |
| Key-bundle fetches and handshakes sent | 120 per user per minute | `[e2ee] fetches_per_minute` | `FAIL KEYS RATE_LIMITED` |
| Size of a key or handshake upload | 384 KiB | fixed | `FAIL KEYS INVALID_DATA` |
| Handshakes waiting for a device | 256, for 30 days; 128 MiB in total | fixed | the oldest of the sender with the most are deleted |
| Devices in an encrypted conversation | 80 | fixed in the web client | the message is not sent |
| Push subscriptions | 10 per account | `[webpush] max_subscriptions` | `FAIL WEBPUSH MAX_REGISTRATIONS` |
| Pushes | 30 triggering messages per account per minute | `[webpush] pushes_per_minute` | further messages are not pushed; each admitted message goes to every subscription of the account |
| Push endpoint | 1024 bytes, `https://`, public addresses only | fixed | `FAIL WEBPUSH INVALID_PARAMS`; a non-public address is refused when pushing |
| Push payload | one 4096-byte record | fixed | tags other than `msgid`, then the text's tail, are dropped |
| Idle push subscription | 30 days | fixed | expires unless the client renews it |
| Concurrent push requests | 32 | fixed | further pushes wait |
| Pending pushes | 256 (in flight or waiting) | fixed | further pushes are dropped (`ferrixd_webpush_total{outcome="dropped"}`) |
| Devices per account | 4 | `[multiclient] max_connections` | multiclient only |
| Self-registrations | 5 per IP (IPv6: per /64) per hour; at most 100,000 sources tracked within the hour | `[account_registration] max_per_ip_per_hour` | `FAIL REGISTER TEMPORARILY_UNAVAILABLE`; when 100,000 sources are tracked and a sweep frees none, a new source is refused even below its quota. `0` = unlimited (no tracking, so no global limit either) |
| Admin login failures | see *Failed logins* | fixed | shared with every other login surface |

## Disconnect reasons → metrics

| Reason string | Metric |
| --- | --- |
| `SendQ exceeded` | `ferrixd_sendq_drops_total` |
| `Excess Flood` | `ferrixd_flood_disconnects_total` |
| `Registration timeout` | `ferrixd_registration_timeouts_total` |
