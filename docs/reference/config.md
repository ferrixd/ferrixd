# Configuration Reference

The complete schema of `ferrixd.toml`. Every table and field, with types,
defaults, and validation rules. For a guided walkthrough, see the
[configuration guide](/guide/configuration).

::: warning Unknown keys are errors
Configuration is **fail-closed**: every table rejects unknown keys. A typo
prevents startup instead of being silently ignored. Validate with
`ferrixd check` after every edit.
:::

Conventions below: **required** fields have no default; everything else may
be omitted. Durations are integer seconds; sizes are bytes.

## Keys by version {#keys-by-version}

This page describes one version of ferrixd; choose yours in the version
menu at the top. Because unknown keys are errors, a configuration that uses
a newer key does not start an older server. Keys arrived in these releases:

| Since | Keys |
| --- | --- |
| 1.18 | `[[links]] services`; `[external_auth]`, `[[accounts]] external` |
| 1.17 | `[account_registration] required`; `[e2ee] policy`; `[link_previews]`; `[multiclient] whois_sessions`; `[plugins.bots.*] offered_in` |
| 1.16 | `[proxy]`, `[dns]`, `[[operator_classes]]`, `[[operators]] class`; `[server]`: `admin_location`, `admin_organization`, `admin_contact`, and lists for the `*_bind` keys; `[tls] hsts_max_age_secs`; `[tls.acme]`: `challenge`, `dns_command`, `dns_wait_secs`, `eab_key_id`, `eab_hmac_key_env`; `[limits]`: `recv_queue`, `nick_changes`, `nick_change_window_secs`; `[account_registration]`: `min_password_length`, `password_reset`, `reset_subject`, `[…smtp] helo_name`; `[plugins] expose_typing`, `[plugins.bots.*] reconnect`; host names in `[[links]] connect` |
| 1.13 | `[updates]`, `[reporting]` |
| 1.11 | `[persistence] retain_messages` |
| 1.7 | `[webpush]`, `[filehost] encryption` |
| 1.6 | `[passkeys]`, `[tls] post_quantum` |
| 1.5 | `[calls.sfu]`; `[calls]`: `relay_only`, `invites_per_minute`, `ring_timeout_secs`, `reconnect_grace_secs`, `screen_share`, `e2ee`, `start_level`, `moderate_level`, `max_bitrate_kbps` and the group-call keys; `[[links]] next_fingerprint`, `rotation_ends` |
| 1.4 | `[[services]]`, `[account_registration]`, `[dnsbl]`, `[multiclient]`, `[web]`, `[admin]`, `[filehost]`, `[calls]`, `[e2ee]`, `[control]`, `[nicks]`, `[logging]`, `[tls.acme]`, `[tls] reload_interval_secs`, `[server] description`, `chantypes`, `[persistence] search`, `search_max_results`, `[plugins] on_missing_grants`, `http`, `bots` |
| 1.3 | `[plugins] config`, `tick_secs` |
| 1.2 | `[plugins] max_memory`, `expose_private_messages`, `state_dir`, `grants` |
| 1.1 | `[[webirc]]`, `[server] icon`, `ws_bind`, `wss_bind` |

1.8, 1.9, 1.10, 1.12, 1.14 and 1.15 added none. No key has been removed or renamed since
1.0, so a configuration always works with a newer 1.x release.

## `[server]` — required {#server-required}

Identity and listeners.

| Field | Type | Default | Description |
| --- | --- | --- | --- |
| `name` | string | **required** | advertised server name, used in numerics and message prefixes |
| `network` | string | `"ferrixnet"` | network name (`ISUPPORT NETWORK=`) |
| `description` | string | the network name | free-text server description shown in `LINKS` and `WHOIS` and sent to linked servers |
| `icon` | string | *unset* | network icon URL (IRCv3 `draft/network-icon`), advertised as `ISUPPORT draft/ICON=`; use an HTTPS URL to a (square) image, optionally with a `{size}` template |
| `chantypes` | string | `"#&"` | accepted channel prefixes (`CHANTYPES`): any non-repeating subset of `#` (network), `&` (server-local, never linked), `+` (modeless) |
| `casemapping` | `"ascii"` \| `"rfc1459"` | `"ascii"` | nick/channel case folding; must be identical network-wide |
| `motd` | array of string | `[]` | message of the day, one entry per line; `REHASH`-reloadable |
| `cloak_key` | string | *unset* | HMAC key enabling [host cloaking](/guide/operators#host-cloaking); omit to disable; keep secret and identical on linked servers |
| `sid` | string | `"42F"` | server ID for S2S; unique per network |
| `link_bind` | addresses | *unset* | inbound S2S listener, e.g. `"0.0.0.0:6666"` |
| `tls_bind` | addresses | **required** | primary TLS listener, e.g. `"0.0.0.0:6697"` or `["203.0.113.5:6697", "[2001:db8::5]:6697"]` |
| `plain_bind` | addresses | *unset* | plaintext listener; loopback-only unless `allow_plain_nonlocal` |
| `allow_plain_nonlocal` | bool | `false` | permit a non-loopback `plain_bind` **or** `ws_bind` (e.g. behind a local TLS-terminating proxy) |
| `wss_bind` | addresses | *unset* | secure WebSocket (`wss://`) listener; terminates TLS with the `[tls]` certificate, then negotiates the `text.ircv3.net`/`binary.ircv3.net` subprotocols |
| `ws_bind` | addresses | *unset* | plaintext WebSocket (`ws://`) listener; loopback-only unless `allow_plain_nonlocal` (prefer `wss_bind`) |
| `password` | string | *unset* | connection password: clients must send a matching `PASS` before registration (464 otherwise); `REHASH`-reloadable |
| `sts` | table | *unset* | IRCv3 strict transport security policy: `{ port = 6697, duration = 2592000, preload = false }`; plaintext connections are told the TLS `port`, TLS connections the `duration` (seconds; `0` clears the policy) |
| `admin_location` | string | the network name | first line of the `ADMIN` answer: where the server is or who runs it; `REHASH`-reloadable, like the next two |
| `admin_organization` | string | the server name | second line: the organisation behind it |
| `admin_contact` | string | a general text | third line: an address or URL to reach you |

*Addresses* are one `"ip:port"` or a list of them. A list opens a listener
for each. An IPv6 address such as `"[::]:6697"` takes IPv4 clients too on
most Linux systems; next to `"0.0.0.0:6697"` it takes IPv6 only.

**Validation:** a non-loopback `plain_bind` or `ws_bind` with
`allow_plain_nonlocal = false` is a configuration error. So are a `name` that
is not one word, a `sid` with other characters than letters and digits, and
two listeners on the same address.

## `[tls]` — required {#tls-required}

| Field | Type | Default | Description |
| --- | --- | --- | --- |
| `cert` | path | *unset* | PEM certificate chain (leaf first) |
| `key` | path | *unset* | PEM private key |
| `self_signed_dev` | bool | `false` | generate an ephemeral self-signed cert at startup — **development only**; ignored when `cert`/`key` are set |
| `dev_hostnames` | array of string | `["localhost"]` | SANs for the dev certificate |
| `reload_interval_secs` | int | `60` | how often the certificate/key files are checked; a changed, valid pair is installed live (a broken one is ignored). `0` disables |
| `post_quantum` | `"prefer"` \| `"require"` \| `"off"` | `"prefer"` | hybrid post-quantum key exchange on every TLS endpoint (IRC, WebSocket, HTTPS, S2S links): `SecP384r1MLKEM1024`, `SecP256r1MLKEM768`, `X25519MLKEM768`, as BSI TR-02102 recommends. `prefer` offers them first and falls back to classical ECDHE; `require` accepts nothing else and TLS 1.3 only; `off` disables them — [details](/guide/tls#post-quantum-key-exchange) |
| `hsts_max_age_secs` | int | *unset* | send `Strict-Transport-Security` with this `max-age` from `[web]` and `[admin]` over TLS; `0` makes browsers forget it. Read [what it covers](/guide/tls#hsts) first |

**Validation:** `cert` and `key` must be set together; if neither is set,
`[tls.acme]` must be configured or `self_signed_dev` must be `true`.

### `[tls.acme]` — optional {#tls-acme-optional}

Built-in certificate management (RFC 8555). Replaces `cert`/`key`.
`REHASH`-reloadable: it starts, changes or stops the manager.
See [TLS → built-in ACME](/guide/tls#option-b-built-in-acme-automatic-certificates).

| Field | Type | Default | Description |
| --- | --- | --- | --- |
| `domains` | array of string | **required** | DNS names on the certificate; wildcards (`*.example.org`) only with `dns-01`. A certificate for other names than these is replaced |
| `dir` | path | **required** | holds `account.key`, `cert.pem`, `key.pem` (created `0700`, keys `0600`) |
| `challenge` | `"http-01"` \| `"dns-01"` | `"http-01"` | how the CA checks that the names are yours: a request to port 80, or a DNS record |
| `http_bind` | socket address | with `http-01` | the responder; must be reachable as port 80 of every domain |
| `dns_command` | array of string | with `dns-01` | the program that publishes the record, with its arguments — [how it is called](/guide/tls#dns-01) |
| `dns_wait_secs` | int | `30` | seconds to wait after publishing, until every name server of the zone has the record |
| `accept_terms` | bool | `false` | must be `true` — agreement to the CA's terms of service |
| `contact` | array of string | `[]` | account contacts, e.g. `mailto:admin@example.org` |
| `directory` | string | Let's Encrypt production | the CA's ACME directory URL |
| `eab_key_id` | string | *unset* | key id of an external account, for CAs that demand one (ZeroSSL, Google Trust Services); needs `eab_hmac_key_env` |
| `eab_hmac_key_env` | string | *unset* | environment variable with that account's HMAC key (base64url) |
| `renew_before_days` | int | `30` | renew when the certificate expires within this many days |

## `[limits]` — optional {#limits-optional}

All fields optional; defaults shown. See also
[Limits & Defaults](/reference/limits) for the hardcoded constants.

| Field | Type | Default | Description |
| --- | --- | --- | --- |
| `max_tag_bytes` | int | `4094` | budget for a client's message-tags section (the IRCv3 client limit); longer input is refused with `417 ERR_INPUTTOOLONG` |
| `max_body_bytes` | int | `512` | wire budget for the message body (RFC 1459) |
| `max_line_bytes` | int | `8704` | fatal frame length — longer frames drop the connection; must be ≥ `max_tag_bytes + max_body_bytes` |
| `registration_timeout_secs` | int | `30` | seconds a connection may stay unregistered; longer only while a verification code for it is being sent |
| `handshake_timeout_secs` | int | `15` | TLS handshake budget |
| `ping_interval_secs` | int | `120` | idle seconds before a server `PING`; a second missed interval disconnects |
| `max_clients_per_ip` | int | `10` | simultaneous connections per source (IPv4 address or IPv6 /64) |
| `max_channels` | int | `50` | channels per client (`CHANLIMIT`); opers exempt |
| `sendq_lines` | int | `2048` | outbound queue depth in lines; overflow disconnects (`SendQ exceeded`) |
| `recv_burst` | int | `20` | inbound token-bucket burst allowance |
| `recv_rate` | int | `10` | sustained inbound commands/second; faster input waits |
| `recv_queue` | int | `256` | inbound lines that may wait (256 KiB at most); a client that sends more is disconnected (`Excess Flood`) |
| `nick_changes` | int | `5` | nick changes a client may make in `nick_change_window_secs`; then `438` until the window has passed. `0` = no limit; `REHASH`-reloadable |
| `nick_change_window_secs` | int | `20` | see `nick_changes` |
| `history_len` | int | `500` | retained messages per chathistory target; at least 1 (`0` counts as 1) |
| `history_max_targets` | int | `50000` | cap on distinct in-memory history targets; LRU-evicted beyond |

**Validation:** the rates, timeouts and `sendq_lines` must not be `0`.

## `[[accounts]]` — optional, repeatable {#accounts-optional-repeatable}

SASL seed accounts. See [Accounts & SASL](/guide/accounts).

| Field | Type | Default | Description |
| --- | --- | --- | --- |
| `name` | string | **required** | account name |
| `password` | string | *unset* | plaintext password, Argon2id-hashed at startup — development convenience |
| `password_hash` | string | *unset* | precomputed Argon2 PHC string (`ferrixd hash-password`) — production |
| `scram` | string | *unset* | precomputed SCRAM-SHA-256 credential (`<iterations>:<b64 salt>:<b64 stored_key>:<b64 server_key>`). **Required for SCRAM logins on a `password_hash` account** — the server never sees that account's plaintext and cannot derive them. `ferrixd hash-password --toml` prints `password_hash` and `scram` together; an account seeded with plaintext `password` gets SCRAM credentials automatically. Keep the default profile (4096 iterations, 16-byte salt) that `hash-password` prints: a credential with another iteration count or salt length shows in the SCRAM challenge and tells that account apart from an unknown name |
| `fingerprints` | array of string | `[]` | permitted TLS client-cert SHA-256 fingerprints (lowercase hex) for SASL EXTERNAL |
| `external` | bool | `false` | the account belongs to the [central login](/guide/accounts#central-login); goes without all the fields above but `name` |

`REHASH`-reloadable. Self-registered accounts (via `REGISTER`) are stored
in `[persistence]` and merged on top. Whoever is logged in to an account that
you take out is logged out, and disconnected where an account is
[required](/guide/accounts#only-with-an-account). A new password counts for the
next login only.

## `[[operators]]` — optional, repeatable {#operators-optional-repeatable}

IRC operator credentials for `OPER`. See
[Operators & Moderation](/guide/operators).

| Field | Type | Default | Description |
| --- | --- | --- | --- |
| `name` | string | **required** | operator name |
| `password` | string | *unset* | plaintext (dev only) |
| `password_hash` | string | *unset* | Argon2 PHC string (production) |
| `hosts` | array of string | `[]` | hostmask globs (`nick!user@host` or bare IP) or address ranges (`*!*@203.0.113.0/24`) allowed to use this block; anywhere else gets `491 ERR_NOOPERHOST`; empty = any host |
| `class` | string | *unset* | the `[[operator_classes]]` entry with this operator's privileges; without one, all of them |

**Validation:** each operator needs `password` or `password_hash`, and the
class must exist. `REHASH`-reloadable.

## `[[operator_classes]]` — optional, repeatable {#operator-classes-optional-repeatable}

Named sets of privileges. See
[Operators → Classes](/guide/operators#operator-classes) for what each one
allows.

| Field | Type | Default | Description |
| --- | --- | --- | --- |
| `name` | string | **required** | what `[[operators]] class` refers to |
| `privileges` | array of string | `[]` | any of `kill`, `kline`, `gline`, `dline`, `chghost`, `wallops`, `rehash`, `die`, `link`, `accounts`, `override`, `inspect`, `dashboard`; another word is an error |

`REHASH`-reloadable; it applies to operators already logged in.

## `[[bans]]` — optional, repeatable {#bans-optional-repeatable}

Startup K-lines, enforced at registration.

| Field | Type | Default | Description |
| --- | --- | --- | --- |
| `mask` | string | **required** | `nick!user@host` glob (`*`, `?`); the host may be an address range such as `203.0.113.0/24` or `2001:db8::/32` |
| `reason` | string | `"Banned"` | shown to the banned client |

`REHASH`-reloadable. Runtime additions: `KLINE`/`DLINE`
([moderation guide](/guide/operators#the-moderation-toolbox)).

## `[[webirc]]` — optional, repeatable {#webirc-optional-repeatable}

Trusted WEBIRC gateways (IRCv3 `WEBIRC`). A web/IRC gateway may rewrite a
client's apparent host and IP so users behind it are seen — and moderated — by
their real address. Empty (the default) disables the `WEBIRC` command.

| Field | Type | Default | Description |
| --- | --- | --- | --- |
| `name` | string | **required** | gateway identifier, matched against the `WEBIRC <gateway>` parameter |
| `password` | string | **required** | shared secret the gateway sends as `WEBIRC <password>`; compared in constant time — use a long random value |
| `hosts` | array of string | **required** | source-address globs (e.g. `"127.0.0.1"`, `"10.0.0.*"`) the gateway may connect from |

A `WEBIRC` is accepted only when it is the connection's **first** command
(before `CAP`/`NICK`/`USER`/`PASS`), the real peer address matches one of
`hosts`, **and** the password matches; the rewritten IP is then re-checked
against D-lines. Any failure closes the connection. `REHASH`-reloadable.

## `[[services]]` — optional, repeatable {#services-optional-repeatable}

RFC 2812 services allowed to register with `SERVICE`
([commands](/reference/commands#services)). Empty refuses every `SERVICE`.
`REHASH`-reloadable.

| Field | Type | Default | Description |
| --- | --- | --- | --- |
| `name` | string | **required** | the service name it must register as |
| `password` | string | **required** | sent by the service with `PASS` before `SERVICE`; compared in constant time; must not be empty. Failures count towards the login throttle |
| `hosts` | list of globs | `[]` | source addresses the service may connect from; empty = any |

```toml
[[services]]
name = "stats"
password = "long-random-secret"
hosts = ["127.0.0.1"]
```

## `[account_registration]` — optional {#account-registration-optional}

Self-registration (`REGISTER`) policy. `REHASH`-reloadable. See
[Accounts → E-mail verification](/guide/accounts#e-mail-verification-verify).

| Field | Type | Default | Description |
| --- | --- | --- | --- |
| `required` | bool | `false` | nobody can connect without logging in to an account ([Accounts](/guide/accounts#only-with-an-account)); sent as `ISUPPORT draft/ACCOUNTREQUIRED` |
| `verification` | string | `"none"` | `"none"` (accounts usable at once), `"smtp"` or `"command"` (code must be confirmed with `VERIFY`; the cap advertises `email-required`) |
| `code_ttl_secs` | int | `86400` | how long a code is valid; an account still unverified then is deleted |
| `code_length` | int | `8` | code length, 6–32 |
| `verify_url` | string | *unset* | link included in the message; `{account}`, `{code}`, `{network}` are substituted (URL-encoded) |
| `subject` | string | `"Your {network} verification code"` | mail subject |
| `max_per_ip_per_hour` | int | `5` | registrations per source address (IPv6: per /64) per hour; `0` = unlimited |
| `before_connect` | bool | `true` | allow `REGISTER` before connection registration completes (the cap's `before-connect` key); `false` answers it with `FAIL REGISTER COMPLETE_CONNECTION_REQUIRED` |
| `min_password_length` | int | `8` | fewest characters of a new password (`REGISTER`, `ACCOUNT PASSWORD`, `RESET` and `SET`); existing passwords stay valid. Clients see it as `min-password-length` in the value of `draft/account-registration` |
| `password_reset` | bool | `true` | a forgotten password can be reset with a code sent to the account's address ([`ACCOUNT RESET`](/guide/accounts#forgotten-password)); needs `verification` |
| `reset_subject` | string | `"Reset your password for {network}"` | subject of that mail |
| `command` | list of strings | `[]` | `verification = "command"`: argv of the delivery program; gets `FERRIXD_PURPOSE` (`verify` or `reset`), `FERRIXD_ACCOUNT`, `FERRIXD_EMAIL`, `FERRIXD_CODE`, `FERRIXD_NETWORK`, `FERRIXD_VERIFY_URL` in its environment; must exit 0 within 30 s |

`[account_registration.smtp]` (`verification = "smtp"`):

| Field | Type | Default | Description |
| --- | --- | --- | --- |
| `host` | string | **required** | relay host (also the TLS name verified against Mozilla's root store) |
| `port` | int | `587` | relay port |
| `security` | string | `"starttls"` | `"starttls"`, `"tls"` (implicit, usually port 465) or `"none"` (local relays only) |
| `username` | string | *unset* | `AUTH PLAIN` login |
| `password_env` | string | *unset* | name of the environment variable holding the SMTP password |
| `from` | string | **required** | sender address |
| `timeout_secs` | int | `20` | per-delivery timeout |
| `helo_name` | string | `[server] name` | the name the server greets the relay with (`EHLO`); relays may refuse a name that does not exist |

## `[dns]` — optional {#dns-optional}

Host names of clients. `REHASH`-reloadable. See
[Operators → Host names](/guide/operators#host-names).

| Field | Type | Default | Description |
| --- | --- | --- | --- |
| `resolve_clients` | bool | `false` | look up the name of each client's address; it counts only if it resolves back to that address |
| `timeout_ms` | int | `2000` | longest wait when a client connects (100–10000); without an answer in time, the address is used |
| `cache_secs` | int | `3600` | how long an answer is remembered, also "no name" |

## `[proxy]` — optional {#proxy-optional}

Load balancers and reverse proxies that say which client a connection comes
from. `REHASH`-reloadable. See
[Deployment → Behind a proxy](/guide/deployment#behind-a-proxy).

| Field | Type | Default | Description |
| --- | --- | --- | --- |
| `protocol_from` | array of string | `[]` | addresses or ranges that begin every connection with a PROXY protocol header (version 1 or 2). For the IRC, WebSocket, web and dashboard listeners, not for server links. A connection from there without the header is closed |
| `headers_from` | array of string | `[]` | addresses or ranges whose HTTP header names the client: WebSocket, web client, uploads, dashboard |
| `header` | `"x-forwarded-for"` \| `"forwarded"` | `"x-forwarded-for"` | which header they set. Only this one is read |

Whoever is listed can claim any address. List only proxies you run, and make
sure they set the header themselves instead of passing on the client's.

## `[dnsbl]` — optional {#dnsbl-optional}

DNS blocklist checks at connect time. No `lists` = disabled.
`REHASH`-reloadable (a reload clears the result cache). See
[Operators → DNS blocklists](/guide/operators#dns-blocklists).

| Field | Type | Default | Description |
| --- | --- | --- | --- |
| `cache_ttl_secs` | int | `3600` | how long a lookup result is cached per address |
| `max_cache_entries` | int | `65536` | cache cap; when full, expired entries are purged and new results go uncached |
| `max_inflight` | int | `256` | concurrent checks; beyond it connections are admitted unchecked (fail open) |
| `lists` | array | `[]` | the blocklists (below) |

`[[dnsbl.lists]]`:

| Field | Type | Default | Description |
| --- | --- | --- | --- |
| `zone` | string | **required** | the blocklist zone, e.g. `dnsbl.dronebl.org` |
| `codes` | list of ints | `[]` | which `127.0.0.<code>` answers count as listed; empty = any |
| `action` | string | `"reject"` | `"reject"` refuses the connection; `"ban"` also refuses the address for `ban_secs` without further lookups; `"mark"` admits it and shows operators the zone in `WHOIS` (320) |
| `ban_secs` | int | `86400` | `ban` duration |
| `reason` | string | `"Your address is listed in {zone}"` | shown to refused clients; `{zone}` and `{ip}` are substituted |
| `timeout_ms` | int | `1500` | per-lookup timeout (1–30000); a timeout counts as not listed |

## `[link_previews]` — optional {#link-previews-optional}

Title, description and picture of links in channel messages. See
[Link Previews](/guide/link-previews).

| Field | Type | Default | Description |
| --- | --- | --- | --- |
| `enabled` | bool | `false` | read the pages that messages link to; the sites see this server's address |
| `per_minute` | int | `6` | previews one user may cause per minute |
| `blocked_hosts` | list | `[]` | what the server never asks: addresses, ranges such as `203.0.113.0/24`, and host names such as `*.intern.example.org`. It never asks itself, anyway |
| `cache_minutes` | int | `60` | how long a preview is used again for the same link |
| `image_dir` | string | *unset* | where small copies of the pictures are kept; without it, previews have none. Needs `[web]` |
| `image_quota_bytes` | int | `268435456` | the most bytes of pictures kept; the oldest are deleted first |
| `image_days` | int | `30` | delete pictures after this many days (`0`: only when the quota is used up) |

## `[multiclient]` — optional {#multiclient-optional}

Several connections per account. `REHASH`-reloadable. See
[Accounts → multiclient](/guide/accounts#several-devices-one-user-multiclient).

| Field | Type | Default | Description |
| --- | --- | --- | --- |
| `enabled` | bool | `false` | a SASL login to an account already online here attaches to that user |
| `max_connections` | int | `4` | devices per account |
| `always_on` | bool | `false` | the user stays (auto-away) when its last connection leaves |
| `always_on_expiry_secs` | int | `604800` | an always-on user without connections quits after this |
| `auto_away_message` | string | `"Disconnected"` | away message while no device is connected |
| `rejoin` | bool | `false` | rejoin an account's previous channels on login (persisted with `[persistence]`, deleted with the account) |
| `whois_sessions` | bool | `true` | tell others in `WHOIS` how many connections a user has (with [`obby.world/whois`](/reference/commands#whois-in-batches)); operators and the user always see them |

## `[web]` — optional {#web-optional}

The built-in HTTP(S) server: the web client, IRC over WebSocket and file
uploads on one port. See [Web Client](/guide/web-client) and
[File Uploads](/guide/uploads).

| Field | Type | Default | Description |
| --- | --- | --- | --- |
| `bind` | socket address | — | address to listen on |
| `tls` | bool | `true` | HTTPS with the `[tls]` certificate; `false` only on loopback (reverse proxy) |
| `public_url` | string | `https://<server name>:<port>` | externally visible base URL for links and `FILEHOST` |
| `irc` | bool | `true` | accept IRC over WebSocket at `/irc` on this port |
| `client` | bool | `false` | serve the [web client](/guide/web-client) from `root` |
| `root` | path | `/usr/share/ferrixd/web` | directory holding the built web client (`ferrixd-web.tar.gz` from a release) |

## `[admin]` — optional {#admin-optional}

The [admin dashboard](/guide/web-client#admin-dashboard) and its HTTP API.

| Field | Type | Default | Description |
| --- | --- | --- | --- |
| `bind` | socket address | — | address to listen on; must be loopback unless `tls = true` |
| `tls` | bool | `false` | HTTPS with the `[tls]` certificate (required for a non-loopback bind) |
| `root` | path | `[web] root` | directory holding `admin.html` |
| `session_secs` | int | `28800` | admin session lifetime |
| `overrides` | path | — | JSON file persisting runtime switches changed with `ferrixd ctl set` or the dashboard |

## `[filehost]` — optional {#filehost-optional}

File uploads (`soju.im/FILEHOST`); needs `[web]`. Limits are
`REHASH`-reloadable, the storage backend is fixed at startup. See
[File Uploads](/guide/uploads).

| Field | Type | Default | Description |
| --- | --- | --- | --- |
| `enabled` | bool | `false` | accept uploads and advertise the endpoint |
| `max_bytes` | int | `26214400` | largest upload (25 MiB) |
| `allowed_types` | string list | images, audio, video, PDF, text/plain | accepted MIME types of plain uploads (`encryption = "optional"`); `type/*` wildcards |
| `quota_bytes` | int | `524288000` | stored bytes per account (0 = unlimited) |
| `uploads_per_hour` | int | `60` | uploads per account per hour (0 = unlimited) |
| `retention_days` | int | `30` | purge uploads older than this (0 = never) |
| `voice_max_secs` | int | `300` | longest Ogg/Opus voice message (0 = no limit); plain uploads only |
| `encryption` | `"required"` \| `"optional"` | `"required"` | `required`: only end-to-end encrypted uploads (zero knowledge — the server never holds a key, name, type or content); `optional`: plain files from other clients too, under `allowed_types` — [guide](/guide/uploads#end-to-end-encryption) |
| `index` | path | `<local dir>/index.db` | SQLite upload index; required for S3 |
| `storage.kind` | `"local"` \| `"s3"` | `"local"` | backend |
| `storage.path` | path | `/var/lib/ferrixd/uploads` | local: directory |
| `storage.endpoint`, `region`, `bucket` | string | — | S3: where |
| `storage.access_key_env`, `secret_key_env` | string | — | S3: environment variables holding the credentials |
| `storage.path_style` | bool | `true` | S3: `<endpoint>/<bucket>` instead of `<bucket>.<host>` |
| `storage.prefix` | string | `""` | S3: object key prefix |

## `[calls]` — optional {#calls-optional}

Voice/video calls (`ferrix.chat/calls`): 1:1 and channel calls.
`REHASH`-reloadable (switching calls off ends running calls). See
[Calls & E2EE](/guide/calls-e2ee#calls).

| Field | Type | Default | Description |
| --- | --- | --- | --- |
| `enabled` | bool | `false` | offer the capability, the `CALL` command and police call frames |
| `stun_urls` | string list | `[]` | STUN URLs handed out by `CALL ICE` |
| `turn_urls` | string list | `[]` | TURN URLs handed out with minted credentials |
| `turn_secret_env` | string | — | environment variable holding the coturn `static-auth-secret`; must not be empty when set |
| `turn_ttl_secs` | int | `3600` | TURN credential lifetime |
| `relay_only` | bool | `false` | tell clients to use TURN relays only (hides participants' IP addresses); needs `turn_urls`, `turn_secret_env` and `require_account = true`; applies to 1:1 and mesh calls, not to SFU-backed channel calls |
| `require_account` | bool | `true` | only logged-in users may call, join channel calls or get TURN credentials |
| `offers_per_minute` | int | `5` | call offers and channel-call starts per user per minute |
| `invites_per_minute` | int | `10` | `CALL INVITE`s per user per minute |
| `max_duration_secs` | int | `14400` | the server ends calls older than this |
| `ring_timeout_secs` | int | `45` | an unanswered 1:1 call ends (`unanswered`) after this |
| `reconnect_grace_secs` | int | `30` | how long a dropped participant keeps its place and may resume |
| `group_calls` | bool | `false` | allow channel calls (opt-in since 1.5) |
| `max_participants` | int | `25` | most participants per channel call (2–1000) |
| `max_concurrent_calls` | int | `500` | most calls (1:1 and channel) this server tracks at once |
| `max_bitrate_kbps` | int | `0` | per-track send bitrate cap handed to clients; `0` leaves it to the browser |
| `group_media` | `"auto"` \| `"sfu"` \| `"mesh"` | `"auto"` | how channel calls carry media; `auto` = the SFU when `[calls.sfu]` is set and its secret environment variable is non-empty, else mesh |
| `mesh_max_participants` | int | `4` | most participants of a mesh call (2–1000) |
| `start_level` | `"member"` \| `"voice"` \| `"op"` | `"member"` | who may start a channel call |
| `moderate_level` | `"member"` \| `"voice"` \| `"op"` | `"op"` | who may mute, kick, ban participants and end a channel call |
| `screen_share` | bool | `true` | allow participants to share their screen (the SFU token grants the screen-share sources only then) |
| `e2ee` | `"off"` \| `"optional"` \| `"required"` | `"optional"` | end-to-end encrypted media: `optional` lets clients encrypt (when all can), `required` refuses channel calls without it and tells clients to refuse unencrypted 1:1 calls, `off` keeps transport encryption only. See [End-to-end encrypted media](/guide/calls-e2ee#end-to-end-encrypted-media) |

### `[calls.sfu]`

The [LiveKit](https://livekit.io)-compatible SFU for channel calls.

| Field | Type | Default | Description |
| --- | --- | --- | --- |
| `url` | string | — | the `wss://` URL browsers connect to |
| `api_url` | string | `url` with `wss`→`https` | where the server calls the room-service API |
| `api_key` | string | — | the API key (token issuer) |
| `api_secret_env` | string | — | environment variable holding the API secret |
| `token_ttl_secs` | int | `600` | lifetime of a join token |

## `[e2ee]` — optional {#e2ee-optional}

The experimental [end-to-end encryption of messages](/guide/encryption#end-to-end-encryption-of-messages)
and its key directory (`ferrix.chat/e2ee`). `REHASH`-reloadable. See
[Calls & E2EE](/guide/calls-e2ee#end-to-end-encryption-key-directory).

| Field | Type | Default | Description |
| --- | --- | --- | --- |
| `enabled` | bool | `false` | offer the capability and the `KEYS` command |
| `policy` | `"off"` \| `"optional"` \| `"required"` | `"optional"` | with `enabled`: `optional` lets clients encrypt, `required` refuses all messages that are not encrypted, `off` is the same as `enabled = false`. Since 1.17 |
| `max_devices` | int | `10` | devices per account |
| `max_prekeys` | int | `100` | one-time prekeys per device |
| `fetches_per_minute` | int | `120` | bundle fetches, and handshakes sent, per user per minute (`30` before 1.17) |

## `[webpush]` — optional {#webpush-optional}

Web Push notifications for direct messages and mentions
(`draft/webpush`, alias `soju.im/webpush`). `REHASH`-reloadable. See
[Web Push](/guide/web-push).

| Field | Type | Default | Description |
| --- | --- | --- | --- |
| `enabled` | bool | `false` | offer the capability, `ISUPPORT VAPID` and the `WEBPUSH` command, and send pushes |
| `subject` | string | `https://<server name>` | VAPID contact sent to push services: a `mailto:` or `https://` URL |
| `max_subscriptions` | int | `10` | push subscriptions (browsers) per account |
| `pushes_per_minute` | int | `30` | messages per account per minute that trigger a push (each is sent to every subscription of the account); further messages are not pushed |

The VAPID key is generated on first use and stored with `[persistence]`
(without it, key and subscriptions last until restart).

## `[passkeys]` — optional {#passkeys-optional}

Passwordless login with passkeys (WebAuthn): enrolment with
`ACCOUNT PASSKEY`, login with SASL `WEBAUTHN` — see
[Passkeys](/guide/accounts#passkeys-webauthn).

| Field | Type | Default | Description |
| --- | --- | --- | --- |
| `enabled` | bool | `false` | offer passkey enrolment and the `WEBAUTHN` mechanism |
| `rp_id` | string | host of `[web] public_url` | the relying-party ID: the web client's host name or a parent domain of it. Passkeys are bound to it — changing it invalidates every enrolled passkey |
| `rp_name` | string | `[server] network` | the name authenticators show |
| `origins` | array of string | origin of `[web] public_url` | origins allowed to run the ceremony; each `scheme://host[:port]` without a path, `https://` (or `http://localhost`), on the RP ID or a subdomain. Compared as browsers send them: case-insensitive, with a default port (`:443`) dropped |
| `require_user_verification` | bool | `true` | require a PIN or biometric on every use; turn off only to accept bare security keys |

**Validation:** with `enabled = true`, either `rp_id` or `[web] public_url`
must be set, and every origin must belong to the RP ID.

## `[external_auth]` — optional {#external-auth-optional}

Logins that a central service checks, see
[Central login](/guide/accounts#central-login). Off without one of the two tables
below.

| Field | Type | Default | Description |
| --- | --- | --- | --- |
| `create_accounts` | bool | `false` | make an account for somebody who logs in the first time |
| `timeout_secs` | int | `10` | the longest time that a login waits for the service, 1 to 60 |

`[external_auth.oauth]` offers SASL `OAUTHBEARER`:

| Field | Type | Default | Description |
| --- | --- | --- | --- |
| `introspection_url` | string | **required** | the token introspection endpoint of the provider (RFC 7662); `https://` only |
| `client_id` | string | **required** | how this server is registered with the provider |
| `client_secret_env` | string | **required** | name of the environment variable with the client secret |
| `audience` | string | *unset* | take only tokens with this value in `aud` |
| `scope` | string | *unset* | take only tokens with this scope, or all of these, separated by spaces |
| `claim` | string | `"preferred_username"` | the field of the answer with the name of the account |
| `ca_file` | path | *unset* | PEM file with the authorities that may certify the provider, instead of the public ones |

`[external_auth.ldap]` checks passwords of SASL `PLAIN`:

| Field | Type | Default | Description |
| --- | --- | --- | --- |
| `url` | string | **required** | `ldaps://<host>[:<port>]`; the port is 636 without one |
| `bind_dn` | string | **required** | the name to log in to the directory with. `{user}` stands for the name of the account: `uid={user},ou=people,dc=example,dc=org`, or `{user}@example.org` for Active Directory |
| `ca_file` | path | *unset* | as for `oauth` |

**Validation:** `audience` or `scope` must be set. Otherwise a token that somebody
gave to any other application of the provider would log in here.

`REHASH`-reloadable. `ca_file` is read again by every `REHASH`.

## `[control]` — optional {#control-optional}

The local administration endpoint for [`ferrixd ctl`](/reference/cli#ferrixd-ctl)
(and the web admin API). Disabled unless configured.

| Field | Type | Default | Description |
| --- | --- | --- | --- |
| `socket` | path | *unset* | Unix domain socket, created mode `0600` — anyone who can open it can administer the server, so keep it in a directory only the service user can reach. It is created in a private directory next to it (`.fxNNNN/s`) and then moved into place, so the directory part of the path should be at most 97 bytes on Linux and Android and 93 bytes elsewhere. A longer directory still works when it is private (mode `0700`, or created by the server): the socket is then bound in place and restricted at once. Otherwise only Linux can create it there, through `/proc/self/fd`, which the service itself must be able to see (systemd `ProtectProc=`/`ProcSubset=` or a container can hide it); `ferrixd check` warns about this case and refuses it where `/proc` is missing. The whole path may be at most 107 bytes on Linux and Android and 103 elsewhere (what `ferrixd ctl` can connect to); a longer one is refused at startup. Unix only |
| `bind` | socket address | *unset* | loopback-only TCP endpoint (Windows, containers); requires `token_env` |
| `token_env` | string | *unset* | name of the environment variable holding the TCP token (≥ 16 characters), compared in constant time |
| `shutdown_grace_secs` | int | `30` | how long `drain` waits for clients to leave |

```toml
[control]
socket = "/run/ferrixd/ctl.sock"
```

## `[nicks]` — optional {#nicks-optional}

Nick protection. `REHASH`-reloadable. See
[Accounts → Nick protection](/guide/accounts#nick-protection).

| Field | Type | Default | Description |
| --- | --- | --- | --- |
| `delay_secs` | int | `0` | RFC 2811 nick delay: after a netsplit or ping timeout the departed user's nick answers `437 ERR_UNAVAILRESOURCE` to everyone else for this long. `0` disables it |
| `reserve_account_nicks` | bool | `false` | every registered account's name is a nick reserved for that account |
| `reservation_grace_secs` | int | `30` | how long someone using another account's reserved nick has to log in before being renamed |
| `guest_prefix` | string | `"Guest"` | forced renames pick `<prefix><5 digits>` |

## `[logging]` — optional {#logging-optional}

Log output defaults, so a service unit or container needs no extra flags.
The CLI flags win over these.

| Field | Type | Default | Description |
| --- | --- | --- | --- |
| `format` | string | `"full"` | `"full"`, `"compact"`, `"pretty"` or `"json"` (one JSON object per line); `--log-format` overrides |
| `filter` | string | *unset* | tracing filter (`info`, `ferrixd=debug,info`, …); `--log` overrides, and an unset filter falls back to `RUST_LOG`, then `info`. Validated at load |

## `[persistence]` — optional {#persistence-optional}

SQLite durability for history, registered channels, and self-registered
accounts. Omit for in-memory-only operation. See
[Message History](/guide/history#persistence).

| Field | Type | Default | Description |
| --- | --- | --- | --- |
| `path` | path | **required** | SQLite database file (created if missing; WAL mode) |
| `load_limit` | int | `5000` | most-recent history rows loaded into RAM at startup |
| `retain_messages` | int | `100000` | history rows kept on disk: rows with an id at or below the newest id minus this are pruned, at startup and while running. `0` keeps everything. Added in 1.11 (before, 100,000 was compiled in) |
| `search` | bool | `true` | offer full-text message search (`soju.im/search`) over the stored history |
| `search_max_results` | int | `100` | most results one `SEARCH` returns |

## `[metrics]` — optional {#metrics-optional}

| Field | Type | Default | Description |
| --- | --- | --- | --- |
| `bind` | socket address | **required** | HTTP listener for `/metrics`; **bind to loopback** — the endpoint has no auth |

Catalogue: [Metrics reference](/reference/metrics).

## `[updates]` — optional {#updates-optional}

The [update check](/guide/updates#update-check). Without this section no
request is made; `ferrixd gen-config` writes it with `enabled = true`.

| Field | Type | Default | Description |
| --- | --- | --- | --- |
| `enabled` | bool | `false` | ask the release source for newer versions |
| `interval_hours` | integer | `24` | hours between checks (1–720), each moved by up to 10 % |
| `source` | URL | `https://ferrixd.github.io/ferrixd/releases.json` | the release manifest, or [your mirror](/guide/updates#use-a-mirror) of it |
| `include_prereleases` | bool | `false` | announce release candidates too |
| `notify_operators` | bool | `true` | tell IRC operators: once when a release is found, and after `OPER` |

## `[reporting]` — optional {#reporting-optional}

[Opt-in reports to a directory service](/guide/reporting). Both switches are
off by default and there is no default service.

| Field | Type | Default | Description |
| --- | --- | --- | --- |
| `url` | URL | — | base URL of the service; `https://` only (`http://` to a loopback address) |
| `state_file` | path | — | where the random instance keys are kept (mode `0600`); required with either report |
| `interval_hours` | integer | `6` | hours between reports (1–168), each moved by up to 10 % |
| `token_env` | string | — | environment variable with a registration token, if the service wants one |

### `[reporting.heartbeat]`

| Field | Type | Default | Description |
| --- | --- | --- | --- |
| `enabled` | bool | `false` | send the anonymous "I am alive" signal |

### `[reporting.listing]`

Everything here is **published as written**.

| Field | Type | Default | Description |
| --- | --- | --- | --- |
| `enabled` | bool | `false` | advertise this server |
| `name` | string | **required** | name in the list (1–64 characters) |
| `description` | string | `""` | up to 300 characters |
| `address` | `host:port` | **required** | the public client address; the service connects to it to verify the listing |
| `tls` | bool | `true` | whether that port speaks TLS |
| `website` | URL | — | `https://…` |
| `contact` | string | — | public contact |
| `tags` | strings | `[]` | up to 8 (lowercase letters, digits, `-`) |

## `[plugins]` — optional {#plugins-optional}

WASM plugin host. See [WASM Plugins](/guide/plugins).

| Field | Type | Default | Description |
| --- | --- | --- | --- |
| `dir` | path | **required** | directory scanned for `*.wasm` at startup (sorted filename order) |
| `fuel` | int | `5000000` | per-hook-call instruction budget |
| `max_memory` | int | `16777216` | per-instance linear-memory cap, bytes |
| `expose_private_messages` | bool | `false` | feed user-to-user DMs to the `ferrix_on_private_message` hook (a privacy decision — off unless you opt in) |
| `expose_typing` | bool | `false` | feed typing notices to the `ferrix_on_tagmsg` hook too; those between two users need `expose_private_messages` as well |
| `state_dir` | path | *unset* | directory for host-managed per-plugin KV state files; unset → in-memory only |
| `tick_secs` | int | `0` | seconds between `ferrix_on_timer` calls; `0` disables the tick (as does no plugin exporting the hook) |
| `grants` | table | `{}` | per-plugin capability grants, plugin name → list of capability names; deny-by-default (see below) |
| `config` | table | `{}` | per-plugin operator settings, plugin name → string table, read back through `ferrix.config_get`; a `"$env:NAME"` value is read from the environment |
| `on_missing_grants` | string | `"refuse"` | a plugin whose manifest requests ungranted capabilities is `"refuse"`d, or loaded with the granted subset (`"degrade"`) |
| `http` | table | `{}` | plugin name → host names it may reach with `ferrix.http_request` (needs the `http` grant) |
| `bots` | table | `{}` | plugin name → `{ nick, realname, channels, reconnect, offered_in }` bot pseudo-client (needs the `bot` grant); `reconnect` (default `true`): it comes back after it was disconnected; `offered_in` (default `[]`): masks of the channels whose operators may bring it in — [guide](/guide/channel-bots) |

Capability names for `grants`: `send_notice`, `send_message`, `kick`, `mode`,
`topic`, `kline`, `gline`, `connect`, `squit`, `http`, `bot`. An
unrecognised name is logged and ignored. Grants are re-applied to the
running plugins on `REHASH` (a removed grant is revoked immediately). Grant the
narrowest set that does the job — `kline` bans a hostmask and disconnects
everyone it matches.

```toml
[plugins.grants]
"20-modbot" = ["send_notice", "kick", "mode"]

[plugins.config."20-modbot"]
report_channel = "#ops"
threshold = "5"
```

## `[[links]]` — optional, repeatable {#links-optional-repeatable}

S2S peer definitions. See [Federation](/guide/federation).

| Field | Type | Default | Description |
| --- | --- | --- | --- |
| `name` | string | **required** | peer's advertised `server.name`; must match at handshake |
| `connect` | `host:port` | *unset* | peer's `link_bind`, by name or address (`irc.example.org:6666`, `[2001:db8::1]:6666`). A name is resolved for each attempt; omit for accept-only links |
| `fingerprint` | string | **required** | peer TLS cert SHA-256, lowercase hex (`ferrixd fingerprint`) — pinned |
| `next_fingerprint` | string | *unset* | successor pin for a [planned rotation](/guide/federation#planned-rotation-overlapping-pins): accepted alongside `fingerprint` until `rotation_ends`, instead of it afterwards. Requires `rotation_ends` |
| `rotation_ends` | UTC timestamp | *unset* | end of the transition, e.g. `2026-12-31T00:00:00Z` (TOML datetime or string; must be UTC). Requires `next_fingerprint` |
| `password` | string | **required** | shared link secret, compared in constant time |
| `protocol` | string | `"ferrix"` | wire protocol on this link: `"ferrix"` (native) or `"ts6"` (charybdis-family bridge, e.g. solanum) |
| `services` | list of strings | `[]` | names of the services servers behind this link that may [log users in and out](/guide/federation#services-on-the-ts6-side). Their accounts are called `<account>@<first name in the list>` here. Without it, no server can log our users in |

## What `REHASH` reloads

`SIGHUP` does the same ([signals](/reference/cli#signals)).

| Reloadable at runtime | Restart required |
| --- | --- |
| `[[accounts]]`, `[[operators]]`, `[[operator_classes]]`, `[[bans]]`, `[[webirc]]`, `[[services]]`, `[nicks]`, `[dns]`, `[dnsbl]`, `[proxy]`, `[account_registration]`, `[multiclient]`, `[calls]`, `[e2ee]`, `[link_previews]`, `[webpush]`, `[passkeys]`, `[external_auth]`, `[filehost]` limits and `encryption`, `[plugins.grants]`, `server.motd`, `server.password`, `server.admin_*`, `[tls]` certificate/key, `post_quantum` and `hsts_max_age_secs`, `[tls.acme]`, `[updates]`, `[reporting]`, `nick_changes` and its window, `[[links]]` definitions | listener bind addresses, the rest of `[limits]`, `[persistence]`, `[metrics]`, `[web]`, `[admin]`, `[control]`, `[filehost.storage]`, the rest of `[plugins]` ([settings of single plugins](/guide/plugins#without-a-restart) apply when the plugin is loaded or replaced), `sid`, `cloak_key`, `casemapping` |

`[tls]` certificate/key reload is live for every TLS listener (no dropped
connections; a bad PEM leaves the previous material armed). A changed
`post_quantum` applies the same way: to every handshake after the reload
(listeners and outbound links), while connections already up keep the
group they negotiated.

`[[links]]` after a `REHASH`:

- operator `CONNECT` (and `ferrixd ctl connect`) uses the refreshed
  definitions immediately, so a newly added link can be dialled at once;
- the boot-time auto-dial loops pick up an edited address, fingerprint or
  certificate on their next attempt, and stop for links removed from the
  file — but `REHASH` never *starts* a loop for a newly added link;
- the **inbound** link listener (`link_bind`) matches each connecting peer
  against the refreshed definitions, so a newly added peer (accept-only or
  not) can link in at once, and a removed peer — or one with a changed
  fingerprint or password — is judged by the new file on its next attempt.
  Links already up are not dropped; `SQUIT` a removed peer to cut it off.
- every `[[links]]` block is validated as a unit (pins, rotation window,
  no pin shared by two links); one invalid block fails the whole `REHASH`
  and the previous pins stay in force.

Runtime switches (`ferrixd ctl set …`, the admin dashboard) override the
file across `REHASH` until reset with `default`.

## Complete annotated example

The exact file `ferrixd gen-config` writes:

<<< @/../ferrixd.example.toml{toml}
