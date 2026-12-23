# IRC Conformance

ferrixd is tested with [irctest](https://github.com/progval/irctest), the
IRC community's conformance suite for servers. It checks replies against
RFC 1459, RFC 2812, the [Modern IRC](https://modern.ircdocs.horse/)
document and the IRCv3 specifications, independently of ferrixd's own
tests.

## Results per release

CI runs the suite on every pull request and every push to `main` and `dev`. From 1.12.0 on, every release has its
results attached on the
[releases page](https://github.com/ferrixd/ferrixd/releases):

| File | Contents |
| --- | --- |
| `irctest-results.md` | version and commit tested, counts, every failed test, every skipped test with its reason |
| `irctest-results.json` | the same, plus the list of passed tests |
| `irctest-results.xml` | the JUnit report as pytest wrote it |

From 1.15.0 on the suite runs twice, once with each value of
[`casemapping`](/reference/config#server-required). The files above are from the run
with the default, `ascii`; those from the run with `rfc1459` are called
`irctest-results-rfc1459.*`.

They are published whether tests fail or not. For any other commit, open
its CI run: the jobs *irctest conformance (ascii)* and *(rfc1459)* show the
table in their summary and keep the files as artifacts.

## Result for 1.15.0

| `casemapping` | Passed | Failed | Skipped | Not selected |
| --- | --- | --- | --- | --- |
| `ascii` (default) | 550 | 0 | 11 | 111 |
| `rfc1459` | 552 | 0 | 9 | 111 |

**A skipped test says nothing about ferrixd.** irctest skips what a server
does not offer:

| Skipped | Why |
| --- | --- |
| 4 or 2 | the tests of the other case mapping: together, the two runs cover both |
| 4 | tests of `WHO` that irctest itself skips, because servers do not agree on the behaviour |
| 2 | messages that are not UTF-8, which ferrixd refuses (`UTF8ONLY`) |
| 1 | several targets in one `PRIVMSG`, which ferrixd does not allow (`TARGMAX=PRIVMSG:1`) |

## How it is run

| Setting | Value |
| --- | --- |
| irctest version | the commit pinned in [`ci/irctest/run.sh`](https://github.com/ferrixd/ferrixd/blob/main/ci/irctest/run.sh), moved deliberately |
| Selected | `-m 'not implementation-specific and not deprecated'`, irctest's own marks for tests of one server's peculiarities and of obsolete behaviour |
| Left out | `ServicesLinksTestCase`: it links a separate services server; ferrixd's services are built in |
| Server configuration | the template in [`ci/irctest/ferrixd.py`](https://github.com/ferrixd/ferrixd/blob/main/ci/irctest/ferrixd.py): defaults apart from the case mapping of the second run, raised flood and connection limits, no limit on account registrations, and multiclient with rejoin |
| Expected failures | [`expected-failures.txt`](https://github.com/ferrixd/ferrixd/blob/main/ci/irctest/expected-failures.txt), empty since 1.4.0. Any failure not on it fails CI |

To run it yourself (Linux, with git, Python 3 and `faketime`):

```sh
cargo build --release -p ferrixd
ci/irctest/run.sh target/release/ferrixd irctest-run
FERRIXD_CASEMAPPING=rfc1459 ci/irctest/run.sh target/release/ferrixd irctest-run-rfc1459
```

The directory has to be new or empty; use another one for the next run.
Append `-n 4` to run four tests at a time.

What clients make of these features is a different question: see
[Client Compatibility](/reference/client-compatibility).
