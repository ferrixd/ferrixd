---
maturity: experimental
since: '1.13'
---

# Directory & Heartbeat Reports

ferrixd can report to a *directory service*: to be found in a public server
list, to be counted in anonymous statistics, or both. This is **optional and
off by default**. There is no default service, no shipped configuration
enables it, and an upgrade never does.

| Question | Listing | Heartbeat |
| --- | --- | --- |
| Purpose | advertise your server | count installations and versions |
| Content | what you write in the configuration, published | coarse, anonymous figures |
| Switch | `[reporting.listing] enabled` | `[reporting.heartbeat] enabled` |
| Identity | its own random ID | its own, different random ID |

Neither switch turns on the other.

::: info The service
The reference service is developed in
[ferrixd/ferrixd-connection-service](https://github.com/ferrixd/ferrixd-connection-service).
No public instance is running yet. Anyone can run a compatible one: the
[protocol](/reference/reporting-protocol) is small and documented.
:::

## Look before you enable

```sh
ferrixd ctl reporting preview
```

prints both payloads exactly as they would be sent, and sends nothing. It
works before anything is configured.

## Heartbeat

```toml
[reporting]
url = "https://directory.example"
state_file = "/var/lib/ferrixd/reporting.json"

[reporting.heartbeat]
enabled = true
```

The complete payload:

| Field | Example | Notes |
| --- | --- | --- |
| `protocol` | `1` | |
| `instance` | `9f2c…` | random, not derived from anything |
| `version` | `1.15.0` | |
| `plugin_abi` | `4` | |
| `os` | `linux` | family only |
| `uptime` | `7-29d` | `<1d`, `1-6d`, `7-29d`, `30d+` |
| `users`, `channels` | `10-49` | `0`, `1-9`, `10-49`, `50-199`, `200-999`, `1000-4999`, `5000+` |
| `features` | `["federation"]` | which of `calls`, `federation`, `persistence`, `plugins`, `uploads` are on |

Not sent: messages, nicks, user or account names, channel names, IP
addresses, the server's or network's name. The service does see the IP
address the request comes from.

## Listing

```toml
[reporting]
url = "https://directory.example"
state_file = "/var/lib/ferrixd/reporting.json"

[reporting.listing]
enabled = true
name = "ExampleNet"
description = "A friendly server about examples."
address = "irc.example.org:6697"
website = "https://example.org"
tags = ["community", "english"]
```

Everything in this section is public. Before the service shows the listing,
it connects to `address` and asks the server to sign a random value
(`LISTING CHALLENGE`). So nobody can list a server that is not theirs, and
the address has to be reachable from the internet.

## See whether it works

```sh
ferrixd ctl reporting status
```

shows the last success and the last error per report. The same is in the
metrics `ferrixd_reports_total` and `ferrixd_report_last_success_seconds`
and in the log (`reporting.*` events). Reports run in the background; if the
service is down they are retried at growing intervals, and IRC is not
affected.

## Turn it off, and get delisted

1. Set `enabled = false` (or remove the section) and `REHASH`. Reporting
   stops at once, even in the middle of a request.
2. To remove a listing immediately, keep `url` and `state_file` and run:

   ```sh
   ferrixd ctl reporting delist
   ```

   Without that, a listing disappears by itself: a service has to drop it
   8 days after the last report.
3. To cut the connection to earlier reports, forget the ID. A report that is
   enabled later starts with a new one:

   ```sh
   ferrixd ctl reporting reset-id
   ```

   This forgets the IDs of both reports, so a heartbeat that stays on is
   counted as a new server. `reset-id listing` or `reset-id heartbeat`
   forgets only that one. Do this after `delist`: the service accepts a removal only from the ID
   that made the listing.

Back up `state_file` if you want to keep the listing's identity when moving
the server. It holds private keys; ferrixd creates it with mode `0600`.
