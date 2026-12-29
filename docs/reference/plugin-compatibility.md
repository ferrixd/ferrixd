# Plugin Compatibility

What plugin authors can rely on: which ABI versions ferrixd supports, what may
change, and how a change that breaks plugins would happen. The ABI itself is
described in the [reference](/reference/plugin-abi). The policy applies from
1.15.0 on; until then no hook, host function or signature had been removed or
changed either.

**In short: a plugin that works with a ferrixd 1.x release works with every
later 1.x release, without being rebuilt.**

## Supported versions

| ABI | Since ferrixd | What it added | Status |
| --- | --- | --- | --- |
| **6** | 1.17.0 | commands and steps of bots, more fields for `bot_say` | current |
| **5** | 1.16.0 | hooks for tag messages and for the state of the bot | supported |
| **4** | 1.4.0 | manifests, G-Lines and links, outbound HTTP, bots | supported |
| **3** | 1.3.0 | messages, kicks, modes, topics, K-Lines, timer, settings, server and channel queries | supported |
| **2** | 1.2.0 | part, kick, mode, invite, private-message and lifecycle hooks, rewriting, key-value store, notices | supported |
| **1** | 1.0.0 | message and join hooks, log; nick and topic hooks since 1.1.0 | supported |

All of them are supported for the whole of 1.x. Nothing is deprecated.

The same as data, with every hook, host function, signature and the ABI that
introduced it:
[plugin-abi.json](https://ferrixd.github.io/ferrixd/plugin-abi.json). The ABI
of each ferrixd release is in the
[release manifest](/guide/updates) (`plugin_abi`).

To see what a module needs and what a server has:

```sh
ferrixd plugin inspect my-plugin.wasm    # uses       plugin ABI 3 (server provides 6)
```

## The version number

The ABI has a single number, separate from the version of ferrixd. It rises
by one when a ferrixd **minor** release adds hooks, host functions or
capabilities. All additions of one release share a number, and patch releases
never change it. Each level contains the ones before it.

Three places show it:

- **`abi` in the manifest** is the level the plugin was written against. A
  server with a lower one refuses to load it.
- **`api` in the `ferrix_on_load` event** is the level of the server. A plugin
  can use it to do more on newer servers, with one restriction: a host
  function the server lacks cannot be imported at all, so a module that
  imports one needs a server that has it. Hooks can always be exported; older
  servers do not call them.
- **`plugin_abi` in the release manifest** is the level of a release, so an
  operator sees a change before updating.

## What may change within 1.x

| Allowed: additions | Not allowed |
| --- | --- |
| a new hook, as an optional export | removing or renaming a hook, host function, capability or manifest field |
| a new host function | changing the signature of one, or what its return values mean |
| a new capability | requiring a grant for what worked without one |
| a new field in an event or a query's answer | removing a field, or changing its type or meaning |
| a new optional manifest field, together with a new ABI number, because older servers refuse unknown fields | a new required export or manifest field |
| a higher limit | a lower default limit for fuel, memory, the store or actions |
| a new event for an existing hook, if it is of the same kind | calling a hook at another point, so that a veto no longer prevents the event |

An event that has to change incompatibly gets a **new hook with a suffix**, as
`ferrix_on_message_v2` did, and the old hook keeps working next to it.

For plugins, this means:

- ignore fields you do not know, and don't rely on their order;
- treat a return value outside the documented ones as an error;
- do not depend on the wording of log lines, or on the exact amount of fuel an
  operation costs. It can change with the interpreter; keep a reserve.

**Exceptions.** A security problem that cannot be fixed compatibly may change
behaviour in any release. The changelog says so under *Security* and *Upgrading
from*, and names what plugins have to do. What operators configure around
plugins (`[plugins]`) falls under the
[stability promise](/internals/roadmap#stability-promise-1-x) for
configuration.

## Deprecation

Something that is to go away is deprecated first:

1. **Announced** in the changelog of a minor release under *Deprecated*, with
   its replacement. It gets an entry in `deprecated` in
   [plugin-abi.json](https://ferrixd.github.io/ferrixd/plugin-abi.json) and in
   the table above.
2. **Visible**: from that release on, `ferrixd plugin inspect` prints a note
   and the server logs a warning at startup for each plugin that uses it.
3. **Kept working** for the rest of 1.x, and for at least **one minor release
   and 90 days** after the announcement, whichever is later.
4. **Removed** in the next major release at the earliest, with an entry in the
   [migration guide](#migration-guide).

This is the [release policy](/internals/release-policy#incompatible-changes)
applied to plugins.

## How it is tested

CI checks this for every change to ferrixd:

- **Frozen plugins**, `crates/ferrixd/tests/plugin_abi.rs`: one module per ABI
  level that has every hook and calls every host function of that level, the
  example from the plugin guide of 1.1.0, and the `llm-assistant` of 1.4.0.
  They have been compiled once and are never rebuilt. If one stops working, the
  change is wrong.
- **The published description** has to match the server: names, signatures,
  capabilities, event and answer fields.
- **Today's examples and the template** are built from source, installed as
  documented, and used over IRC in a running server
  (`ci/plugins/plugins.py`).
- **The demo plugins of the SDK's latest release**, one for each of its ten
  languages, run in the server in the same way.

## Migration guide

Nothing in 1.x requires a migration. These are the steps that are worth
taking, and the form a required one would have.

### To ABI 6 from ABI 5

Nothing has to change. The hooks `ferrix_on_bot_command` and `ferrix_on_bot_action`
and the new fields of `bot_say` do nothing on older servers, but a module that imports
`bot_commands` or `bot_workflow` does not load there. State `abi = 6` and ferrixd 1.17.0 then.

### To ABI 5 from ABI 4

Nothing has to change. Both additions are hooks, which older servers do not
call. So a plugin that can do without them exports them and keeps `abi = 4` in
its manifest: with `abi = 5`, servers before 1.16.0 refuse to load it.

### To ABI 4 from an earlier level

Nothing has to change. To use the new functions:

1. Add a [manifest](/reference/plugin-abi#manifests-abi-4) with `abi = 4` and
   the capabilities you use. Operators then learn about a missing grant when
   the server starts, not when the plugin fails to act.
2. Raise the ferrixd version you state to 1.4.0.

### From `ferrix_on_message` to `ferrix_on_message_v2`

The older hook receives the bare text and is not deprecated. To learn who
wrote a message and where, export the newer one. **If both are exported, only
the newer one is called**, so remove the old one:

| Property | `ferrix_on_message` | `ferrix_on_message_v2` |
| --- | --- | --- |
| Receives | `hello` | `{"source":"alice","target":"#lobby","text":"hello"}` |
| Returns | 0 allows, anything else blocks | the same |

### From an `alloc` that allocates every time

The plugin guide of ferrixd 1.0 and 1.1 showed an `alloc` that returned new
memory for each event. The server never frees it, so such a plugin fills its
16 MiB in time, and from then on does nothing. Keep one buffer only, and
free or reuse it for the next event, as the
[word-filter](https://github.com/ferrixd/ferrixd/blob/main/examples/plugins/word-filter/src/lib.rs)
does, or use the SDK.

### A future incompatible change

For each one, this section will name what is removed and since when it has been
deprecated, show the code before and after, and say how to support both the
old and the new ferrixd with one source. The release will be a new major
version of ferrixd. Its manifest check refuses plugins it cannot run and says
why; they do not fail silently.
