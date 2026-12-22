# ADR 0002: SQLite with a write-behind queue for persistence

- **Status:** Accepted (recorded retroactively)
- **Date:** 2026-12-21 (decision taken for 1.0, July 2026; extended through 1.9)
- **Related:** [#115](https://github.com/ferrixd/ferrixd/issues/115),
  [#113](https://github.com/ferrixd/ferrixd/issues/113),
  [Persistence & Durability](/guide/persistence)

## Context

An IRC server that keeps history must store every message of every
channel it hosts, while delivering those messages with low latency. The
project goals that constrain the choice:

- **One static binary.** Releases are fully static musl builds for many
  targets, built without `cmake`, OpenSSL or a C++ toolchain. Running
  ferrixd must not require a separate database server.
- **Message delivery must not wait for the disk.** A slow disk should slow
  durability, never chat.
- **Operators back up and inspect one file**, with standard tools.
- Besides history, the server needs a small, rarely written, strongly
  consistent store: registered channels, accounts and their credentials,
  later the E2EE key directory and Web Push subscriptions.
- Full-text search (`soju.im/search`) arrived in 1.4 and should not need a
  second engine.

## Decision

All durable state lives in **one SQLite database** (`[persistence] path`),
embedded through `rusqlite` with SQLite compiled in (`bundled`), in WAL
mode. It is written through two paths:

1. **History is write-behind.** Recording a message assigns its `msgid`,
   stores it in the in-memory ring that serves `CHATHISTORY` and pushes it
   onto an unbounded queue; for ordinary messages fan-out to the recipients
   follows and never waits for the queue (kept `TAGMSG`s, the lines of
   a multiline batch and plugin-sent messages are delivered first and
   recorded afterwards; a `STATUSMSG` is delivered but never recorded).
   One dedicated OS thread owns the
   history connection and commits the queue in transactions of up to 256
   operations, retrying transient errors (about a minute when the database
   is locked, about 16 s for an immediate error such as a full disk). The
   in-memory rings, not the database, serve history requests; the database
   exists to survive restarts and to back search.
2. **Registrations are synchronous.** Channel registrations, accounts, the
   key directory and Web Push state are rare writes; `chanreg.rs` writes
   them on its own connection behind a mutex, inside the command that
   changes them.

Search is an FTS5 table over the history table, kept up to date by
triggers. Online backups use SQLite's backup API (`ferrixd ctl backup`).
Uploads keep their own SQLite index next to the upload store.

## Alternatives considered

| Option | Pros | Cons |
| --- | --- | --- |
| PostgreSQL / MySQL | concurrent writers, replication, mature tooling for large archives | a second service to install, secure, back up and upgrade; network round trips; contradicts "one binary" |
| Embedded key-value store (RocksDB, LMDB, sled, redb) | fast appends | RocksDB needs a C++ build; no SQL for inspection; no built-in full-text search; schema and migrations by hand |
| Append-only log files | simplest write path | indexing, pruning, redaction and search all hand-written; no transactions for registrations |
| Synchronous SQLite writes for history | a delivered message is durable | every message waits for an `fsync`; disk latency becomes chat latency; a locked database stalls delivery |
| No persistence (memory only) | nothing to operate | history, registrations and accounts lost on every restart |

## Consequences

- **Positive.** No external service; one file to back up and inspect
  (`sqlite3` works on it in WAL mode); transactions for the registration
  store; FTS5 search with no extra dependency; the static build stays
  free of C++ and `cmake`.
- **Negative — a durability window.** Delivery and the commit are
  independent, so a delivered message may not yet be durable. A crash loses what was accepted but not committed; a clean
  shutdown waits only 2 s. This is documented on
  [Persistence & Durability](/guide/persistence) and observable via
  `ferrixd_persist_pending`.
- **Negative — an unbounded queue.** If the disk is slower than the
  traffic for a long time, memory holds the difference; failed batches are
  dropped after the retries run out — about a minute while the database is
  locked, about 16 s for an immediate error such as a full disk
  (`ferrixd_persist_failed_total`).
- **Negative — single node, single writer.** Each server of a federated
  network has its own database; there is no shared or replicated store and
  no high-availability failover. History rows with an id at or below the
  newest id minus `retain_messages` (default 100,000) are deleted, at
  startup and (since 1.11) continuously while running — fewer rows can
  remain when redactions and erasures left gaps — and only `load_limit`
  rows are loaded back, so `CHATHISTORY` is not a long-term archive.
  Archives of up to 10 million messages are benchmarked
  ([Benchmarks](/internals/benchmarks#sqlite-archive), #113): `SEARCH` and
  writes stay usable, but disk use and restart time grow with the archive.
- **Code that depends on this decision:** `persist.rs` (writer, retries,
  pruning), `history.rs` (`PersistSink`, progress counters, flush
  barriers), `chanreg.rs` (synchronous store and migrations), `search.rs`,
  `backup.rs`, `cli.rs` (shutdown grace), the `ferrixd_persist_*` metrics.
