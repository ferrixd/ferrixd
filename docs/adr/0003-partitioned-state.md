# ADR 0003: Partitioned (sharded) shared state with per-connection mailboxes

- **Status:** Accepted (recorded retroactively)
- **Date:** 2026-12-21 (decision taken for 1.0, July 2026)
- **Related:** [#117](https://github.com/ferrixd/ferrixd/issues/117),
  [Architecture](/internals/architecture#concurrency-model)

## Context

An IRC server is a large shared data structure — who is connected, which
channels exist, who is in them, with which modes — that every connection
reads and many connections change at the same time. Traditional IRC
daemons run one single-threaded event loop over that structure. ferrixd
targets tens of thousands of connections per node on ordinary multi-core
hosts, written in safe Rust (`unsafe_code = "forbid"`), with these
requirements:

- a slow or malicious client must not slow down anyone else;
- no lock may be held while waiting for I/O;
- the design must stay deadlock-free as features are added;
- commands must be authorized in one place.

## Decision

- **One async task pair per connection** on a tokio multi-threaded
  runtime with a fixed number of worker threads: a *reader* task that
  decodes lines, applies the inbound rate limit and dispatches commands,
  and a *writer* task that drains the connection's **bounded mailbox**
  (its SendQ) to the socket.
- **Shared state is partitioned**, not behind one lock and not owned by one
  actor. The registries in `state::Server` are `DashMap`s (internally
  sharded hash maps) keyed by case-folded nick and channel name, and by
  client id; each channel and each client has its own `parking_lot` mutex
  for its data. Channel members are keyed by client id, so a nick change
  re-keys nothing.
- **Delivery is "snapshot under lock, send after unlock":** fan-out
  collects the recipients' mailbox handles while holding the channel lock,
  drops the lock, then sends. Sends never block: a full mailbox
  disconnects that recipient (`SendQ exceeded`).
- **Locking discipline:** at most one channel lock at a time; the only
  permitted nesting is channel data → client data, never the reverse; no
  lock is held across an `.await` or any I/O.
- **The command dispatcher is the single authorization chokepoint.**

## Alternatives considered

| Option | Pros | Cons |
| --- | --- | --- |
| One global `Mutex`/`RwLock` around all state | trivially consistent | every command on every core serialises on one lock; one slow critical section stalls the server |
| Single event-loop actor owning all state (the classic ircd model) | no locks, deterministic ordering | uses one core for all command processing; a slow handler stalls everyone; harder to scale beyond one core |
| One actor per channel | channel operations serialise naturally | cross-channel operations (QUIT, NICK, KILL) need multi-actor coordination; more message hops per delivery |
| One OS thread per connection | simple blocking code | ~MBs of stack per connection; does not reach ~100k connections |

## Consequences

- **Positive.** Contention is per shard and per entry, so unrelated
  channels proceed in parallel. Memory per connection is a budget (the
  mailbox is bounded). Backpressure from a slow reader never reaches the
  sender's task. The density measurements in
  [`loadtest/`](https://github.com/ferrixd/ferrixd/tree/main/loadtest)
  depend on this design.
- **Negative.** There is no global ordering of events across channels;
  each channel's lock orders its own events. Operations spanning several
  channels (QUIT, NICK, netsplit cleanup) visit them one at a time, so an
  observer can see a partially applied change for a moment. The locking
  rules are enforced by review and tests, not by the type system — a
  violation can deadlock.
- **Negative.** A recipient whose mailbox is full is disconnected rather
  than slowed down; very large channels need a large enough `sendq_lines`.
- **Code that depends on this decision:** `state.rs` (registries,
  `ClientEntry`/`ChannelEntry`), `connection.rs` (reader/writer tasks,
  SendQ), `deliver.rs` (per-recipient rendering), `command.rs` (dispatch).
  The locking rules are documented in
  [Architecture → Locking discipline](/internals/architecture#locking-discipline).
