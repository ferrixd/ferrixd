---
maturity: beta
since: '1.15'
keywords: [SDK, WebAssembly]
---

# Developing Plugins

This guide takes you from nothing to a plugin that runs in a server. The exact
contract is in the [Plugin ABI reference](/reference/plugin-abi); how long it
stays valid, in [Plugin Compatibility](/reference/plugin-compatibility); how
operators run plugins, in [WASM Plugins](/guide/plugins).

A plugin is a WebAssembly module. The server calls its **hooks**, functions
such as `ferrix_on_message_v2`, when something happens. The plugin answers
"allow" or "block", and calls **host functions** to look things up, remember
them or act. It has no other access: no files, no sockets, no clock of its
own.

## Your first plugin

You need [Rust](https://rustup.rs) and a copy of the
[template](https://github.com/ferrixd/ferrixd/tree/main/examples/plugins/template):

```sh
git clone --depth 1 https://github.com/ferrixd/ferrixd
cp -r ferrixd/examples/plugins/template my-plugin
cd my-plugin
cargo test
cargo build --release --target wasm32-unknown-unknown
```

This plugin answers `!ping`:

```rust
use ferrixd_plugin::{self as fx, Verdict};

fx::hook!(ferrix_on_message_v2, |ev| {
    if ev.str("text") == "!ping" {
        fx::send_message(ev.str("target"), "pong");
    }
    Verdict::Allow
});
```

| File | Contents |
| --- | --- |
| `src/lib.rs` | the plugin, with a unit test |
| `my-plugin.plugin.toml` | the [manifest](#the-manifest) |
| `rust-toolchain.toml` | installs the `wasm32-unknown-unknown` target |
| `.github/workflows/ci.yml` | tests and builds the plugin in your repository |

To make it yours, change the name in `Cargo.toml`, in the manifest and in the
manifest's file name.

## The SDK

The [plugin SDK](https://github.com/ferrixd/ferrixd-plugin-sdk) wraps the ABI
for Rust, C, C++, Zig, Go (TinyGo), AssemblyScript, Nim, D, Odin and C3: it
manages the memory events arrive in, reads their JSON, and gives every host
function a proper type. Each language has the same demo plugin, and CI runs all
ten in this version of ferrixd. The SDK's README has the build command for
each language.

- **For Rust, it is on [crates.io](https://crates.io/crates/ferrixd-plugin)**
  (`cargo add ferrixd-plugin`), and for AssemblyScript on
  [npm](https://www.npmjs.com/package/ferrixd-plugin). The
  [releases](https://github.com/ferrixd/ferrixd-plugin-sdk/releases) have one
  archive per language. A registry can be behind them. Cargo cannot use the
  repository as a `git` dependency, because it does not support the
  repository's SHA-256 object format.
- **Use a version that knows the ABI you need**: the SDK's
  [changelog](https://github.com/ferrixd/ferrixd-plugin-sdk/blob/main/CHANGELOG.md)
  says which one brought what. Plugins built with an older SDK run on this
  server, too.
- **Its license is MIT OR Apache-2.0**, like ferrixd's, from version 1.1.0 on.
  Version 1.0.0 is GPL-3.0-or-later. The SDK becomes part of your module, so a
  module built with 1.0.0 comes under the GPL's terms when you give it to
  others.

You can do without it. The
[word-filter](https://github.com/ferrixd/ferrixd/tree/main/examples/plugins/word-filter)
is a complete plugin in one file with no dependencies, and any language that
compiles to `wasm32` without WASI will do.

## Hooks

Export a hook and the server calls it; leave it out and nothing happens.

| Kind | Hooks | What they can do |
| --- | --- | --- |
| Messages | `ferrix_on_message_v2`, `ferrix_on_private_message` | block, or replace the text with `set_text`. Private messages only if the operator allows it |
| Tag messages | `ferrix_on_tagmsg` | block. Reactions and the like; typing notices only if the operator allows it (ABI 5) |
| Moderation | `ferrix_on_join`, `_nick`, `_topic`, `_part`, `_kick`, `_mode`, `_invite` | block |
| Observation | `ferrix_on_connect`, `_quit`, `_away`, `_account` | the answer is ignored |
| Own events | `ferrix_on_load`, `_timer`, `_http_response`, `_bot_message`, `_bot_status` (ABI 5), `_bot_command` and `_bot_action` (ABI 6) | the answer is ignored |

[The reference](/reference/plugin-abi#hook-exports-all-optional) lists what
each one receives. Things that surprise people:

- **Actions run after the hook, but before the message is delivered.** An
  answer sent from `ferrix_on_message_v2` appears *above* the message it
  answers. If that matters, store the answer and send it from
  `ferrix_on_timer`; the operator has to set `tick_secs` for that.
- **Your own output does not come back.** The server does not call hooks for
  what plugins send.
- **Other plugins run too**, in the order of their file names. The first
  block wins, and you see the text as earlier plugins left it.
- **`user_info` knows local users only.** Messages from linked servers arrive
  as well, and their senders are unknown to it.
- **New fields can appear** in any event. Ignore what you don't know.

## The manifest

The manifest says what the plugin is and what it needs. It is installed next
to the module, as `my-plugin.plugin.toml` beside `my-plugin.wasm`:

```toml
name = "my-plugin"                # the file name, without .wasm
version = "0.1.0"
abi = 4                           # the ABI you wrote it against
description = "Answers !ping"
capabilities = ["send_message"]   # the grants it needs

[config]                          # default settings
answer = "pong"
```

- **`capabilities`**: every action needs a grant from the operator. If one
  you list is missing, the server refuses the plugin at startup and says
  which, instead of letting it fail later. Ask only for what you use.
- **`abi`**: a server with an older ABI refuses the plugin with a clear
  message. `ferrixd plugin inspect` shows the lowest level your module needs
  (*uses*).
- **`[config]`**: defaults for the settings you read with `config_get`. The
  operator overrides them in `[plugins.config.my-plugin]`. They are all
  strings.
- **`sha256`** pins the module, for example in a release.

All rules are in the [reference](/reference/plugin-abi#manifests-abi-4).

## Building

```sh
cargo build --release --target wasm32-unknown-unknown
ferrixd plugin inspect target/wasm32-unknown-unknown/release/my_plugin.wasm
```

`inspect` reports what would keep the module from loading, such as a function
the server does not provide or WASI imports, and what is probably a mistake,
such as a misspelled hook:

```text
  hooks      ferrix_on_mesage
  uses       plugin ABI 3 (server provides 6)
  note       ferrix_on_mesage is not a hook of plugin ABI 6 and is never called
```

## Testing

**The logic, natively.** Keep decisions in functions without host calls and
test them with `cargo test`, as the template does. Outside WebAssembly the
SDK's host functions do nothing.

**The module, without a server.** `ferrix-mockhost`, from the
[SDK's releases](https://github.com/ferrixd/ferrixd-plugin-sdk/releases), runs
one hook with the server's limits and prints what the plugin did:

```sh
ferrix-mockhost call my_plugin.wasm ferrix_on_message_v2 \
  '{"source":"alice","target":"#lobby","text":"!ping"}' --config answer=hello
```

```json
{
  "returned": 0,
  "blocked": false,
  "trap": null,
  "actions": [{ "action": "message", "target": "#lobby", "text": "hello" }],
  "refused": [],
  "fuel_used": 50909
}
```

(Shortened.) `--grant` limits the grants, and `--world world.json` supplies the
users and channels that queries find.

**In a server.** Save this as `dev.toml`, put module and manifest into
`plugins/`, and connect an IRC client to `127.0.0.1:6667` without TLS.
`ferrixd run --dev` does not work here: it reads no configuration.

```toml
[server]
name = "dev.example"
plain_bind = "127.0.0.1:6667"
tls_bind = "127.0.0.1:6697"

[tls]
self_signed_dev = true

[control]
socket = "ctl.sock"

[plugins]
dir = "plugins"
tick_secs = 1

[plugins.grants]
my-plugin = ["send_message"]
```

```sh
ferrixd -c dev.toml
ferrixd -c dev.toml ctl plugin reload my-plugin   # after each build
ferrixd -c dev.toml ctl plugins     # calls, blocks and traps so far
```

## Errors

**A plugin that fails allows the event.** When a call traps (a panic, an
access outside the memory, no fuel left), the server logs `plugin.trap`, counts
it, throws away everything that call queued, and carries on as if the plugin
were not there. A filter that crashes on some message therefore lets it
through.

| What happens | What the server does |
| --- | --- |
| panic or other trap | allows the event, logs `plugin.trap`, counts it |
| an action returns `1` (`http_request`: a negative number) | it was refused: no grant, an invalid target, or the budget is used up (4 per call, 120 a minute). Without a grant, the log says so |
| a query returns `-1` | there is no such nick, channel, key or setting |
| a query returns more than your buffer holds | nothing was written: ask again with a buffer of that length. The SDK does |
| `kv_set` returns `1` | the store is full (256 keys, 64 KiB) |
| the module does not load | logs `plugin.refused` with the reason; the server starts without the plugin |

So:

- **Don't unwrap what comes from outside.** Treat a field that is missing or
  has an unexpected type as "nothing to do".
- **Check what actions return**, and log a refusal once rather than for every
  message.
- **A trap does not reset your memory.** The module lives on with whatever
  state the failed call left. Change your state last, after everything that
  can fail.

## Logging

`log_at(level, text)` writes to the server's log, up to 4,096 bytes at a time:
`0` debug, `1` info, `2` warn, `3` error. The lines carry the plugin's name:

```text
INFO plugin log: my-plugin loaded, server ABI 6 plugin=my-plugin
```

Debug lines appear with `ferrixd --log debug`. Log what an operator needs to
know, not what people write: messages are private, and logs are kept.

`ferrixd ctl plugins` and
[`/metrics`](/reference/metrics#plugin-counters) count calls, blocks and
traps. Traps should stay at zero.

## Fuel and memory

Each call may use 5,000,000 units of **fuel**, about one per WebAssembly
instruction, unless the operator changes it. Then it traps. A hook that checks
a message needs some 50,000 to 500,000; `fuel_used` from the mock host tells
you. Test with the longest message you can get and with a full store: loops
over every byte are what adds up. While your hook runs, that message waits.

**Memory** is limited to 16 MiB. The server asks your `alloc` for space before
each event and never gives it back, so reuse one buffer. The SDK does; a
plugin that allocates each time fills its memory in time and then does nothing.

What has to survive a restart or a
[replacement](/guide/plugins#without-a-restart) belongs in the **key-value
store**, not in memory. No hook announces either: write what matters when it
changes. It is written to disk only if the operator sets `state_dir`.

## Publishing

1. Test it with the ferrixd version you name, and say which grants it needs
   and why.
2. Tag a release. Attach the `.wasm` and the manifest if you want to spare
   people the build.
3. Add it to the [catalog](/reference/plugin-catalog#adding-your-plugin).

A new ferrixd 1.x release does not require a new build of your plugin:
[that is promised](/reference/plugin-compatibility).

## Examples

| Plugin | Shows |
| --- | --- |
| [template](https://github.com/ferrixd/ferrixd/tree/main/examples/plugins/template) | the SDK, a setting, an action, project layout |
| [word-filter](https://github.com/ferrixd/ferrixd/tree/main/examples/plugins/word-filter) | blocking, without SDK or dependencies |
| [greeter](https://github.com/ferrixd/ferrixd/tree/main/examples/plugins/greeter) | JSON events, a grant, the key-value store |
| [llm-assistant](https://github.com/ferrixd/ferrixd/tree/main/examples/plugins/llm-assistant) | a bot and outbound HTTP |
