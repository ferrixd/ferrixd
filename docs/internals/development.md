# Building & Testing

Everything you need to hack on ferrixd.

## Toolchain

`rust-toolchain.toml` selects the current **stable** toolchain (with
`rustfmt` and `clippy`); with `rustup`, it is installed automatically. The
minimum supported Rust version is **1.95** (`rust-version` in
`Cargo.toml`), and CI builds on exactly that toolchain too:

```sh
git clone https://github.com/ferrixd/ferrixd
cd ferrixd
cargo build            # debug
cargo build --release  # optimized (release profile strips symbols)
```

No system libraries needed for the default build — SQLite is bundled
(`rusqlite`/`bundled`) and the WASM interpreter (`wasmi`) is pure Rust.

Run a development server from the checkout:

```sh
cargo run -p ferrixd -- run --dev
```

## The quality gates

The Rust gates CI runs — all must pass:

```sh
cargo test                                # unit + integration tests
cargo clippy --all-targets -- -D warnings # lints are errors
cargo fmt --check                         # formatting
cargo deny check                          # license/advisory/dependency audit
```

CI additionally checks the MSRV (`cargo check` on Rust 1.95), builds and
tests the web client, uses the [plugins](#plugins) in a running server, and runs
the irctest conformance suite. The
web client's gates, from `web/` (Node 24):

```sh
npm ci
npm run typecheck   # tsc --noEmit
npm test            # vitest: protocol, SCRAM, chat model, accessibility
npm run build       # → web/dist
npm run e2e         # browser tests; need the build and target/release/ferrixd
```

Install the browsers for the last one with `npx playwright install`. More in
[Web Client Architecture](/internals/web-client#working-on-it).

### Plugins

```sh
cargo test -p ferrixd --test plugin_abi                     # frozen plugins, published ABI
python3 ci/plugins/plugins.py lint                          # fmt, clippy, tests of the examples
python3 ci/plugins/plugins.py run --binary target/release/ferrixd
```

`examples/plugins/template/setup.sh` has to have run once. A change to the ABI
follows [Plugin Compatibility](/reference/plugin-compatibility) and
[ADR 0009](/adr/0009-plugin-abi-policy). The [plugin catalog](/reference/plugin-catalog)
is in the [ferrixd-plugins](https://github.com/ferrixd/ferrixd-plugins)
repository, with a copy of `docs/public/plugin-abi.json`.

### Lint policies

Two lint policies deserve a call-out, because they're unusual and
non-negotiable:

- `unsafe_code = "forbid"` at the workspace level — code that needs
  `unsafe` needs a different design.
- `panic!`/`unwrap`/`expect` are **clippy errors in the data path** — use
  `Result` and structured errors. Tests are exempt.

## Testing philosophy

- **Unit tests** live beside their modules; **integration tests** drive
  real connections (including TLS) against an in-process server.
- **Conformance**: capabilities are implemented against the IRCv3 spec
  text, and CI runs the [irctest](https://github.com/progval/irctest)
  suite (`not implementation-specific and not deprecated`) against a
  release build with ferrixd's controller (`ci/irctest/ferrixd.py`). The
  expected-failures baseline (`ci/irctest/expected-failures.txt`) is empty,
  so any failure fails the job. `ci/irctest/run.sh` runs it locally
  (install `faketime` so the time-dependent tests run quickly); the
  results are published [per release](/reference/conformance).
- **Spec drift**: `ci/ircv3-drafts.toml` pins every implemented draft spec;
  the weekly `spec-watch` workflow reports upstream changes and likely
  ratifications ([policy](/reference/capabilities#draft-specifications-and-ratification)).
- **Fuzzing** the parsers (nightly toolchain):

  ```sh
  cargo install cargo-fuzz
  cargo +nightly fuzz list                    # one target per parser
  mkdir -p fuzz/corpus/parse_message          # what a run found, git ignores it
  cargo +nightly fuzz run parse_message fuzz/corpus/parse_message fuzz/seeds/parse_message
  ```

  The targets assert that nothing panics and that length budgets hold on
  arbitrary input. If you touch a parser, run its target for a while before
  opening a PR. `ci/fuzz/run.sh 40` runs all of them for 40 seconds each, as CI
  does. A new parser for input from the network needs a target, with seeds of
  real traffic in `fuzz/seeds/`.

## Load testing

The `loadtest/` crate (excluded from the workspace build) is the
connection-density generator behind the 100k figure:

```sh
cd loadtest
cargo run --release -- --help
```

It opens tens of thousands of registered connections with configurable
join/message behavior and reports latency and throughput. Methodology
notes live in `loadtest/`'s README. The headline result: ~100,000
concurrent connections on an 8-core host at ~1.38 GB RSS (~13.8 KB per
connection), scaling linearly with connection count.

## Repository layout for contributors

| Path                      | What lives there                                                                         |
| ------------------------- | ---------------------------------------------------------------------------------------- |
| `crates/ferrix-protocol/` | wire model, parser, encoder — dependency-light, fuzz-facing                              |
| `crates/ferrixd/src/`     | the daemon (module map in [Architecture](/internals/architecture))                       |
| `web/`                    | web client + admin dashboard (TypeScript, bQuery, Vite); `npm run dev` proxies to a local ferrixd |
| `examples/plugins/`       | example plugins and the template for new ones                                            |
| `ci/`                     | what CI runs besides unit tests: irctest, linked servers, upgrades, restore, plugins, fuzzing, performance; `ircv3-drafts.toml` pins the draft specs |
| `fuzz/`                   | cargo-fuzz targets                                                                       |
| `loadtest/`               | density and traffic load generator (own crate, excluded)                                 |
| `monitoring/`             | Grafana dashboard and Prometheus alert rules                                             |
| `scripts/`                | installer scripts (POSIX sh — must stay dash/BusyBox/Termux-compatible — and PowerShell) |
| `docs/`                   | this documentation (VitePress)                                                           |
| `.github/workflows/`      | `ci.yml` (gates above), `docs.yml` (this site), `spec-watch.yml` (weekly draft check), `reliability.yml` (weekly soak, upgrade and federation runs) and `release.yml` (13-target build matrix, web bundle, container image) |

## Working on the docs

```sh
cd docs
npm ci
npm run dev      # live-reload dev server
npm run build    # also checks internal links
npm run check    # what CI runs: style, build, links, and every page in a browser
npm run build:site  # the published site with all versions (needs the tags)
```

The rules for writing are in [Writing Documentation](/internals/docs-style).

## Cutting a release

1. Bump `version` in the workspace `Cargo.toml`
   (`[workspace.package]`).
2. Merge the release pull request from `dev` into `main`, then publish a
   GitHub Release tagged `vX.Y.Z` (`gh release create vX.Y.Z --target main`,
   or the GitHub UI). The tag
   must equal the crate version — the workflow refuses mismatches. Publishing
   the Release is what triggers the build; a bare tag push does not.
3. `release.yml` builds all 13 targets (musl statics + BSD/Android via `cross`,
   native macOS/Windows) and the web bundle (`ferrixd-web.tar.gz`),
   generates SHA-256 checksums, attaches them to the release, and pushes a
   multi-arch container image to ghcr.io. A `workflow_dispatch` run is a dry
   run: builds everything, publishes nothing.

The full checklist lives in [Releasing](/internals/releasing).

## Conventions

- Match the existing style; `rustfmt` settles formatting arguments.
- Error handling: `thiserror`-style structured errors in library code,
  `anyhow` at the CLI boundary.
- New capabilities: implement against the IRCv3 spec text, add
  integration tests, and cover negotiation (LS/REQ/ACK/NAK) — not just
  the happy path.
- New limits: every bound needs a defined consequence, a log line, and —
  if clients can hit it — a metric.
