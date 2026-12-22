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
from pathlib import Path

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE.parent / "upgrade"))
upgrade = importlib.import_module("upgrade")
_irc = importlib.import_module("ircclient")
Client, IrcError, parse, wait_for_port = _irc.Client, _irc.IrcError, _irc.parse, _irc.wait_for_port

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
    """(msgid, text) of every message CHATHISTORY returns, oldest first,
    paging back from the newest."""
    c = Client("127.0.0.1", port, account + "_h")
    c.register(caps=upgrade.HISTORY_CAPS, sasl=(account, password))
    c.send(f"JOIN {target}")
    c.wait_numeric("366")
    out: list[tuple[str, str]] = []
    before = "*"
    while True:
        c.send(f"CHATHISTORY BEFORE {target} {before} 100" if before != "*" else f"CHATHISTORY LATEST {target} * 100")
        page: list[tuple[str, str]] = []
        batch = None
        deadline = time.monotonic() + 15
        while True:
            tags, _, command, params = parse(c.recv_line(deadline))
            if command == "BATCH" and params[0].startswith("+") and params[1:2] == ["chathistory"]:
                batch = params[0][1:]
            elif command == "BATCH" and batch and params[0] == "-" + batch:
                break
            elif command == "PRIVMSG" and tags.get("batch") == batch:
                page.append((tags.get("msgid", ""), params[-1]))
            elif command == "FAIL":
                raise IrcError(f"CHATHISTORY: {params}")
        if not page:
            break
        out = page + out
        before = f"msgid={page[0][0]}"
        if len(page) < 100:
            break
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


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--binary", required=True, type=_irc.executable)
    ap.add_argument("--workdir", default="restore-run")
    ap.add_argument("--port", type=int, default=16867)
    ap.add_argument("--messages", type=int, default=300)
    ap.add_argument("--out")
    args = ap.parse_args()
    binary = str(Path(args.binary).resolve())
    work = Path(args.workdir).resolve()
    if work.exists():
        shutil.rmtree(work)
    source_root, backup_root, restore_root = work / "source", work / "backup", work / "restored"
    backup_root.mkdir(parents=True)
    failures: list[str] = []
    report: dict = {"tool": "ci/restore/restore.py", "version": upgrade.version_of(binary)}

    # 1. The source instance, filled.
    src_port, dst_port = args.port, args.port + 10
    source = start(binary, write_config(source_root, "source", src_port), src_port)
    restored = None
    try:
        upgrade.seed("127.0.0.1", src_port)
        alice_pw = dict(upgrade.ACCOUNTS)["alice"]
        urls = {
            name: upload(src_port + 2, "alice", alice_pw, name, kind, data)
            for name, (kind, data) in FILES.items()
        }
        writer = Client("127.0.0.1", src_port, "writer")
        writer.register(sasl=("bob", dict(upgrade.ACCOUNTS)["bob"]))
        writer.send(f"JOIN {upgrade.CHANNEL}")
        writer.wait_numeric("366")
        writer.send(f"JOIN {BULK}")
        writer.wait_numeric("366")
        writer.send(f"REGISTER {BULK}")
        writer.wait(lambda t, s, cmd, p: cmd == "REGISTER" and p[0] == "SUCCESS", f"REGISTER {BULK}")
        for name, url in urls.items():
            writer.send(f"PRIVMSG {upgrade.CHANNEL} :file {name}: {url}")
            time.sleep(0.12)
        for i in range(args.messages):
            writer.send(f"PRIVMSG {BULK} :bulk line {i}")
            time.sleep(0.11)  # below the flood limit

        # What the source serves right before the backup is requested: the
        # backup must contain all of it (its recovery point is later).
        before_backup = history(src_port, "alice", alice_pw, BULK)

        # 2. Backup while the source keeps receiving messages: a writer
        # sends throughout, from before the backup starts until it ends.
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
        backup_db = backup_root / "ferrixd.db"
        cmd = [binary, "-c", str(source_root / "ferrixd.toml"), "ctl", "backup", str(backup_db)]
        result = subprocess.run(cmd, capture_output=True, text=True, check=False)  # nosec B603  # nosemgrep  -- argument list, no shell; the binary is validated by executable()
        if result.returncode != 0:
            failures.append(f"ctl backup failed: {result.stdout}{result.stderr}")
            raise IrcError("backup failed")
        uploads_src, uploads_dst = source_root / "uploads", backup_root / "uploads"
        uploads_dst.mkdir()
        index = sqlite3.connect(uploads_src / "index.db")
        target = sqlite3.connect(uploads_dst / "index.db")
        index.backup(target)
        target.close()
        index.close()
        copied = 0
        for f in uploads_src.iterdir():
            if f.is_file() and not f.name.startswith("index.db"):
                shutil.copy2(f, uploads_dst / f.name)
                copied += 1
        ended = time.monotonic()
        report["backup_secs"] = round(ended - started, 3)
        stop_writing.set()
        background.join()
        report["writes_during_backup"] = sum(started <= t <= ended for t in sent_at)
        report["writes_concurrent"] = len(sent_at)
        writer.send(f"PRIVMSG {BULK} :written after the backup")
        writer.quit()
        report["backup_bytes"] = {
            "database": backup_db.stat().st_size,
            "uploads": sum(f.stat().st_size for f in uploads_dst.iterdir()),
            "upload_files": copied,
        }

        # 3. Verify the backup in isolation.
        started = time.monotonic()
        cmd = [binary, "verify-backup", "--json", str(backup_db)]
        verify = subprocess.run(cmd, capture_output=True, text=True, check=False)  # nosec B603  # nosemgrep  -- argument list, no shell; the binary is validated by executable()
        report["verify_backup_secs"] = round(time.monotonic() - started, 3)
        if verify.returncode != 0:
            failures.append(f"verify-backup failed: {verify.stdout}{verify.stderr}")
        else:
            report["verify_backup"] = json.loads(verify.stdout)

        # 4. Restore into a fresh directory; start an isolated instance.
        started = time.monotonic()
        restore_root.mkdir()
        shutil.copy2(backup_db, restore_root / "ferrixd.db")
        shutil.copytree(uploads_dst, restore_root / "uploads")
        config = write_config(restore_root, "restored", dst_port)
        restored = start(binary, config, dst_port)
        report["restore_to_serving_secs"] = round(time.monotonic() - started, 3)

        # 5. Compare.
        problems = upgrade.check("127.0.0.1", dst_port)
        failures.extend(f"restored instance: {p}" for p in problems)
        after = history(dst_port, "alice", alice_pw, BULK)
        restored_ids = {m for m, _ in after}
        # The restored window ends at the backup, later than the snapshot,
        # so once a window is full it starts later too: compare from the
        # first snapshot line it holds, which may be at most SLACK lines in.
        # A snapshot far from a full window must be served whole.
        first = next((i for i, (m, _) in enumerate(before_backup) if m in restored_ids), None)
        if first is None and before_backup:
            failures.append(f"none of the {len(before_backup)} lines the source served before the backup is restored")
            first = len(before_backup)
        elif first and (len(before_backup) < WINDOW - SLACK or first > SLACK):
            failures.append(f"the restored history starts {first} line(s) after the source's: {before_backup[:3]}")
        compared = before_backup[first or 0:]
        missing = [(m, t) for m, t in compared if m not in restored_ids]
        if missing:
            failures.append(f"{len(missing)} message(s) the source had before the backup are not restored: {missing[:3]}")
        order = [m for m, _ in after if m in {x for x, _ in compared}]
        if order != [m for m, _ in compared]:
            failures.append("the restored history is not in the source's order")
        if any(t == "written after the backup" for _, t in after):
            failures.append("a message written after the backup appeared in the restore")
        # The backup is one consistent moment: of the messages written while
        # it ran, the restore holds the first k in order, with no gaps.
        concurrent = [int(t.split()[1]) for _, t in after if t.startswith("concurrent ")]
        if concurrent != list(range(len(concurrent))):
            failures.append(f"the messages written during the backup are restored with gaps: {concurrent}")
        report["concurrent_restored"] = len(concurrent)
        for name, url in urls.items():
            try:
                data = download(dst_port + 2, url)
            except OSError as exc:
                failures.append(f"upload {name} not served by the restored instance: {exc}")
                continue
            if hashlib.sha256(data).digest() != hashlib.sha256(FILES[name][1]).digest():
                failures.append(f"upload {name} differs after the restore")
        db_failures, db_report = compare_databases(source_root / "ferrixd.db", backup_db, restore_root / "ferrixd.db")
        failures.extend(db_failures)
        report["compared"] = {
            **db_report,
            "chathistory_before_backup": len(before_backup),
            "chathistory_restored": len(after),
            "chathistory_compared": len(compared),
            "uploads": len(urls),
            "accounts": len(upgrade.ACCOUNTS),
        }
    except IrcError as exc:
        failures.append(str(exc))
    finally:
        for proc in (restored, source):
            if proc and (problem := stop(proc)):
                failures.append(problem)

    report["ok"] = not failures
    report["failures"] = failures
    text = json.dumps(report, indent=2)
    if args.out:
        Path(args.out).write_text(text)
    print(text)
    return 0 if not failures else 1


if __name__ == "__main__":
    sys.exit(main())
