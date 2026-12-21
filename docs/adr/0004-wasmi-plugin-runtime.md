# ADR 0004: `wasmi` as the WebAssembly plugin runtime

- **Status:** Accepted (recorded retroactively)
- **Date:** 2026-12-21 (decision taken for 1.0, July 2026; ABI extended up to v4 in 1.4)
- **Related:** [#114](https://github.com/ferrixd/ferrixd/issues/114),
  [#129](https://github.com/ferrixd/ferrixd/issues/129),
  [WASM Plugins](/guide/plugins), [Plugin ABI](/reference/plugin-abi)

## Context

Operators want to extend moderation (spam filters, word filters, bots)
without forking the daemon. Plugin code is written by third parties and
must be treated as **untrusted**. Requirements:

- a plugin cannot read or write server memory, files or the network except
  through host functions the operator grants;
- a plugin with an infinite loop or a memory leak cannot wedge or crash the
  server;
- the sandbox must not weaken the hardening of the process — in particular
  `MemoryDenyWriteExecute=true` under systemd, i.e. no writable-executable
  memory;
- the build stays pure Rust and static (no `cmake`, no C/C++ runtime), on
  every release target including 32-bit ARM, i686 and Android;
- hooks run on the message path, so their cost must be bounded per call.

## Decision

Plugins are WebAssembly modules executed by the **`wasmi`** interpreter
(currently `wasmi` 2.x):

- every hook call runs under a deterministic **fuel** budget
  (`[plugins] fuel`, default 5,000,000) and each instance's linear memory
  is capped (`max_memory`, default 16 MiB); running out of either traps;
- a runtime trap or fuel exhaustion **fails open**: the event is allowed,
  the trap is logged and counted per plugin (`traps`) in `/metrics`;
- a malformed module or a missing required export is **refused at load
  time**: it is logged as an error (`plugin.refused`) and does not run;
  a missing optional hook is not a trap — the event is allowed without a
  log entry or a count, except that a plugin without the v2
  channel-message hook has its v1 hook (raw text) called instead, which
  can still block the message;
- the only authority a plugin has is the set of host imports in the
  `ferrix` namespace; actions (notices, kicks, modes, K-/G-lines, HTTP,
  bots, …) are each behind an explicit per-plugin grant, deny by default;
- hooks run synchronously on the task that handles the event, one call at a
  time per plugin instance.

## Alternatives considered

| Option | Pros | Cons |
| --- | --- | --- |
| `wasmtime` (Cranelift JIT) | much faster execution; epoch interruption; mature | generates machine code at run time, so `MemoryDenyWriteExecute` must be relaxed; large dependency; JIT support differs per target |
| `wasmer` | several back-ends, including an interpreter | large dependency; the JIT back-ends have the same W^X problem |
| Embedded scripting language (Lua, Rhai) | easy for plugin authors | Lua needs a C library; Rhai has no instruction-level budget by default; a single language instead of "anything that compiles to WASM" |
| Native shared-library plugins | fastest, full power | no sandbox at all; incompatible with `unsafe_code = "forbid"` and with static musl builds |
| Out-of-process plugins over IPC | strong isolation via the OS | process management, IPC latency on the message path, and a protocol to version |

## Consequences

- **Positive.** No JIT: the process keeps `MemoryDenyWriteExecute`; the
  dependency is pure Rust and builds for all release targets. Fuel bounds the
  guest instructions of each hook call deterministically and turns an
  infinite loop into a trap; host work after the call — the periodic flush
  of plugin key-value state to `state_dir` — is outside the fuel budget. Plugins can be
  written in any language that targets `wasm32-unknown-unknown`.
- **Negative — speed.** An interpreter is slower than JIT-compiled code;
  heavy plugins (large regex sets, parsing) cost noticeably more CPU per
  message. Because hooks run synchronously, a plugin that uses most of its
  fuel adds that time to the latency of the event it filters. The runtime's
  resource usage is not yet benchmarked
  ([#114](https://github.com/ferrixd/ferrixd/issues/114)).
- **Negative — fail-open.** A crashing filter plugin degrades to "no
  filtering" rather than blocking traffic. This keeps the server available
  but means a broken moderation plugin lets spam through; operators must
  watch the trap counters.
- **Negative — ABI surface.** The ABI is a project-specific contract
  (`ferrix` imports, hook exports, the memory contract), versioned within
  1.x; there is no SDK yet
  ([#129](https://github.com/ferrixd/ferrixd/issues/129),
  [#130](https://github.com/ferrixd/ferrixd/issues/130)).
- **Code that depends on this decision:** `plugin.rs` (host, hooks, fuel,
  grants), `pluginpkg.rs` (manifests), `bot.rs`, `netclient.rs` (plugin
  HTTP), the `ferrixd plugin inspect` command, `examples/plugins/`.
