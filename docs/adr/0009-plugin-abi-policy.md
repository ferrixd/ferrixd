# ADR 0009: One additive plugin ABI number, tested with frozen plugins

- **Status:** Accepted
- **Date:** 2026-12-23
- **Related:** [#130](https://github.com/ferrixd/ferrixd/issues/130),
  [policy](/reference/plugin-compatibility), [ABI reference](/reference/plugin-abi),
  [ADR 0004](/adr/0004-wasmi-plugin-runtime)

## Context

The plugin ABI has grown in four steps since 1.0 and nothing in it has been
removed. That was habit, not a promise: no page said what may change, and no
test would have noticed a break. CI built one example from the current source,
which shows that new plugins work, not that old ones still do. Plugins are
compiled files that operators may no longer be able to rebuild.

## Decision

- **A single integer** describes the ABI. It rises when a minor release adds
  something. Every level contains all earlier ones.
- **Within 1.x only additions.** An event that has to change incompatibly gets
  a new hook with a suffix; the old one stays. Removal needs a deprecation and
  a new major version.
- **The levels are part of the code.** `HOOK_EXPORTS` and `HOST_IMPORTS` in
  `plugin.rs` name the ABI that introduced each entry. `plugin inspect`
  derives the level a module needs from them, and a test compares them with the
  published `plugin-abi.json`.
- **Frozen modules** in `tests/fixtures/plugin-abi/`, one per level plus two
  real plugins of earlier releases, run in every build. They are never
  regenerated: a change that needs that breaks plugins.
- **Unknown imports are refused by name** at load, unknown hooks are logged.

## Alternatives considered

| Option | Pros | Cons |
| --- | --- | --- |
| Semantic version (`major.minor`) for the ABI | familiar | the major part could only change with ferrixd's own major version, so it would say nothing new |
| Separate versions per hook or capability | precise | authors and operators would have to compare lists instead of one number |
| A version in the import module's name (`ferrix4`) | incompatible versions could coexist | every level would need its own set of functions; not needed as long as changes are additive |
| The WebAssembly component model with WIT | typed interfaces, generated bindings | a different module format: all existing plugins and SDKs would have to change |

## Consequences

- Mistakes in the ABI stay for the whole of 1.x. A new hook or host function
  deserves the review of a public interface.
- An addition means: the table in `plugin.rs`, `plugin-abi.json`, the
  reference, and a new frozen module for the new level.
- What old plugins rely on without it being documented (exact fuel costs, log
  wording) is not covered, and the policy says so.
