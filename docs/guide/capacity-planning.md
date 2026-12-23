# Capacity Planning

What a ferrixd host needs for 100, 1,000 and 10,000 users, and how to
calculate it for your own case. Numbers marked **measured** come from a load
test with a published report; numbers marked **estimate** are calculated
from them.

## Recommendations

For users connected over TLS, with room to spare. "Users" are connections
at the same time, not registered accounts.

| Users online | CPU | Memory | Disk without uploads | Open files | Typical host |
| ---: | --- | --- | --- | ---: | --- |
| 100 | 1 core | 256 MiB | 1 GB | 1,024 | the smallest VPS, a Raspberry Pi |
| 1,000 | 1 core | 512 MiB | 5 GB | 4,096 | a small VPS |
| 10,000 | 2–4 cores | 2 GB | 10 GB SSD | 20,480 | a small dedicated host or VPS with guaranteed cores |

These are estimates: the measured use below, plus at least twice as much
memory for full history buffers and the operating system, plus spare CPU for
the moment everybody reconnects. No Raspberry Pi was measured. Uploads,
plugins and an SFU for group calls come on top.

**Memory follows the number of connections, CPU follows the number of
deliveries, disk follows how much history and how many files you keep.**

## Measured profiles

| Profile | What the users do |
| --- | --- |
| **idle** | connected and registered, in no channel, silent |
| **active** | everyone is in a channel of 50; one user in ten writes a message every 5 seconds |
| **peak** | the same with a message every second: an event, or a very lively evening |

The active profile is already busier than most communities: 1,000 users
write 20 messages per second, 1.7 million a day.

| Users | Profile | Memory (RSS) | CPU (cores) | Messages/s | Deliveries/s | Latency p50 / p99 |
| ---: | --- | ---: | ---: | ---: | ---: | --- |
| 100 | idle | 17 MiB | 0.00 | – | – | – |
| 100 | active | 17 MiB | 0.003 | 2 | 98 | 0.7 / 1.5 ms |
| 100 | peak | 17 MiB | 0.009 | 10 | 490 | 0.5 / 0.8 ms |
| 1,000 | idle | 42 MiB | 0.00 | – | – | – |
| 1,000 | active | 47 MiB | 0.018 | 20 | 980 | 0.7 / 1.1 ms |
| 1,000 | peak | 48 MiB | 0.07 | 100 | 4,900 | 0.5 / 0.9 ms |
| 10,000 | idle | 296 MiB | 0.00 | – | – | – |
| 10,000 | active | 343 MiB | 0.13 | 199 | 9,750 | 1.9 / 4.3 ms |
| 10,000 | peak | 349 MiB | 0.53 | 996 | 48,800 | 1.5 / 3.3 ms |

*Measured on 2026-12-22, all over TLS, with SQLite history and search on. No
delivery was lost and nobody was disconnected.*
[Raw reports](https://github.com/ferrixd/ferrixd/tree/main/loadtest/results/2026-12-22-capacity)

**What these numbers are not.** They come from one 4-vCPU cloud container
(Xeon at 2.3 GHz, shared) with the load generator on the same host, over
loopback, in runs of 10 to 20 seconds. So network latency is not included,
the history buffers had not filled up (see [below](#memory)), and your
hardware will differ. The tested binary was a development build of 1.13.0.

To measure your own host (two descriptors per client, so 10,000 clients need
a hard open-file limit, `ulimit -Hn`, of at least 20,000):

```sh
cargo build --release -p ferrixd
(cd loadtest && cargo build --release)
ulimit -Sn 20000 &&
python3 loadtest/run-benchmarks.py --ferrixd target/release/ferrixd \
  --loadtest loadtest/target/release/loadtest --out results --only capacity \
  --host-label "what this host is"
```

## What TLS costs

| Measured | Plaintext | TLS |
| --- | ---: | ---: |
| Memory per idle connection, 10,000 users | 19 KiB | 29 KiB |
| Memory, 10,000 users, active | 246 MiB | 343 MiB |
| CPU, 10,000 users, active | 0.12 cores | 0.13 cores |
| CPU per connection setup, 1,000 / 10,000 users | 0.2 / 1.2 ms | 0.9 / 1.7 ms |

*Measured.* TLS costs about 10 KiB per connection and work when a
connection is set up; encrypting the messages hardly shows. That is no
reason to use plaintext.

Setting up is what sizes the CPU of a large server: after a restart
everybody reconnects at once. 10,000 users took 17 CPU-seconds
(*measured*, 7 s on this host), which is about 17 s on a single core
(*estimate*).

## Calculating your own case

### Memory

```text
memory ≈ 14 MiB + users × 34 KiB + channels × history_len × 0.5 KB
```

The first two parts are fitted to the measurements. The third is an
**estimate**: ferrixd keeps the last `history_len` messages (default 500)
of every channel and conversation in memory, and a short message took about
0.4 KB in the 10,000-user runs. Long messages take more.

### CPU

A message to a channel is one *delivery* for each other member.

```text
deliveries/s = messages/s × (members − 1)
cores ≈ deliveries/s × 15 µs
```

15 µs is on the safe side: 11 to 15 µs were *measured* in the busy profiles
here, and 7 µs with
[one channel of 1,000](/internals/benchmarks#message-load-and-fan-out).
Plan for at most half the cores you have. A
[plugin](/internals/benchmarks#budget-recommendation) adds its own time to
every message.

### Disk: history

About 230 bytes per message, including indexes and the search index
(*measured* with [up to 10 million messages](/internals/benchmarks#sqlite-archive)
of 6 to 20 words).

| `[persistence] retain_messages` | Disk |
| ---: | ---: |
| 100,000 (default) | 23 MB |
| 1 million | 230 MB |
| 10 million | 2.3 GB |

The setting bounds the disk use, no matter how busy the server is. Keep
twice the size free: `ferrixd ctl backup` writes a full copy.

### Disk: uploads

Files are stored as they are, plus a small record each. What bounds them is
`[filehost]` [retention and quota](/guide/uploads):

```text
uploads ≈ files per day × average size × retention_days
worst case = accounts × quota_bytes
```

The defaults, 30 days and 500 MiB per account, allow 500 GB with 1,000
accounts. Nobody fills that by accident, but somebody may on purpose:
lower the quota, or store uploads in S3. Both formulas are *estimates*.

### Network

```text
outbound ≈ deliveries/s × 200 bytes
```

*Estimate*, for short messages with message tags: 48,800 deliveries per
second are about 80 Mbit/s, 980 are less than 2 Mbit/s. Uploads and history
playback come on top. Calls go directly between the participants or through
your TURN server or SFU, never through ferrixd.

## Examples

**A club: 150 members, up to 80 online, 2,000 messages and 20 photos of
3 MB a day.**

- Memory: 14 MiB + 80 × 34 KiB + 30 channels × 500 × 0.5 KB ≈ **24 MiB**.
- CPU: not measurable.
- History: the default window of 100,000 messages lasts 50 days. For two
  years, set `retain_messages = 1500000`: 1.5 million × 230 B ≈ **350 MB**.
- Uploads: 20 × 3 MB × 30 days = **1.8 GB**.
- Result: the smallest VPS with 10 GB of disk.

**A community: 1,000 online, 150 channels, 50,000 messages and 300 files of
2 MB a day.**

- Memory: 14 MiB + 33 MiB + 150 × 500 × 0.5 KB (36 MiB) ≈ **85 MiB**.
- CPU: if a quarter of the day's messages fall into one hour, that is
  3.5 messages/s; with 200 members per channel 700 deliveries/s ×
  15 µs ≈ **0.01 cores**.
- History for a year: 18 million × 230 B ≈ **4.2 GB**, and as much again for
  a backup. Searching a common word in that much takes about half a second
  ([10 million: 0.28 s](/internals/benchmarks#sqlite-archive)).
- Uploads: 300 × 2 MB × 30 = **18 GB**.
- Result: 1 core, 1 GB, 40 GB SSD.

**A large network: 10,000 online, with an event channel of 5,000 in which 10
people write a message every 5 seconds.**

- Memory: 14 MiB + 332 MiB + 500 channels × 500 × 0.5 KB (119 MiB) ≈
  **465 MiB**.
- CPU: 2 messages/s × 4,999 ≈ 10,000 deliveries/s × 15 µs ≈ **0.15 cores**,
  plus the everyday load of 0.13.
- Network: 10,000 × 200 B ≈ 16 Mbit/s for the event channel.
- After a restart: 17 CPU-seconds of handshakes, so 4 cores bring everyone
  back within seconds; the number of
  [connections per address](/reference/limits) and the listen backlog matter
  more ([tuning](/internals/benchmarks#tls-and-connection-density)).
- Result: 4 cores, 2 GB, `LimitNOFILE=65536`.

## Beyond 10,000

Not measured with TLS or with traffic. Memory grew in proportion from 1,000
to 10,000 connections, so 50,000 users would need about 1.6 GiB
(*estimate*). An older release held 99,750 idle plaintext connections on an
8-core host ([details](/internals/benchmarks#tls-and-connection-density)).
Test with your own load before relying on it. Linking servers
([federation](/guide/federation)) spreads connections, but every server
still receives the channels its users are in.

## Watching the limits

The [monitoring bundle](/guide/monitoring) shows memory, CPU, open files,
database size and deliveries, and warns before the open files run out.
Compare after a month, and correct the numbers you started with.
