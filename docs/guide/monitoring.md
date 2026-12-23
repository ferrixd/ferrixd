---
maturity: beta
since: '1.13'
keywords: [alerts, dashboard]
---

# Monitoring with Prometheus & Grafana

ferrixd ships a Grafana dashboard and a set of Prometheus alert rules in
[`monitoring/`](https://github.com/ferrixd/ferrixd/tree/main/monitoring).
This page sets them up. What each metric means is in the
[metrics reference](/reference/metrics).

| File | What it is |
| --- | --- |
| `monitoring/grafana/ferrixd.json` | the dashboard, for Grafana's import |
| `monitoring/prometheus/prometheus.yml` | a minimal scrape configuration |
| `monitoring/prometheus/alerts.yml` | alert rules |

## 1. Enable the endpoint

```toml
[metrics]
bind = "127.0.0.1:9090"
```

Restart ferrixd and check it:

```sh
curl -s http://127.0.0.1:9090/metrics | grep ferrixd_clients
```

The endpoint has **no authentication and no TLS**. Keep it on loopback or a
private network. Prometheus itself also listens on port 9090 by default: if
both run on one host, move one of them, for example ferrixd to
`127.0.0.1:9464`.

## 2. Scrape it

Copy the two files to where Prometheus reads its configuration, adjust the
target, and reload Prometheus:

```sh
base=https://raw.githubusercontent.com/ferrixd/ferrixd/main/monitoring/prometheus
curl -fsSLO "$base/prometheus.yml" && curl -fsSLO "$base/alerts.yml"
promtool check config prometheus.yml
```

With an existing Prometheus, add the scrape job and the rule file to it
instead. Keep the job name `ferrixd`, or change it in `alerts.yml` too. For
several servers, list them all as targets of the one job: the dashboard has
a selector for the instance.

## 3. Import the dashboard

1. In Grafana, add the Prometheus server as a data source.
2. Open **Dashboards → New → Import** and upload `ferrixd.json`.
3. Pick the data source, the job and the instance at the top.

To provision it from files instead, put `ferrixd.json` into a directory that
a [dashboard provider](https://grafana.com/docs/grafana/latest/administration/provisioning/#dashboards)
points at. The data source is a variable, so nothing in the file needs
editing.

## What it shows

| Row | Panels |
| --- | --- |
| **Overview** | version, uptime, clients, channels, days left on the certificate, draining or not |
| **Connections** | active and new connections, disconnects by a limit |
| **Messages and delivery** | messages sent, lines delivered, outgoing traffic, commands and their p99 latency |
| **Resources** | CPU, memory, file descriptors against the limit |
| **Database and persistence** | pending, committed and lost writes, size of the database and its write-ahead log |
| **Federation** | state of each configured link, linked servers, users behind the links |
| **Plugins** | calls, blocks, traps and actions per plugin; blocklist hits and Web Push |

Some panels stay empty by design:

- **Resources** need Linux: ferrixd reads them from `/proc`. On other systems
  use the platform's exporter
  ([windows_exporter](https://github.com/prometheus-community/windows_exporter),
  [node_exporter](https://github.com/prometheus/node_exporter) for hosts).
- **Database**, **Federation** and **Plugins** only have data where
  `[persistence]`, `[[links]]` or `[plugins]` is configured.
- Servers older than 1.13 lack the delivery, resource, database size and
  federation metrics.

## Alerts

| Alert | Fires when |
| --- | --- |
| `FerrixdDown` | the endpoint has not answered for 2 minutes |
| `FerrixdPopulationDrop` | more than 20 % of the clients left within 15 minutes |
| `FerrixdLinkDown` | a configured link has been down for 5 minutes |
| `FerrixdCertExpiring` | the certificate expires within 14 days |
| `FerrixdPersistenceBacklog` | over 1,000 writes wait for the database for 5 minutes |
| `FerrixdPersistenceFailed` | a write was given up on: messages are missing from the archive |
| `FerrixdFileDescriptors` | over 80 % of the descriptor limit is used |
| `FerrixdFloodKills` | more than one flood disconnect per second for 10 minutes |
| `FerrixdPluginTraps` | a plugin traps, and so no longer enforces its policy |
| `FerrixdUpdateCheckFailing` | the [update check](/guide/updates) is on and has failed for a day |

The thresholds are starting points. Small or very large networks will want
other values for the population drop and the backlog.

A test in the server's test suite checks that the dashboard and the rules
only use metrics the server emits, so a renamed metric cannot leave an empty
panel behind unnoticed.
