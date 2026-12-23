# greeter — example ferrixd plugin

Sends a notice to people who join a channel for the first time. It shows a
JSON event, an action that needs a grant, and the key-value store.

```sh
rustup target add wasm32-unknown-unknown
cargo test
cargo build --release --target wasm32-unknown-unknown
cp target/wasm32-unknown-unknown/release/greeter.wasm /etc/ferrixd/plugins/
cp greeter.plugin.toml /etc/ferrixd/plugins/
ferrixd plugin inspect /etc/ferrixd/plugins/greeter.wasm
```

```toml
[plugins]
dir = "/etc/ferrixd/plugins"
state_dir = "/var/lib/ferrixd/plugin-state"   # remember across restarts

[plugins.grants]
greeter = ["send_notice"]      # to send the greeting

[plugins.config.greeter]
channels = "#lobby, #help"
message = "Welcome to {channel}, {nick}! The rules are in the topic."
```

It stores the nick and channel of the people it greeted last, up to 8,000
bytes (a few hundred), and greets somebody it has forgotten again.
