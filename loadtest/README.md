# ferrixd load generator

A standalone tool (excluded from the main workspace so it needn't satisfy the
daemon's strict lints) with these modes:

- **density** (below): open many idle connections and measure what they cost;
- **[connect](#connect-mode-connection-setup-plaintext-and-tls)**: the same,
  plaintext or TLS, with setup times per step and the server's memory and
  CPU per connection;
- **[traffic](#traffic-mode-message-load-and-delivery-latency)**: clients
  that actually write and read, with end-to-end delivery latency per message
  (plaintext or TLS), including the long-running `soak` profile;
- **`wat <in.wat> <out.wasm>`**: compiles a text-format plugin, such as the
  benchmark filter in [`ci/loadtest/plugins/filter.wat`](../ci/loadtest/plugins/filter.wat).

The full benchmark set this release publishes is run by
[`run-benchmarks.py`](run-benchmarks.py); its results and how to read them
are in [Benchmarks](../docs/internals/benchmarks.md). `--only capacity` runs
the profiles behind [Capacity Planning](../docs/guide/capacity-planning.md).

## Density mode

Opens many concurrent IRC connections, registers each, optionally joins a
channel, and holds the connections open so the server's resource use can be
measured.

```sh
cargo run --release -- <host:port> <count> [src_ips] [hold_secs] [chan_bucket]
# e.g. 100k connections across 4 loopback source IPs, held 45s, no channel:
cargo run --release -- 127.0.0.1:6667 100000 4 45 0
```

`src_ips` spreads sockets across `127.0.0.1 … 127.0.0.N`. A single
`(src_ip, dst_ip:port)` pair is limited to the ~28k ephemeral ports in
`/proc/sys/net/ipv4/ip_local_port_range`, so reaching 100k from one machine
requires ≥4 source addresses. `chan_bucket` groups clients into channels of that
size (`0` = don't join); grouping keeps channel fan-out bounded so a density run
doesn't become an O(N²) broadcast storm.

## Connect mode: connection setup, plaintext and TLS

```sh
loadtest connect 127.0.0.1:6697 --count 10000 --tls --src-ips 4 \
    --concurrency 500 --hold 20 --server-pid $(pidof ferrixd) --out connect.json
```

Opens `--count` connections, at most `--concurrency` setting up at once,
registers each (and joins a channel of `--chan-bucket` clients, if given),
holds them for `--hold` seconds and closes them. `--tls` connects with TLS
(any certificate is accepted, the handshake is verified). The report has:

| Field | Meaning |
| --- | --- |
| `setup_ms.{tcp_connect,tls_handshake,registration,total}` | p50/p95/p99/max per step, measured at the client while up to `--concurrency` connections set up at once |
| `established`, `failed`, `ramp_secs`, `setup_rate_per_sec` | how many connections came up, and how fast |
| `closed_during_ramp`, `closed_during_hold`, `alive_at_rss_sample` | connections the server closed (each is read, and its PINGs answered, from the moment it is set up), and how many were still open when the RSS was sampled: `rss_per_connection_kib` divides by that |
| `server_resources` | with `--server-pid`: RSS before, with all connections established and peak; `rss_per_connection_kib`; CPU seconds during the ramp, `cpu_ms_per_connection_setup`; average cores used while the connections are held idle |

Run it once plaintext and once TLS, each against a fresh server, to compare
the two (the RSS a server keeps after connections close would distort the
second run).

## Results

Measured on an 8-core / 31 GB Linux host, ferrixd release build, **plaintext**
listener, clients from 4 loopback source IPs, `max_clients_per_ip` raised.

| Connections | Server RSS | Per-connection | OS threads |
|------------:|-----------:|---------------:|-----------:|
| 0 (baseline)| 6.0 MB     | —              | 9          |
| 10,000      | 144 MB     | ~13.8 KB       | 9          |
| **99,750**  | **1.38 GB**| **~13.8 KB**   | **9**      |

Observations:

- **Linear memory.** Per-connection cost is identical (~13.8 KB) at 10k and
  100k — no super-linear blow-up from the registries or the channel/nick maps.
  Extrapolating, ~1M connections would need ~14 GB of connection state.
- **Constant thread count.** The daemon stays at 8 worker threads + 1 regardless
  of connection count: it is one async *task* per connection (green-scheduled),
  not one OS thread. This is why memory, not scheduler overhead, is the limit.
- **99.7% registered** (99,739 / 100,000) — the shortfall is a handful of
  duplicate-nick / timing losses in the generator, not server refusals.
- **Establishment ~1,600 conn/s** here, but that is *client*-limited (one
  machine driving both ends); the server never refused or flood-killed a
  connection during the ramp.

## Tuning notes (for a real 100k+ deployment)

- **File descriptors:** `ulimit -n` ≥ connections + headroom (we ran with 1 M).
- **Ephemeral ports / source IPs:** widen `ip_local_port_range` and/or accept on
  several addresses; a single client IP tops out near 28k.
- **Listen backlog:** raise `net.core.somaxconn` for large accept bursts.
- **`max_clients_per_ip`:** the daemon's per-IP throttle must be raised when many
  clients share a source IP (as in this loopback test).
- **TLS:** these figures are for the plaintext listener, which isolates the
  connection-handling cost. Real deployments are TLS-only; rustls session state
  adds on the order of tens of KB per connection, so budget RAM accordingly.

## Traffic mode: message load and delivery latency

Connection density says how many clients fit; it does not say how long a
message takes to reach them when they are busy. `traffic` answers that:

```sh
cargo build --release                       # in loadtest/
ferrixd -c ../ci/loadtest/ferrixd.toml &    # plaintext on 127.0.0.1:16667
./target/release/loadtest traffic 127.0.0.1:16667 --profile large-channel \
    --server-pid $! --server-config ../ci/loadtest/ferrixd.toml --out report.json
```

Every client registers and joins its channel before the clock starts. Senders
then post `PRIVMSG #ltN :lt <sender> <seq> <micros>` at a fixed rate; every
receiver subtracts the embedded send instant (one clock, shared by all clients
of the process) from its arrival time. That is the **end-to-end latency**:
client write → server parse, fan-out, SendQ → client read.

### Profiles

| Profile | Shape | What it stresses |
| --- | --- | --- |
| `small-channels` | 2000 clients in channels of 10, everyone sends 0.5 msg/s | many targets, cheap fan-out |
| `large-channel` | 1000 clients in one channel, 20 senders at 2 msg/s | fan-out (each line → 999 deliveries) |
| `slow-receivers` | `large-channel` + 10 receivers that pause 50 ms after every line | whether a full SendQ only hurts its own connection |
| `reconnect-replay` | 1000 clients in channels of 50; 100 history lines per channel; then 90 % drop and reconnect at once, each replaying `CHATHISTORY LATEST * 100`, while 2 senders per channel keep talking | reconnect burst + history replay beside live traffic |
| `ci` | 60 clients in channels of 6, 5 s | a smoke run small enough for every CI build |
| `bench` | 300 clients in one channel, 10 senders at 4 msg/s, 20 s | the fixed load [`ci/perf/compare.py`](../ci/perf/compare.py) compares base and head with |
| `soak` | 400 clients in channels of 20, 2 senders per channel at 1 msg/s; 50 history lines per channel; every 300 s all but 10 clients per channel reconnect and replay `CHATHISTORY LATEST * 50`; 1 h by default | a long run: memory, CPU and latency drift, database growth |

Every number is a flag: `--clients`, `--channel-size` (`0` = one channel),
`--senders` (per channel), `--rate` (msg/s per sender), `--duration`,
`--slow`, `--slow-delay-ms`, `--stable` (non-reconnecting clients per
channel), `--prefill`, `--replay-limit`, `--src-ips`, `--drain`,
`--churn-every` (seconds between reconnect storms, `soak`), `--sample-every`
(seconds between time-series samples) and `--db` (the server's database
file, whose size is sampled). `--tls` connects with TLS.

### The report

Printed as a summary and, with `--out`, written as JSON:

| Field | Meaning |
| --- | --- |
| `messages_sent` | load lines written by the senders |
| `deliveries.{normal,slow}.expected` | per sent line, the receivers in place in that channel (sender excluded; reconnecting clients excluded) |
| `deliveries.*.received` / `missing` | lines that arrived / `expected − received` — a receiver that was slow, disconnected or starved still counts as expected, so losses never drop out of the result |
| `latency.{normal,slow}` | p50 / p95 / p99 / max end-to-end latency in ms, **per group** — the slow receivers never pollute the normal clients' percentiles |
| `replay` | `reconnect-replay`/`soak`: clients, failures, `short` (replays that returned fewer history lines than were stored and requested), replayed lines (vs. the minimum expected) and p50/p95/p99 time from reconnect to the end of the replay batch |
| `disconnects` | setup failures (with the first errors), and connections the server closed during the run, per group |
| `server_resources` | with `--server-pid` (Linux `/proc`): peak and final RSS, CPU seconds and average cores over the measured phase |
| `commit`, `server_version` | `--commit`, else `$GITHUB_SHA`, else `git rev-parse HEAD`; the version from the server's `004` |
| `host` | OS, kernel, CPU model and count, memory, `--host-label` |
| `transport`, `server_config` | plaintext or TLS (`--tls`) and, from `--server-config`, history persistence, `history_len`, search, `sendq_lines` |
| `before_after` | server RSS and database size (`--db`) before the clients connect and 3 s after the run stops |
| `storms` | `soak`/`reconnect-replay`: how many reconnect storms ran (the time series counts them as they happen) |
| `timeseries` | with `--sample-every`: per sample the server's RSS and cores used, database size, lines sent and delivered, latency p50/p99 of that window, replays and storms so far. [`ci/soak/summarize.py`](../ci/soak/summarize.py) compares the start and the end of a soak run |
| `load` | every load parameter of the run |

`--fail-on-loss` exits `2` when a *normal* receiver missed a delivery or a
client failed to set up — a correctness gate, not a performance one.

### Server settings

The generator's clients share a few loopback addresses, so the server's
per-IP connection limit must be raised (`[limits] max_clients_per_ip`, see
[`ci/loadtest/ferrixd.toml`](../ci/loadtest/ferrixd.toml)). Senders stay
below the default flood limit (10 lines/s). Run the generator on the same
host as the server only for relative comparisons — it competes for the same
CPUs (`host.same_host_as_server`).

### In CI

- The `loadtest` job in `.github/workflows/ci.yml` runs the `ci` profile
  against a release build on every push and uploads `loadtest-report.json`.
  It fails only on lost deliveries or setup failures.
- The `perf` job compares the pull request's build with its base on the
  same runner: [`ci/perf/compare.py`](../ci/perf/compare.py) alternates
  them over several rounds (`bench` profile and a TLS `connect` run) and
  judges the medians against the tolerances in
  [`ci/perf/baseline.json`](../ci/perf/baseline.json). Shared runners are
  too noisy for fixed absolute limits, so it compares relative to the base
  measured minutes earlier on the same machine, and calls a metric
  inconclusive when its rounds spread more than its tolerance. See
  [Benchmarks § Regression checks](../docs/internals/benchmarks.md#regression-checks-in-ci).
- `.github/workflows/reliability.yml` runs the `soak` profile weekly
  (5 hours on a hosted runner; 72 hours when dispatched on a self-hosted
  one).

### Example (illustrative only)

A 4-CPU container, debug build of the server, same host as the generator,
SQLite history on:

| Profile (reduced) | Sent | Normal missing | Normal p50 / p95 / p99 | Slow p99 |
| --- | ---: | ---: | --- | --- |
| `large-channel`, 300 clients, 6 s | 240 | 0 / 71,760 | 1.3 / 1.9 / 2.5 ms | — |
| `slow-receivers`, 200 clients, 8 s | 320 | 0 / 60,800 | 1.3 / 2.0 / 3.4 ms | 13.8 s (652 of 2,880 missing) |
| `reconnect-replay`, 200 clients, 8 s | 128 | 0 / 512 | 0.8 / 1.3 / 16.5 ms | — |

The slow receivers fell seconds behind while everyone else stayed in the
low milliseconds — the SendQ isolates them as intended.
