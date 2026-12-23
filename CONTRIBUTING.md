# Contributing to ferrixd

Thanks for wanting to help. This file is the short version; the
[Development guide](https://ferrixd.github.io/ferrixd/internals/development)
has the long one.

## Ground rules

These are enforced by CI, not by taste:

- **No `unsafe`.** `unsafe_code = "forbid"` applies to the whole workspace.
- **No panics on the data path.** `unwrap`, `expect`, `panic!`, and `todo!` are
  lint-denied outside tests. Handle the error or make the state unrepresentable.
- **`cargo fmt` and `cargo clippy --all-targets -- -D warnings` must be clean.**
- **Every behaviour change carries a test.** Protocol work belongs in
  `crates/ferrixd/tests/integration.rs`, which drives the real `serve` loop over
  in-memory sockets — a unit test on a helper is not enough to prove a client
  sees the right thing.
- **Parsers are fuzzed.** A change to one that reads from the network must
  survive its target locally, e.g. `cargo +nightly fuzz run parse_message`
  (`cargo +nightly fuzz list` shows them).

## Getting set up

```sh
cargo test --workspace          # unit + integration tests
cargo clippy --workspace --all-targets -- -D warnings
cargo fmt --all
cargo run -p ferrixd -- run --dev   # a zero-config server on localhost
```

`run --dev` starts a self-signed TLS listener on `127.0.0.1:6697` and plaintext
on `127.0.0.1:6667` — point a client at it and try your change for real.

## Protocol changes

ferrixd tries to be a *correct* IRCv3 server, not an opinionated one:

- follow the [IRCv3 specifications](https://ircv3.net/); when a draft
  capability changes upstream, the implementation follows it;
- what the server advertises it must enforce — if you add an `ISUPPORT` token
  or a capability value, wire it to the constant the handler actually uses;
- a new client-visible state change almost always needs an S2S frame too, or it
  silently stops at the server boundary. See
  [the S2S protocol reference](https://ferrixd.github.io/ferrixd/reference/s2s-protocol).

Backwards compatibility on a link matters: extend a frame with optional trailing
parameters and keep parsing the old form, so a 1.x network with mixed versions
keeps working.

## Plugins

- To write one, follow the
  [guide](https://ferrixd.github.io/ferrixd/guide/plugin-development); to have
  it listed, see the
  [catalog's rules](https://github.com/ferrixd/ferrixd-plugins/blob/main/catalog/README.md).
- A change to the plugin ABI follows
  [Plugin Compatibility](https://ferrixd.github.io/ferrixd/reference/plugin-compatibility):
  additions only, with an entry in `docs/public/plugin-abi.json` and a new
  frozen module for a new ABI level. Never rebuild the modules in
  `crates/ferrixd/tests/fixtures/plugin-abi/`.

## Commits and pull requests

- Explain **why** in the commit body, not just what — the diff already says what.
- Keep a PR to one topic. A refactor and a fix in one branch is two reviews
  fighting each other.
- Update the docs in `docs/` in the same PR. A feature nobody can find is not
  finished. How they are written:
  [Writing Documentation](docs/internals/docs-style.md); `npm run check` in
  `docs/` checks it.

## AI-assisted contributions

ferrixd is developed with heavy use of AI coding assistants (Claude Code
sessions write much of the code, and automated AI review — CodeRabbit,
Codacy — comments on pull requests). That is allowed, and it is disclosed.
These rules make sure a human stays accountable for every change.

### Accountability

- **A human owns every change.** The person who opens a pull request — or
  asks an assistant to open it — is its author and answers for it: they
  must understand every line, be able to explain why it is correct, and fix
  what breaks. "The AI wrote it" is not an explanation.
- **The maintainer who merges** is accountable for the review. AI tools are
  never reviewers of record, and an AI approval or a green AI review never
  replaces a human review.
- **Nothing is merged unread.** The reviewer reads the full diff of the
  final state, not just a summary of it (an AI-written PR description is a
  summary).

### Review requirements by change category

| Category | Examples | Required before merge |
| --- | --- | --- |
| **Documentation, typos** | `docs/`, README, comments | a human reads the diff; technical claims are checked against the code or linked to evidence |
| **Behaviour change, bug fix** | handlers, delivery, web client features | human review of the full diff; a test that fails without the change; CI green |
| **Security-sensitive** | authentication (SASL, SCRAM, passkeys, tokens, `OPER`), cryptography, the parser (`ferrix-protocol`), S2S origin and route checks, the plugin sandbox and grants, uploads and the HTTP server, the control socket and admin API, rate limits | line-by-line human review; a regression test per finding or fix; the threat it addresses stated in the PR; never merged on AI review alone |
| **Compatibility surfaces** | configuration keys, commands and numerics, capabilities, S2S frames, plugin ABI, CLI, the SQLite schema | checked against the [stability promise](https://ferrixd.github.io/ferrixd/internals/roadmap#stability-promise-1-x) and the [release policy](https://ferrixd.github.io/ferrixd/internals/release-policy); an [ADR](https://ferrixd.github.io/ferrixd/adr/) for a decision that is hard to reverse |
| **Dependencies, CI, release tooling** | `Cargo.toml`, workflows, `deny.toml` | a human checks why the dependency or permission is needed; `cargo deny check` passes |
| **Release pull requests** | `dev` → `main` | the [release checklist](https://ferrixd.github.io/ferrixd/internals/release-policy#release-checklist) |

While the project has a single maintainer, that maintainer reviews the
final diff **separately from the session that produced it** (as a reviewer,
not as the author), and security-sensitive changes additionally get an
independent review — by a second person when one is available, otherwise by
an automated review whose every finding is answered on the pull request.

### Tests and documentation

- A test written by an assistant must be **shown to fail** without the fix
  it accompanies. Tests are never weakened, skipped, deleted or re-baselined
  to make a change pass; if a test is wrong, the PR says why it changes.
- Lints are not silenced to get green (`#[allow]` needs a reason in a
  comment, and never for `unsafe_code`).
- Documentation describes what the code does, not what was intended. Claims
  about performance, security or compatibility link to evidence — a test, a
  benchmark with its conditions, or the code. Spec links, issue numbers and
  references must be checked to exist; assistants invent them.
- Findings of automated AI review are triaged by a human: each is fixed or
  answered with the reason it is not valid.

### Transparency

- Say in the pull request whether and how AI tools were used (the template
  has a section for it). Commits produced in an assistant session keep the
  tool's `Co-Authored-By:` trailer and, where available, a link to the
  session.
- Security reviews done with AI assistance are recorded as such in
  [Security Reviews](https://ferrixd.github.io/ferrixd/internals/security-reviews).
- Do not paste secrets, private vulnerability details or other people's
  personal data into AI tools.

## Security issues

Do not open a public issue — see [SECURITY.md](SECURITY.md).
