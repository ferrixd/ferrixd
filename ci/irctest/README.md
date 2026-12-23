# irctest in CI

The `irctest` job in `.github/workflows/ci.yml` runs the
[irctest](https://github.com/progval/irctest) conformance suite
(`not implementation-specific and not deprecated`) against a release build, once with each case mapping (`ascii`, `rfc1459`).

- `ferrixd.py` — the irctest controller (copied into
  `irctest/controllers/` by the job; to be upstreamed). It takes the case
  mapping from `FERRIXD_CASEMAPPING` (default: `ascii`) and declares the
  `ISUPPORT` values ferrixd is expected to send; change them there when
  they change on purpose. If the server exits
  before it listens itself (checked on Linux by its own listening socket,
  or that of its `faketime` wrapper's child, in `/proc`; where there is no
  `/proc`, a TCP connection is the check, and another process's listener
  can pass it), for example because another
  process took a port picked for it, the controller starts it again, up to
  three times: on a fresh TLS port when the controller picked that one. The
  ports irctest picks stay as they are, since its clients connect to them.
- `expected-failures.txt` — the accepted failures (none); any failure fails
  CI. `ServicesLinksTestCase` is deselected: it expects a separate services
  server linked as `My.Little.Services`, and ferrixd's services are built in.
- `run.sh` — gets irctest at the pinned commit, runs the selection above and
  writes `irctest-results.{xml,json,md}`, or `irctest-results-rfc1459.*` with
  `FERRIXD_CASEMAPPING=rfc1459`. CI runs it on every push, and
  `release.yml` attaches its results to every release
  ([docs](https://ferrixd.github.io/ferrixd/reference/conformance)).
- `compare.py` — compares the JUnit report with the expected failures, and
  writes the results and the job summary; `test_compare.py` tests it.

Install `faketime` (libfaketime) so the time-dependent tests run fast; without
it they wait in real time. Run it locally:

```sh
cargo build --release -p ferrixd
ci/irctest/run.sh target/release/ferrixd irctest-run -n 4
FERRIXD_CASEMAPPING=rfc1459 ci/irctest/run.sh target/release/ferrixd irctest-run-rfc1459 -n 4
```

To move to a newer irctest, change `commit` in `run.sh`, run it, and update
the counts and the skipped tests in `docs/reference/conformance.md`.
