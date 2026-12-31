---
maturity: stable
since: '1.0'
keywords: [WebAssembly, bots, moderation]
---

# WASM Plugins

ferrixd can load **WebAssembly plugins** that hook into server events:
they can veto or **rewrite** messages, veto joins, nick changes, topics,
parts, kicks, mode changes, and invites, observe connects, quits, away and
account changes, run on a timer, keep bounded persistent state, query a
read-only view of the server, and — when the operator grants it — act:
notices, messages, kicks, modes, topics, K- and G-Lines, `CONNECT`/`SQUIT`,
calls to allowlisted HTTP APIs, and a bot pseudo-client of their own.
Plugins run inside a
pure-Rust WASM interpreter ([`wasmi`](https://docs.rs/wasmi)) under a
strict sandbox:

- **No ambient authority.** A plugin can only call the host functions
  ferrixd provides (`ferrix.*`). No filesystem, no sockets, no process —
  persistence exists only through the host-managed, size-bounded
  key-value store, and the network only through the `http` grant, limited
  to the hosts you list in `[plugins.http]`.
- **A fuel budget per call and a memory cap per instance.** Every hook
  invocation gets a bounded number of WASM instructions (default
  5,000,000); linear memory tops out at `max_memory` (default 16 MiB). An
  infinite loop *traps* instead of wedging the server; unbounded
  `memory.grow` fails.
- **Fail-open on error.** If a plugin traps, runs out of fuel, or is
  malformed, the event is **allowed** and the trapped call's queued output
  is discarded — a broken plugin degrades to a no-op, never to a denial
  of service against your own users.
- **Deny-by-default capabilities.** Active abilities (sending notices or
  messages, kicking, setting modes and topics, K-Lining) work only when
  *you* grant them per plugin in the config; a plugin cannot grant itself
  anything. Plugin-produced text is sanitized (no CR/LF injection),
  budgeted, and rate-limited, and server-originated output never re-enters
  the plugin hooks.

## Enabling the plugin host

```toml
[plugins]
dir = "/etc/ferrixd/plugins"     # every *.wasm here is loaded at startup
fuel = 5000000                   # per-call instruction budget (optional)
max_memory = 16777216            # per-instance linear-memory cap in bytes (optional)
state_dir = "/var/lib/ferrixd/plugin-state"  # optional: persist plugin KV stores
expose_private_messages = false  # optional: feed DMs to plugins (privacy: your call)
expose_typing = false            # optional: feed typing notices to them, too
tick_secs = 0                    # optional: >0 calls ferrix_on_timer that often

[plugins.grants]                 # optional: per-plugin capabilities
"20-modbot" = ["send_notice", "kick", "mode"]

[plugins.config."20-modbot"]     # optional: settings the plugin reads back
report_channel = "#ops"
threshold = "5"
```

The grant names are `send_notice`, `send_message`, `kick`, `mode`, `topic`,
`kline`, and since ABI 4 the network-layer `gline`, `connect` and `squit`,
plus `http` and `bot`. Grant the narrowest set that does the job: `kline`
and `gline` ban hostmasks and disconnect everyone they match, `squit`
splits the network. An unrecognised name is logged and ignored — it never
becomes a grant.

Grants are re-read on `REHASH` and applied to the running plugins at once,
so removing a line from `[plugins.grants]` revokes it without a restart
(`ferrixd ctl plugin revoke <plugin> <capability>` does the same on the
spot).

If a plugin ships a **manifest** (a `name.plugin.toml` sidecar, or an
embedded `ferrix.manifest` section — see the
[ABI reference](/reference/plugin-abi#manifests-abi-4)), the server checks
its requested capabilities against your grants at load and refuses it with
a clear message when something is missing (`on_missing_grants = "degrade"`
loads it with what it was granted instead). `ferrixd plugin inspect
file.wasm` shows what a module is and what it would need before you deploy
it.

Files load in sorted filename order (which is also hook call order — handy
for prioritization: `10-antispam.wasm`, `20-links.wasm`). A file that fails
to load is logged and skipped; the server still starts.

## What plugins can do

| Hook | Fires on | Non-zero return means |
| --- | --- | --- |
| `ferrix_on_message` / `_v2` | every channel `PRIVMSG`/`NOTICE` (local and federated) | message blocked |
| `ferrix_on_private_message` | user-to-user `PRIVMSG`/`NOTICE` (only if `expose_private_messages`) | message blocked |
| `ferrix_on_tagmsg` | reactions and other messages that consist of tags only (ABI 5); typing only if `expose_typing` | dropped |
| `ferrix_on_join` | every channel join attempt (local and federated) | join rejected |
| `ferrix_on_nick` | a registered local client's nick change | nick change rejected |
| `ferrix_on_topic` | a local `TOPIC` that sets a new topic | topic change rejected |
| `ferrix_on_part` | a local `PART` | part rejected (user stays) |
| `ferrix_on_kick` | a local `KICK` (after the op check) | kick cancelled |
| `ferrix_on_mode` | a local channel `MODE` change (after the op check) | whole change cancelled |
| `ferrix_on_invite` | a local `INVITE` (after the checks) | invite cancelled |
| `ferrix_on_connect` | a client completes registration | *(observe-only)* |
| `ferrix_on_quit` | a registered client disconnects | *(observe-only)* |
| `ferrix_on_away` | a client goes away or comes back | *(observe-only)* |
| `ferrix_on_account` | a client logs in to or out of an account | *(observe-only)* |
| `ferrix_on_timer` | every `tick_secs` seconds, if you set it | *(observe-only)* |
| `ferrix_on_load` | once at load, with your granted capabilities | *(observe-only)* |
| `ferrix_on_http_response` | an `http_request` you made finished (ABI 4) | *(observe-only, may act)* |
| `ferrix_on_bot_message` | your bot was mentioned or messaged (ABI 4) | *(observe-only, may act)* |
| `ferrix_on_bot_status` | your bot came up or was disconnected (ABI 5) | *(observe-only, may act)* |
| `ferrix_on_bot_command` | somebody called a command of your bot (ABI 6) | *(observe-only, may act)* |
| `ferrix_on_bot_action` | somebody stops your bot, allows or refuses a step, or tells it something (ABI 6) | *(observe-only, may act)* |

The `message`, `tagmsg` and `join` hooks run for **local and federated traffic alike**, so policy is uniform
for everything this node delivers. The moderation hooks (`nick`, `topic`, `part`, `kick`, `mode`,
`invite`) run for local session commands, always *after* the channel's own permission checks —
plugin policy narrows authority, never widens it. `ferrix_on_timer` is the one hook with no
event behind it: it fires on the interval you configure (and only if some plugin exports it),
which is where cooldown expiry, counter rollover and scheduled announcements belong.
A blocked message is not delivered and
not recorded in history; the sender gets `FAIL PRIVMSG MSG_BLOCKED …`
(standard-replies, with NOTICE fallback), with your custom reason if the
plugin set one via `ferrix.set_reason`. Plugins are consulted in order;
the first block wins.

Beyond vetoing, message hooks can **rewrite**: call `ferrix.set_text` with
the replacement and return `0`. The rewritten text is what recipients,
history, and linked servers see, and what later plugins in the chain are
shown. The host sanitizes every plugin-produced string (CR/LF stripped,
length-capped), so a plugin can never smuggle protocol frames.

Plugins also get, without any grant:

- `ferrix.kv_get` / `ferrix.kv_set` — a per-plugin key-value store
  (bounded: 256 keys / 64 KiB; persisted under `state_dir` if configured).
  Karma counters, flood trackers, warn lists.
- `ferrix.now_ms` — wall-clock time for cooldowns and rate limiting.
- `ferrix.random_bytes` — entropy from the OS CSPRNG. A sandbox has none of
  its own, and nonces rolled from the clock are guessable.
- `ferrix.channel_members`, `ferrix.user_info`, `ferrix.user_channels`,
  `ferrix.channel_info`, `ferrix.server_info` — read-only queries against
  the live server state.
- `ferrix.config_get` — the operator's `[plugins.config.<name>]` settings,
  so one `.wasm` file ships to every network and is *configured*, not
  recompiled, per site.
- `ferrix.log` / `ferrix.log_at` — into the server log, at a level you pick.

Granted plugins can also **act**. Every action is queued during the hook
call and executed by the server afterwards, sourced from the server itself
(max 4 per hook call, 120/minute per plugin):

| Host function | Grant | Does |
| --- | --- | --- |
| `ferrix.send_notice` | `send_notice` | server NOTICE to a nick or channel |
| `ferrix.send_message` | `send_message` | server PRIVMSG to a nick or channel |
| `ferrix.kick` | `kick` | remove a user from a channel |
| `ferrix.set_mode` | `mode` | apply channel modes, e.g. `+b` or `+m` |
| `ferrix.set_topic` | `topic` | set or clear a channel topic |
| `ferrix.kline` | `kline` | ban a hostmask and disconnect who it matches |

That is enough for a moderation bot that warns, mutes the channel, bans the
mask, kicks the offender, and reports what it did — with the operator
deciding, grant by grant, how far it may go. Channel-directed notices and
messages are relayed to linked servers, so the whole channel sees them;
K-Lines, like the `KLINE` command, apply to the node that ran them.

### Network-wide automation (ABI 4)

`ferrix.gline`, `ferrix.connect` and `ferrix.squit` let a plugin act on the
whole link tree — an anti-abuse plugin that G-Lines a botnet, a link-health
plugin that re-dials a peer. Because their reach is the network, every
such action is **audited**: logged as `plugin.action`, counted in
`ferrixd_plugin_actions_total{plugin,action}`, and announced to every IRC
operator on the server. They also draw on a stricter budget (10 per
minute). G-Lines a plugin sets are recorded as `plugin:<name>`, so
`ferrixd ctl bans purge plugin:<name>` lifts them all at once.

### Bots and outbound HTTP: an LLM assistant (ABI 4)

Two more grants make "a helper bot in `#help`" possible without a separate
process — and without giving up the sandbox:

- **`bot`** gives the plugin a pseudo-client. It is a real session on the
  server (bot-mode `+B`), so it joins channels, gets banned and moderated,
  and threads its replies (`+reply`) like any user. When someone
  mentions it by name or messages it privately, the plugin's
  `ferrix_on_bot_message` hook fires; it answers with `ferrix.bot_say`. It can also
  offer [commands](/guide/bot-commands) that clients complete, and show the
  [steps](/guide/bot-steps) of its work. With `offered_in`, operators of channels
  [bring it in](/guide/channel-bots) themselves. A bot
  that was killed comes back by itself. To keep it out, ban it, or set
  `reconnect = false` in its `[plugins.bots]` entry.
- **`http`** lets the plugin make outbound HTTP requests — but only to
  hosts you list for it, asynchronously, with a timeout, a size cap and at
  most four in flight. The response comes back through
  `ferrix_on_http_response`.

```toml
[plugins.grants]
llm-assistant = ["bot", "http"]

[plugins.http]
llm-assistant = ["api.openai.com"]      # nothing else is reachable

[plugins.bots.llm-assistant]
nick = "helper"
channels = ["#help"]

[plugins.config.llm-assistant]
model = "<your model>"
api_key = "$env:OPENAI_API_KEY"          # read from the server's environment
```

The complete plugin is in
[`examples/plugins/llm-assistant`](https://github.com/ferrixd/ferrixd/tree/main/examples/plugins/llm-assistant):
it answers mentions through any OpenAI-compatible chat API, with a per-user
cooldown.

## Finding and installing plugins

The [plugin catalog](/reference/plugin-catalog) lists plugins with the grants
they need, their settings, and the ferrixd versions they work with. To install
one:

1. Get the module, or build it as its entry says, and look at it:
   `ferrixd plugin inspect word-filter.wasm`.
2. Put `word-filter.wasm` and its manifest `word-filter.plugin.toml` into
   `[plugins] dir`.
3. Add its grants and settings to the configuration.
4. Run `ferrixd ctl rehash`, so that the server knows the new settings, and
   `ferrixd ctl plugin load word-filter`. Then check `ferrixd ctl plugins`.

A plugin that works with one 1.x release works with every later one
([Plugin Compatibility](/reference/plugin-compatibility)), so an update of
ferrixd needs no update of your plugins.

## Without a restart

<Maturity level="beta" since="1.18" />

Clients and linked servers stay connected while a plugin changes:

| Command | Effect |
| --- | --- |
| `ferrixd ctl plugin load <name>` | loads `<name>.wasm` from `[plugins] dir` |
| `ferrixd ctl plugin reload <name>` | replaces the running plugin with the file as it is now |
| `ferrixd ctl plugin unload <name>` | stops it until it is loaded again, at the latest by a restart (to keep it away, take the file out of the directory) |

The name is that of the file, without `.wasm`. In the dashboard, the same
commands need the privilege `rehash`. Each change is logged (`plugin.changed`)
and announced to operators.

- **A module that is refused changes nothing.** The old plugin keeps running, and
  the command says why. A module is refused for the same reasons as at startup,
  and also if its `ferrix_on_load` traps.
- **Each event is seen by the old or by the new module**, never by both. Events
  for the plugin wait for the moment of the change. A call of a bot's command that was
  already checked against the old module's description is refused, and the caller is
  asked to try again.
- **The key-value store stays**, also without `state_dir`. What else the plugin had
  in memory is gone, so a plugin should keep in the store what it needs. When a
  plugin is *unloaded*, the store lasts only with `state_dir`.
- **Grants and settings** are those of the last `REHASH`. A grant taken away with
  `plugin revoke` stays away.
- **Its bot stays connected** and in its channels when the plugin is replaced, and
  the new module gets `ferrix_on_bot_status` as if the bot had just come. Steps the
  bot was showing end as failed, and commands the new module does not describe are
  gone. If its entry in `[plugins.bots]` changed, the bot disconnects and comes
  back with the new one. If the plugin no longer has the grant `bot`, its bot
  leaves. So it does when a plugin is unloaded.
- **An answer to an HTTP request** of the old module is dropped.

The rest of `[plugins]` (`dir`, `state_dir`, `fuel`, `tick_secs` and the two
`expose_` settings) is read at startup only. `REHASH` alone never loads or
replaces a module. A server that was started without `[plugins]` has to be
restarted first.

## Writing your own

[Developing Plugins](/guide/plugin-development) starts from a template and
covers the SDK, manifests, testing, errors and publishing. The exact contract
is the [Plugin ABI](/reference/plugin-abi).

## Choosing a fuel budget

Fuel is a deterministic instruction budget, not wall time. The default
(5,000,000) is generous for string scanning on chat-sized payloads while
still bounding a runaway loop to well under a millisecond of interpreter
work. Raise it if your plugin legitimately does heavy per-message work;
remember it runs on every channel message this node handles.

If a plugin exhausts its fuel, that call traps → the event is allowed →
the trap is logged. Watch your logs after deploying a new plugin.

## Debugging

- Load failures and traps appear in the server log with the plugin's
  filename.
- `ferrixd plugin inspect file.wasm` shows the manifest, the hooks a
  module exports, the `ferrix.*` functions it imports and the grants those
  need — before you deploy it.
- On a running server, `ferrixd ctl plugins` lists loaded plugins with
  their live grants and call/block/trap counters; the same counters are in
  [`/metrics`](/reference/metrics#plugin-counters).
- To try a plugin before it goes to production, run a
  [small local server](/guide/plugin-development#testing).
