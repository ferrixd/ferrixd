# Metrics

The Prometheus catalogue served at `[metrics].bind` (`/metrics`, text
exposition format `0.0.4`). Setup, a ready-made Grafana dashboard and alert
rules: [Monitoring with Prometheus & Grafana](/guide/monitoring).

## Gauges

Read live at scrape time.

| Metric | Help |
| --- | --- |
| `ferrixd_clients` | Currently connected clients |
| `ferrixd_channels` | Currently existing channels |
| `ferrixd_draining` | 1 while a drain refuses new connections |
| `ferrixd_persist_pending` | Operations accepted for persistence but not yet committed (only with `[persistence]`) |
| `ferrixd_database_bytes` | Size of the SQLite database file (only with `[persistence]`; since 1.13) |
| `ferrixd_database_wal_bytes` | Size of its write-ahead log (only with `[persistence]`; since 1.13) |
| `ferrixd_start_time_seconds` | When the server started, Unix time (since 1.13) |
| `ferrixd_build_info{version}` | Always 1; the label names the running version (since 1.13) |

## Counters

Monotonic since process start.

| Metric | Help | Incremented when |
| --- | --- | --- |
| `ferrixd_connections_total` | Connections accepted | a connection reaches the session loop — i.e. past the D-line check, the per-IP throttle, and (on the TLS listener) the handshake, but before registration |
| `ferrixd_commands_total` | Commands dispatched | any client command is dispatched |
| `ferrixd_messages_total` | Messages relayed | a local client sends a PRIVMSG/NOTICE with a text |
| `ferrixd_lines_sent_total` | Lines written to local clients | a line was written to a client's socket: every recipient of a message counts, and so do replies (since 1.13) |
| `ferrixd_bytes_sent_total` | Bytes of those lines | as above; before TLS and WebSocket framing (since 1.13) |
| `ferrixd_sendq_drops_total` | SendQ-overflow disconnects | a client is dropped with `SendQ exceeded` |
| `ferrixd_flood_disconnects_total` | Excess-flood disconnects | a client has more input waiting than `recv_queue` lines or 256 KiB (`Excess Flood`). Sending faster than `recv_rate` alone only makes it wait |
| `ferrixd_registration_timeouts_total` | Registration-timeout disconnects | an unregistered connection exceeds `registration_timeout_secs` |
| `ferrixd_persist_enqueued_total` | Operations accepted for persistence | a message, redaction, rename or DM erasure is queued (only with `[persistence]`) |
| `ferrixd_persist_committed_total` | Operations committed to the database | the writer's transaction commits |
| `ferrixd_persist_failed_total` | Operations given up on after retries (lost) | the writer exhausts its retries (about a minute), or hits a non-transient error (e.g. a corrupt file) |

The three disconnect counters correspond one-to-one to the
[DoS controls](/internals/security#dos-controls) and to identically-worded
log lines — metrics and logs always agree on why a client left.

## Histograms

| Metric | Help |
| --- | --- |
| `ferrixd_command_duration_seconds` | Command handler latency, per command |

`ferrixd_command_duration_seconds` is a per-command histogram of how long the
handler took, carrying a `command` label. Buckets (seconds): `5e-05`, `0.0001`,
`0.00025`, `0.0005`, `0.001`, `0.005`, `0.025`, `0.1`, `+Inf`; the usual
`_bucket`, `_sum`, and `_count` series are emitted. Label cardinality is
**bounded**: unknown or unhandled verbs collapse to `command="other"`, so a
client sending arbitrary command names cannot inflate the series set.

## Plugin counters

Emitted only when the [WASM plugin host](/guide/plugins) has plugins loaded,
one series per plugin (`plugin` label, the file stem):

| Metric | Help |
| --- | --- |
| `ferrixd_plugin_calls_total` | Plugin hook invocations |
| `ferrixd_plugin_blocks_total` | Events blocked by a plugin (veto hooks only — an observe-only hook's return value is discarded and never counted) |
| `ferrixd_plugin_traps_total` | Plugin traps and fuel exhaustions |

`ferrixd_plugin_traps_total` is the one to alert on: the host fails **open**,
so a trapping plugin quietly stops enforcing whatever policy it was loaded for
while everything else keeps working.

```text
increase(ferrixd_plugin_traps_total[15m]) > 0
```

`ferrixd_plugin_actions_total{plugin,action}` counts every action the
server applied for a plugin (`kline`, `gline`, `connect`, `squit`, `http`,
`bot_join`, `bot_part`, `bot_say`, `bot_commands`,
`bot_workflow`, …).

Label cardinality is bounded by the number of `.wasm` files in `[plugins].dir`.

## Federation

Since 1.13.

| Metric | Type | Help |
| --- | --- | --- |
| `ferrixd_link_up{peer}` | gauge | 1 while the configured link is established, 0 while it is not; one series per `[[links]]` entry |
| `ferrixd_links` | gauge | Directly linked servers |
| `ferrixd_remote_servers` | gauge | Servers reachable behind the direct links |
| `ferrixd_remote_users` | gauge | Users on linked servers |

## Process

Since 1.13, on Linux and Android only (read from `/proc`). The names are the
ones Prometheus client libraries use, so generic process dashboards work.

| Metric | Type | Help |
| --- | --- | --- |
| `process_cpu_seconds_total` | counter | User and system CPU time spent |
| `process_resident_memory_bytes` | gauge | Resident memory |
| `process_open_fds` | gauge | Open file descriptors (one per connection, plus a few) |
| `process_max_fds` | gauge | The descriptor limit (`LimitNOFILE`, `ulimit -n`) |

## TLS

| Metric | Type | Help |
| --- | --- | --- |
| `ferrixd_tls_cert_not_after_seconds` | gauge | `notAfter` of the served certificate (Unix time); updated on every reload. Absent when unknown |

## Update check and reporting

Since 1.13, for the [update check](/guide/updates) and [reporting](/guide/reporting).

| Metric | Type | Help |
| --- | --- | --- |
| `ferrixd_update_available{latest,security}` | gauge | 1 while a newer release exists. Absent before the first successful check |
| `ferrixd_update_last_check_seconds` | gauge | Last successful update check (Unix time). Absent before the first one |
| `ferrixd_update_check_failures` | gauge | Failed update checks since the last success. Absent while the check is off |
| `ferrixd_report_last_success_seconds{kind}` | gauge | Last report the directory service accepted (Unix time, 0 = none yet). Absent while the report is off |

## Labelled counters

Feature counters with one label, emitted once the first event happens.
The label values come from your configuration or are fixed, never from
clients, so the series count is bounded.

| Metric | Label | Help |
| --- | --- | --- |
| `ferrixd_dnsbl_lookups_total` | `zone` | DNSBL lookups performed |
| `ferrixd_dnsbl_hits_total` | `zone` | addresses found listed |
| `ferrixd_dnsbl_timeouts_total` | `zone` | lookups that exceeded `timeout_ms` (counted as not listed) |
| `ferrixd_dnsbl_skipped_total` | `reason` | checks skipped (`inflight`: the `max_inflight` cap was reached) |
| `ferrixd_reports_total` | `report` | [reports](/guide/reporting) to the directory service, by kind and outcome: `heartbeat_sent`, `heartbeat_failed`, `listing_sent`, `listing_failed` (since 1.13) |
| `ferrixd_webpush_total` | `outcome` | Web Push requests: `delivered` (2xx), `gone` (404/410: removing the subscription is attempted; if the database deletion fails it stays registered and is retried at its next push), `failed` (anything else, incl. refused or unreachable endpoints), `dropped` (more than 256 pushes pending) |

A rising timeout rate means a list is slow or unreachable — connections are
then admitted unchecked for that list.

## Endpoint behavior

- Plain HTTP/1.1, hand-rolled responder — every request path returns the
  same `200 OK` body with `Content-Type: text/plain; version=0.0.4`, then
  the connection closes.
- **No authentication, no TLS** on this endpoint by design — bind it to
  loopback or a private interface only.

## Useful queries

```text
# connect rate (attacks show up here first)
rate(ferrixd_connections_total[1m])

# messages per second, and the lines they turn into
rate(ferrixd_messages_total[5m])
rate(ferrixd_lines_sent_total[5m])

# who is absorbing abuse: flood-kills vs sendq drops vs registration stalls
rate(ferrixd_flood_disconnects_total[5m])
rate(ferrixd_sendq_drops_total[5m])
rate(ferrixd_registration_timeouts_total[5m])

# population trend
ferrixd_clients

# p99 handler latency per command (needs a scrape range)
histogram_quantile(0.99, sum by (le, command) (rate(ferrixd_command_duration_seconds_bucket[5m])))
```
