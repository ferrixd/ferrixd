# Persistence & Durability

What ferrixd writes to disk, **when** a write is durable, and how much a
crash can cost. This page states the guarantees of the current
implementation (`crates/ferrixd/src/persist.rs`, `chanreg.rs`,
`cli.rs`); the decision behind the design is recorded in
[ADR 0002](/adr/0002-sqlite-persistence).

::: tip Short version
Delivery and durability are **independent**. A message becomes durable
when the history writer's SQLite transaction that contains it commits,
normally within milliseconds; delivery never waits for that commit, and
the commit does not wait for delivery. Either can happen first — a
recipient may see a message that a crash then loses, or a message may be
committed before every recipient has received it. A clean shutdown waits up to 2 s for that;
`ferrixd ctl drain` waits for all of it; a crash or `kill -9` loses what
was not yet committed. Registrations and accounts are written
synchronously and are durable when the command that changed them
answers.
:::

## Two storage paths

All persistent state lives in the SQLite file named by
`[persistence] path` (plus the upload index under `[filehost]`). It is
written through two different paths:

| Path | What uses it | When it is durable |
| --- | --- | --- |
| **Write-behind queue** (`persist.rs`) | message history: `PRIVMSG`/`NOTICE`, kept `TAGMSG`s, channel events, redactions, channel renames, DM-history erasures | when the writer thread's transaction containing the operation commits — independent of delivery, which never waits for it |
| **Synchronous store** (`chanreg.rs`) | registered channels, accounts (credentials, e-mail, certificate fingerprints, passkeys, profiles, login tokens), the E2EE key directory, Web Push keys and subscriptions, server secrets | before the command that changed it gets its reply: the write happens inside the command |

Some state is **not** persisted at all and starts over after a restart:
read markers (`MARKREAD`), upload tokens (`ACCOUNT TOKEN`), live
sessions, channel membership and the modes of unregistered channels,
`MONITOR` lists, active calls, and plugin key-value state unless
`[plugins] state_dir` is set. Settings changed at runtime (`ferrixd ctl
set`, the admin dashboard) are kept in the JSON file named by
`[admin] overrides`, not in SQLite — without it they last until the next
restart.

## The write-behind model

```
client ─► dispatch ─► history.record() ─► delivery to recipients (fan-out)
                           │                 ┆ independent — either may finish first
                           └─► unbounded queue ─► writer thread ─► SQLite (WAL)
                                accepted              batches ≤ 256     committed
```

1. **Accept.** When a message is recorded, the server assigns its
   `msgid`, appends it to the in-memory ring that serves `CHATHISTORY`,
   and pushes a copy onto an unbounded in-process queue. This is the
   moment the operation is *accepted* (`ferrixd_persist_enqueued_total`).
   The copy is queued *before* fan-out to the recipients begins; from
   then on, delivery and the writer thread run independently, and
   delivery never waits for the disk.
2. **Batch.** A dedicated OS thread (`ferrixd-persist`) blocks on the
   queue. As soon as one operation arrives it takes it plus whatever else
   is already queued, up to **256 operations**, and writes them in **one
   transaction**. There is no timer: under light load each message is its
   own transaction; under heavy load batches fill up and the per-message
   cost falls.
3. **Commit.** The database runs in **WAL mode** with SQLite's default
   `synchronous = FULL` (the bundled SQLite is built without overriding
   it), so a commit returns only after the WAL is synced to stable storage.
   From this point the operation survives a crash and a power loss —
   provided the storage honours `fsync`
   (`ferrixd_persist_committed_total`).
4. **Retry or fail.** A transient error (database busy or locked, I/O
   error, disk full, cannot open) is retried: each attempt waits up to 5 s
   for a lock, and the back-off between attempts is 50 ms … 8 s (9 attempts,
   roughly a minute in total). A non-transient error (a corrupt file, a
   schema problem) fails at once. A failed batch is **lost** and counted in
   `ferrixd_persist_failed_total`; the server logs it and goes on.

`ferrixd_persist_pending` (accepted − committed − failed) is the backlog
that a crash would lose at this moment.

### Delivery is not persistence

| Event | What the sender and recipients know |
| --- | --- |
| a client receives the message, or its `echo-message` with a `msgid` | the message was **accepted** and delivered; it is in this server's memory and in `CHATHISTORY` |
| the writer commits the batch | the message is **durable** — no client is told about this |
| the writer gives up on the batch | the message stays in memory until restart, but is missing from disk, from `SEARCH` and from every later backup |

There is no acknowledgement to the client that a message reached the disk.
A client that saw a `msgid` knows the server accepted the message, not that
it will survive a crash.

Search (`soju.im/search`) reads the database, so a message becomes
searchable when it is committed, not when it is delivered.

On a linked network every server records the messages for the channels and
DMs it hosts members of, each in its own database. A message delivered to
two servers is persisted (or lost) independently on each.

## Shutdown and crash behaviour

| How the process ends | What happens to the queue | Possible loss |
| --- | --- | --- |
| `ferrixd ctl drain` | stops accepting, then waits until **every** accepted operation is committed or failed; `--wait` reports progress | none (except operations that *failed*, which are counted) |
| `SIGTERM`, `SIGINT` (Ctrl-C), `docker stop`, `systemctl stop`, `RESTART` | a flush barrier is queued and the server waits **up to 2 s** for it; a warning is logged if the queue does not drain in time | what was still uncommitted after 2 s |
| crash, `kill -9`, OOM kill | nothing — the writer thread dies with the process | everything accepted but not committed |
| power loss, kernel panic | as a crash; committed transactions survive because the WAL was synced | everything accepted but not committed |
| disk full / database locked for a long time | operations wait in memory while the writer retries; after about a minute a batch is given up | the failed batches (counted), and memory grows meanwhile |

Synchronous writes (registrations, accounts, the key directory, Web Push)
are not affected by any of this: they are either committed before the
command answered, or the command reported an error.

## How big is the window?

There is no fixed flush interval to quote: the window is "the queue's
current backlog". In practice:

- **Normal operation, local SSD.** The writer commits as soon as messages
  arrive. A commit costs roughly one `fsync` — typically well under 10 ms on
  local SSDs, more on spinning disks and network storage. A crash loses the
  messages of the last commit interval, normally a few milliseconds of
  traffic.
- **Burst.** During a burst batches grow to 256 operations; the backlog is
  what arrived during one commit plus whatever was queued behind it. Watch
  `ferrixd_persist_pending`.
- **Slow or locked storage.** If the disk cannot keep up, or something holds
  the database lock (an external `sqlite3` shell, a long backup on slow
  storage), the backlog grows for as long as that lasts — the queue is
  unbounded so delivery never blocks. After roughly a minute of failed
  attempts a batch is given up.

These are properties of the design, not measured guarantees: no benchmark
of the commit latency on reference hardware is published yet (see
[Known Limitations](/guide/known-limitations#persistence-and-sqlite)). To
know your own window, alert on `ferrixd_persist_pending` and
`rate(ferrixd_persist_failed_total[5m]) > 0`.

## Configuration that matters

| Setting | Default | Effect on persistence |
| --- | --- | --- |
| `[persistence] path` | unset | no `[persistence]` block: nothing is written, history lives only in memory, registrations and self-registered accounts are not available |
| `[persistence] load_limit` | `5000` | how many of the most recent rows are loaded back into the in-memory rings at startup — older rows stay on disk but are not served by `CHATHISTORY` |
| `[persistence] search` | `true` | maintains the FTS5 index (triggers on the history table) — extra work in the same transaction |
| `[limits] history_len` / `history_max_targets` | `500` / `50000` | the in-memory rings that serve requests; independent of what is on disk |
| retention on disk | 100,000 rows (compiled in) | the history table is pruned to the newest 100,000 rows **at startup**; within a run it grows |

The batch size (256), the lock timeout (5 s), the retry schedule and the
2 s shutdown grace are compiled in and not configurable.

## Backups

`ferrixd ctl backup <file>` waits until everything accepted *before the
backup started* is committed, then copies the database online and records
that point in a manifest (`guaranteed` row and msgid). Messages accepted
while the copy runs may or may not be in it. Operations that had already
failed are reported as `failed_before_backup`, and a failure during the wait
makes the backup refuse. Verify a copy with `ferrixd verify-backup`. See
[Deployment → Backup](/guide/deployment#backup).

## Operator checklist

- Put the database on local, `fsync`-honouring storage. Network file
  systems and some container overlay setups do not give SQLite the
  guarantees above.
- Stop the server with `ferrixd ctl drain` (or give the service manager a
  stop timeout longer than 2 s and drain first) when no message may be lost.
- Alert on `ferrixd_persist_pending` growing and on any increase of
  `ferrixd_persist_failed_total`.
- Do not hold long transactions on the live database from outside; read it,
  or use `ferrixd ctl backup`.
