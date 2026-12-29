# ADR 0005: Federation — a spanning tree of pinned mutual-TLS links, with logical clocks and channel timestamps

- **Status:** Accepted (recorded retroactively)
- **Date:** 2026-12-21 (decision taken for 1.0, July 2026; TS6 bridge in 1.1, rotation in 1.5)
- **Related:** [#122](https://github.com/ferrixd/ferrixd/issues/122),
  [#119](https://github.com/ferrixd/ferrixd/issues/119),
  [#120](https://github.com/ferrixd/ferrixd/issues/120),
  [Federation](/guide/federation), [S2S Protocol](/reference/s2s-protocol)

## Context

Several ferrixd servers should form one IRC network: shared channels,
network-wide nicks, messages and moderation. The design had to answer
four questions:

1. **Trust** — who may link, and how is a peer authenticated?
2. **Topology** — may servers form cycles, and how are frames routed?
3. **Ordering and conflicts** — how do servers agree after a split, when
   both sides changed the same nick or channel?
4. **Compatibility** — can it talk to existing charybdis-family networks?

IRC networks traditionally form a **spanning tree**: every server pair is
connected by exactly one path, so flooding a frame to every link except the
one it came from reaches each server exactly once. Conflicts after a
netsplit are traditionally resolved by **timestamps** (TS6): the older
channel or nick wins. Both rely on rough clock agreement between servers.

## Decision

- **Trust: explicit, per peer.** A link is mutual TLS with the peer's
  certificate **SHA-256 fingerprint pinned** in the configuration (two pins
  during a planned rotation), plus a shared link password compared in
  constant time. No CA trust, no plaintext link mode. Routed frames
  (users, channels, server introductions) have their origin checked
  against the link that routes that SID — except that `STOPIC` and
  `SMODE` with the server-less source `*` are accepted from any
  authenticated link without a route check; network-wide frames such as
  `SBAN`, `SWALLOPS`, `SACCT` and `SKEY` are trusted from any
  authenticated link.
- **Topology: a tree, enforced.** Each server introduction carries its
  uplink, so every server knows the whole tree. A handshake or
  introduction that names an already known SID or server name would close
  a cycle and is refused (`ERROR`, link dropped). Frames are forwarded to
  every link except the one they arrived on (spanning-tree flooding),
  deduplicated per link for channel fan-out. Redundant links are allowed in
  the configuration but only one path is active: a refused link keeps
  re-dialling every 30 s and acts as a warm standby.
- **Ordering: per-link FIFO over a unique path.** Because there is exactly
  one path between two servers and each hop is an ordered TLS stream,
  frames from one origin arrive everywhere in the order they were sent.
  There is no global order across origins.
- **Logical clocks: reserved, not yet relied on.** The protocol defines a
  Lamport clock (`s2s::Lamport`, `tick`/`observe`) and the `UID` frame
  carries a `<lamport>` field. The current implementation sends `0` in
  that field and does not use received values: no conflict rule depends on
  it today. The field is kept so that a future version can order
  introductions without changing the frame format.
- **Conflicts: deterministic rules.**
  - *Nicks:* a nick held anywhere on the network is refused locally (`433`);
    a genuine collision after a split is resolved by comparing network
    UIDs — the smaller UID wins and the other user is killed. This needs no
    clock.
  - *Channels:* `SJOIN` and `SMODE` carry the channel's creation timestamp
    (Unix seconds from the creating server's wall clock); on a netjoin the
    **older** channel wins and the younger side loses its modes and member
    status, as in TS6. Since 1.17 a topic also says how old its channel is and
    goes with it, but after a split the topic set last stays.
- **Compatibility:** a link may be marked `protocol = "ts6"`; the TS6 bridge
  translates at that edge and the rest of the network keeps the native
  protocol. New native frames are added only backwards-compatibly
  (optional trailing parameters; unknown frames are ignored), so mixed 1.x
  versions interoperate.

## Alternatives considered

| Option | Pros | Cons |
| --- | --- | --- |
| Full mesh / arbitrary graph with loop detection by message IDs | redundant paths, no single point of failure | every frame needs a network-unique ID and a duplicate cache on every server; ordering across paths is lost; much harder to reason about netsplits |
| CA-based TLS trust for links | familiar PKI | any certificate the CA issues could link; revocation is slow; pinning is explicit per peer |
| Pure Lamport/vector-clock conflict resolution (no wall clocks) | no dependence on clock agreement | needs persistent causal metadata on every object; channel ages are what IRC users expect to win; not compatible with TS6 |
| Adopt TS6 as the native protocol | interoperable with solanum & co. by default | no message tags, `msgid`, `REDACT`, `RENAME`, calls or metadata frames; ferrixd features would stop at the server boundary |
| A central coordinator (one authoritative hub) | simple consistency | single point of failure and a bottleneck; not federation |

## Consequences

- **Positive.** Routing is simple and loop-free by construction; netsplits
  are well defined (everything behind the dropped link splits off); a
  peer cannot inject state for servers it does not route; mixed-version
  networks keep working.
- **Negative — no redundancy while linked.** Every server on the path
  between two others is a single point of failure for them. When a hub
  goes down, the tree splits until a standby link reconnects — its next
  attempt starts about 30 s after the previous one ended, and a hanging
  attempt delays it further; there is no recovery deadline. This needs a
  running dial loop: a standby added with `REHASH` and refused on its one
  `CONNECT` attempt is not retried after a split until a restart.
- **Negative — wall clocks still matter for channels.** Channel conflict
  resolution and `server-time` tags use the servers' wall clocks. Clock
  skew does not break convergence (both sides compare the same numbers and
  reach the same result), but a server with a clock far in the past can win
  channel conflicts it should lose. Servers should run NTP.
- **Negative — the Lamport field is unused.** Documentation must not
  promise Lamport ordering until the implementation relies on it; this ADR
  is the reference for its status.
- **Code that depends on this decision:** `link.rs` (transport, handshake,
  pins, auto-dial), `s2s.rs` (frames, `Lamport`), `state.rs` (routing,
  `route_authorize`, `remote_join`, netsplit handling), `ts6.rs`.
