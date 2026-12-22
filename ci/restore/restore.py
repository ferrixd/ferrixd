#!/usr/bin/env python3
"""Backup and restore drill: back up a running server, restore it into an
isolated instance, and compare.

    restore.py --binary target/release/ferrixd [--workdir DIR] [--out report.json]
               [--messages N]

1. Start a *source* instance with persistence, local uploads and a control
   socket, and fill it over IRC and HTTP: two accounts, a registered channel
   with a topic and the upgrade seed, a direct message, two uploaded files
   whose links are posted to that channel, and a second registered channel
   with `--messages` lines of history.
2. While it keeps running and receiving messages, take the backup the
   documented way: `ferrixd ctl backup` for the database, SQLite's online
   backup for the uploads index, then a copy of the upload files.
3. Check the backup with `ferrixd verify-backup`.
4. Restore into a fresh directory and start a second, *isolated* instance on
   other ports (the source stays up, so nothing is shared by accident).
5. Compare the restored instance with what the source held at the backup:
   both accounts log in, the channel's topic and founder are back, every
   line CHATHISTORY served on the source before the backup was requested is
   served by the restore, in order (CHATHISTORY serves the newest
   `history_len`, 500, lines per target: past that, the lines both windows
   cover), every uploaded file downloads with the
   same SHA-256 — and, row by row in the databases, every message up to
   the backup's guaranteed recovery point, every account and every channel
   registration is identical.
6. Report the durations (backup, verify, restore-to-serving) and sizes.

Exit status 0 means the restore is complete and identical.
"""

from __future__ import annotations

import argparse
import base64
import hashlib
import http.client
import importlib
import json
import shutil
import signal
import sqlite3
import subprocess  # nosec B404  -- runs only the binaries the operator names
import sys
import threading
import time
from dataclasses import dataclass, field
from pathlib import Path

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE.parent / "upgrade"))
upgrade = importlib.import_module("upgrade")
_irc = importlib.import_module("ircclient")
Client, IrcError, wait_for_port = _irc.Client, _irc.IrcError, _irc.wait_for_port

CONFIG = """\
[server]
name = "{name}.ferrixd.local"
network = "restore"
tls_bind = "127.0.0.1:{tls}"
plain_bind = "127.0.0.1:{plain}"

[tls]
self_signed_dev = true

[persistence]
path = "{root}/ferrixd.db"

[control]
socket = "{root}/ctl.sock"

[web]
bind = "127.0.0.1:{web}"
tls = false

[filehost]
enabled = true
encryption = "optional"
uploads_per_hour = 1000

[filehost.storage]
kind = "local"
path = "{root}/uploads"
"""

# name → (content type, bytes): a plain file, and an end-to-end encrypted
# one (opaque bytes to the server, as a client's ciphertext is).
FILES = {
    "notes.txt": ("text/plain", b"restore drill notes\n" * 200),
    # "FXE1" ‖ IV (12) ‖ ciphertext ‖ tag (16): the server checks only the frame.
    "blob.bin": ("application/vnd.ferrix.encrypted", b"FXE1" + bytes(12) + bytes(range(256)) * 1024 + bytes(16)),
}


def write_config(root: Path, name: str, base_port: int) -> Path:
    root.mkdir(parents=True, exist_ok=True)
    config = root / "ferrixd.toml"
    config.write_text(
        CONFIG.format(name=name, root=root, plain=base_port, tls=base_port + 1, web=base_port + 2)
    )
    return config


def start(binary: str, config: Path, port: int) -> subprocess.Popen:
    log = (config.parent / "server.log").open("ab")
    cmd = [binary, "-c", str(config), "--log", "info"]
    proc = subprocess.Popen(cmd, cwd=config.parent, stdout=log, stderr=subprocess.STDOUT)  # nosec B603  # nosemgrep  -- argument list, no shell; the binary is validated by executable()
    try:
        wait_for_port("127.0.0.1", port)
        wait_for_port("127.0.0.1", port + 2)
    except BaseException:
        # Not serving: don't leave it running on the drill's ports.
        proc.kill()
        proc.wait()
        raise
    return proc


def stop(proc: subprocess.Popen) -> str | None:
    """SIGTERM, then SIGKILL after 30 s. A server that had to be killed is
    a failure of the drill; the message is returned."""
    proc.send_signal(signal.SIGTERM)
    try:
        proc.wait(timeout=30)
    except subprocess.TimeoutExpired:
        proc.kill()
        proc.wait()
        return f"the server (pid {proc.pid}) did not stop within 30 s of SIGTERM"
    return None


def upload(web_port: int, account: str, password: str, name: str, kind: str, data: bytes) -> str:
    conn = http.client.HTTPConnection("127.0.0.1", web_port, timeout=15)
    try:
        conn.request("POST", "/upload", body=data, headers={
            "Authorization": "Basic " + base64.b64encode(f"{account}:{password}".encode()).decode(),
            "Content-Type": kind,
            "Content-Disposition": f'attachment; filename="{name}"',
        })
        response = conn.getresponse()
        body = response.read()
        if response.status >= 400:
            raise IrcError(f"upload {name}: HTTP {response.status} {body[:200]!r}")
        return response.getheader("Location") or body.decode().strip()
    finally:
        conn.close()


def download(web_port: int, url: str) -> bytes:
    path = url.split("/files/", 1)[1]
    conn = http.client.HTTPConnection("127.0.0.1", web_port, timeout=15)
    try:
        conn.request("GET", f"/files/{path}")
        response = conn.getresponse()
        body = response.read()
        if response.status != 200:
            raise OSError(f"HTTP {response.status}")
        return body
    finally:
        conn.close()


# The channel the bulk lines go to (registered, so the restored server
# serves its history: an unregistered channel created afresh starts empty).
BULK = "#bulk"
# CHATHISTORY serves the newest `[limits] history_len` entries per target —
# messages and events (the drill's own JOINs and PARTs) alike.
WINDOW = 500
# How much later than the snapshot's a full restored window may start: the
# events in it, and the lines written between the snapshot and the backup.
SLACK = 10


def history(port: int, account: str, password: str, target: str) -> list[tuple[str, str]]:
    """(msgid, text) of every message CHATHISTORY returns, oldest first."""
    c = Client("127.0.0.1", port, account + "_h")
    c.register(caps=upgrade.HISTORY_CAPS, sasl=(account, password))
    c.send(f"JOIN {target}")
    c.wait_numeric("366")
    out = c.history(target)
    c.quit()
    return out


def rows(db: Path, sql: str, *params) -> list[tuple]:
    con = sqlite3.connect(f"file:{db}?mode=ro", uri=True)
    try:
        return con.execute(sql, params).fetchall()
    finally:
        con.close()


def compare_databases(source: Path, backup: Path, restored: Path) -> tuple[list[str], dict]:
    """Row-level comparison: every message up to the backup's guaranteed
    row, every account and channel registration, source against restored."""
    failures: list[str] = []
    manifest = json.loads(rows(backup, "SELECT value FROM ferrixd_backup WHERE key = 'manifest'")[0][0])
    guaranteed = manifest["guaranteed_through"]["row"] or 0
    query = "SELECT id, folded, msgid, time_ms, source, account, kind, target, body FROM history WHERE id <= ? ORDER BY id"
    src, dst = rows(source, query, guaranteed), rows(restored, query, guaranteed)
    if src != dst:
        missing = len(set(src) - set(dst))
        failures.append(f"history up to row {guaranteed}: {len(src)} rows in the source, {len(dst)} restored, {missing} differ")
    for table, query in (
        ("accounts", "SELECT * FROM accounts ORDER BY folded"),
        ("channels", "SELECT * FROM channels ORDER BY folded"),
    ):
        a = rows(source, query)
        b = rows(restored, query)
        if a != b:
            failures.append(f"table {table}: {len(a)} rows in the source, {len(b)} restored, contents differ")
    return failures, {"guaranteed_row": guaranteed, "history_rows_compared": len(src)}


@dataclass
class Drill:
    """One run: where things are, and what it found."""

    binary: str
    work: Path
    source_port: int
    messages: int
    failures: list[str] = field(default_factory=list)
    report: dict = field(default_factory=dict)

    @property
    def restored_port(self) -> int:
        return self.source_port + 10

    @property
    def source(self) -> Path:
        return self.work / "source"

    @property
    def backup(self) -> Path:
        return self.work / "backup"

    @property
    def restored(self) -> Path:
        return self.work / "restored"


ALICE = ("alice", dict(upgrade.ACCOUNTS)["alice"])
BOB = ("bob", dict(upgrade.ACCOUNTS)["bob"])


def fill(drill: Drill) -> tuple[Client, dict[str, str]]:
    """Step 1: fill the running source. Returns the client that writes to
    the bulk channel, and the uploads' URLs by name."""
    port = drill.source_port
    upgrade.seed("127.0.0.1", port)
    urls = {name: upload(port + 2, *ALICE, name, kind, data) for name, (kind, data) in FILES.items()}
    writer = Client("127.0.0.1", port, "writer")
    writer.register(sasl=BOB)
    for channel in (upgrade.CHANNEL, BULK):
        writer.send(f"JOIN {channel}")
        writer.wait_numeric("366")
    writer.send(f"REGISTER {BULK}")
    writer.wait(lambda t, s, cmd, p: cmd == "REGISTER" and p[0] == "SUCCESS", f"REGISTER {BULK}")
    for name, url in urls.items():
        writer.send(f"PRIVMSG {upgrade.CHANNEL} :file {name}: {url}")
        time.sleep(0.12)
    for i in range(drill.messages):
        writer.send(f"PRIVMSG {BULK} :bulk line {i}")
        time.sleep(0.11)  # below the flood limit
    return writer, urls


def copy_uploads(source: Path, target: Path) -> int:
    """Copy the uploads index (an online backup) and files; the number of
    files."""
    target.mkdir()
    index = sqlite3.connect(source / "index.db")
    copy = sqlite3.connect(target / "index.db")
    index.backup(copy)
    copy.close()
    index.close()
    files = [f for f in source.iterdir() if f.is_file() and not f.name.startswith("index.db")]
    for f in files:
        shutil.copy2(f, target / f.name)
    return len(files)


def back_up(drill: Drill, writer: Client) -> None:
    """Step 2: back up while the source keeps receiving messages: `writer`
    sends throughout, from before the backup starts until it ends."""
    stop_writing = threading.Event()
    sent_at: list[float] = []

    def keep_writing() -> None:
        while not stop_writing.is_set():
            writer.send(f"PRIVMSG {BULK} :concurrent {len(sent_at)}")
            sent_at.append(time.monotonic())
            stop_writing.wait(0.11)  # below the flood limit

    background = threading.Thread(target=keep_writing, daemon=True)
    background.start()
    time.sleep(0.25)
    started = time.monotonic()
    database = drill.backup / "ferrixd.db"
    cmd = [drill.binary, "-c", str(drill.source / "ferrixd.toml"), "ctl", "backup", str(database)]
    result = subprocess.run(cmd, capture_output=True, text=True, check=False)  # nosec B603  # nosemgrep  -- argument list, no shell; the binary is validated by executable()
    if result.returncode != 0:
        raise IrcError(f"ctl backup failed: {result.stdout}{result.stderr}")
    copied = copy_uploads(drill.source / "uploads", drill.backup / "uploads")
    ended = time.monotonic()
    stop_writing.set()
    background.join()
    writer.send(f"PRIVMSG {BULK} :written after the backup")
    writer.quit()
    drill.report["backup_secs"] = round(ended - started, 3)
    drill.report["writes_during_backup"] = sum(started <= t <= ended for t in sent_at)
    drill.report["writes_concurrent"] = len(sent_at)
    drill.report["backup_bytes"] = {
        "database": database.stat().st_size,
        "uploads": sum(f.stat().st_size for f in (drill.backup / "uploads").iterdir()),
        "upload_files": copied,
    }


def verify_backup(drill: Drill) -> None:
    """Step 3: verify the backup in isolation."""
    started = time.monotonic()
    cmd = [drill.binary, "verify-backup", "--json", str(drill.backup / "ferrixd.db")]
    verify = subprocess.run(cmd, capture_output=True, text=True, check=False)  # nosec B603  # nosemgrep  -- argument list, no shell; the binary is validated by executable()
    drill.report["verify_backup_secs"] = round(time.monotonic() - started, 3)
    if verify.returncode != 0:
        drill.failures.append(f"verify-backup failed: {verify.stdout}{verify.stderr}")
    else:
        drill.report["verify_backup"] = json.loads(verify.stdout)


def restore(drill: Drill) -> subprocess.Popen:
    """Step 4: restore into a fresh directory; start an isolated instance."""
    started = time.monotonic()
    drill.restored.mkdir()
    shutil.copy2(drill.backup / "ferrixd.db", drill.restored / "ferrixd.db")
    shutil.copytree(drill.backup / "uploads", drill.restored / "uploads")
    config = write_config(drill.restored, "restored", drill.restored_port)
    server = start(drill.binary, config, drill.restored_port)
    drill.report["restore_to_serving_secs"] = round(time.monotonic() - started, 3)
    return server


def common_window(before: list, restored_ids: set[str]) -> tuple[list, list[str]]:
    """The part of the snapshot the restored window must hold, and what is
    wrong with where that window starts.

    The restored window ends at the backup, later than the snapshot, so once
    a window is full it starts later too: compare from the first snapshot
    line it holds, which may be at most SLACK lines in. A snapshot far from
    a full window must be served whole."""
    if not before:
        return [], []
    first = next((i for i, (m, _) in enumerate(before) if m in restored_ids), None)
    if first is None:
        return [], [f"none of the {len(before)} lines the source served before the backup is restored"]
    if first and (len(before) < WINDOW - SLACK or first > SLACK):
        return before[first:], [f"the restored history starts {first} line(s) after the source's: {before[:3]}"]
    return before[first:], []


def compare_history(before: list, after: list) -> tuple[list[str], dict]:
    """What the source served right before the backup against what the
    restore serves, both as (msgid, text), oldest first."""
    restored_ids = {m for m, _ in after}
    compared, failures = common_window(before, restored_ids)
    missing = [(m, t) for m, t in compared if m not in restored_ids]
    if missing:
        failures.append(f"{len(missing)} message(s) the source had before the backup are not restored: {missing[:3]}")
    expected = [m for m, _ in compared]
    wanted = set(expected)
    if [m for m, _ in after if m in wanted] != expected:
        failures.append("the restored history is not in the source's order")
    if any(t == "written after the backup" for _, t in after):
        failures.append("a message written after the backup appeared in the restore")
    # The backup is one consistent moment: of the messages written while it
    # ran, the restore holds the first k in order, with no gaps.
    concurrent = [int(t.split()[1]) for _, t in after if t.startswith("concurrent ")]
    if concurrent != list(range(len(concurrent))):
        failures.append(f"the messages written during the backup are restored with gaps: {concurrent}")
    return failures, {
        "concurrent_restored": len(concurrent),
        "chathistory_before_backup": len(before),
        "chathistory_restored": len(after),
        "chathistory_compared": len(compared),
    }


def compare_uploads(web_port: int, urls: dict[str, str]) -> list[str]:
    failures = []
    for name, url in urls.items():
        try:
            data = download(web_port, url)
        except OSError as exc:
            failures.append(f"upload {name} not served by the restored instance: {exc}")
            continue
        if hashlib.sha256(data).digest() != hashlib.sha256(FILES[name][1]).digest():
            failures.append(f"upload {name} differs after the restore")
    return failures


def compare(drill: Drill, before: list, urls: dict[str, str]) -> None:
    """Step 5: compare the restored instance with the source."""
    port = drill.restored_port
    drill.failures += [f"restored instance: {p}" for p in upgrade.check("127.0.0.1", port)]
    failures, served = compare_history(before, history(port, *ALICE, BULK))
    drill.failures += failures
    drill.failures += compare_uploads(port + 2, urls)
    failures, stored = compare_databases(*(root / "ferrixd.db" for root in (drill.source, drill.backup, drill.restored)))
    drill.failures += failures
    drill.report["concurrent_restored"] = served.pop("concurrent_restored")
    drill.report["compared"] = {**stored, **served, "uploads": len(urls), "accounts": len(upgrade.ACCOUNTS)}


def run(drill: Drill) -> None:
    servers = [start(drill.binary, write_config(drill.source, "source", drill.source_port), drill.source_port)]
    try:
        writer, urls = fill(drill)
        # What the source serves right before the backup is requested: the
        # backup must contain all of it (its recovery point is later).
        before = history(drill.source_port, *ALICE, BULK)
        back_up(drill, writer)
        verify_backup(drill)
        servers.append(restore(drill))
        compare(drill, before, urls)
    except IrcError as exc:
        drill.failures.append(str(exc))
    finally:
        drill.failures += [problem for server in reversed(servers) if (problem := stop(server))]


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--binary", required=True, type=_irc.executable)
    ap.add_argument("--workdir", default="restore-run")
    ap.add_argument("--port", type=int, default=16867)
    ap.add_argument("--messages", type=int, default=300)
    ap.add_argument("--out")
    args = ap.parse_args()
    drill = Drill(str(Path(args.binary).resolve()), Path(args.workdir).resolve(), args.port, args.messages)
    if drill.work.exists():
        shutil.rmtree(drill.work)
    drill.backup.mkdir(parents=True)
    drill.report = {"tool": "ci/restore/restore.py", "version": upgrade.version_of(drill.binary)}
    run(drill)
    drill.report["ok"] = not drill.failures
    drill.report["failures"] = drill.failures
    text = json.dumps(drill.report, indent=2)
    if args.out:
        Path(args.out).write_text(text)
    print(text)
    return 1 if drill.failures else 0


if __name__ == "__main__":
    sys.exit(main())
