# Plugin ABI

The exact contract between ferrixd and a WASM plugin. To write one, start with
[Developing Plugins](/guide/plugin-development). What may change, and how, is
in [Plugin Compatibility](/reference/plugin-compatibility). The same contract
as data:
[plugin-abi.json](https://ferrixd.github.io/ferrixd/plugin-abi.json).

## Runtime

- Interpreter: [`wasmi`](https://docs.rs/wasmi) — pure Rust, no JIT.
- Target: any `wasm32-unknown-unknown` module (no WASI — there is no
  filesystem to import anyway).
- Loading: every `*.wasm` in `[plugins].dir`, sorted by filename; that
  order is also hook invocation order. A file that fails to instantiate is
  logged and skipped.
- Fuel: each hook call executes under `[plugins].fuel` instructions
  (default **5,000,000**). Exhaustion traps the call.
- Memory: a plugin's linear memory may grow up to `[plugins].max_memory`
  bytes (default **16 MiB**); a `memory.grow` beyond the cap fails.
- Timer: with `[plugins].tick_secs > 0` the host calls `ferrix_on_timer`
  on every loaded plugin that exports it, on the same fuel budget as any
  other hook.
- Error policy: **fail-open** — a trap, missing export at call time, or
  out-of-fuel condition allows the event and logs the failure. A trapped
  call's queued output (replacement text, reason, actions) is discarded:
  the hook behaves as if it never ran. A plugin can degrade to a no-op; it
  cannot take the server down or veto by crashing.

## Required exports

| Export | Signature | Purpose |
| --- | --- | --- |
| `memory` | linear memory | the host reads/writes event payloads here |
| `alloc` | `(i32) -> i32` | return a pointer to `len` writable bytes; the host calls this before each event to place the payload |

`alloc` may be a trivial bump allocator; **the host never frees what it
returns**. Exactly one payload is live per hook call (the host allocates,
writes, calls the hook, and the hook consumes it before returning), so the
safe idiom is to reuse a single fixed buffer. A plugin that instead hands
out fresh memory on every call — and never reclaims it — grows its own
linear memory monotonically until it hits `max_memory`, after which every
`alloc` fails and the plugin fail-opens. That is bounded (it can never
exhaust host RAM beyond the per-instance cap), but it silently disables the
plugin, so manage the buffer deliberately.

## Hook exports (all optional)

Every hook has the signature `(ptr: i32, len: i32) -> i32` and receives a
UTF-8 payload written at `ptr` (`len` bytes). Return `0` to allow;
non-zero blocks the event (except the observe-only hooks, whose return
value is ignored).

### Veto hooks

| Export | Payload (JSON unless noted) | Blocked event yields |
| --- | --- | --- |
| `ferrix_on_message` | raw message text (v1) | `FAIL PRIVMSG MSG_BLOCKED` |
| `ferrix_on_message_v2` | `{"source","target","text"}` | `FAIL PRIVMSG MSG_BLOCKED` |
| `ferrix_on_private_message` | `{"source","target","text"}` | `FAIL PRIVMSG MSG_BLOCKED` (on the sender's server; on a recipient's server it is dropped silently, see below) |
| `ferrix_on_tagmsg` | `{"source","target","tags":{…}}` (ABI 5) | `FAIL TAGMSG MSG_BLOCKED` |
| `ferrix_on_join` | `{"nick","channel"}` | `FAIL JOIN JOIN_BLOCKED` |
| `ferrix_on_nick` | `{"old","new"}` | `432 ERR_ERRONEUSNICKNAME` |
| `ferrix_on_topic` | `{"nick","channel","topic"}` | `FAIL TOPIC TOPIC_BLOCKED` |
| `ferrix_on_part` | `{"nick","channel","reason"}` | `FAIL PART PART_BLOCKED` |
| `ferrix_on_kick` | `{"nick","channel","target","reason"}` | `FAIL KICK KICK_BLOCKED` |
| `ferrix_on_mode` | `{"nick","channel","modes"}` (raw mode string + args) | `FAIL MODE MODE_BLOCKED` |
| `ferrix_on_invite` | `{"nick","channel","target"}` | `FAIL INVITE INVITE_BLOCKED` |

### Observe-only hooks (return value ignored)

| Export | Payload | Fires when |
| --- | --- | --- |
| `ferrix_on_connect` | `{"nick","user","host","account"}` (`account` may be `null`) | a client completed registration |
| `ferrix_on_quit` | `{"nick","reason"}` | a registered client disconnects (QUIT, drop, KILL) |
| `ferrix_on_away` | `{"nick","message"}` (`message` is `null` when the user came back) | a registered client set or cleared its away state |
| `ferrix_on_account` | `{"nick","account"}` (`account` may be `null`) | a client logged in to or out of an account |
| `ferrix_on_timer` | `{"tick":<n>,"now_ms":<n>}` | every `[plugins].tick_secs` seconds (see below) |
| `ferrix_on_load` | `{"api":6,"plugin":"<name>","granted":["…"]}` | once at load time, reporting the granted capabilities |
| `ferrix_on_http_response` | `{"id","status","headers":{…},"body"}` or `{"id","error"}` | an `http_request` finished (ABI 4); delivered only to the plugin that asked. May act |
| `ferrix_on_bot_message` | `{"source","account","target","channel","private","text","msgid"}` (`channel`/`account`/`msgid` may be `null`) | the plugin's bot was mentioned by name in a channel, or messaged privately (ABI 4). May act |
| `ferrix_on_bot_status` | `{"nick","connected","reason"}` (`reason` is `null` when `connected`) | the plugin's bot came up or was disconnected (ABI 5); delivered only to that plugin. May act |
| `ferrix_on_bot_command` | `{"source","account","context","channel","command","options":{…},"msgid"}` (`account`/`channel`/`msgid` may be `null`) | somebody called one of the commands the plugin's bot described (ABI 6); delivered only to that plugin, after the server has checked the call. `context` is `public`, `private` or `pm`. May act |
| `ferrix_on_bot_action` | `{"source","account","operator","target","action","workflow","step","content"}` (`account`/`step`/`content` may be `null`) | somebody who may do so steers the work of the plugin's bot (ABI 6), see [steps of a bot](#steps-of-a-bot); delivered only to that plugin. May act |

Rules:

- If a plugin exports both `ferrix_on_message` and `ferrix_on_message_v2`,
  **only v2 is called**.
- Channel message hooks fire for every channel `PRIVMSG`/`NOTICE` this
  node delivers — locally originated **and** relayed over S2S.
- `ferrix_on_private_message` fires **only** when the operator set
  `[plugins].expose_private_messages = true`; by default plugins never see
  DMs. It fires on the server of the sender and on the server of a
  recipient relayed over S2S (single lines and multi-line messages alike);
  a server that only passes a DM on towards its recipient does not run it.
- `ferrix_on_tagmsg` fires for messages that consist of tags only:
  reactions, typing notices and what else clients send that way. `tags` holds
  them by name, unescaped, with `null` for one without a value. Notices that
  someone is typing are left out unless the operator set
  `[plugins].expose_typing = true`, and private ones, as private messages, unless
  `expose_private_messages` is on. It fires for local and relayed ones; one
  from a linked server is dropped without a `FAIL`.
- `ferrix_on_nick` fires for a **registered** client's nick change (not
  for the nick chosen during the initial handshake); `ferrix_on_topic`,
  `ferrix_on_kick`, `ferrix_on_mode` (channel modes only, after the op
  check), and `ferrix_on_invite` fire after the channel's own permission
  checks — plugin policy narrows authority, never widens it.
- Plugins are consulted in load order; the **first block short-circuits**
  (later plugins don't see the event).
- A blocked message is not delivered, not echoed, and not recorded in
  history — on the server whose plugin blocked it. A message from another
  server that a plugin here blocks (a relayed channel message, or a DM to
  a local user) is dropped here without a `FAIL`: the sender's server has
  already echoed and recorded it, and the servers it reached before keep
  it. A rewrite here applies here (and, for a channel message, on the
  servers it is passed on to).
- `ferrix_on_timer` only runs when the operator set `[plugins].tick_secs`
  to a non-zero value **and** at least one plugin exports the hook; there
  is no event context, so `set_text` does nothing and only actions apply.
  Ticks are skipped rather than queued if the host falls behind.

## Host imports

Module name `ferrix`. This is the complete ambient authority of a plugin;
everything else is compute under the fuel budget.

### Always available

| Import | Signature | Behavior |
| --- | --- | --- |
| `log` | `(ptr, len)` | logs a UTF-8 string at `info` level, truncated to 4096 bytes |
| `set_text` | `(ptr, len)` | replace the current message's text (message hooks only, then return `0`). Sanitized: CR/LF/NUL stripped, capped at 400 bytes. Later plugins see the rewritten text; the rewrite reaches echo, history, and the S2S relay |
| `set_reason` | `(ptr, len)` | set a custom reason for the `FAIL` reply when this call returns non-zero. Control characters stripped, capped at 200 bytes |
| `kv_set` | `(kptr, klen, vptr, vlen) -> i32` | store a value under a UTF-8 key; empty value deletes. `0` = ok, `1` = a bound was exceeded |
| `kv_get` | `(kptr, klen, outptr, outcap) -> i32` | returns the value length, written to `outptr` when `outcap` suffices; `-1` when absent |
| `now_ms` | `() -> i64` | wall-clock milliseconds since the Unix epoch (for cooldowns; not monotonic across clock adjustments) |
| `channel_members` | `(cptr, clen, outptr, outcap) -> i32` | JSON array of the channel's member nicks (local + remote, first 512). Returns the needed length, written when it fits; `-1` for an unknown channel |
| `user_info` | `(nptr, nlen, outptr, outcap) -> i32` | JSON `{"nick","user","host","account","away","oper","bot"}` for a locally connected user. Same length contract; `-1` for an unknown nick |
| `user_channels` | `(nptr, nlen, outptr, outcap) -> i32` | JSON array of the channels a locally connected user is in (first 512). Same length contract; `-1` for an unknown nick |
| `channel_info` | `(cptr, clen, outptr, outcap) -> i32` | JSON `{"name","topic","topic_set_by","topic_set_at","modes","members","remote_members","bans","created_at","registered"}`. The `+k` key is never reported. `-1` for an unknown channel |
| `server_info` | `(outptr, outcap) -> i32` | JSON `{"name","sid","network","version","users","remote_users","channels","opers","servers","uptime_secs"}` |
| `config_get` | `(kptr, klen, outptr, outcap) -> i32` | read one operator-supplied setting from `[plugins.config.<plugin>]`. Same length contract; `-1` when the key is unset (so "" and "not configured" stay distinguishable) |
| `random_bytes` | `(outptr, len) -> i32` | fill up to **256** bytes from the OS CSPRNG; returns the count written, `-1` on failure. A sandbox has no entropy of its own — do not roll nonces from `now_ms` |
| `log_at` | `(level, ptr, len)` | like `log`, choosing the severity: `0` debug, `1` info, `2` warn, `3` error (anything else: info) |

### Capability-gated (see `[plugins].grants`)

Every action below returns `0` when it was queued and `1` when it was
refused — no grant, an invalid target, or the budget exhausted. All of them
execute host-side *after* the hook call returns, sourced from the server
itself.

| Import | Capability | Signature | Behavior |
| --- | --- | --- | --- |
| `send_notice` | `send_notice` | `(tptr, tlen, ptr, len) -> i32` | queue a server NOTICE to a nick or channel |
| `send_message` | `send_message` | `(tptr, tlen, ptr, len) -> i32` | queue a server PRIVMSG to a nick or channel |
| `kick` | `kick` | `(cptr, clen, nptr, nlen, rptr, rlen) -> i32` | remove a nick from a channel; an empty reason becomes `Kicked by <plugin>` |
| `set_mode` | `mode` | `(cptr, clen, mptr, mlen) -> i32` | apply a channel mode change, e.g. `"+b nick!*@*"` or `"+m"` |
| `set_topic` | `topic` | `(cptr, clen, tptr, tlen) -> i32` | set a channel topic, truncated to the advertised `TOPICLEN` in characters; empty text clears it |
| `kline` | `kline` | `(mptr, mlen, rptr, rlen) -> i32` | K-Line a `nick!user@host` glob and disconnect whoever it matches |

#### Network layer (ABI 4)

These act on the whole link tree, so each one is **audited** — a
`plugin.action` log event, the `ferrixd_plugin_actions_total{plugin,action}`
counter, and a server notice to every local IRC operator — and draws on a
separate, stricter budget of **10 per rolling minute** (in addition to the
general one).

| Import | Capability | Signature | Behavior |
| --- | --- | --- | --- |
| `gline` | `gline` | `(mptr, mlen, rptr, rlen) -> i32` | network-wide ban, applied like `GLINE`: local K-Line, matching users disconnected, propagated to every linked server. Recorded as set by `plugin:<name>`, so `ferrixd ctl bans purge plugin:<name>` removes everything one plugin set |
| `connect` | `connect` | `(nptr, nlen) -> i32` | bring up the configured `[[links]]` peer `name` (like `CONNECT`) |
| `squit` | `squit` | `(sptr, slen, rptr, rlen) -> i32` | drop a directly-linked server (like `SQUIT`) |

#### Outbound HTTP (ABI 4)

| Import | Capability | Signature | Behavior |
| --- | --- | --- | --- |
| `http_request` | `http` | `(ptr, len) -> i32` | JSON `{"method","url","headers":{…},"body"}` (method `GET`/`POST`/`PUT`/`PATCH`/`DELETE`, default `GET`). Returns a request id `> 0`; the answer arrives later through `ferrix_on_http_response`. `-1` not granted, `-2` malformed or host not allow-listed, `-3` too many in flight or budget spent |

The URL's host must be listed for the plugin in `[plugins.http]`: a bare
host allows the scheme's default port (443/80) only, `host:port` that port
(e.g. `"127.0.0.1:11434"` for a local model server). URLs whose path
contains spaces or control characters are refused. The
server performs the request off the hot path with a 30 s timeout, a 256 KiB
response cap and at most **4** requests in flight per plugin; `Host`,
`Content-Length`, `Connection` and `Transfer-Encoding` cannot be set by the
plugin, and header values may not contain line breaks. `https://` is
verified against Mozilla's root store.

#### Bot pseudo-client (ABI 4)

With the `bot` grant and a `[plugins.bots.<plugin>]` entry, the server runs
a pseudo-client for the plugin: a real session (bot-mode `+B`, joined to the
configured channels) whose commands go through the ordinary dispatcher —
so channel modes, bans, flood rules and other plugins' policies apply to it
like to any user.

| Import | Capability | Signature | Behavior |
| --- | --- | --- | --- |
| `bot_join` | `bot` | `(cptr, clen) -> i32` | join a channel |
| `bot_part` | `bot` | `(cptr, clen, rptr, rlen) -> i32` | leave a channel |
| `bot_say` | `bot` | `(ptr, len) -> i32` | JSON `{"target","text","reply_to","notice"}`: send a message (or notice). `reply_to` is a `msgid` and becomes a thread reply (`+reply`, plus `+draft/reply` for older clients). Text may contain line breaks; it is split into lines of ≤ 400 bytes, at most 8 per call (longer answers end in `[…]`), up to 4000 bytes in total. `channel_context` (ABI 6, optional) names the channel a private answer is about. `workflow` (ABI 6, optional) is the workflow this answer ends, and `failed` says that it did not work out |
| `bot_commands` | `bot` | `(ptr, len) -> i32` | say which commands the bot has (ABI 6), see below. The list replaces the one before. `1` if it is not valid; the reason is in the log |
| `bot_workflow` | `bot` | `(ptr, len) -> i32` | report what the bot is doing (ABI 6), see [below](#steps-of-a-bot). `1` if it is not valid; the reason is in the log |

A bot that is killed or loses its connection comes back by itself, after 2
seconds and then after longer and longer pauses of up to 5 minutes, to its
configured channels and those it was in. A ban on it keeps it out like any
user, and `reconnect = false` in `[plugins.bots.<plugin>]` turns this off. While
it is away, `bot_join`, `bot_part` and `bot_say` return `1`. Its commands can be set at
any time, best in `ferrix_on_load` or `ferrix_on_bot_status`.

`bot_commands` takes this JSON (`contexts` must have at least one entry, the
fields `options`, `requires`, `choices` and the descriptions of options are
optional):

```json
{
  "commands": [
    {
      "name": "weather",
      "description": "Look up the weather",
      "contexts": ["public", "private"],
      "options": [
        { "name": "city", "type": "string", "required": true, "description": "Which one?" },
        { "name": "unit", "type": "string", "choices": ["celsius", "kelvin"] }
      ],
      "requires": { "account": true, "min-channel-rank": "op" }
    }
  ]
}
```

Contexts are `public`, `private` (about a channel, to the bot alone) and `pm`. Types
are `string`, `int`, `bool`, `user` and `channel`. A rank is `voice` or `op`; such a
command cannot have the context `pm`, where nobody has a rank.
There are at most 64 commands with 16 options each, 64 choices for an option,
200 characters in a description, and 24 KiB in total. Users call the commands with
[bot commands](/guide/bot-commands). The server checks the name, the options, the
place and what the command requires, answers a wrong call itself, and only then
calls `ferrix_on_bot_command`. A bot answers with `bot_say` and the `msgid` as
`reply_to`; for a call in private, `target` is the caller and `channel_context`
the channel.

#### Steps of a bot

A bot that needs a while can show its [steps](/guide/bot-steps) (ABI 6). It starts a
workflow, reports steps, and ends the workflow with its answer. Each report is one
call of `bot_workflow`:

```json
{ "workflow": "w1", "state": "start", "target": "#help", "name": "Looking it up",
  "trigger": "<msgid of the question>", "features": ["interactive", "approval"] }
```

```json
{ "workflow": "w1", "step": "s1", "type": "tool-call", "state": "pending-approval",
  "tool": "shell", "label": "Restart the server", "content": { "cmd": "restart" } }
```

| Field | Values |
| --- | --- |
| `workflow`, `step` | IDs of your choice: 1 to 64 of `a-z`, `A-Z`, `0-9`, `-`, `_`, `.`, `~`, `+`. Clients see others, which never come twice |
| `state` of a workflow | `start`, `reasoning`, `running`, and at the end `complete`, `failed` or `cancelled` |
| `state` of a step | `start`, `running`, `pending-approval` (needs the feature `approval`), `complete`, `failed`, `cancelled` |
| `type` of a step | `reasoning`, `tool-call` (needs `tool`), `tool-result`, `text` |
| `content` | an object for `tool-call`, a string for the others. A string is added to what the step had before |
| `target`, `name`, `trigger`, `features` | only at the start. `target` is a channel or a nick |

End a workflow with `"workflow": "w1"` in `bot_say`, or with a last report if there is
no answer. An answer that the server refuses or blocks ends it with `failed`. The
server ends one with `failed` after ten minutes without a report or a decision.

A workflow whose `target` is a nick belongs to that user. If they change their nick,
the server sends the steps and the answer to the new one; go on using the `target` you
began with. If they leave, nobody gets them. The same goes for a channel that gets
another name. An answer that comes after the end of its workflow is sent without
steps, to the same user or channel; one to a nick with an unknown `workflow` is not
sent.

Decisions of users come to `ferrix_on_bot_action`:

| `action` | Meaning | Who may |
| --- | --- | --- |
| `approve`, `reject` | go on with the step, or do not | who asked, and channel operators |
| `cancel` | stop all of it | who asked, and channel operators |
| `input` | `content` has a text for you, at most 1000 bytes | who asked |

The server checks this and drops all other decisions. Who asked is whoever sent the
message in `trigger`, if the plugin got that message; without it, only channel
operators can decide. `cancel` and `input` need the feature `interactive`. A step is
decided once. The bot has to act on it: after `cancel` it reports `cancelled`, and
the server adds who it was.

A string that does not fit into one message goes out in pieces, up to about 20 KB. A
longer one is cut, an object that is too large is left out, and clients are told so.
Everybody in the channel sees the steps: **leave out what is secret**.

Action budget: at most **4** actions per hook call and **120** per rolling
minute per plugin. Server-originated output does **not** re-enter the
plugin hooks, so a plugin cannot feed itself an event loop.

Bounds and shapes:

- Targets are at most 64 bytes and may not contain whitespace, `,`, `*`,
  `?`, `!` or control characters. `kick`, `set_mode` and `set_topic`
  require a channel (`#…`).
- A mode string is one `[+-]` flag word (≤128 bytes) plus at most **8**
  arguments of ≤64 bytes each (`"+bo mask nick"`). `o`/`v` arguments are nicks; the host
  translates them to network UIDs. A nick that resolves to nobody cancels
  the **whole** change rather than applying half of it. Since 1.17, a ban can have
  an [end](/guide/channels#bans-that-end-t) (`~t:<minutes>:<mask>`); it does not
  shorten an entry for the same mask that is there already.
- A K-Line mask is at most 128 bytes, carries no whitespace and no leading
  `:` (extended `~a:account` masks are fine). It is recorded as set by
  `plugin:<name>`, applies to this node like the `KLINE` command, and — as
  with `KLINE` — is not propagated across the network.
- Channel-directed notices and messages are relayed to the peers holding
  members, so plugin output reaches the whole channel, not just this node.
  Kicks, modes and topics likewise reach the whole network, attributed to the
  server whose plugin produced them and recorded in every node's history.
- Actions the plugin queued during a call that later traps are discarded
  along with the rest of its output.

### Key-value store bounds

| Bound | Value |
| --- | --- |
| keys per plugin | 256 |
| key length | 128 bytes (UTF-8) |
| value length | 8192 bytes |
| total (keys + values) | 64 KiB |

The store is per-plugin and in-memory; with `[plugins].state_dir` set, the
host persists it to `<state_dir>/<plugin>.kv`: a change is written after at
most about 3 seconds, off the wasm execution path, and once more when the server
stops. Plugins never see the file.

### Operator settings

`ferrix.config_get` reads `[plugins.config.<plugin>]` — a plain string
table the operator fills in, so one `.wasm` file can be deployed with
site-specific parameters instead of recompiled per network:

```toml
[plugins.config.greeter]
channel = "#lobby"
message = "Welcome!"

[plugins.grants]
greeter = ["send_notice"]
```

The table is read once at load time. It is configuration, not state: a
plugin cannot write to it (that is what the key-value store is for).

A value of the form `"$env:NAME"` is replaced by the server's environment
variable `NAME` at load time, so secrets such as API keys stay out of the
config file:

```toml
[plugins.config.llm-assistant]
api_key = "$env:OPENAI_API_KEY"
```

## Manifests (ABI 4)

A plugin may describe itself with a TOML manifest — either a **sidecar**
file next to the module (`modbot.wasm` → `modbot.plugin.toml`) or embedded
in the module as a custom section named **`ferrix.manifest`**. The sidecar
wins if both exist; a bare `.wasm` with neither loads exactly as before.

```toml
name = "modbot"
version = "1.2.0"
abi = 4                                # the ABI it needs
description = "Kicks flooders"
capabilities = ["send_notice", "kick"] # what it needs
sha256 = "…"                           # optional, sidecar only: pin the module bytes

[config]                               # defaults under [plugins.config.<name>]
threshold = "5"
```

At load the host:

- refuses a manifest that needs a **newer ABI**, whose `sha256` does **not
  match** the module, or that names an **unknown capability** (an embedded
  manifest cannot carry `sha256`: the checksum would have to cover itself);
- compares `capabilities` with `[plugins.grants]` and, when something is
  missing, **refuses** the plugin with a precise log line
  (`plugin.refused`) — or, with `[plugins] on_missing_grants = "degrade"`,
  loads it with the granted subset;
- warns when the module imports host functions whose capabilities the
  manifest does not request;
- merges `[config]` under the operator's settings (the operator wins).

`ferrixd plugin inspect <file.wasm>` prints the manifest, the module's
hooks and host imports and the capabilities those imports need, without
loading it into a server.

## Grant revocation

Grants are re-read on **`REHASH`** and applied to the *running* plugins: a
capability removed from `[plugins.grants]` stops working immediately, and
each revocation is logged (`plugin.revoked`) and announced to operators.
`ferrixd ctl plugin revoke <plugin> <capability>` revokes one grant on the
spot (until the next REHASH re-reads the file); `ferrixd ctl plugins` lists
every plugin with its live grants and counters.

## Replacement at runtime

`ferrixd ctl plugin reload` starts the new module, with the key-value store of
the old one, and calls its `ferrix_on_load` before it takes over. If that traps,
the old module goes on, and what the new one changed in the store is dropped. If
its bot is connected, `ferrix_on_bot_status` follows. HTTP request ids go on from
those of the old module, and answers to its requests are not delivered.
[For operators](/guide/plugins#without-a-restart)

## Call sequence

For each event, per plugin, the host:

1. serializes the event payload (UTF-8/JSON as above);
2. calls the plugin's `alloc(len)` → `ptr`;
3. writes the payload into `memory` at `ptr`;
4. sets the fuel budget and calls the hook with `(ptr, len)`;
5. interprets the return value (`0`/non-zero), treating any trap as `0`
   (allow) and discarding the trapped call's queued output;
6. applies a surviving replacement (`set_text` + return `0`) and executes
   queued actions.

Payloads are never null-terminated; always use the `len` you're given.

## Versioning expectations

The current level is ABI 6. Every ABI 1–5 plugin loads and runs unchanged, and
stays supported for all of 1.x: [Plugin Compatibility](/reference/plugin-compatibility).

What a module can get wrong is caught when it loads: one that imports a
function the server does not provide is refused with the function's name, and
an export that looks like a hook but is none (`ferrix_on_mesage`), or has the
wrong signature, is logged as `plugin.hook_ignored`. `ferrixd plugin inspect`
reports the same beforehand.
