# my-plugin

A template for a [ferrixd](https://github.com/ferrixd/ferrixd) plugin in Rust.
As it is, the plugin answers `!ping` in a channel with `pong`.

## Start

Copy this directory, then rename the plugin: `name` in `Cargo.toml` and in
`my-plugin.plugin.toml`, the name of that file, and "my-plugin" in
`src/lib.rs`.

```sh
./setup.sh      # fetches the SDK into vendor/, once
cargo test      # the logic, without a server
cargo build --release --target wasm32-unknown-unknown
```

`setup.sh` needs a shell, `curl` and `tar`; on Windows, run it in Git Bash.

## Try it

Without a server, using `ferrix-mockhost` from the
[SDK's releases](https://github.com/ferrixd/ferrixd-plugin-sdk/releases):

```sh
ferrix-mockhost call target/wasm32-unknown-unknown/release/my_plugin.wasm \
  ferrix_on_message_v2 '{"source":"alice","target":"#lobby","text":"!ping"}'
```

In a server, install the module and the manifest under the same name:

```sh
cp target/wasm32-unknown-unknown/release/my_plugin.wasm /etc/ferrixd/plugins/my-plugin.wasm
cp my-plugin.plugin.toml /etc/ferrixd/plugins/
ferrixd plugin inspect /etc/ferrixd/plugins/my-plugin.wasm
```

```toml
[plugins.grants]
my-plugin = ["send_message"]

[plugins.config.my-plugin]
answer = "pong"
```

Plugins are loaded when ferrixd starts. The
[developer guide](https://ferrixd.github.io/ferrixd/guide/plugin-development)
explains the rest.

## License

The template itself is MIT OR Apache-2.0, like ferrixd: use it for anything.
**The SDK it uses is GPL-3.0-or-later**, and it becomes part of your module, so
a module you give to others comes under the GPL's terms. If that does not suit
you, write against the ABI directly, as the
[word-filter](https://github.com/ferrixd/ferrixd/tree/main/examples/plugins/word-filter)
example does.
