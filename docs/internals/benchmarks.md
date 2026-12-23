# Benchmarks

What ferrixd costs and how it behaves under load, measured for 1.11
([milestone v1.11](https://github.com/ferrixd/ferrixd/milestone/2)). Every
number on this page comes from a report in
[`loadtest/results/2026-12-22/`](https://github.com/ferrixd/ferrixd/tree/main/loadtest/results/2026-12-22),
and every report records the commit, the host and the parameters it was
made with. The [last section](#reproducing) shows how to rerun them.
What a host needs for a given number of users is in
[Capacity Planning](/guide/capacity-planning), with runs of its own.

::: warning Read these numbers as a lower bound for a real server
All runs used **one 4-vCPU cloud container** (shared Intel Xeon @ 2.1 GHz,
15 GB RAM, Linux 6.18), with the **load generator on the same host** as the
server, over loopback. So the generator's own work (TLS handshakes, parsing
every delivered line) competes with the server for the same four cores. A
dedicated server host does better on CPU-bound numbers. What these runs show
reliably is how costs *scale* and *compare*: TLS against plaintext, 1 plugin
against 8, 100,000 messages against 10 million.
:::

## Summary

| Question | Answer (this host) |
| --- | --- |
| Memory per idle connection | **19 KiB** plaintext, **29 KiB** TLS |
| CPU per connection setup (server) | **0.2–1.1 ms** plaintext, **1.4–2.4 ms** TLS (handshake included) |
| Idle connections | no measurable CPU (10,000 TLS connections held: 0.002 cores) |
| Fan-out, 1,000 members, 40 msg/s | **40,000 deliveries/s**, p50 2.9 ms, p99 6.7 ms (TLS: 9.1 ms), 0.27 cores, nothing lost |
| Slow receivers | isolated: everyone else's p99 6.0 ms while 10 slow readers fell 18–37 s behind |
| Reconnect storm, 900 clients at once | all replayed their history (100 lines each) within 1.3 s, live traffic p99 12 ms |
| SQLite archive, write throughput | 25–32k messages/s in bulk, **14k/s** while also pruning to the window |
| `SEARCH`, 1M messages | 9–34 ms idle; p50 43 ms beside 2,000 writes/s |
| Disk | **~230 bytes per message** (message, indexes, search index) |
| WASM plugin, cheap filter | **~3 µs** per message per plugin; no effect on latency at 4,000 msg/s with 8 plugins |
| WASM plugin, worst case | a plugin using its whole default fuel budget costs **6.4 ms per message** and caps the server near 155 msg/s |

## TLS and connection density

`loadtest connect` opens the connections, at most 500 setting up at once,
registers each one, holds them for 20 s and closes them. Every count ran
against a fresh server, once plaintext and once TLS (the server's self-signed
certificate; the generator offers classic X25519, not the post-quantum
hybrid groups)
([#109](https://github.com/ferrixd/ferrixd/issues/109)).

| Measured | 1,000 plaintext | 1,000 TLS | 10,000 plaintext | 10,000 TLS |
| --- | ---: | ---: | ---: | ---: |
| Server RSS, all established | 31.6 MiB | 41.7 MiB | 198 MiB | 294 MiB |
| **RSS per connection** | **19.3 KiB** | **29.7 KiB** | **19.0 KiB** | **28.8 KiB** |
| Server CPU during the ramp | 0.23 s | 1.37 s | 11.4 s | 23.8 s |
| **CPU per connection setup** | 0.23 ms | 1.37 ms | 1.14 ms | 2.38 ms |
| CPU while the connections are held idle | 0 | 0 | 0 | 0.002 cores |
| Setup rate | 769/s | 852/s | 2,535/s | 764/s |
| TLS handshake p50 / p95 / p99 | — | 78 / 161 / 188 ms | — | 201 / 437 / 563 ms |
| Registration p50 / p95 / p99 | 11 / 53 / 55 ms | 76 / 191 / 225 ms | 38 / 182 / 332 ms | 197 / 445 / 559 ms |

How to read it:

- **TLS costs about 10 KiB more per connection** (the rustls session and
  its buffers) and two to six times the setup CPU. Idle, it costs nothing
  either way.
- **Setup times are queueing, not handshake cost.** With 500 handshakes in
  flight and the generator doing the client side on the same four cores,
  each one waits for the others. The server's own CPU time per TLS setup is
  1.4–2.4 ms. The rise from 1,000 to 10,000 connections, in both modes, is
  contention on the shared host.
- **The TCP connect p95 of about 1 s** in every run (not in the table) is
  the client's SYN retry after the listen backlog overflowed with 500
  concurrent connects. It is not server latency. A server facing many
  reconnects at once should raise `net.core.somaxconn` and
  `net.ipv4.tcp_max_syn_backlog`.
- **50,000 connections were not measured.** This container allows 20,000
  open files. Extrapolating linearly from 10,000 (memory per connection was
  flat between 1,000 and 10,000) gives about 1.4 GiB RSS for 50,000 TLS
  connections. That is an estimate, not a measurement. An earlier density
  run, on an older release and an 8-core host, held 99,750 idle plaintext
  connections at 1.38 GB, 13.8 KB each
  ([`loadtest/README.md`](https://github.com/ferrixd/ferrixd/blob/main/loadtest/README.md#results)).
  Today's 19 KiB per plaintext connection is the figure to plan with.

## Message load and fan-out

`loadtest traffic` measures each line's end-to-end latency from its
`PRIVMSG` to every receiver, and counts every delivery that didn't arrive
as missing. Each profile ran for 30 s against a fresh server with SQLite
history on ([#110](https://github.com/ferrixd/ferrixd/issues/110)).

| Profile | Shape | Sent | Deliveries | Missing | p50 / p95 / p99 | Server |
| --- | --- | ---: | ---: | ---: | --- | --- |
| `small-channels` | 2,000 clients, 200 channels of 10, everyone 0.5 msg/s | 30,000 | 270,000 (9,000/s) | 0 | 0.71 / 1.32 / 1.77 ms | 0.20 cores, 71 MiB |
| — over TLS | | 30,000 | 270,000 | 0 | 0.76 / 1.41 / 1.70 ms | 0.20 cores, 91 MiB |
| `large-channel` | 1,000 clients in one channel, 20 senders at 2 msg/s | 1,200 | 1,198,800 (40,000/s) | 0 | 2.91 / 4.80 / 6.67 ms | 0.27 cores, 40 MiB |
| — over TLS | | 1,200 | 1,198,800 | 0 | 2.93 / 6.34 / 9.11 ms | 0.26 cores, 53 MiB |
| `slow-receivers` | `large-channel` + 10 receivers that pause 50 ms after every line | 1,200 | 1,186,800 to normal receivers | 0 | 2.91 / 4.45 / 5.99 ms | 0.28 cores, 41 MiB |
| `reconnect-replay` | 1,000 clients in channels of 50; 900 reconnect at once and replay 100 lines each, beside live traffic | — | 9,600 live | 0 | 0.52 / 0.69 / 12.1 ms | 0.11 cores, 48 MiB |

- **Fan-out is cheap for the server.** 40,000 deliveries/s from one large
  channel used about a quarter of one core. Latency in the large channel
  is the time to write one line into 999 send queues, plus the generator
  reading 999 sockets on the same cores.
- **A slow reader only hurts itself.** The 10 slow receivers fell 18 s
  (p50) to 37 s (p99) behind and got 35 % of their lines before the run
  ended. The 990 others kept a p99 of 6 ms, no different from the run
  without slow readers. Their send queues filled, and the server neither
  waited for them nor disconnected them within the run.
- **Reconnect storms**: all 900 clients reconnected at once, and every
  replay arrived complete (90,000 lines), within 1.1 s (p50) to 1.3 s
  (p99) of reconnecting. Live traffic in the same channels stayed at a
  p95 of 0.7 ms; the p99 of 12 ms is the storm itself.
- **TLS** changes fan-out latency only at the tail (p99 9.1 against 6.7 ms)
  and adds memory per connection, as above.

## SQLite archive

`examples/archive_bench` drives the server's own persistence writer and
search index on a scratch database, without a network server, so the
numbers isolate storage. Messages are 6–20 words over 50 channels, with
common words (in about half the messages), mid-frequency words (1 in 40)
and rare ones (1 in 15,000)
([#113](https://github.com/ferrixd/ferrixd/issues/113)).

| Operation | 100k messages | 1M messages | 10M messages |
| --- | ---: | ---: | ---: |
| Bulk write | 31.6k/s | 30.6k/s | 25.1k/s |
| Disk (checkpointed) | 23 MB | 228 MB | 2.31 GB |
| — per message | 234 B | 228 B | 231 B |
| — split: messages / their indexes / search index | 15 / 4 / 4 MB | 146 / 37 / 44 MB | 1.48 GB / 375 MB / 450 MB |
| `SEARCH` p50, common word, one channel | 4.1 ms | 28.9 ms | 284 ms |
| — mid-frequency word, one channel | 3.4 ms | 11.8 ms | 85 ms |
| — mid-frequency word, all channels | 1.0 ms | 8.6 ms | 79 ms |
| — rare word | 0.07 ms | 0.36 ms | 3.7 ms |
| — by sender | 2.8 ms | 34 ms | 82 ms |
| **Writes and searches together** (2,000 writes/s offered, 4 searching threads) | | | |
| — writes committed | 2,000/s | 2,000/s | 2,000/s |
| — search p50 / p99 | 5.5 / 314 ms | 43 / 502 ms | 266 / 2,516 ms |
| — searches/s | 213 | 48 | 7.9 |
| Restart with the default retention, from an archive this size (after the mixed phase: 20,000 rows more) | 0.1 s | 4.2 s | **56 s** |

**What 1.11 changed because of this benchmark:**

- **Text search** ordered the matches by row before applying its limit,
  so it sorted every match. On 1 million messages a common word took
  230 ms, and a search across all channels 438 ms
  ([`archive-1.10-query.json`](https://github.com/ferrixd/ferrixd/blob/main/loadtest/results/2026-12-22/archive-1.10-query.json)).
  It now walks the full-text index newest-first and stops at the limit:
  29 ms and 9 ms. Under concurrent writes the p50 fell from 240 to 43 ms.
- **Retention ran only at startup.** An archive that grew to 10 million
  rows over a long uptime cost **56 s** of deleting at the next start,
  before the server served anyone. The writer now prunes while running.
  An archive written at the same rate with the default window of 100,000
  rows stays at about 101,000 rows and 29 MB, and restarts in 0.007 s
  ([`archive-retain-100k.json`](https://github.com/ferrixd/ferrixd/blob/main/loadtest/results/2026-12-22/archive-retain-100k.json)).
- **A continuously pruned search index fragmented.** Every deleted row
  leaves a delete marker in a new FTS5 segment, and FTS5's automatic
  merging never folds those into the old large ones. With the first version
  of continuous pruning, the 100,000-row window's search index grew to
  25 MB instead of 4 MB, and prefix searches took 30 ms instead of 5 ms. The
  writer now merges the index each time a quarter of the window has been
  pruned. Bulk writes, with pruning and merging, run at 14k/s, still seven
  times the 2,000/s the mixed phase offers:

| 100,000-row window, 1M messages written | prune only | prune + merge (1.11) |
| --- | ---: | ---: |
| Search index | 25 MB | 5 MB |
| `SEARCH` p50, common word / all channels | 23 / 10 ms | 8 / 2.3 ms |
| Mixed phase: search p50, searches/s | 22 ms, 60/s | 7.4 ms, 169/s |
| Bulk write | 19.0k/s | 14.3k/s |

**Effect on delivery.** Searches and the writer run off the delivery path,
on their own threads and connections. With 500 clients in one channel
(20,000 deliveries/s) on a server holding the 1M-message archive, delivery
was the same as on an empty database: p50 1.6 ms, p99 2.9 ms. Four clients
searching continuously, 8 searches/s each (searches p50 38 ms, p99 83 ms),
raised the delivery p95 to 17 ms and p99 to 34 ms, and server CPU from
0.14 to 0.54 cores. Nothing was lost (`search-none.json`, `search-4.json`).
(One in five of those searches was meant to be the two-word `release
build` with a limit of 50; the harness did not escape the space, so the
server searched `release` alone, with its default limit. The harness
escapes it now; the run was not repeated.)
A `SEARCH` runs on the event-loop thread that handles that client's
commands, and searches share the index's single connection. A heavy search
load therefore shows up as tail latency for the clients on the same thread.

### Retention recommendation

- **Keep the default (`retain_messages = 100000`)** unless you need search
  over more. The cost is about 25 MB on disk, `SEARCH` in single-digit
  milliseconds, and no measurable restart time.
- **Up to ~1 million rows** is comfortable: about 230 MB, searches of
  10–35 ms, and startup a little longer than with the default (the
  startup load reads only `load_limit` rows).
- **Beyond that, plan for it.** At 10 million rows, a common-word search
  takes 0.3 s idle and seconds under load, and the file is 2.3 GB. Put the
  database on SSD, and expect `SEARCH` to be the first thing users notice.
- Lowering `retain_messages` deletes the excess at the next start, in one
  go, as 1.10 did at every start. Deleting 9.9 million rows took 56 s here.
  The file doesn't shrink (its pages are reused): run `VACUUM` with the
  server stopped to reclaim the space.

## WASM plugins

Copies of a benchmark filter plugin
([`ci/loadtest/plugins/filter.wat`](https://github.com/ferrixd/ferrixd/blob/main/ci/loadtest/plugins/filter.wat))
were loaded on every channel message. The filter scans the text for a word
and allows the message. The server log confirmed every copy loaded. Two
loads were used: fan-out (500 clients in one channel, 40 msg/s) and rate
(2,000 clients in channels of 10, ~4,000 msg/s)
([#114](https://github.com/ferrixd/ferrixd/issues/114)).

| Plugins | Fan-out: p50 / p99 | Rate: p50 / p99 | Rate: server CPU (30 s) | RSS |
| ---: | --- | --- | ---: | ---: |
| 0 | 1.63 / 2.99 ms | 0.52 / 1.45 ms | 19.6 s | 95.8 MiB |
| 1 | 1.63 / 2.98 ms | 0.52 / 1.39 ms | 19.9 s | 97.1 MiB |
| 4 | 1.66 / 2.89 ms | 0.47 / 1.42 ms | 21.7 s | 97.1 MiB |
| 8 | 1.60 / 2.89 ms | 0.51 / 1.35 ms | 22.3 s | 97.1 MiB |

Eight plugins on 120,000 messages added 2.7 s of CPU: **about 3 µs per
message per plugin**, including the call, copying the event in and the
fuel metering. Latency did not move. Each loaded instance adds its linear
memory, here 128 KiB, and its compiled code.

**The worst case is what a budget is for.** A plugin that spins until its
fuel runs out (`burn.wat`) costs a full budget on every message:

| One plugin burning its whole budget | `fuel = 5000000` (default) | `fuel = 500000` |
| --- | ---: | ---: |
| CPU per message | 6.4 ms | 0.6 ms |
| Delivery p50 / p99 at 40 msg/s, 500 members | 31 / 79 ms | 2.3 / 3.8 ms |
| Message rate one such plugin can sustain | ~155/s | ~1,700/s |

Calls to one plugin are serialised: each plugin instance handles one
message at a time for the whole server. That makes its per-call time a
ceiling on the server's message rate, and the waiting shows up as delivery
latency. The trap is logged and the message allowed (fail-open), so
nothing is lost, only slowed down.

### Budget recommendation

- **Fuel is roughly 1.3 ns per unit on this CPU** (6.4 ms for 5 million).
  Size it from your peak message rate. With *n* plugins on every message
  and a peak of *r* messages/s, a plugin that always exhausts its fuel
  takes *fuel × 1.3 ns × r* of one core's time. Keep that well below one.
- **Lower `fuel` on busy servers.** The default (5,000,000, ~6 ms) is
  generous for a filter or moderation plugin, which needs microseconds. At
  500,000 a runaway plugin costs 0.6 ms per message, and the server still
  sustains about 1,700 msg/s.
- **Watch the trap counters** (`ferrixd_plugin_traps_total`, and per
  plugin on the dashboard). A plugin that traps on fuel regularly is
  either broken or needs a larger budget, and every trap cost a full
  budget of CPU.
- **Memory**: `max_memory` (default 16 MiB) caps each instance. The
  benchmark plugin used 128 KiB, and most plugins need well under the cap.

## Soak test

The `soak` profile ([#111](https://github.com/ferrixd/ferrixd/issues/111))
runs 400 clients in channels of 20, with 2 senders per channel at 1 msg/s,
on SQLite history. Every 300 s all but 10 clients per channel drop and
reconnect, each replaying `CHATHISTORY LATEST * 50`. Every 60 s it samples
server RSS, CPU, database size and the window's delivery latency.
[`ci/soak/summarize.py`](https://github.com/ferrixd/ferrixd/blob/main/ci/soak/summarize.py)
compares the start of the run (after a 10 % warm-up) with its end, and
flags RSS growth over 10 %, a doubled p99, and any loss.

A **1-hour run** on this host (`soak.json`, 11 reconnect storms):

| Measured | After warm-up | End |
| --- | ---: | ---: |
| Delivery p50 / p99 (per window) | 0.38 / 0.68 ms | 0.45 / 0.68 ms |
| Server CPU | 0.03 cores | 0.03 cores |
| Server RSS | 31.1 MiB | 39.4 MiB |

Nothing was lost: all 1,296,000 deliveries and all 2,200 replays (110,000
lines) arrived. The database grew to 25.7 MB and stopped there after about
52 minutes, when retention began to prune.

**The run was flagged for its RSS growth**, 27 % after the warm-up. The
growth slowed but had not clearly stopped when the hour ended. Two shorter
runs with 59 storms each looked for a leak per reconnect:

| Run | RSS |
| --- | --- |
| 10 minutes, no SQLite (`soak-churn-no-sqlite.json`) | 36 MiB after 15 storms, then 36–39 MiB, 37.6 MiB at the end |
| 20 minutes, with SQLite (`soak-churn.json`) | 42 MiB after 10 storms, level until storm 33, then up to 47.7 MiB while the database grew to 16 MB |

So reconnecting does not appear to leak: without SQLite, the last 40-odd
storms added no steady growth. The rest appears only with SQLite, while
the database grows. SQLite's page caches would explain it, but that was
not confirmed, and no run was long enough to show where RSS settles. The
**72-hour run** that #111 asks for has to answer that. It needs a
self-hosted runner: dispatch
`reliability.yml` with `soak_minutes: 4320` and `runner: self-hosted`.
GitHub-hosted runners stop after 6 hours, so the weekly scheduled run
soaks for 5.

## Backup and restore

The [restore drill](/guide/deployment#the-restore-drill) at its weekly
size ([#136](https://github.com/ferrixd/ferrixd/issues/136),
[`restore.json`](https://github.com/ferrixd/ferrixd/blob/main/loadtest/results/2026-12-22/restore.json)):
a running server with two accounts, two registered channels, 3,033
messages and two uploads (one plain, one encrypted) was backed up with a
client writing from before the backup until after it. The backup was
verified, restored into an isolated instance, and compared.

| Step | Duration | Size |
| --- | ---: | ---: |
| `ctl backup` + uploads index + upload files | 0.009 s | 572 KiB database, 288 KiB uploads |
| `verify-backup` | 0.016 s | |
| Restore to serving (copy, start, first answer) | 0.20 s | |

Result: identical. Every row up to the recovery point (3,033 of 3,033)
matched, along with accounts, channel registrations and both uploads'
SHA-256. Over IRC: logins, topic, the 496 messages both `CHATHISTORY`
windows hold, in order, and the line written after the backup absent.
Backup and restore durations grow with the database file, which is copied
page by page. Expect seconds per gigabyte on SSD, not minutes, but this
run doesn't measure that.

## Regression checks in CI

Shared CI runners differ from run to run and from machine to machine, so
fixed absolute limits would fail on noise. The `perf` job in `ci.yml`
compares relative to the base instead
([#112](https://github.com/ferrixd/ferrixd/issues/112)):

1. It builds the pull request's head and its base commit (in a worktree,
   with a separate target directory) on the same runner, in the same job.
2. [`ci/perf/compare.py`](https://github.com/ferrixd/ferrixd/blob/main/ci/perf/compare.py)
   runs both in alternating order, base, head, head, base and so on,
   three rounds each. Each run uses a fresh server and an empty database:
   the `bench` traffic profile, then 500 TLS connections.
3. It compares the **medians** per metric against the tolerances in
   [`ci/perf/baseline.json`](https://github.com/ferrixd/ferrixd/blob/main/ci/perf/baseline.json).
   Each metric has a relative tolerance for a warning and for a failure,
   plus an absolute floor, so that 0.2 → 0.3 ms is not a "50 %
   regression".
4. A metric whose rounds spread wider than its own tolerance is reported as
   **inconclusive**, never as a regression.
5. Results go to the job summary, `::warning::` annotations and the
   `perf-report.json` artifact. The job fails only on lost deliveries or
   failed connections, and on a regression past a metric's `fail`
   tolerance (`--fail-on-regression`, which the CI job sets). The tolerances start wide and should be tightened only
   with measurements behind them.

The metrics: deliveries/s, delivery latency p50/p95/p99, server CPU per
1,000 deliveries, peak RSS, TLS setup p95, server CPU per TLS connection,
and RSS per TLS connection.

**1.10.0 against 1.11.0 on this host**
([`perf-1.10.0-vs-1.11.0.json`](https://github.com/ferrixd/ferrixd/blob/main/loadtest/results/2026-12-22/perf-1.10.0-vs-1.11.0.json)):
no metric moved past its warning tolerance. Throughput was identical
(11,959 deliveries/s, which the profile fixes). Latency moved 5–7 % with a
spread of 15–33 % between rounds, so this host can't resolve differences of
that size. Peak RSS was 21.36 against 21.34 MiB. The same run with the
official 1.10.0 release binary as base reported a 15 % peak-RSS
"regression" and a 49 % lower RSS per TLS connection. The release binaries
are statically linked against musl, whose allocator behaves differently
from glibc's. **Compare builds made the same way**, as the CI job does.

That also bears on the tables above: they were measured with glibc release
builds. With the official musl binaries, expect different memory figures:
in this benchmark, 31.8 KiB per TLS connection against 16.0 KiB.

## Reproducing

Build both tools, raise the open-file limit, and run the set; each case
starts its own server. The hard limit (`ulimit -Hn`) must be at least 20,000:

```sh
cargo build --release -p ferrixd
cargo build --release -p ferrixd --example archive_bench
cargo build --release --manifest-path loadtest/Cargo.toml
# Connections, traffic, plugins, and delivery on a 1M-message archive
# (archive_bench wants a new or empty --dir):
./target/release/examples/archive_bench --dir /tmp/archive-1m --stages 1000000 --out archive-1m.json
ulimit -Sn 20000 &&
python3 loadtest/run-benchmarks.py --ferrixd target/release/ferrixd \
    --loadtest loadtest/target/release/loadtest --out results/ \
    --archive /tmp/archive-1m/archive.db
# The archive table (needs ~3 GB free for 10M):
./target/release/examples/archive_bench --dir /tmp/archive \
    --stages 100000,1000000,10000000 --out archive.json
./target/release/examples/archive_bench --dir /tmp/archive-ret \
    --stages 1000000 --retain 100000 --out archive-retain-100k.json
# Soak (see above), restore drill, upgrade from an old release (these two
# want a new or empty --workdir; by default ./restore-run and ./upgrade-run):
python3 ci/restore/restore.py --binary target/release/ferrixd --messages 3000 --out restore.json
python3 ci/upgrade/upgrade.py run --old /path/to/ferrixd-1.9.1 --new target/release/ferrixd
```

`--connect-counts 1000,10000,50000` adds 50,000 connections on a host
that allows it (raise `ulimit -n` past 100,000, and `--src-ips` spreads the
generator over loopback addresses).

`run-benchmarks.py` measures on one host only: it starts each case's
server itself and connects to `127.0.0.1`, and `--host-label` only labels
the reports. For a two-host setup, start `ferrixd` on the server host
with `ci/loadtest/ferrixd.toml`, its binds changed to a reachable
address and `allow_plain_nonlocal = true` under `[server]` (or no
`plain_bind`, and `--tls` for every run). Then run `loadtest` directly on
the generator host, for example
`loadtest connect <server>:16697 --tls --count 10000` or
`loadtest traffic <server>:16667 --profile large-channel` (`--src-ips`
applies to loopback targets only). Without
`--server-pid` the reports then hold no server memory or CPU: read those
on the server host.
