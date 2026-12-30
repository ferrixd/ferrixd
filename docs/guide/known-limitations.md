# Known Limitations

The technical limits and known gaps of ferrixd, collected in one place.
Each entry links to the page with the details and, where work is planned,
to the GitHub issue that tracks it. This page describes **1.18.0**; it is
reviewed with every minor release.

For the maturity of each feature see [Feature Maturity](/reference/maturity);
for every configurable bound see [Limits & Defaults](/reference/limits).

## Persistence and SQLite

- **Delivered is not durable.** History is written behind the client's
  request, independently of delivery: a recipient may already have a
  message that is not yet committed. A crash
  or `kill -9` loses messages that were accepted but not yet committed —
  normally a few milliseconds of traffic, more while the disk is slow or
  the database is locked. A clean stop waits only 2 s (compiled in);
  `ferrixd ctl drain --wait` exits 0 only once everything accepted before
  its barrier is committed — exit code 3 means a timeout, 4 that writes
  were given up on during the drain; a batch that failed earlier shows
  only in `ferrixd_persist_failed_total` (traffic from linked servers that arrives later is
  not covered).
  [Persistence & Durability](/guide/persistence)
- **The write queue is unbounded.** If the disk cannot keep up for long,
  memory grows; a batch that still fails after its retries (about a minute while the database is locked, about 16 s for an immediate error such as a full disk) is
  dropped and counted (`ferrixd_persist_failed_total`).
- **Not an archive.** The history table keeps an ID window of
  `[persistence] retain_messages` rows (default 100,000; an ID window, not
  a row count, so after redactions or erasures fewer rows remain), pruned
  at startup and while running. Only `load_limit` (5,000) rows are loaded
  back at a start, and `CHATHISTORY` serves the in-memory rings
  (`history_len`, 500 per target); `SEARCH` covers the whole table.
  `retain_messages = 0` keeps everything, at the disk and restart cost
  measured in [Benchmarks](/internals/benchmarks#sqlite-archive).
  [Message History](/guide/history#retention-on-disk)
- **One server, one file.** There is no replication, no shared database
  between linked servers and no failover. Each server has its own history.
- **No encryption at rest.** The SQLite database holds messages, accounts
  and metadata in plaintext (passwords as hashes).
  [Encryption & Trust Model](/guide/encryption)
- **Large archives cost time.** Search, restart and disk use up to 10
  million messages are measured in
  [Benchmarks](/internals/benchmarks#sqlite-archive); nothing larger has
  been tried.
- **Not everything is persisted.** Read markers, upload tokens, password reset
  codes, `MONITOR` and `SILENCE` lists, live sessions and calls, and the modes
  of unregistered channels start over after a restart.
- **Some history is per server.** `CHATHISTORY` can only backfill what this
  server recorded, so messages and reactions sent during a split are missing on
  the other side.

## Federation and TS6

- **Tree topology only.** Active links never form a cycle, so every hub is a
  single point of failure for the servers behind it. Standby links take over
  only after a split, on their next attempt (about 30 s after the previous
  one ended).
  [Federation → Redundancy and availability limits](/guide/federation#redundancy-and-availability-limits)
- **Wall clocks matter for channels.** Channel conflicts after a split are
  resolved by creation timestamps from each server's clock; run NTP. The
  protocol's Lamport field is not used yet. [ADR 0005](/adr/0005-federation-model)
- **Same settings network-wide.** `casemapping` and `cloak_key` must match on
  every server; with an SFU, every server must use the same deployment.
- **Server-local state.** Upload tokens and `ACCOUNT TOKEN REVOKE` apply to
  one server only; `&` channels never cross links.
- **Central login.** The bundled web client cannot get a token for
  `OAUTHBEARER`. The directory is asked by a simple bind over `ldaps://`: no
  search, no groups, no StartTLS. Sessions stay open when somebody is disabled
  centrally. `REGISTER` stays open beside it, so somebody else can take a name
  first, unless you close it (`ferrixd ctl set registration off`). [Central login](/guide/accounts#central-login)
- **TS6 bridge scope.** `TAGMSG` (client tags, reactions), `REDACT`,
  `RENAME`, `SETNAME` and `GLINE` are dropped at the bridge, multi-line
  messages cross it as single lines (`SMULTI` is dropped); messages lose their origin `msgid` and `server-time`. The
  local `sid` must be TS6-shaped. Channel modes only one side knows are not
  enforced on the other, and a nick collision may disconnect both users.
  Only solanum is tested. Services there can log users of this side in
  (since 1.18), but not with SASL, and their accounts have no profile here.
  [Server Compatibility → TS6 servers](/reference/server-compatibility#ts6-servers)
- **Mixed versions** link with each other within 1.x, but releases before
  1.12 can disagree about a channel after a netsplit, and a feature works
  only if every server on the path knows it.
  [Server Compatibility → Rolling updates](/reference/server-compatibility#rolling-updates)
- **Crossing changes with older or TS6 servers.** If two operators on two
  servers set different topics, keys or limits for the same channel within the
  time a frame needs to cross, the servers agree on one of them since 1.17. On
  a link to a TS6 server, and on some links to an older server, each
  server keeps the other's until the next change or relink.
  [S2S protocol → Crossing changes](/reference/s2s-protocol#crossing-changes)
- **Merged channels can bring a removed ban back.** After a split, a ban or
  mode removed on one side returns if the other side still had it
  ([Federation → Nick collisions](/guide/federation#nick-collisions)). Lists
  merged past their size limit keep only what fits on each server.

## Clients and compatibility

- **Drafts change.** Fourteen negotiated capabilities follow IRCv3 drafts or
  an unmerged proposal; their behaviour follows upstream and may change.
  [Capability matrix](/reference/capabilities#capability-matrix)
- **Vendor features need ferrixd-aware clients.** Calls (`ferrix.chat/calls`)
  and encrypted uploads are usable in the first-party web client; other
  clients cannot join calls and see encrypted uploads as links (opened by
  the viewer page only while the web client is served). [Encrypted
  messages](/guide/encryption#end-to-end-encryption-of-messages) show a placeholder in
  other clients.
- **Some lengths are not advertised.** User names are cut to 10 characters, and
  no ISUPPORT token says so.
- **Third-party upload clients** cannot upload while
  `[filehost] encryption = "required"` (the default) unless they implement
  the encrypted container; they get `415`.
  [File Uploads](/guide/uploads#end-to-end-encryption)
- **`CAP REQ` is all-or-nothing**, as the spec requires: one unknown token
  rejects the whole request.
- **Clients differ in what they show.** Which features WeeChat, Irssi,
  HexChat, Halloy and The Lounge support against ferrixd is listed in
  [Client Compatibility](/reference/client-compatibility).
- **Metadata has no history.** `METADATA <target> SYNC <since>` returns every
  subscribed key, not only those changed since, because ferrixd does not record
  when a key changed. [Metadata](/reference/commands#metadata)

## Web client, media and browsers

- **Modern browsers only**: Chrome and Edge 111, Firefox 121, Safari 16.4 or
  later. What each can do is in
  [Browser Compatibility](/reference/browser-compatibility).
- **Phones.** Tests emulate them; no release has been tested systematically on
  a physical one. Android browsers cannot share a screen, and iOS pauses the
  camera when the app is not in front.
- **End-to-end encrypted calls** need WebRTC encoded transforms (current
  Chrome, Edge, Safari, Firefox); encrypted mesh and 1:1 video use VP8 only.
- **Screen-share audio** depends on the browser: Chromium shares tab audio
  (system audio on Windows and ChromeOS); Firefox and Safari share none.
- **Calls** need TURN for many NAT setups, keep mesh calls small
  (`mesh_max_participants`, default 4), and have no recording. Their
  [quality](/reference/media-quality) was measured on emulated networks, not
  in the field, and without an SFU.
- **Passkeys** need WebAuthn in a secure context (HTTPS) and an origin
  listed in `[passkeys] origins`.
- **Web Push** needs the browser's push service (it is not available in
  every browser or private mode) and the opt-in in each browser. On the iPhone
  and iPad it works only in the installed app.
- **The ignore list** of the web client is kept in each browser and does not
  follow the account.
- **Notifications on Android** go through the service worker, as Chrome there
  requires; this is tested in a desktop browser, not on a phone.
- **Accessibility.** Calls have no captions, images no descriptions, and no
  screen reader has been used to test the client yet.
  [Accessibility](/guide/accessibility#known-limitations)

## Encryption and privacy

- **Messages are readable for the server** and its operator, including direct
  messages and their history, unless a conversation is
  [encrypted end to end](/guide/encryption#end-to-end-encryption-of-messages).
- **Encrypted uploads** hide files from the upload store, not from the chat
  server: the link with its key is in a chat message (unless that is encrypted).
- **E2EE call keys** can be substituted by a malicious server unless
  participants compare the safety code.
- **Encrypted messages** are experimental and off by default. New devices see no
  older messages, a conversation can have at most 80 devices, and mentions in encrypted
  channels cause no push. Nobody independent has reviewed the design.
  [Threat model](/internals/message-encryption#threat-model)
- **A message to an account that is away waits on one server**: the one the
  sender uses. History is not copied between linked servers.
- **No independent security audit** has been done yet; one is
  [prepared](/internals/security-assessment), not commissioned.
  [Security Reviews](/internals/security-reviews)

Details: [Encryption & Trust Model](/guide/encryption).

## Performance and benchmarks

The published numbers are narrow measurements, not capacity guarantees:

- **~100k connections** were measured with **mostly idle, plaintext**
  connections from 4 loopback source addresses on one 8-core / 31 GB Linux
  host, with the generator on the same machine and `max_clients_per_ip`
  raised; 99.7 % registered. Real deployments use TLS, which adds on the
  order of tens of KB per connection; it is measured only up to 10,000
  connections ([#109](https://github.com/ferrixd/ferrixd/issues/109),
  [Benchmarks](/internals/benchmarks#tls-and-connection-density)).
  [`loadtest/`](https://github.com/ferrixd/ferrixd/tree/main/loadtest)
- **Latency figures** from the `traffic` mode come from a 4-CPU container
  running a debug build on the same host as the generator; they show
  relative behaviour, not production latency.
- **CI compares, it does not measure capacity.** Every change is compared
  with its base on a shared runner, which finds large regressions only
  ([Regression checks](/internals/benchmarks#regression-checks-in-ci)). The
  72-hour soak on dedicated hardware has not been run
  ([#111](https://github.com/ferrixd/ferrixd/issues/111)).
- **Plugins** run in an interpreter, synchronously, on the path of the event
  they filter; see the
  [budget recommendation](/internals/benchmarks#budget-recommendation).
- **Capacity figures** come from one shared 4-vCPU host with the load
  generator beside the server, up to 10,000 users; larger numbers are
  extrapolated. [Capacity Planning](/guide/capacity-planning)

## Plugins

- **Fail-open.** A plugin that traps or runs out of fuel lets the event
  through; a broken moderation plugin does not block spam.
- **Memory is lost when a plugin is replaced** at runtime; only its key-value
  store goes on, and no hook tells the plugin beforehand.
  [What stays](/guide/plugins#without-a-restart)
- **Some settings need a restart**: the directory, the fuel, the timer and
  what is exposed to plugins.
- **SDK 1.0.0 is GPL-3.0-or-later.** From 1.1.0 on the SDK has ferrixd's
  license.
  [What that means](/guide/plugin-development#the-sdk)
- **Catalog plugins are not audited.** Most have to be built from source, and an
  entry says only that the plugin was tried with the version it names.

## Operations and documentation

- **Documentation per version** exists from 1.9 on, for the last release of
  each minor line. Texts of older versions are not corrected afterwards.
- **Monitoring** covers one server at a time: the dashboard and alert rules
  have no network-wide view.
- **Release artifacts** are built for 13 targets, and most are used on their
  platform before a release is published. Which ones are not, and why, is in
  [Installation](/guide/installation).
- **Reporting** has a protocol and a client, but there is no public
  directory service yet. [Server Listing & Reporting](/guide/reporting)
- **The PROXY protocol** is not accepted on the listener for server links.
- **External ACME accounts and `dns-01`** are tested with a simulated CA only.
  [TLS](/guide/tls#dns-01)
- **The open-file limit** is not raised by the server; set it in the service
  definition. [Production Deployment](/guide/deployment#system-requirements)
- **Support window.** Only the latest minor release receives general bug
  fixes; superseded minor lines get security and data-loss fixes for 90
  days after their successor. See the
  [release and support policy](/internals/release-policy#supported-versions).
