# Observability

ferrixd exposes three windows into a running server: **Prometheus metrics**,
**structured tracing logs** (human-readable or JSON), and the
**`ferrixd check`** validator for catching problems before they're running
problems. For a live look without any of that, there is
`ferrixd ctl status` and the [admin dashboard](/guide/web-client#admin-dashboard).

## Prometheus metrics

Enable the endpoint in the config:

```toml
[metrics]
bind = "127.0.0.1:9090"
```

Scrape `http://127.0.0.1:9090/metrics` — standard text exposition format,
no dependencies, no auth (**so bind to loopback** or a private interface
and let your Prometheus reach it there).

```yaml [prometheus.yml]
scrape_configs:
  - job_name: ferrixd
    static_configs:
      - targets: ["127.0.0.1:9090"]
```

What you get (full catalogue with types: [Metrics reference](/reference/metrics)):

| Metric | Watch it for |
| --- | --- |
| `ferrixd_clients` | people connected to this server; a drop is a mass disconnect. After a netsplit `ferrixd_remote_users` drops instead |
| `ferrixd_channels` | channel count |
| `ferrixd_connections_total` | accept rate; spikes = connect flood |
| `ferrixd_commands_total` / `ferrixd_messages_total` | traffic shape |
| `ferrixd_lines_sent_total` | delivery throughput: one message to 100 members is 100 lines |
| `ferrixd_link_up` | a configured link that is down reads 0 |
| `ferrixd_persist_pending` / `ferrixd_persist_failed_total` | a disk that cannot keep up / messages lost to the archive |
| `ferrixd_sendq_drops_total` | clients too slow to drain their queue |
| `ferrixd_flood_disconnects_total` | clients that kept sending faster than allowed — abuse or a broken bot |
| `ferrixd_registration_timeouts_total` | connect-and-stall behavior, port scans |
| `ferrixd_command_duration_seconds` | per-command handler latency (histogram, `command` label) |
| `ferrixd_tls_cert_not_after_seconds` | certificate expiry — alert well before it (renewal broken?) |
| `ferrixd_plugin_traps_total` | a plugin that traps has stopped enforcing its policy (fail-open) |
| `ferrixd_dnsbl_*_total` | blocklist lookups, hits, timeouts and skips per zone |

The three `…_total` disconnect counters map one-to-one to the
[DoS controls](/internals/security#dos-controls): SendQ overflow, too
much waiting input ("Excess Flood"), and registration timeout. A healthy
server shows them near zero; a server under attack shows you which control
is absorbing it.

### Dashboard and alerts

The repository ships a Grafana dashboard and Prometheus alert rules for
these metrics: see [Monitoring with Prometheus & Grafana](/guide/monitoring).

## Logging & tracing

ferrixd logs through [`tracing`](https://docs.rs/tracing) with
**per-connection spans**: every log line produced while handling a
connection carries that connection's context (remote address, nick once
registered), so one misbehaving client can be followed through the log
without grepping for guesses.

Control verbosity with the standard `RUST_LOG` grammar, either via the
environment or the CLI (the flag wins) — or change it on a running server
without a restart: `ferrixd ctl log-level "info,ferrixd::link=debug"`.

```sh
ferrixd --log info
ferrixd --log debug                       # verbose: per-command detail
ferrixd --log "info,ferrixd::link=debug"  # module-targeted: debug S2S only
```

Format and color:

```sh
ferrixd --log-format pretty     # human-friendly multi-line (development)
ferrixd --log-format compact    # terse single lines
ferrixd --log-format full       # default
ferrixd --log-format json       # one JSON object per line, for log pipelines
ferrixd --color never           # for log shippers that dislike ANSI
```

The same defaults can live in the config file, so a container or unit file
needs no flags (the flags still win):

```toml
[logging]
format = "json"
filter = "info,ferrixd::link=debug"
```

### JSON logs

`json` writes exactly one object per line to stdout — the startup banner is
replaced by a `server.start` event so the stream stays machine-readable.
Event fields are flattened to the top level next to `timestamp`, `level`,
`message` and `target`:

```json
{"timestamp":"2026-12-01T14:15:54.88Z","level":"INFO","message":"S2S link established","event":"link.up","peer":"hub.example","sid":"1AB","protocol":"ferrix","target":"ferrixd::link"}
```

Key events carry a stable **`event`** field, so a pipeline can match on it
instead of on the human-readable `message` (which may be reworded):

| `event` | Level | Fields |
| --- | --- | --- |
| `server.start` | info | `version`, `server`, `network`, `sid`, `tls_bind`, `dev` |
| `server.shutdown` | info | `cause` (`sigint`, `sigterm`, `die`, `restart`) |
| `server.restart` / `server.reexec` | warn / info | `oper` / `exe` |
| `nick.forced` | info | `peer`, `old`, `new`, `reason` |
| `control.command` / `control.denied` | info / warn | `cmd`, `args` (passwords redacted) |
| `server.drain` | warn | `grace_secs` |
| `settings.changed` | info | `key`, `value` — a runtime switch was set |
| `backup.taken` | info | `file`, `guaranteed_row` |
| `admin.login` / `admin.login_failed` | info / warn | `peer`, `name` |
| `admin.command` | info | `admin`, `cmd` |
| `web.auth_failed` | warn | `peer` — a wrong password for an upload |
| `multiclient.attach` / `multiclient.detached` / `multiclient.expired` | info | `peer`, `nick`, `connections` / `nick` / `count` |
| `account.registered` / `account.verified` / `account.dropped` | info | `account` (`peer`, `verified` on registration; `service` if a central login made it) |
| `account.removed` | info | `account` (taken out of `[[accounts]]`, noticed by `REHASH`) |
| `account.load_failed` | error | `err`, `loaded` (how many stored accounts could be read; the others are missing) |
| `account.verification_failed` | warn | `account`, `err` |
| `account.expired` | info | `count` |
| `account.drop_pending` | warn | `count` — dropped accounts whose rows could not be deleted from the database yet; it is retried |
| `account.reset_requested` / `account.password_reset` / `account.reset_failed` | info / info / warn | `account`, `peer` / `account` / `account`, `err` (the mail was not sent) |
| `external.denied` | debug | `service` (`oauth`, `ldap`), `peer`, `why` — a wrong token or password |
| `external.no_account` | info | `service`, `account`, `peer`, `why` — the [central login](/guide/accounts#central-login) vouches for somebody who gets no account here |
| `external.unavailable` | warn | `service`, `err` — a login could not be checked |
| `account.oper_change` | info | `oper`, `account`, `change` |
| `service.up` / `service.rejected` | info / warn | `peer`, `service`, `distribution` |
| `connection.accepted` | debug | `peer` |
| `connection.rejected` | info/debug | `peer`, `cause` (`dline`, `kline`, `per_ip_limit`, `dnsbl`), `reason` |
| `connection.closed` | info | `peer`, `elapsed`, `reason` |
| `oper.up` / `oper.failed` | info / warn | `oper`, `mask` |
| `oper.kill` / `oper.override` | info / warn | `oper`, `target`, `reason` / `oper`, `channel`, `change` (`SAMODE`, `SAJOIN`) |
| `ban.added` / `ban.removed` / `ban.expired` | info | `kind` (`kline`, `gline`, `dline`), `mask`; `oper` unless it expired; `reason`, `affected` when added |
| `channel.bot_added` / `channel.bot_removed` | info | `channel`, `nick`, `by` — a channel operator changed the [bots](/guide/channel-bots) |
| `channel.oper_change` | info | `oper`, `channel`, `change` — an operator changed a registration |
| `rehash` | info / warn | `oper`, `ok`, `err` |
| `server.rehash` / `server.rehash_failed` | info / error | `cause` (`sighup`), `err` |
| `config.warning` | warn | the message says which setting works but is probably not meant |
| `tls.reload` | info | `cause` (`file_change` when the watcher installed it), `cert` |
| `tls.reload_failed` | warn | `cert`, `err` |
| `tls.acme_issued` / `tls.acme_failed` / `tls.acme_placeholder` | info / warn / warn | `domains` / `err`, `retry_secs` |
| `tls.acme_cleanup_failed` | warn | `domain`, `err` — the DNS record is still there |
| `update.available` | info / warn | `latest`, `security` (warn when a newer release fixes a security problem) |
| `update.check_failed` | debug | `err` |
| `reporting.on` / `reporting.off` | info | `kind` (`heartbeat`, `listing`), `url` |
| `reporting.identity` | info | `kind` — a random instance ID was made |
| `reporting.sent` / `reporting.failed` | debug / warn | `kind`, `err` (`failed` is `warn` once per outage, then `debug`) |
| `link.up` / `link.down` | info | `peer`, `sid`, `protocol` |
| `link.tls` | info | `peer`, `kx` (the key exchange group) |
| `link.pin_rotation` | info | `peer` — it presented the certificate of `next_fingerprint` |
| `link.sendq_exceeded` / `link.backpressure_timeout` | warn | `peer` — it reads too slowly; the first one closes the link |
| `services.refused` | warn | `peer_sid`, `sid`, `uid` — a server that is not in the link's `services` tried to log a user in or out, or used a name that is not its own |
| `link.line_too_long` | warn | `peer`, `bytes` — the line was dropped |
| `link.writer_stalled` | warn | — a closed link did not finish writing within 5 s |
| `calls.group_started` / `calls.group_ended` | info | `call`, `mode` / `call`, `reason` |
| `calls.moderated` | info | `call`, `action` |
| `calls.offered` / `calls.answered` / `calls.ended` | debug | `call` (`reason` when it ended) — 1:1 calls |
| `calls.ban_limit` | warn | `evicted` — a call's ban list is full, its oldest entries dropped out |
| `calls.relay_unavailable` | error | — `relay_only` is on, but there is no TURN server to offer |
| `calls.sfu_error` | warn | `method`, `attempt`, `status` or `error` |
| `calls.sfu_retry_dropped` | debug | `method` — a newer decision replaced the failed request |
| `filehost.upload` / `filehost.purge` | info | `id`, `account`, `mime`, `size` / `purged` (expired files) |
| `filehost.discard_failed` / `filehost.discard_unrecorded` | warn | `id`, `error` — a refused upload is still in the store; after the first it is deleted later |
| `webpush.register` / `webpush.gone` | info | `account` — a subscription was added / has ended at the push service |
| `plugin.trap` | warn | `plugin`, `err` |
| `plugin.action` | warn | `plugin`, `action` (`gline`/`connect`/`squit`), `detail`, `outcome` |
| `plugin.changed` | info | `plugin`, `op` (`load`, `reload`, `unload`) — without a restart |
| `plugin.revoked` / `plugin.refused` | warn / error; warn without a restart | `plugin`, `capability` / `err` (`op` without a restart) |
| `plugin.hook_ignored` | warn | `plugin` — an export with a hook's name that is not one, or has the wrong signature |
| `plugin.bot_up` / `plugin.bot_down` | info | `plugin`, `nick` / `reason` |

These names are part of the 1.x stability promise; new events and fields
may be added.

Under systemd, plain stdout logging lands in the journal:

```sh
journalctl -u ferrixd -f
```

The log is for the operator of the machine. IRC operators can have
[server notices](/guide/operators#server-notices) instead.

Notable events at `info` and above include listener startup, S2S link
establishment/loss (with peer names), plugin loads and traps, `OPER`
attempts, K/D-line hits, and every disconnect with its reason.

## `ferrixd check` — the third pillar {#ferrixd-check-the-third-pillar}

Observability starts before startup. `check` loads the config **and**
builds the TLS material, then prints a colorized summary of exactly what a
`run` would start: listeners, limits, accounts/operators/bans counts,
persistence, metrics, links, plugins.

```sh
ferrixd -c /etc/ferrixd/ferrixd.toml check
```

Non-zero exit on any problem — put it in CI and in your deploy pipeline,
and `REHASH` (or restart) only after it passes.

## Correlating the three

A worked example — "users complain about disconnects":

1. **Metrics**: `rate(ferrixd_sendq_drops_total[5m])` is climbing →
   clients aren't draining their queues.
2. **Logs**: filter for `SendQ exceeded` — the spans name the nicks and
   IPs; it's one bouncer host with a saturated uplink.
3. **Config**: decide — raise `sendq_lines` for legitimate slow consumers,
   or let the control do its job.

Every disconnect reason a control produces (`SendQ exceeded`,
`Excess Flood`, `Registration timeout`, `Ping timeout`, K-line reasons) is
both a log line and, for the first three, a metric increment — the two
views always agree.
