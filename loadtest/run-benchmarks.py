#!/usr/bin/env python3
"""Run the published benchmark set and write one JSON report per case.

    loadtest/run-benchmarks.py --ferrixd target/release/ferrixd \
        --loadtest loadtest/target/release/loadtest --out loadtest/results/<date> \
        [--only connect,traffic,plugins,search] [--connect-counts 1000,10000,50000]
        [--archive archive.db]

Every case starts a fresh server on an empty database (the `search` case on
a copy of `--archive`, an archive written by `examples/archive_bench`), so
the cases never influence each other. The results and the reading of them
are in docs/internals/benchmarks.md; the host is recorded in every report.

Cases:

* **connect** — `loadtest connect` with `--connect-counts` connections,
  plaintext and TLS (#109).
* **traffic** — the traffic profiles `small-channels`, `large-channel`,
  `slow-receivers` and `reconnect-replay` in plaintext, and the first two
  over TLS (#110).
* **capacity** — the reference profiles of docs/guide/capacity-planning.md:
  100, 1,000 and 10,000 users, idle and talking in channels of 50 with one
  user in ten writing, every 5 s (`active`) or every second (`peak`); idle
  and active in plaintext too, for the cost of TLS (#138). Not run by default.
* **plugins** — `large-channel` (500 clients) and `small-channels` at 2
  msg/s per client (~4,000 lines/s) with 0, 1, 4 and 8 copies of the filter
  plugin (`ci/loadtest/plugins/filter.wat`); the server's log must show each
  copy loaded. Then the worst case: one plugin that burns its whole fuel
  budget on every message (`burn.wat`), at fuel 5,000,000 (the default) and
  500,000 (#114).
* **search** — `large-channel` (500 clients) on a server whose database
  holds the archive (its channels registered), without and with 4 clients
  each running a `SEARCH` every 125 ms, alternating one channel and all of
  them (#113).

Raise the open-file limit first (`ulimit -n`), and for more than ~28,000
connections from one host use several source addresses (`--src-ips`).
"""

from __future__ import annotations

import argparse
import importlib
import json
import shutil
import signal
import socket
import sqlite3
import subprocess  # nosec B404  -- runs only the binaries the operator names
import sys
import tempfile
import threading
import time
from pathlib import Path

REPO = Path(__file__).resolve().parent.parent
sys.path.insert(0, str(REPO / "ci" / "upgrade"))
_irc = importlib.import_module("ircclient")
Client, parse = _irc.Client, _irc.parse

CONFIG = """\
[server]
name = "bench.ferrixd.local"
network = "bench"
tls_bind = "127.0.0.1:{tls}"
plain_bind = "127.0.0.1:{plain}"

[tls]
self_signed_dev = true
dev_hostnames = ["localhost"]

[limits]
max_clients_per_ip = 200000
max_channels = 100

[persistence]
path = "{db}"
retain_messages = {retain}
{extra}
"""

PLAIN, TLS = 18667, 18697


def archive_channels(db: Path) -> list[str]:
    with sqlite3.connect(db) as conn:
        return [r[0] for r in conn.execute(
            "SELECT DISTINCT target FROM history WHERE target LIKE '#%' ORDER BY target")]


def register_channels(db: Path) -> None:
    """Register every channel of the archive. An unregistered channel
    created afresh erases what an earlier channel of its name left behind,
    so the first JOIN would start deleting the archive instead of serving it."""
    channels = archive_channels(db)
    with sqlite3.connect(db) as conn:
        # The schema chanreg.rs creates (an archive written by
        # examples/archive_bench has only the history tables).
        conn.execute("""CREATE TABLE IF NOT EXISTS channels (
            folded TEXT PRIMARY KEY, name TEXT NOT NULL, founder TEXT NOT NULL,
            topic_text TEXT, topic_setby TEXT NOT NULL, topic_setat INTEGER NOT NULL,
            mode_flags INTEGER NOT NULL, key TEXT, lim INTEGER)""")
        conn.executemany(
            "INSERT OR IGNORE INTO channels (folded, name, founder, topic_text, topic_setby,"
            " topic_setat, mode_flags, key, lim) VALUES (?, ?, 'bench', NULL, 'bench', ?, 3, NULL, NULL)",
            [(c, c, int(time.time())) for c in channels])


def tag_escape(value: str) -> str:
    """A SEARCH attribute value, escaped as a message-tag value: the
    attributes are one IRC parameter, so a space would end them."""
    return (value.replace("\\", "\\\\").replace(";", "\\:").replace(" ", "\\s")
            .replace("\r", "\\r").replace("\n", "\\n"))


class Server:
    def __init__(self, binary: str, extra: str = "", archive: Path | None = None, log: str = "warn"):
        self.work = Path(tempfile.mkdtemp(prefix="ferrixd-bench-"))
        db = self.work / "bench.db"
        retain = 100000
        if archive:
            shutil.copy(archive, db)
            register_channels(db)
            retain = 0
        self.config = self.work / "ferrixd.toml"
        self.config.write_text(CONFIG.format(plain=PLAIN, tls=TLS, db=db, retain=retain, extra=extra))
        self.log = (self.work / "server.log").open("wb")
        cmd = [binary, "-c", str(self.config), "--log", log]
        self.proc = subprocess.Popen(cmd, cwd=self.work, stdout=self.log, stderr=subprocess.STDOUT)  # nosec B603  # nosemgrep  -- argument list, no shell; the binary is validated by executable()
        deadline = time.monotonic() + 120
        try:
            for port in (PLAIN, TLS):
                while True:
                    try:
                        socket.create_connection(("127.0.0.1", port), timeout=1).close()
                        break
                    except OSError:
                        if time.monotonic() > deadline:
                            raise RuntimeError("server did not start; see " + str(self.work / "server.log"))
                        time.sleep(0.2)
        except BaseException:
            # Not serving: stop it, or it holds the benchmark ports.
            self.proc.kill()
            self.proc.wait()
            self.log.close()
            raise

    @property
    def pid(self) -> int:
        return self.proc.pid

    def log_count(self, needle: str) -> int:
        self.log.flush()
        return (self.work / "server.log").read_text(errors="replace").count(needle)

    def stop(self) -> None:
        self.proc.send_signal(signal.SIGTERM)
        try:
            self.proc.wait(timeout=60)
        except subprocess.TimeoutExpired:
            self.proc.kill()
        shutil.rmtree(self.work, ignore_errors=True)


def loadtest(args: argparse.Namespace, *argv: str) -> None:
    print("  $ loadtest " + " ".join(argv), flush=True)
    subprocess.run([args.loadtest, *argv], check=True, stdout=subprocess.DEVNULL)  # nosec B603  # nosemgrep  -- argument list, no shell; the binary is validated by executable()


def case(args, name: str, extra: str = "", archive: Path | None = None, log: str = "warn"):
    out = Path(args.out) / f"{name}.json"
    print(f"== {name}", flush=True)
    return out, Server(args.ferrixd, extra, archive, log)


def run_connect(args) -> None:
    for count in [int(c) for c in args.connect_counts.split(",")]:
        for tls in (False, True):
            out, server = case(args, f"connect-{'tls' if tls else 'plain'}-{count}")
            try:
                port = TLS if tls else PLAIN
                loadtest(args, "connect", f"127.0.0.1:{port}", "--count", str(count),
                         *(["--tls"] if tls else []), "--src-ips", str(args.src_ips),
                         "--concurrency", "500", "--hold", "20", "--server-pid", str(server.pid),
                         "--host-label", args.host_label, "--out", str(out))
            finally:
                server.stop()


def traffic(args, name: str, profile: str, *extra_args: str, tls: bool = False, extra: str = "",
            archive: Path | None = None, during=None, plugins: int | None = None) -> None:
    out, server = case(args, name, extra, archive, "info" if plugins is not None else "warn")
    try:
        if plugins is not None:
            loaded = server.log_count("loaded WASM plugin")
            if loaded != plugins:
                raise RuntimeError(f"{loaded} of {plugins} plugins loaded; see {server.work}/server.log")
        port = TLS if tls else PLAIN
        stop = threading.Event()
        worker = None
        if during:
            worker = threading.Thread(target=during, args=(stop, out), daemon=True)
            worker.start()
        loadtest(args, "traffic", f"127.0.0.1:{port}", "--profile", profile, *extra_args,
                 *(["--tls"] if tls else []), "--src-ips", str(args.src_ips),
                 "--server-pid", str(server.pid), "--server-config", str(server.config),
                 "--host-label", args.host_label, "--out", str(out))
        stop.set()
        if worker:
            worker.join(timeout=30)
    finally:
        server.stop()


def run_traffic(args) -> None:
    for profile in ("small-channels", "large-channel", "slow-receivers", "reconnect-replay"):
        traffic(args, f"traffic-{profile}", profile)
    for profile in ("small-channels", "large-channel"):
        traffic(args, f"traffic-{profile}-tls", profile, tls=True)


def run_capacity(args) -> None:
    for users in (100, 1000, 10000):
        for tls in (True, False):
            suffix = "tls" if tls else "plain"
            out, server = case(args, f"capacity-{users}-idle-{suffix}")
            try:
                loadtest(args, "connect", f"127.0.0.1:{TLS if tls else PLAIN}", "--count", str(users),
                         *(["--tls"] if tls else []), "--src-ips", str(args.src_ips), "--concurrency", "200",
                         "--hold", "10", "--server-pid", str(server.pid),
                         "--host-label", args.host_label, "--out", str(out))
            finally:
                server.stop()
            for load, rate in (("active", "0.2"), ("peak", "1")):
                if tls or load == "active":
                    traffic(args, f"capacity-{users}-{load}-{suffix}", "small-channels", "--clients", str(users),
                            "--channel-size", "50", "--senders", "5", "--rate", rate, "--duration", "20", tls=tls)


def run_plugins(args) -> None:
    wasm_dir = Path(tempfile.mkdtemp(prefix="ferrixd-plugins-"))
    wasm = wasm_dir / "filter.wasm"
    cmd = [args.loadtest, "wat", str(REPO / "ci/loadtest/plugins/filter.wat"), str(wasm)]
    subprocess.run(cmd, check=True)  # nosec B603  # nosemgrep  -- argument list, no shell; the binary is validated by executable()
    try:
        for n in (0, 1, 4, 8):
            d = wasm_dir / f"set{n}"
            d.mkdir()
            for i in range(n):
                shutil.copy(wasm, d / f"filter{i}.wasm")
            extra = f'\n[plugins]\ndir = "{d}"\n' if n else ""
            # Fan-out (one line, 499 deliveries) and message rate (~4,000
            # lines/s, each through every plugin).
            traffic(args, f"plugins-{n}", "large-channel", "--clients", "500", extra=extra, plugins=n)
            traffic(args, f"plugins-rate-{n}", "small-channels", "--rate", "2", extra=extra, plugins=n)
        # The worst case: one plugin that burns its whole fuel budget on
        # every message, at the default budget and at a tenth of it. Plugin
        # calls are serialised per plugin, so this bounds the message rate.
        burn = wasm_dir / "burn"
        burn.mkdir()
        cmd = [args.loadtest, "wat", str(REPO / "ci/loadtest/plugins/burn.wat"), str(burn / "burn.wasm")]
        subprocess.run(cmd, check=True)  # nosec B603  # nosemgrep  -- argument list, no shell; the binary is validated by executable()
        for fuel in (5_000_000, 500_000):
            extra = f'\n[plugins]\ndir = "{burn}"\nfuel = {fuel}\n'
            traffic(args, f"plugins-burn-{fuel}", "large-channel", "--clients", "500",
                    extra=extra, plugins=1)
    finally:
        shutil.rmtree(wasm_dir, ignore_errors=True)


SEARCH_INTERVAL = 0.125  # 8 searches/s per client: under the 10 lines/s flood limit


def search_load(clients: int, words: list[str], channels: list[str]):
    """`clients` connections in every archive channel, each running SEARCH
    at most every SEARCH_INTERVAL, alternating one channel and all of them;
    their latencies are written next to the traffic report."""
    def run(stop: threading.Event, out: Path) -> None:
        samples: list[float] = []
        failures = [0]
        errors: list[str] = []
        lock = threading.Lock()

        def one(i: int) -> None:
            try:
                c = Client("127.0.0.1", PLAIN, f"srch{i}", timeout=60)
                c.register(caps=["batch", "message-tags", "server-time", "soju.im/search"])
                for k in range(0, len(channels), 10):
                    c.send("JOIN " + ",".join(channels[k:k + 10]))
                    time.sleep(1.2)
                for _ in channels:
                    c.wait_numeric("366")
            except (OSError, RuntimeError) as exc:  # connection or protocol (IrcError)
                with lock:
                    failures[0] += 1
                    errors.append(f"setup: {exc}")
                return
            n = 0
            while not stop.is_set():
                word = words[(i + n) % len(words)]
                scope = f"in={channels[(i + n) % len(channels)]};" if n % 2 else ""
                n += 1
                started = time.monotonic()
                try:
                    c.send(f"SEARCH {scope}text={tag_escape(word)};limit=50")
                    batch = None
                    deadline = time.monotonic() + 60
                    while True:
                        _tags, _, cmd, params = parse(c.recv_line(deadline))
                        if cmd == "BATCH" and params[0].startswith("+") and "search" in " ".join(params):
                            batch = params[0][1:]
                        elif cmd == "BATCH" and batch and params[0] == "-" + batch:
                            break
                        elif cmd == "FAIL":
                            raise RuntimeError(params)
                    elapsed = time.monotonic() - started
                    with lock:
                        samples.append(elapsed * 1000)
                    time.sleep(max(0.0, SEARCH_INTERVAL - elapsed))
                except (OSError, RuntimeError) as exc:  # connection, protocol, FAIL
                    with lock:
                        failures[0] += 1
                        errors.append(f"search: {exc}")
                    return
            c.quit()

        threads = [threading.Thread(target=one, args=(i,), daemon=True) for i in range(clients)]
        for t in threads:
            t.start()
        stop.wait()
        for t in threads:
            t.join(timeout=60)
        samples.sort()
        pick = lambda q: round(samples[min(len(samples) - 1, int(q * len(samples)))], 2) if samples else None
        out.with_suffix(".search.json").write_text(json.dumps({
            "searchers": clients, "searches": len(samples), "failures": failures[0], "errors": errors[:5],
            "p50_ms": pick(0.50), "p95_ms": pick(0.95), "p99_ms": pick(0.99),
            "max_ms": round(samples[-1], 2) if samples else None,
        }, indent=2))
    return run


def run_search(args) -> None:
    if not args.archive:
        print("search: --archive not given, skipped")
        return
    archive = Path(args.archive)
    base = ["--clients", "500", "--duration", "30"]
    traffic(args, "search-none", "large-channel", *base, archive=archive)
    traffic(args, "search-4", "large-channel", *base, archive=archive,
            during=search_load(4, ["the", "server", "deploy", "rare17", "release build"],
                               archive_channels(archive)))


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--ferrixd", required=True, type=_irc.executable)
    ap.add_argument("--loadtest", required=True, type=_irc.executable)
    ap.add_argument("--out", required=True)
    ap.add_argument("--only", default="connect,traffic,plugins,search")
    ap.add_argument("--connect-counts", default="1000,10000")
    ap.add_argument("--src-ips", type=int, default=4)
    ap.add_argument("--archive")
    ap.add_argument("--host-label", default=socket.gethostname())
    args = ap.parse_args()
    args.ferrixd = str(Path(args.ferrixd).resolve())
    args.loadtest = str(Path(args.loadtest).resolve())
    Path(args.out).mkdir(parents=True, exist_ok=True)
    runners = {"connect": run_connect, "traffic": run_traffic, "capacity": run_capacity, "plugins": run_plugins, "search": run_search}
    for name in args.only.split(","):
        runners[name](args)
    return 0


if __name__ == "__main__":
    sys.exit(main())
