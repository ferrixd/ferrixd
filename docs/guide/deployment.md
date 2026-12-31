---
keywords: [systemd, production, hardening, reverse proxy, load balancer, PROXY protocol, HAProxy, X-Forwarded-For]
---

# Production Deployment

Everything needed to run ferrixd for other people: what the host must
offer, two reference installations (**systemd** on a Linux host and
**Docker Compose**), certificates, monitoring, backups, updates, the way
back, and a [checklist](#commissioning-checklist) before you announce the
address.

| Step | Section |
| --- | --- |
| 1. Choose a host | [System requirements](#system-requirements) |
| 2. Install | [systemd](#systemd) or [Docker Compose](#docker-compose) |
| 3. Know what to keep | [Data directories](#data-directories) |
| 4. Certificates | [Certificates](#certificates) |
| 5. Open the ports | [Firewalling](#firewalling) |
| 6. Watch it | [Monitoring and logging](#monitoring-and-logging) |
| 7. Save it | [Backup](#backup) and [the restore drill](#the-restore-drill) |
| 8. Keep it current | [Updating](#updating) and [Rolling back](#rolling-back) |
| 9. Go live | [Commissioning checklist](#commissioning-checklist) |

## System requirements

| Resource | Minimum | Comfortable for 1,000 users |
| --- | --- | --- |
| CPU | 1 core of any [supported architecture](/guide/installation) | 1–2 cores |
| Memory | 128 MiB free for the server | 512 MiB |
| Disk | 1 GB | 10 GB SSD, more with uploads |
| Open files | clients + 200 | 65,536 (`LimitNOFILE`) |

What these are based on, larger networks, and disk for history and uploads:
[Capacity Planning](/guide/capacity-planning).

- **Operating system.** The Linux binaries are static and need no libraries;
  any kernel that Rust supports (3.2 or newer) will do. This guide uses
  systemd. FreeBSD, macOS and Windows work, but the reference setups are for
  Linux.
- **Disk.** The database must be on a local file system. SQLite's WAL mode
  does not work over NFS or SMB.
- **Time.** Keep the clock synchronised (NTP). Message times, certificate
  checks and conflict resolution between linked servers depend on it.
- **Network.** A public DNS name that resolves to the host, and the ports
  under [Firewalling](#firewalling). Outbound connections are only made for
  what you configure: links, ACME, DNSBLs, SMTP, S3, Web Push, plugins,
  [link previews](/guide/link-previews), the [update check](/guide/updates).
- **Open files.** Every client needs a file descriptor, and systemd starts
  services with a limit of 1,024. ferrixd does not raise it by itself: at
  the limit, new connections fail while existing ones continue. The unit
  below sets `LimitNOFILE`.

## The shape of a production instance

::: diagram A production instance: IRC clients, browsers and linked servers reach it from outside; metrics, admin and control listen on this machine only.

```text
                 ┌─────────────────────────────┐
clients ── TLS ──┤ :6697  IRC       [metrics]  ├── 127.0.0.1:9090 ─ Prometheus
browsers ─ HTTPS ┤ :8443  [web]     [admin]    ├── 127.0.0.1:8080 ─ SSH tunnel
peers ──── mTLS ─┤ :6666  link_bind [control]  ├── ctl.sock ─────── ferrixd ctl
                 └──────────────┬──────────────┘
                                │
      /var/lib/ferrixd/ferrixd.db   history, channels, accounts, keys
      /var/lib/ferrixd/uploads/     uploads, if [filehost] is local
      /etc/ferrixd/ferrixd.toml     configuration, certificates
```

:::

- One static binary, no runtime dependencies. The web client is a separate
  directory of static files (`ferrixd-web.tar.gz` from the release, or
  already inside the container image).
- State: **one SQLite file** (if persistence is enabled) holds history,
  registrations, accounts and E2EE keys. Add the uploads directory (and its
  `index.db`) if you enable local [file uploads](/guide/uploads), the
  `overrides` JSON if you use runtime switches, and the ACME directory if
  ferrixd manages its own certificates.
- Config + certificates under `/etc/ferrixd`.

## systemd

### 1. User, directories, binary

```sh
useradd --system --home /var/lib/ferrixd --shell /usr/sbin/nologin ferrixd
mkdir -p /etc/ferrixd /var/lib/ferrixd
chown ferrixd:ferrixd /var/lib/ferrixd

curl -fsSL https://raw.githubusercontent.com/ferrixd/ferrixd/main/scripts/install.sh | sh
# → /usr/local/bin/ferrixd (running as root)
```

### 2. Config

```sh
cd /etc/ferrixd
ferrixd gen-config -o ferrixd.toml
$EDITOR ferrixd.toml
```

Production essentials in that file:

```toml
[server]
name = "irc.example.org"
network = "examplenet"
tls_bind = "0.0.0.0:6697"

[tls]
cert = "/etc/ferrixd/fullchain.pem"
key  = "/etc/ferrixd/privkey.pem"

[persistence]
path = "/var/lib/ferrixd/ferrixd.db"

[metrics]
bind = "127.0.0.1:9090"

[control]                       # for `ferrixd ctl` (backup, drain, …)
socket = "/run/ferrixd/ctl.sock"
```

Optional, as needed: `[web]` + `[filehost]` for the
[web client and uploads](/guide/web-client), `[admin]` for the dashboard,
`[tls.acme]` instead of certbot ([TLS](/guide/tls)).

Key readable by the service user, then validate:

```sh
chown root:ferrixd /etc/ferrixd/privkey.pem && chmod 640 /etc/ferrixd/privkey.pem
sudo -u ferrixd ferrixd -c /etc/ferrixd/ferrixd.toml check
```

### 3. Unit file

```ini
# /etc/systemd/system/ferrixd.service
[Unit]
Description=ferrixd — Ferrous IRC Daemon
After=network-online.target
Wants=network-online.target

[Service]
User=ferrixd
Group=ferrixd
ExecStart=/usr/local/bin/ferrixd -c /etc/ferrixd/ferrixd.toml
# `systemctl reload ferrixd` reads the configuration again, like REHASH.
ExecReload=/bin/kill -HUP $MAINPID
Restart=on-failure
RestartSec=2
# One descriptor per client; the default of 1,024 ends at about 1,000 users.
LimitNOFILE=65536
# Stopping waits up to 2 seconds for queued messages to reach the database,
# whatever is set here. `ferrixd ctl drain --wait` waits for all that were
# queued when it began; for later ones from linked servers, 2 seconds apply.
TimeoutStopSec=60
# Creates /run/ferrixd (owned by ferrixd) for the [control] socket.
RuntimeDirectory=ferrixd
RuntimeDirectoryMode=0750

# ferrixd needs nothing beyond its config, its state dir, and sockets:
NoNewPrivileges=true
ProtectSystem=strict
ProtectHome=true
ReadWritePaths=/var/lib/ferrixd
PrivateTmp=true
PrivateDevices=true
ProtectKernelTunables=true
ProtectControlGroups=true
# AF_UNIX: the [control] socket (and local logging); AF_INET/6: everything else.
RestrictAddressFamilies=AF_UNIX AF_INET AF_INET6
MemoryDenyWriteExecute=true
CapabilityBoundingSet=
# Only if [tls.acme] binds port 80 directly:
# AmbientCapabilities=CAP_NET_BIND_SERVICE
# CapabilityBoundingSet=CAP_NET_BIND_SERVICE

[Install]
WantedBy=multi-user.target
```

```sh
systemctl daemon-reload
systemctl enable --now ferrixd
journalctl -u ferrixd -f
```

`MemoryDenyWriteExecute=true` works because the WASM host is an
interpreter — no JIT pages needed. The default ports are all above 1024, so
no capabilities are required — unless built-in ACME binds its HTTP-01
responder to port 80 directly (uncomment the two capability lines, or
forward port 80 to an unprivileged `http_bind` instead).

The control socket is created mode `0600` and owned by the service user,
so run `ferrixd ctl` as that user:

```sh
sudo -u ferrixd ferrixd -c /etc/ferrixd/ferrixd.toml ctl status
```

### 4. Web client (optional)

```sh
mkdir -p /usr/share/ferrixd/web
curl -fsSL https://github.com/ferrixd/ferrixd/releases/latest/download/ferrixd-web.tar.gz \
  | tar -xz -C /usr/share/ferrixd/web
```

and enable [`[web]`](/guide/web-client). Repeat it with every update, so
that client and server match.

## Docker Compose

Release images are published to the GitHub Container Registry for
`linux/amd64` and `linux/arm64`, with the web client already inside:

```sh
docker pull ghcr.io/ferrixd/ferrixd:latest   # or a version: :1.18.0, :1.18, :1
```

To use it with the repository's compose file, replace `build: .` with
`image: ghcr.io/ferrixd/ferrixd:1.18.0`. To build locally instead, the
repository's `docker-compose.yml` is production-usable as-is:

```sh
git clone https://github.com/ferrixd/ferrixd && cd ferrixd
docker build -t ferrixd .
docker run --rm --user "$(id -u):$(id -g)" -v "$PWD":/etc/ferrixd ferrixd gen-config
$EDITOR ferrixd.toml           # set [persistence] path = "/var/lib/ferrixd/ferrixd.db"
docker compose up -d
docker compose logs -f
```

What the compose file gives you: the `6697` port mapping, the config
bind-mount (read-only), a named volume on `/var/lib/ferrixd`, a healthcheck,
and graceful shutdown on `docker stop` (SIGTERM = Ctrl-C). Add your real
certificates as extra read-only mounts and reference them from the config.
For the web client, add a `"8443:8443"` port mapping and a `[web]`
section (`bind = "0.0.0.0:8443"`, `client = true`; the image's
`/usr/share/ferrixd/web` is the default `root`). For `ferrixd ctl` inside a
container, use a `[control] socket` on the data volume
(`/var/lib/ferrixd/ctl.sock`) and run
`docker compose exec ferrixd ferrixd ctl status`.

Utility commands run through the same image:

```sh
docker compose exec ferrixd ferrixd check
docker run --rm -it ferrixd hash-password
```

## Data directories

| Path (as set up above) | Setting | Content | If it is lost |
| --- | --- | --- | --- |
| `/etc/ferrixd/ferrixd.toml` | `-c` | the configuration, with password hashes and link passwords | write it again |
| `/etc/ferrixd/*.pem` | `[tls]` | certificate and private key | issue them again |
| `/var/lib/ferrixd/ferrixd.db` (and `-wal`, `-shm` beside it) | `[persistence] path` | history, accounts, registered channels, bans set at runtime, passkeys, push subscriptions | **gone**: back it up |
| `/var/lib/ferrixd/uploads/` | `[filehost.storage]` | uploaded files and their `index.db` | **gone**: back it up |
| `/var/lib/ferrixd/overrides.json` | `[admin] overrides` | runtime switches | falls back to the configuration |
| `/var/lib/ferrixd/acme/` | `[tls.acme] dir` | ACME account and certificate | issued again (mind the CA's rate limits) |
| `/var/lib/ferrixd/plugin-state/` | `[plugins] state_dir` | what plugins stored | depends on the plugin |
| `/var/lib/ferrixd/reporting.json` | `[reporting] state_file` | random instance keys | a new identity; an old listing expires |

The service user must be able to write to `/var/lib/ferrixd` and nothing
else. In a container, all of it goes on one volume mounted at
`/var/lib/ferrixd`; without a volume, everything is lost with the container.
Without `[persistence]`, history, accounts and channel registrations live in
memory only.

## Certificates

Clients refuse a certificate that is self-signed or does not cover the
server's name, so production needs one from a public CA. One certificate
serves the IRC port, the web client and server links. All options are on
the [TLS page](/guide/tls).

The simplest option is to let ferrixd do it: [`[tls.acme]`](/guide/tls#option-b-built-in-acme-automatic-certificates)
obtains and renews certificates itself.

With certbot (or any other ACME client), ferrixd watches the certificate
and key files (`[tls] reload_interval_secs`, default 60 s) and installs a
renewed pair on its own — no restart, no dropped connections. A deploy hook
only has to put the files in place; `ferrixd ctl reload-certs` makes it
take effect immediately instead of within the minute:

```sh
#!/bin/sh
# /etc/letsencrypt/renewal-hooks/deploy/ferrixd
install -o root -g ferrixd -m 640 \
    /etc/letsencrypt/live/irc.example.org/privkey.pem /etc/ferrixd/privkey.pem
install -o root -g ferrixd -m 644 \
    /etc/letsencrypt/live/irc.example.org/fullchain.pem /etc/ferrixd/fullchain.pem
# Optional — otherwise the file watch picks it up within reload_interval_secs.
sudo -u ferrixd ferrixd -c /etc/ferrixd/ferrixd.toml ctl reload-certs
# A bad PEM fails the reload and leaves the previous certificate armed,
# so the listener never goes dark.
```

An established outbound S2S link keeps the certificate it handshook with until
it reconnects. `REHASH` rebuilds the TLS client configuration for **every**
outbound link, so the reloaded certificate is presented on the next (re)connect
— whether that is the automatic reconnect loop after a drop, an operator
`CONNECT`, or a `SQUIT` + `CONNECT` forcing it immediately.

## Firewalling

| Port                     | Who needs it                                          |
| ------------------------ | ----------------------------------------------------- |
| `6697/tcp`               | the world (or your users)                             |
| `8443/tcp` (`[web]`)     | the world, if you serve the web client or uploads     |
| `80/tcp` (`[tls.acme]`)  | the CA's validation servers, if you use built-in ACME |
| `6667/tcp`               | **nobody** — keep plaintext off or loopback-only      |
| `6666/tcp` (`link_bind`) | linked peers only — allowlist their addresses         |
| `9090/tcp` (metrics)     | Prometheus only — bind loopback/private, never public |
| `8080/tcp` (`[admin]`)   | **nobody** — loopback only; reach it over SSH         |

## Behind a proxy

<Maturity since="1.16" />

ferrixd terminates TLS itself and can face the internet directly. If a load
balancer or a reverse proxy stands before it, tell ferrixd about it. Otherwise
everybody has the address of the proxy: ten of them reach
`max_clients_per_ip`, and a ban on one is a ban on all.

There are two ways, depending on what the proxy forwards:

| The proxy forwards | Set | For |
| --- | --- | --- |
| connections (HAProxy in TCP mode, nginx `stream`, cloud load balancers) | `protocol_from` | IRC, WebSocket, web client, dashboard |
| HTTP requests (nginx, Caddy, HAProxy in HTTP mode) | `headers_from` | WebSocket, web client, uploads, dashboard |

```toml
[proxy]
protocol_from = ["10.0.0.5"]      # the PROXY protocol, version 1 or 2
headers_from = ["127.0.0.1"]      # an HTTP header names the client
header = "x-forwarded-for"        # or "forwarded" (RFC 7239)
```

A connection from `protocol_from` **must** begin with the header, so switch it
on at both ends together. In HAProxy:

```text
backend ferrixd
    mode tcp
    server irc1 10.0.0.10:6697 send-proxy-v2 check-send-proxy check
```

In nginx, for the web client:

```nginx
location / {
    proxy_pass http://127.0.0.1:8443;
    proxy_http_version 1.1;
    proxy_set_header Upgrade $http_upgrade;
    proxy_set_header Connection "upgrade";
    proxy_set_header Host $host;
    proxy_set_header X-Forwarded-For $proxy_add_x_forwarded_for;
    proxy_read_timeout 1h;
    client_max_body_size 30m;
}
```

::: warning List only what is yours
Whoever is listed can claim any address, and with it get around bans and
limits. The range of a whole cloud provider or `0.0.0.0/0` is a mistake.
ferrixd reads only the header you name, because proxies pass others on as the
client wrote them. With several proxies in a row, it takes the last address
that is not one of `headers_from`.
:::

Server links (`link_bind`) take no PROXY header: let peers connect directly.

## Monitoring and logging

**Metrics.** Enable `[metrics]` on loopback and import the
[ready-made Grafana dashboard and alert rules](/guide/monitoring). If you
set up only a few alerts, take these:

| Alert | Why |
| --- | --- |
| the server does not answer (`up == 0`) | it is down |
| `ferrixd_persist_failed_total` increases | messages are being lost; usually a full disk |
| certificate expires in less than 14 days | renewal is broken |
| open files above 80 % of the limit | new users will soon be refused |
| free disk space | history and uploads grow |

**Logs.** ferrixd writes one line per event to standard output and never to a
file of its own, so the service manager keeps and rotates the log:

```sh
journalctl -u ferrixd --since today
journalctl -u ferrixd --since today -g "WARN|ERROR"
docker compose logs --since 1h ferrixd
```

`[logging] format = "json"` is made for log collectors: every notable event
has a stable [`event` name](/guide/observability). `ferrixd ctl log-level`
changes the level without a restart. Logs contain IP addresses, nicks and
account names, but no messages: set a retention that suits your privacy
rules, for example `MaxRetentionSec=14day` in `journald.conf`.

**Health check** for a load balancer or a script: a TCP connection to
`6697`, or, with more meaning, `ferrixd ctl status` (exit status 0 while the
server is running).

## Backup

Everything durable is the SQLite file. With WAL mode (ferrixd's default),
a consistent online backup is:

```sh
ferrixd ctl backup /backup/ferrixd-$(date +%F).db
```

It first waits until every message the server had accepted when the
command arrived is committed — except writes that had already failed, which
are lost and counted in `failed_before_backup` (see the
[durability promise](/guide/persistence#delivery-is-not-persistence)), then copies the
database with SQLite's online backup API while the server keeps running.
The copy is self-contained (no `-wal` file) and carries a manifest — also
printed by the command — stating its **recovery point**:

| Field | Meaning |
| --- | --- |
| `guaranteed_through.row` / `.msgid` | every message up to this one that [retention](/guide/persistence) still kept is in the backup, except writes that had already failed before it (`failed_before_backup`) |
| `high_water.row` / `.msgid` | the newest message actually in it (≥ guaranteed: messages committed while the copy ran) |
| `messages`, `accounts`, `registered_channels` | counts in the copy |
| `persist_failed_total`, `failed_before_backup` | persistence writes given up on since the server started, and how many of them before this backup — those messages were lost before the copy and are not in it (a failure *while* the backup waits makes it refuse instead) |
| `uploads.status` | `not_included` (local upload directory — back it up separately), `external_reference` (S3: messages point into the bucket, which is not in the backup) or `not_applicable` |

Messages accepted *after* the backup started may or may not be included.
If persistence writes fail while the backup waits for its recovery point,
the command refuses to write a backup rather than claim a recovery point
it does not have.
(`sqlite3 … ".backup …"` from outside works too, but has no manifest, so its
recovery point is unknown.)

### Verify a backup before you need it

```sh
ferrixd verify-backup /backup/ferrixd-2026-12-04.db
```

restores the file into a fresh, empty scratch directory and boots an
**isolated** server on it — no listeners, no links, no plugins, no
uploads; the backup file itself is not modified and nothing outside the
scratch directory is touched. It then checks SQLite integrity, that every
stored account restored and has a usable credential (an account without a
password, SCRAM credentials or certificate fingerprint fails the check),
that every registered channel's founder account exists — or is declared in
the config file's `[[accounts]]` (read from `--config` when present), and that the guaranteed message is retrievable by
its original msgid (it warns when the manifest records writes lost before
the backup). It exits `0` when the restore is sound and `1`
otherwise; `--json` prints the full report, `--keep` keeps the scratch
directory, `--scratch <dir>` places it. Run it before every upgrade.

The config directory (`/etc/ferrixd`) completes the picture, plus:

- the **`[admin] overrides`** file (e.g. `/var/lib/ferrixd/overrides.json`)
  if you use runtime switches — without it, a restored server falls back
  to the config file's values;
- the **uploads directory** if you host files locally. Its `index.db` is a
  live SQLite database in WAL mode, so don't copy it with a plain file
  copy while the server runs: either stop the server and copy the whole
  directory, or take an online backup of the index
  (`sqlite3 /var/lib/ferrixd/uploads/index.db ".backup /backup/uploads-index.db"`)
  and then copy the upload files. End-to-end encrypted uploads are
  ciphertext whose keys are not in the upload store; they live in the
  links inside messages (and, for avatars, in account profiles), so
  restoring files is useful only together with the message history and
  the persistence database. Still protect the uploads backup like any
  other: with `encryption = "optional"`, or uploads from before 1.7,
  plain files sit next to the encrypted ones, and the index records who
  uploaded what and when. Encrypt it or restrict access unless you have
  verified every file is encrypted. The persistence database backup holds
  the links, keys included.

Restore = stop, put everything back, start.

### The restore drill

`ci/restore/restore.py` runs the whole procedure and checks the result, so
you can try it before you need it:

```sh
python3 ci/restore/restore.py --binary /usr/local/bin/ferrixd --messages 3000 --out restore.json
```

1. It starts a scratch server with persistence and local uploads. It seeds
   accounts, a registered channel, history, a DM and two uploads (one
   plain, one encrypted), with their links posted in the channel.
2. It backs up the running server (`ctl backup`, an online backup of the
   uploads `index.db`, and the upload files) while a client writes,
   from before the backup starts until after it ends. The restore must
   hold the messages written during that time as a gap-free prefix. (At
   this size the backup itself takes about 10 ms, so a write rarely lands
   inside it. The report's `writes_during_backup` counts the messages the
   client sent between the start of the database backup and the end of the
   uploads copy; it does not show that any was stored while the database
   was copied.)
3. It runs `verify-backup` on the copy.
4. It restores everything into a fresh directory and starts an isolated
   instance on other ports.
5. It compares the two:
   - over IRC: logins, topic, `CHATHISTORY` (the newest 500-entry window
     both instances serve: the same messages in the same order with the
     same msgids, the restored window starting at most 10 entries later),
     `SEARCH`, and that a line sent after the backup is absent;
   - over HTTP: every upload's bytes, by SHA-256;
   - row by row: history up to `guaranteed_through.row`, plus accounts and
     channels.

The report records `backup_secs`, `verify_backup_secs` and
`restore_to_serving_secs`, the time from the start of the restore to the
restored server answering. It runs on every build (CI `restore`) and,
larger, every week. The measured durations are in
[Benchmarks](/internals/benchmarks#backup-and-restore).

## Updating {#updating}

To hear about new releases, enable the [update check](/guide/updates); which
versions get fixes is in the [release policy](/internals/release-policy).
Read *Upgrading from* in the
[changelog](https://github.com/ferrixd/ferrixd/blob/main/CHANGELOG.md) first.

```sh
curl -fsSL https://raw.githubusercontent.com/ferrixd/ferrixd/main/scripts/install.sh | sh -s -- update
# restarts only if the new version accepts the config
sudo -u ferrixd /usr/local/bin/ferrixd -c /etc/ferrixd/ferrixd.toml check \
  && systemctl restart ferrixd
```

The installer replaces the binary atomically (safe while running), the
restart picks it up. Afterwards, log in to the dashboard once: `check`
validates the configuration, not whether your operator block's `hosts`
admits the address you reach the dashboard from (over an SSH tunnel that
is `127.0.0.1` or `::1`).

For a **rolling restart** of one server in a network, drain it first.

### Upgrade paths

Within 1.x every release opens the database of every earlier one, in place;
there is no separate migration step. The new binary converts the schema on
its first start. That is tested, not assumed:

| Test | From | Runs |
| --- | --- | --- |
| `crates/ferrixd/tests/upgrade.rs`: reference databases written by the real binaries, opened by the current code (accounts log in, founders, history order and msgids, search, `verify-backup`, a second open changes nothing; an interrupted migration completes) | 1.0.0, 1.3.1, 1.6.0, 1.9.1, 1.10.0, 1.11.0, 1.12.0, 1.13.0, 1.14.0, 1.15.0, 1.16.1, 1.17.1 | every build |
| `ci/upgrade/upgrade.py`: a live old server is seeded over IRC (accounts, a registered channel, history, a DM), stopped, and the new binary started on its files, then checked over IRC | 1.0.0, 1.9.1, 1.10.0, 1.11.0, 1.12.0, 1.13.0, 1.14.0, 1.15.0, 1.16.1, 1.17.1 | every build (CI `upgrade`) |
| the same | every release since 1.0.0 | weekly (`reliability.yml`) |

So skipping releases is fine: 1.2 → 1.18 is one step. Two things change
across versions by design:

- **Direct messages from before 1.4.0** were filed by nick. Since 1.4.0
  they are filed by account. The old rows are not re-filed, so after the
  upgrade they are no longer shown to either side, because nicks are not
  identities ([1.4.0 changelog](https://github.com/ferrixd/ferrixd/blob/main/CHANGELOG.md)).
- **A pre-1.4 database gains the full-text index** on the first start,
  which indexes the whole history table once, in one transaction. Since
  1.11 an index that an interrupted earlier migration left incomplete is
  rebuilt.

**Before every upgrade:** take a backup (`ferrixd ctl backup`), verify it
(`ferrixd verify-backup`), and keep the old binary. Then `check` the
config with the new one, drain, and restart as shown above.

### Rolling back

To roll back, stop the new version and start the old binary again (the
installer can fetch it: `install --version v1.17.1`; in a container, set the
image tag back). Put the web client of the same version back too. Two
routes work:

- **Back to a release since 1.9.1 on the same database.** This is
  tested for 1.18 → 1.17.1, 1.16.1, 1.15.0, 1.14.0, 1.13.0, 1.12.0, 1.11.0, 1.10.0 and 1.9.1: a database
  1.18 wrote opens in those versions with accounts, channels, history and search intact.
  They ignore what they do not know. Before 1.18, that is the mark of an account that
  belongs to the [central login](/guide/accounts#central-login): nobody can log in to it,
  or, if it was handed over, its old password, certificates, passkeys and login tokens
  count again. What to do then is [below](#rolling-back-with-a-central-login). Before 1.17, it is also the modes `+M` and `+c`, the
  bots that belong to a registered channel, and the end of a ban (`~t:`): such an entry
  matches nobody there. Before 1.16, stored bans, and the ban and access lists of registered
  channels, have no effect either. Bans in the configuration do.
  **The configuration has to suit the old version too.** Releases reject
  keys they don't know, so a setting added after the version you go back
  to stops it from starting (`unknown field`). The last ones added are
  [those of 1.18, 1.17 and 1.16](/reference/config#keys-by-version), the sections `[updates]` and `[reporting]` (1.13) and
  `[persistence] retain_messages` (1.11): remove them before starting an
  older version ([keys by version](/reference/config#keys-by-version)). Run
  `ferrixd -c <config> check` with the old binary first.
- **To anything older, or if in doubt: restore the backup** taken before
  the upgrade (stop, put the files back, start the old binary). Messages
  and registrations made since the backup are lost. That is the price of
  the guarantee.

Releases before 1.9.1 are not tested against newer databases. Restore the
backup instead of trying.

#### Rolling back with a central login

Versions before 1.18 do not know the [central login](/guide/accounts#central-login).

- **Accounts in the configuration** with `external = true` do not exist there once you
  have removed that line, so somebody else could register the name and get the channels
  of the account. So replace the line with a `password_hash` of a long random password
  that nobody knows, before you start the old version. Undo that after the return.
- **Accounts that were handed over** open with their old password, certificates, passkeys
  and login tokens again, as long as the old version runs. If somebody could still have
  these who must not get in, keep clients and linked servers away from the old version
  (`ferrixd ctl` works without them).
- **Accounts that are changed there lose the mark**, also for 1.18. Before you roll
  back, note those with `external=true` in `ferrixd ctl accounts`. After the return, do
  this for each that no longer has it, before you let people in again:
  `ferrixd ctl account external <name> on`.
- **Who has logged in meanwhile stays connected.** `ferrixd ctl clients` shows the
  account of each session; end those with `ferrixd ctl kill <nick>`.

### Graceful drain

```sh
ferrixd ctl drain --wait --timeout 120
```

Draining refuses new connections (they get an `ERROR` asking them to try
another server), tells every connected client the server is restarting,
waits up to `[control] shutdown_grace_secs` for them to leave, disconnects
the rest, then waits until **every operation accepted for persistence up
to that point is committed** — an empty server can still have history
writes in flight — and only then shuts down. Messages a linked server keeps
relaying after that point are not waited for (they are the peer's to keep),
so `persistence.settled` may read `false` while `complete` is `true`. Your service manager then starts the new binary.

With `--wait` the command returns only when it is safe to stop the
process:

| Exit | Meaning |
| --- | --- |
| `0` | no client left and the persistence backlog is committed |
| `3` | the timeout elapsed first; stderr names the open step (`clients` or `persistence`) |
| `4` | the drain finished, but persistence writes failed during it (lost; see the log) |
| `1` | the control endpoint could not be reached or reported an error |

`ferrixd ctl drain-status` answers at any time, machine-readably
(`--json`):

```json
{
  "accepting_connections": false,
  "draining": true,
  "phase": "flushing_persistence",
  "waiting_for": "persistence",
  "clients": 0,
  "persistence": { "enabled": true, "pending": 12, "committed": 48210,
                   "failed": 0, "failed_during_drain": 0, "retrying": true,
                   "writer_stopped": false, "settled": false },
  "complete": false
}
```

`phase` runs `serving` → `disconnecting_clients` → `flushing_persistence`
→ `complete`. The same facts are metrics without per-user labels
(`ferrixd_draining`, `ferrixd_clients`, `ferrixd_persist_pending`).
`writer_stopped: true` means the persistence writer thread has ended: what
it still held counts as `failed_during_drain` (so `--wait` exits `4`), and
`settled` stays `false`.

For Docker: rebuild/pull the image, `docker compose up -d`. Watch `ferrixd_clients` recover and skim the log for anything new.

## Commissioning checklist {#commissioning-checklist}

Work through it once before users arrive. The commands assume the systemd
setup; `ctl` stands for
`sudo -u ferrixd ferrixd -c /etc/ferrixd/ferrixd.toml ctl`.

**Host**

- [ ] The clock is synchronised: `timedatectl` says `System clock synchronized: yes`.
- [ ] The limit is in effect: `grep 'open files' /proc/$(pidof ferrixd)/limits`
      shows more than your expected users + 200.
- [ ] The service starts after a reboot (try it).
- [ ] The database is on a local disk with room for
      [the history and uploads you keep](/guide/capacity-planning).

**Configuration**

- [ ] `ferrixd check` passes as the service user.
- [ ] `/etc/ferrixd` is not readable by other users.
- [ ] `[persistence]` is on (`check` prints the database under `history`).
- [ ] Every human operator has their own `[[operators]]` block with
      `password_hash`.
- [ ] [Rate limits](/reference/limits) suit your audience: many users behind
      one address (a school, a gateway) need a higher `max_clients_per_ip`.
- [ ] `[updates]` is on or off on purpose.
- [ ] With `[web]` and `[filehost]`: `public_url` is right, quota and
      retention are chosen, `encryption` stays `required` unless other IRC
      clients have to upload plain files.

**Reachable, and not more than intended**

- [ ] From another network:
      `openssl s_client -connect irc.example.org:6697 -servername irc.example.org </dev/null`
      ends with `Verify return code: 0 (ok)`.
- [ ] Certificate renewal was tried once
      (`certbot renew --dry-run`, or the ACME log line).
- [ ] A port scan from outside shows only the ports you
      [meant to open](#firewalling): not `6667`, `8080` or `9090`.
- [ ] `link_bind`, if used, is reachable by the peers only.
- [ ] `[admin]` listens on loopback or has `tls = true`.

**Operations**

- [ ] Prometheus scrapes the server, and a test alert reached you.
- [ ] A backup runs daily (`ctl backup`), is copied to another machine, and
      its result is monitored.
- [ ] `ferrixd verify-backup` passed on a real backup, and you have restored
      one once.
- [ ] You know how to [go back](#rolling-back) to the previous version.
- [ ] `ctl drain --wait` was tried once.
- [ ] Users know whom to contact, and that you
      [can read their messages](/guide/encryption).

**End to end**

- [ ] Two clients on different networks exchange messages in a channel.
- [ ] An account can be registered (if enabled), and logs in again after a
      server restart; the channel's history is still there.
