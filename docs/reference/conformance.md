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

They are published whether tests fail or not. For any other commit, open
its CI run: the job *irctest conformance* shows the table in its summary
and keeps the files as the artifact `irctest-report`.

## Result for 1.13.0

| Passed | Failed | Skipped | Not selected |
| --- | --- | --- | --- |
| 510 | 0 | 51 | 111 |

**A skipped test says nothing about ferrixd.** irctest skips what a server
does not offer:

| Skipped | Why |
| --- | --- |
| 27 | **metadata.** irctest now tests `draft/metadata-3`; ferrixd implements the previous draft, `draft/metadata-2`. Its metadata support is therefore covered only by ferrixd's own tests |
| 9 | optional behaviour ferrixd does not have: several targets in one `PRIVMSG`, `KICK` or `NAMES`, an invitation that overrides `+l`, a no-CTCP channel mode, messages that are not UTF-8, metadata before registration |
| 6 | the `HELPOP` command and the mute extended ban, which ferrixd does not have |
| 4 | `rfc1459` case mapping: the suite runs with ferrixd's default, `ascii` |
| 5 | tests irctest itself skips for lack of consistent behaviour among servers, or of an expectation to check |

## How it is run

| | |
| --- | --- |
| irctest version | the commit pinned in [`ci/irctest/run.sh`](https://github.com/ferrixd/ferrixd/blob/main/ci/irctest/run.sh), moved deliberately |
| Selected | `-m 'not implementation-specific and not deprecated'`, irctest's own marks for tests of one server's peculiarities and of obsolete behaviour |
| Left out | `ServicesLinksTestCase`: it links a separate services server; ferrixd's services are built in |
| Server configuration | the template in [`ci/irctest/ferrixd.py`](https://github.com/ferrixd/ferrixd/blob/main/ci/irctest/ferrixd.py): defaults, except raised flood and connection limits, no limit on account registrations, and multiclient with rejoin |
| Expected failures | [`expected-failures.txt`](https://github.com/ferrixd/ferrixd/blob/main/ci/irctest/expected-failures.txt), empty since 1.4.0. Any failure not on it fails CI |

To run it yourself (Linux, with git, Python 3 and `faketime`):

```sh
cargo build --release -p ferrixd
ci/irctest/run.sh target/release/ferrixd irctest-run
```

The directory has to be new or empty; use another one for the next run.
Append `-n 4` to run four tests at a time.

What clients make of these features is a different question: see
[Client Compatibility](/reference/client-compatibility).
