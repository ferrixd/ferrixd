---
maturity: beta
since: '1.13'
keywords: [upgrade, new version]
---

# Updates

ferrixd can tell you that a newer release exists. It only tells: it never
downloads, installs or restarts anything. How to install an update and how
to go back is in [Production Deployment](/guide/deployment#updating); which
versions get fixes is in the
[Release & Support Policy](/internals/release-policy).

## Update check

```toml
[updates]
enabled = true
```

Shortly after the start, and then once a day, the server fetches a small
public file (the *release manifest*) and compares the versions in it with
its own.

**Default.** Without an `[updates]` section nothing is requested, so an
existing installation does not start contacting anyone because it was
upgraded. `ferrixd gen-config` and the example configuration contain the
section with `enabled = true`, where you can see it and change it.

### What you see

| Where | What |
| --- | --- |
| log | one `update.available` line per release: `warn` if it fixes a security problem, otherwise `info` |
| `ferrixd ctl status`, `ctl update-status` | latest version, security flag, last check, last error |
| metrics | `ferrixd_update_available`, `ferrixd_update_last_check_seconds`, `ferrixd_update_check_failures` ([reference](/reference/metrics)) |
| admin dashboard | on the overview, for administrators |
| IRC operators | one server notice when a release is found, and one after `OPER` (`notify_operators = false` turns both off) |

The message also says when an upgrade needs a look first (a new major
version, a changed plugin ABI), what the newest release of your own minor
line is, and until when that line gets security fixes. Pre-releases are
ignored unless `include_prereleases = true`.

### What is sent

This, and nothing else:

```http
GET /ferrixd/releases.json HTTP/1.1
Host: ferrixd.github.io
Connection: close
User-Agent: ferrixd
Accept: application/json
```

No version, server name, instance ID, statistics, cookie or cache validator.
A [test](https://github.com/ferrixd/ferrixd/blob/main/crates/ferrixd/tests/outbound.rs)
compares the request byte by byte. GitHub, which hosts the file, sees the
IP address the request comes from, as with any web request. The check is
independent of [reporting](/guide/reporting).

### When it fails

Without a network, with a slow or broken answer, or when rate limited, the
check is logged at `debug` and tried again after an hour, then at growing
intervals up to the normal one. Start, shutdown and clients never wait for
it. `ctl update-status` shows the last error, and the
[alert](/guide/monitoring#alerts) `FerrixdUpdateCheckFailing` fires after a
day without success.

### Turn it off

Set `enabled = false` or remove the section, then `REHASH` (or
`ferrixd ctl rehash`). A request in progress is dropped.

### Use a mirror

For networks without internet access, copy the manifest to a web server of
your own and point the check at it:

```toml
[updates]
enabled = true
source = "https://mirror.internal.example/ferrixd/releases.json"
```

```sh
# on a machine with internet access, e.g. daily
curl -fsS -o releases.json https://ferrixd.github.io/ferrixd/releases.json
```

The format (unknown fields are ignored):

```json
{
  "schema": 1,
  "releases": [
    { "version": "1.15.0", "date": "2026-12-23", "security": false, "plugin_abi": 4 }
  ],
  "support": { "1.15": null, "1.14": "2027-03-23", "1.13": "2027-03-23" }
}
```

`support` maps a minor line to the last day it gets security fixes, `null`
for the current one. A line that is missing is no longer supported.

## The web client

The web client is the bundle your `[web] root` points at (the container image
contains it). Update it together with the server. Open tabs and installed
apps still run the old client until they reload. They notice (when the tab becomes visible,
when it reconnects, and every 30 minutes) and show a small **Reload** prompt.
Nobody is reloaded without asking. During a call, or while there is unsent
text, the prompt stays out of the way until that is over.
