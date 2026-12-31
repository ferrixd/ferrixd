---
maturity: beta
since: '1.15'
---

# Plugin Catalog

Plugins for ferrixd that you can install, or read to see how one is written.
To write your own, start with [Developing Plugins](/guide/plugin-development).

**[Open the catalog](https://github.com/ferrixd/ferrixd-plugins/blob/main/CATALOG.md)**: every listed
plugin with what it does, the grants it needs, an example configuration and
its settings. It has a repository of its own,
[ferrixd-plugins](https://github.com/ferrixd/ferrixd-plugins), so it grows
independently of ferrixd's releases.

- **Official** plugins are maintained by the ferrixd project, in that
  repository or among the
  [examples](https://github.com/ferrixd/ferrixd/tree/main/examples/plugins).
  CI builds them and checks in a real server what they do.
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
5. **Load** it: `ferrixd ctl rehash`, so that the server knows the new settings,
   and `ferrixd ctl plugin load word-filter`. Restart ferrixd
   instead if it was started without `[plugins]`, or is older than 1.18. `ferrixd ctl plugins` then lists it with its grants and counters.

A plugin that needs a newer ABI, or a grant you have not given, is refused;
the command and the log say why (`plugin.refused`). More in the
[plugin guide](/guide/plugins).

The plugins of the ferrixd-plugins repository are built together, by a script
that runs in a container and writes the manifests too:
`OUT=/etc/ferrixd/plugins ./build.sh`.

## Adding your plugin

Open a pull request in
[ferrixd-plugins](https://github.com/ferrixd/ferrixd-plugins) that adds one
file to `catalog/`. The
[contribution guidelines](https://github.com/ferrixd/ferrixd-plugins/blob/main/catalog/README.md)
list the fields and what an entry has to fulfil. CI checks it.
