# Plugin Catalog

Plugins for ferrixd that you can install, or read to see how one is written.
To write your own, start with [Developing Plugins](/guide/plugin-development).

- **Official** plugins live in the
  [ferrixd repository](https://github.com/ferrixd/ferrixd/tree/main/examples/plugins).
  CI builds them, runs them in a real server and checks what they do, for
  every change to ferrixd.
- **Community** plugins are everything else, wherever they are hosted. Their
  maintainers answer for them. An entry means that somebody showed the plugin
  to work with the ferrixd version named; it is **not a security review**.

A plugin can only do what you grant it, but what you grant it, it can do. Read
the source of a community plugin before you give it `kline`, `gline`, `mode`
or `http`, and note that every plugin sees the channel messages of your
server.

## Installing a plugin

The plugins are published as source. With
[Rust](https://rustup.rs) installed:

1. **Build** it, in the plugin's directory at the version or revision listed:

   ```sh
   rustup target add wasm32-unknown-unknown
   cargo build --release --target wasm32-unknown-unknown
   ```

2. **Copy** the module and its manifest into the plugin directory
   (`[plugins] dir`), under the same name. cargo writes `_` where the name has
   `-`:

   ```sh
   cp target/wasm32-unknown-unknown/release/word_filter.wasm /etc/ferrixd/plugins/word-filter.wasm
   cp word-filter.plugin.toml /etc/ferrixd/plugins/
   ```

3. **Look** at what you are about to run: its hooks, the grants it needs and
   the ABI it uses.

   ```sh
   ferrixd plugin inspect /etc/ferrixd/plugins/word-filter.wasm
   ```

4. **Configure** it, as shown with each plugin. The names in
   `[plugins.grants]` and `[plugins.config]` are the file name without
   `.wasm`.
5. **Restart** ferrixd. Plugins are loaded at startup only. `ferrixd ctl
   plugins` then lists them with their grants and counters.

A plugin that needs a newer ABI, or a grant you have not given, is refused at
startup; the log says why (`plugin.refused`). More in the
[plugin guide](/guide/plugins).

The FlauschCode plugins share one repository with a build script of their own
that runs in a container and writes the manifests:
`OUT=/etc/ferrixd/plugins ./build.sh`.

<!-- catalog:begin (ci/plugins/catalog.py --write) -->

## Official plugins

| Plugin | What it does | ABI | ferrixd | Grants |
| --- | --- | --- | --- | --- |
| [greeter](#greeter) | Welcomes people who join a channel for the first time | 3 | ≥ 1.4.0 | `send_notice` |
| [llm-assistant](#llm-assistant) | A bot that answers mentions through an OpenAI-compatible chat API | 4 | ≥ 1.4.0 | `bot`, `http` |
| [word-filter](#word-filter) | Blocks channel messages that contain listed words | 3 | ≥ 1.4.0 | none |

### greeter

Welcomes people who join a channel for the first time. Shows how a plugin acts with a grant and remembers something. It keeps the last few hundred people it has greeted, by nick and channel. They are forgotten at a restart unless `[plugins] state_dir` is set.

| | |
| --- | --- |
| Version | 1.0.0 |
| Plugin ABI | 3 |
| ferrixd | 1.4.0 or later |
| Tested with | every ferrixd release, by CI |
| Grants | `send_notice` |
| License | MIT OR Apache-2.0 |
| Maintainer | ferrixd, [source](https://github.com/ferrixd/ferrixd/tree/main/examples/plugins/greeter) |

```toml
[plugins.grants]
greeter = ["send_notice"]

[plugins.config.greeter]
channels = "#lobby, #help"
message = "Welcome to {channel}, {nick}! The rules are in the topic."
```

| Setting | Meaning |
| --- | --- |
| `channels` | comma-separated channels; empty greets nobody |
| `message` | the notice; `{nick}` and `{channel}` are filled in |

### llm-assistant

A bot that answers mentions through an OpenAI-compatible chat API. Shows a bot of its own and outbound HTTP. Whoever writes to the bot sends that text to the API you configure: tell your users. A cooldown per person limits the cost.

| | |
| --- | --- |
| Version | 0.1.1 |
| Plugin ABI | 4 |
| ferrixd | 1.4.0 or later |
| Tested with | every ferrixd release, by CI |
| Grants | `bot`, `http` |
| License | MIT OR Apache-2.0 |
| Maintainer | ferrixd, [source](https://github.com/ferrixd/ferrixd/tree/main/examples/plugins/llm-assistant) |

```toml
[plugins.grants]
llm-assistant = ["bot", "http"]

[plugins.http]
llm-assistant = ["api.openai.com"]

[plugins.bots.llm-assistant]
nick = "helper"
channels = ["#help"]

[plugins.config.llm-assistant]
model = "<your model>"
api_key = "$env:OPENAI_API_KEY"
```

| Setting | Meaning |
| --- | --- |
| `model` | the model to ask for (required) |
| `api_key` | the API key (required); `$env:NAME` reads it from the environment |
| `endpoint` | the chat-completions URL; its host must be in `[plugins.http]` |
| `system_prompt` | the instructions for the model |
| `max_tokens` | longest answer, in tokens |
| `cooldown_secs` | seconds between two questions of one person |

### word-filter

Blocks channel messages that contain listed words. The smallest useful plugin, and the one to read first: one file, no SDK, no dependencies. A listed word blocks a message when it occurs as a whole word, in any case. The sender sees the configured reason.

| | |
| --- | --- |
| Version | 1.0.0 |
| Plugin ABI | 3 |
| ferrixd | 1.4.0 or later |
| Tested with | every ferrixd release, by CI |
| Grants | none |
| License | MIT OR Apache-2.0 |
| Maintainer | ferrixd, [source](https://github.com/ferrixd/ferrixd/tree/main/examples/plugins/word-filter) |

```toml
[plugins.config.word-filter]
words = "casino, lottery"
reason = "No advertising, please"
```

| Setting | Meaning |
| --- | --- |
| `words` | comma-separated words; empty blocks nothing |
| `reason` | what the sender is told |

## Community plugins

| Plugin | What it does | ABI | ferrixd | Grants |
| --- | --- | --- | --- | --- |
| [flauschcode-antiflood](#flauschcode-antiflood) | Slows down floods and repeated messages, kicks repeat offenders | 3 | ≥ 1.4.0 | `send_notice`, `kick` |
| [flauschcode-chanbot](#flauschcode-chanbot) | Keeps channels open with a bot, gives accounts operator status, protects topic and modes | 4 | ≥ 1.4.0 | `bot`, `mode` |
| [flauschcode-greeter](#flauschcode-greeter) | Welcomes newcomers once per account or nick | 3 | ≥ 1.4.0 | `send_notice` |
| [flauschcode-karma](#flauschcode-karma) | Counts nick++ and nick--, answers !karma | 3 | ≥ 1.4.0 | `send_message` |
| [flauschcode-linkguard](#flauschcode-linkguard) | Lets only people with an account post links | 3 | ≥ 1.4.0 | none |
| [flauschcode-seen](#flauschcode-seen) | Answers !seen with when and where somebody was last active | 3 | ≥ 1.4.0 | `send_message` |

### flauschcode-antiflood

Slows down floods and repeated messages, kicks repeat offenders. Limits how many messages a person may send, and how often the same one. Operators and bots are exempt.

| | |
| --- | --- |
| Version | 1.0.0 (`d7d559967120`) |
| Plugin ABI | 3 |
| ferrixd | 1.4.0 or later |
| Tested with | ferrixd 1.15.0 |
| Grants | `send_notice`, `kick` |
| License | MIT |
| Maintainer | FlauschCode, [source](https://github.com/ferrixd/ferrixd-plugins) |
| Texts in | German |

```toml
[plugins.grants]
"10-antiflood" = ["send_notice", "kick"]

[plugins.config."10-antiflood"]
strikes_to_kick = "0"
```

| Setting | Meaning |
| --- | --- |
| `max_messages` | messages allowed per window (6) |
| `window_secs` | length of that window (8) |
| `repeat_limit` | how often the same text may be sent (3) |
| `repeat_window_secs` | window for repeated texts (60) |
| `strikes_to_kick` | blocked messages until a kick; 0 never kicks (3) |
| `strike_window_secs` | how long a strike counts (300) |

### flauschcode-chanbot

Keeps channels open with a bot, gives accounts operator status, protects topic and modes. The bot also needs `[plugins.bots."60-chanbot"]` with a nick, and `[plugins] tick_secs` above 0.

| | |
| --- | --- |
| Version | 1.0.0 (`d7d559967120`) |
| Plugin ABI | 4 |
| ferrixd | 1.4.0 or later |
| Tested with | ferrixd 1.15.0 |
| Grants | `bot`, `mode` |
| License | MIT |
| Maintainer | FlauschCode, [source](https://github.com/ferrixd/ferrixd-plugins) |
| Texts in | German |

```toml
[plugins]
tick_secs = 1

[plugins.grants]
"60-chanbot" = ["bot", "mode"]

[plugins.bots."60-chanbot"]
nick = "warden"
channels = ["#lobby"]

[plugins.config."60-chanbot"]
nick = "warden"
channels = "#lobby"
op_accounts = "alice"
```

| Setting | Meaning |
| --- | --- |
| `nick` | the bot's nick |
| `channels` | channels to hold open |
| `op_accounts` | accounts that get +o |
| `invex` | invite exceptions to restore, `#ops ~a:account mask; #x mask` |
| `check_secs` | seconds between checks (60) |
| `protect` | protected channels; empty is all of `channels` |
| `trusted_accounts` | accounts that may change topic and modes |

### flauschcode-greeter

Welcomes newcomers once per account or nick. Stores only checksums of who was greeted. Set `channels` and `message`: the defaults are the author's.

| | |
| --- | --- |
| Version | 1.0.0 (`d7d559967120`) |
| Plugin ABI | 3 |
| ferrixd | 1.4.0 or later |
| Tested with | ferrixd 1.15.0 |
| Grants | `send_notice` |
| License | MIT |
| Maintainer | FlauschCode, [source](https://github.com/ferrixd/ferrixd-plugins) |
| Texts in | German |

```toml
[plugins.grants]
"30-greeter" = ["send_notice"]

[plugins.config."30-greeter"]
channels = "#lobby"
message = "Welcome, {nick}!"
```

| Setting | Meaning |
| --- | --- |
| `channels` | channels to greet in |
| `message` | the notice; `{nick}` and `{channel}` are filled in |

### flauschcode-karma

Counts nick++ and nick--, answers !karma. Only for people who are in the channel, and not for oneself. Needs `[plugins] tick_secs = 1` to answer.

| | |
| --- | --- |
| Version | 1.0.0 (`d7d559967120`) |
| Plugin ABI | 3 |
| ferrixd | 1.4.0 or later |
| Tested with | ferrixd 1.15.0 |
| Grants | `send_message` |
| License | MIT |
| Maintainer | FlauschCode, [source](https://github.com/ferrixd/ferrixd-plugins) |
| Texts in | German |

```toml
[plugins]
tick_secs = 1

[plugins.grants]
"40-karma" = ["send_message"]

[plugins.config."40-karma"]
cooldown_secs = "60"
```

| Setting | Meaning |
| --- | --- |
| `cooldown_secs` | seconds between two votes of one person for the same nick (60) |

### flauschcode-linkguard

Lets only people with an account post links. Links to allowed domains and their subdomains are open to everyone.

| | |
| --- | --- |
| Version | 1.0.0 (`d7d559967120`) |
| Plugin ABI | 3 |
| ferrixd | 1.4.0 or later |
| Tested with | ferrixd 1.15.0 |
| Grants | none |
| License | MIT |
| Maintainer | FlauschCode, [source](https://github.com/ferrixd/ferrixd-plugins) |
| Texts in | German |

```toml
[plugins.config."20-linkguard"]
allow_domains = "example.org"
```

| Setting | Meaning |
| --- | --- |
| `allow_domains` | domains anyone may link to; set your own, the default is the author's |
| `channels` | channels it applies to; empty is all |

### flauschcode-seen

Answers !seen with when and where somebody was last active. Never repeats what was said, and keeps quiet about secret and private channels. Needs `[plugins] tick_secs = 1` to answer.

| | |
| --- | --- |
| Version | 1.0.0 (`d7d559967120`) |
| Plugin ABI | 3 |
| ferrixd | 1.4.0 or later |
| Tested with | ferrixd 1.15.0 |
| Grants | `send_message` |
| License | MIT |
| Maintainer | FlauschCode, [source](https://github.com/ferrixd/ferrixd-plugins) |
| Texts in | German |

```toml
[plugins]
tick_secs = 1

[plugins.grants]
"50-seen" = ["send_message"]

[plugins.config."50-seen"]
hide_channels = "#ops, #staff"
```

| Setting | Meaning |
| --- | --- |
| `hide_channels` | channels it says nothing about (#ops) |

<!-- catalog:end -->

## Adding your plugin

Open a pull request that adds one file to
[`catalog/`](https://github.com/ferrixd/ferrixd/tree/main/catalog). The
[contribution guidelines](https://github.com/ferrixd/ferrixd/blob/main/catalog/README.md)
list the fields and what an entry has to fulfil. CI checks it.
