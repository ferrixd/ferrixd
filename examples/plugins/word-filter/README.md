# word-filter — example ferrixd plugin

Blocks channel messages that contain a listed word, and tells the sender why.
It is the smallest useful plugin: one file, no SDK, no dependencies. Read
[`src/lib.rs`](src/lib.rs) first if you want to know what a plugin consists
of; for a plugin of your own, start from the [template](../template).

```sh
rustup target add wasm32-unknown-unknown
cargo test
cargo build --release --target wasm32-unknown-unknown
cp target/wasm32-unknown-unknown/release/word_filter.wasm /etc/ferrixd/plugins/word-filter.wasm
cp word-filter.plugin.toml /etc/ferrixd/plugins/
ferrixd plugin inspect /etc/ferrixd/plugins/word-filter.wasm
```

```toml
[plugins.config.word-filter]
words = "casino, lottery"
reason = "No advertising, please"
```

It needs no grants. Words match as a whole and in any case: `casino` blocks
"Casino!" but not "occasional". To load it, run
`ferrixd ctl rehash` and `ferrixd ctl plugin load word-filter`; after changing the
settings, the same with `reload`. Before ferrixd 1.18, or if it was started without
`[plugins]`, restart it instead.
