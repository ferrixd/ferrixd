# Architecture Decision Records

An Architecture Decision Record (ADR) captures one significant decision:
the context it was made in, what was decided, the alternatives that were
considered, and the consequences the project lives with. ADRs are
written so that a contributor who joins later can see **why** the code is
shaped the way it is — and what it would cost to change it.

## Records

| ADR | Title | Status |
| --- | --- | --- |
| [0001](/adr/0001-record-architecture-decisions) | Record architecture decisions | Accepted |
| [0002](/adr/0002-sqlite-persistence) | SQLite with a write-behind queue for persistence | Accepted |
| [0003](/adr/0003-partitioned-state) | Partitioned (sharded) shared state with per-connection mailboxes | Accepted |
| [0004](/adr/0004-wasmi-plugin-runtime) | `wasmi` as the WebAssembly plugin runtime | Accepted |
| [0005](/adr/0005-federation-model) | Federation: a spanning tree of pinned mutual-TLS links, with logical clocks and channel timestamps | Accepted |
| [0006](/adr/0006-no-lts-line-yet) | No long-term-support line for 1.x yet | Accepted |
| [0007](/adr/0007-update-check) | Update check against a static manifest | Accepted |
| [0008](/adr/0008-reporting-protocol) | Opt-in reporting with signed, separate identities | Accepted |
| [0009](/adr/0009-plugin-abi-policy) | One additive plugin ABI number, tested with frozen plugins | Accepted |
| [0010](/adr/0010-message-encryption) | Messages are encrypted with MLS, one group per sending device | Proposed |
| [0011](/adr/0011-external-identities) | An account belongs to one login authority | Proposed |

ADRs 0002–0005 record decisions taken before the ADR process existed
(1.0–1.9). They were written retroactively in December 2026 from the code,
the changelog and the design notes, and describe the decision as it is
implemented today.

## Process

- **When to write one.** Write an ADR for a decision that is expensive to
  reverse or that constrains future work: a storage engine, a
  concurrency model, a wire-protocol property, a sandbox boundary, a
  dependency that shapes the build. A bug fix or a new command does not
  need one.
- **How.** Copy the [template](/adr/template) to
  `docs/adr/NNNN-short-title.md` with the next free number, fill it in,
  add it to the table above and to the sidebar in
  `docs/.vitepress/navigation.mts`, and open a pull request. The ADR is
  reviewed like code; it is *Accepted* when the pull request is merged.
- **Changing a decision.** ADRs are not edited to reverse them. Write a
  new ADR that supersedes the old one, and set the old one's status to
  `Superseded by NNNN`. Corrections of fact (a wrong file name, a
  clarified consequence) may be edited in place.
- **Statuses.** `Proposed` → `Accepted` → (`Deprecated` | `Superseded by
  NNNN`). `Rejected` records an option that was deliberately not taken.
