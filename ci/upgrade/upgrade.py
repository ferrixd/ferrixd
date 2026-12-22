#!/usr/bin/env python3
"""Upgrade check: data written by an older ferrixd must survive a newer one.

    upgrade.py run --old OLD_BINARY --new NEW_BINARY [--workdir DIR] [--reference FILE.db]

1. Start OLD on an empty database and *seed* it over IRC: two self-registered
   accounts, a registered channel with a topic, channel messages from both
   accounts and a direct message.
2. Stop it gracefully (SIGTERM drains the write-behind queue).
3. Optionally save the database as the old release left it (`--reference`):
   a reference database for `crates/ferrixd/tests/upgrade.rs`.
4. Start NEW on the same database and *check* it over IRC: both accounts log
   in with SASL PLAIN, the channel's topic is back, every seeded message is
   replayed by CHATHISTORY in order, the direct message too, and SEARCH finds
   the old messages.
5. Run `NEW verify-backup` on a copy, when NEW has it (a full integrity
   pass over accounts, channels and messages).

`seed` and `check` can also be run on their own against a running server
(`--host`, `--port`). Exit status 0 means every check passed.
"""

from __future__ import annotations

import argparse
import importlib
import shutil
import signal
import sqlite3
import subprocess  # nosec B404  -- runs only the binaries the operator names
import sys
import time
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
_irc = importlib.import_module("ircclient")
Client, IrcError, parse, wait_for_port = _irc.Client, _irc.IrcError, _irc.parse, _irc.wait_for_port
executable = _irc.executable

ACCOUNTS = [("alice", "pw-alice-1"), ("bob", "pw-bob-2")]
CHANNEL = "#upgrade"
TOPIC = "seeded before the upgrade"
# (sender index, text), in send order.
MESSAGES = [(i % 2, f"seed message {i} from {ACCOUNTS[i % 2][0]}") for i in range(20)]
DIRECT = "direct seed message"

CONFIG = """\
[server]
name = "upgrade.ferrixd.local"
network = "upgrade"
tls_bind = "127.0.0.1:{tls}"
plain_bind = "127.0.0.1:{plain}"

[tls]
self_signed_dev = true

[persistence]
path = "{db}"
"""


def seed(host: str, port: int) -> None:
    clients = []
    for name, password in ACCOUNTS:
        c = Client(host, port, name)
        c.register(caps=["draft/account-registration"])
        c.send(f"REGISTER * {name}@example.org {password}")
        c.wait(lambda t, s, cmd, p: cmd == "REGISTER" and p[0] == "SUCCESS", f"REGISTER {name}")
        clients.append(c)
    alice, bob = clients
    for c in clients:
        c.send(f"JOIN {CHANNEL}")
        c.wait_numeric("366")
    alice.send(f"REGISTER {CHANNEL}")
    alice.wait(lambda t, s, cmd, p: cmd == "REGISTER" and p[0] == "SUCCESS", "REGISTER channel")
    alice.send(f"TOPIC {CHANNEL} :{TOPIC}")
    alice.wait(lambda t, s, cmd, p: cmd == "TOPIC", "TOPIC")
    for sender, text in MESSAGES:
        clients[sender].send(f"PRIVMSG {CHANNEL} :{text}")
        # Stay well below the flood limit, and keep the order unambiguous.
        time.sleep(0.12)
    alice.send(f"PRIVMSG bob :{DIRECT}")
    bob.wait(lambda t, s, cmd, p: cmd == "PRIVMSG" and p[-1] == DIRECT, "the direct message")
    # The last channel line has reached the other member: it was recorded.
    for c in clients:
        c.quit()
    print(f"seeded {len(ACCOUNTS)} accounts, {CHANNEL}, {len(MESSAGES)} channel messages, 1 DM")


HISTORY_CAPS = ["batch", "draft/chathistory", "server-time", "message-tags"]


def replay(client: Client, target: str) -> list[str]:
    """The PRIVMSG texts of `target`'s whole history, oldest first: pages of
    `CHATHISTORY LATEST`, then `BEFORE msgid=…`, until one comes back short."""
    texts: list[str] = []
    before = None
    while True:
        selector = f"BEFORE {target} msgid={before}" if before else f"LATEST {target} *"
        client.send(f"CHATHISTORY {selector} 100")
        page: list[tuple[str, str]] = []
        batch = None
        deadline = time.monotonic() + 15
        while True:
            tags, _, command, params = parse(client.recv_line(deadline))
            if command == "BATCH" and params[0].startswith("+") and params[1:2] == ["chathistory"]:
                batch = params[0][1:]
            elif command == "BATCH" and batch and params[0] == "-" + batch:
                break
            elif command == "PRIVMSG" and batch and tags.get("batch") == batch:
                page.append((tags.get("msgid", ""), params[-1]))
            elif command == "FAIL":
                raise IrcError(f"CHATHISTORY {target}: {params}")
        texts = [t for _, t in page] + texts
        if len(page) < 100 or not page[0][0]:
            return texts
        before = page[0][0]


# Direct-message history is filed by identity (account, else nick) since
# 1.4.0; DMs that 1.0–1.3 filed under nicks are deliberately not shown to
# an account afterwards (CHANGELOG 1.4.0), so a nick-taker never reads them.
DM_BY_IDENTITY = (1, 4, 0)


def parse_version(text: str) -> tuple[int, ...]:
    """`ferrixd 1.9.1` → (1, 9, 1)."""
    word = text.split()[-1] if text.split() else ""
    try:
        return tuple(int(x) for x in word.split("-")[0].split("."))
    except ValueError:
        return ()


def check(host: str, port: int, old_version: tuple[int, ...] = DM_BY_IDENTITY) -> list[str]:
    """Run every check; return the failures (empty = all passed).
    `old_version` is the release that wrote the data."""
    failures: list[str] = []
    clients = {}
    for name, password in ACCOUNTS:
        c = Client(host, port, name + "_")
        try:
            c.register(caps=HISTORY_CAPS, sasl=(name, password))
            clients[name] = c
        except IrcError as exc:
            failures.append(f"account {name} cannot log in: {exc}")
    if "alice" not in clients:
        return failures
    alice = clients["alice"]

    # The registered channel's topic is restored on the first join.
    alice.send(f"JOIN {CHANNEL}")
    lines = alice.wait_numeric("366")
    topics = [parse(line)[3][-1] for line in lines if parse(line)[2] == "332"]
    if topics != [TOPIC]:
        failures.append(f"{CHANNEL} topic after the upgrade: {topics!r}, expected {[TOPIC]!r}")

    got = replay(alice, CHANNEL)
    want = [text for _, text in MESSAGES]
    if [t for t in got if t.startswith("seed message")] != want:
        failures.append(f"{CHANNEL} history: {len(got)} lines, expected the {len(want)} seeded in order: {got!r}")

    if "bob" in clients:
        got = replay(clients["bob"], "alice")
        if old_version >= DM_BY_IDENTITY and DIRECT not in got:
            failures.append(f"the direct message is not in bob's history with alice: {got!r}")
        if old_version < DM_BY_IDENTITY and DIRECT in got:
            failures.append(
                "a direct message filed by nick before 1.4.0 is shown to an account; "
                "it must stay hidden (CHANGELOG 1.4.0)"
            )

    # SEARCH, where the new server offers it.
    alice.send("CAP LS 302")
    caps = " ".join(alice.wait(lambda t, s, c, p: c == "CAP" and p[1] == "LS" and p[-2:-1] != ["*"], "CAP LS"))
    if "soju.im/search" in caps:
        alice.send("CAP REQ soju.im/search")
        alice.wait(lambda t, s, c, p: c == "CAP" and p[1] in ("ACK", "NAK"), "CAP ACK")
        alice.send(f"SEARCH in={CHANNEL};text=seed;limit=100")
        found = 0
        batch = None
        deadline = time.monotonic() + 15
        while True:
            tags, _, command, params = parse(alice.recv_line(deadline))
            if command == "BATCH" and params[0].startswith("+"):
                batch = params[0][1:]
            elif command == "BATCH" and batch and params[0] == "-" + batch:
                break
            elif command == "PRIVMSG" and tags.get("batch") == batch:
                found += 1
            elif command == "FAIL":
                failures.append(f"SEARCH failed: {params}")
                break
        if found != len(MESSAGES):
            failures.append(f"SEARCH found {found} seeded messages, expected {len(MESSAGES)}")
    for c in clients.values():
        c.quit()
    return failures


def start(binary: str, config: Path, workdir: Path, log: Path) -> subprocess.Popen:
    cmd = [binary, "-c", str(config), "--log", "info"]
    return subprocess.Popen(cmd, cwd=workdir, stdout=log.open("ab"), stderr=subprocess.STDOUT)  # nosec B603  # nosemgrep  -- argument list, no shell; the binary is validated by executable()


def stop(proc: subprocess.Popen) -> None:
    proc.send_signal(signal.SIGTERM)
    try:
        proc.wait(timeout=30)
    except subprocess.TimeoutExpired:
        proc.kill()
        raise IrcError("the server did not stop within 30 s of SIGTERM")


def version_of(binary: str) -> str:
    out = subprocess.run([binary, "--version"], capture_output=True, text=True, check=False)  # nosec B603  # nosemgrep  -- argument list, no shell; the binary is validated by executable()
    return out.stdout.strip() or out.stderr.strip()


def save_reference(db: Path, out: Path) -> None:
    """Copy `db` as the old release left it into one self-contained file
    (`VACUUM INTO` folds the WAL in and changes no schema or row). A binary
    copy, not an SQL dump: DM keys hold NUL bytes, which `quote()` cuts."""
    out.unlink(missing_ok=True)
    con = sqlite3.connect(db)
    con.execute("VACUUM INTO ?", (str(out),))
    con.close()


def run(args: argparse.Namespace) -> int:
    args.old = str(Path(args.old).resolve())
    args.new = str(Path(args.new).resolve())
    workdir = Path(args.workdir).resolve()
    if workdir.exists():
        shutil.rmtree(workdir)
    workdir.mkdir(parents=True)
    db = workdir / "ferrixd.db"
    config = workdir / "ferrixd.toml"
    config.write_text(CONFIG.format(tls=args.port + 30, plain=args.port, db=db))
    log = workdir / "server.log"
    old, new = version_of(args.old), version_of(args.new)
    print(f"upgrade: {old} → {new}")

    proc = start(args.old, config, workdir, log)
    try:
        wait_for_port("127.0.0.1", args.port)
        seed("127.0.0.1", args.port)
    finally:
        stop(proc)
    if args.reference:
        save_reference(db, Path(args.reference))
        print(f"upgrade: reference database written to {args.reference}")

    started = time.monotonic()
    proc = start(args.new, config, workdir, log)
    try:
        wait_for_port("127.0.0.1", args.port)
        print(f"upgrade: {new} serving the old database after {time.monotonic() - started:.1f}s")
        failures = check("127.0.0.1", args.port, parse_version(old))
    finally:
        stop(proc)

    help_text = subprocess.run([args.new, "--help"], capture_output=True, text=True, check=False).stdout  # nosec B603  # nosemgrep  -- argument list, no shell; the binary is validated by executable()
    if "verify-backup" in help_text:
        copy = workdir / "copy.db"
        con = sqlite3.connect(db)
        con.execute("VACUUM INTO ?", (str(copy),))
        con.close()
        cmd = [args.new, "verify-backup", str(copy)]
        verify = subprocess.run(cmd, capture_output=True, text=True, check=False)  # nosec B603  # nosemgrep  -- argument list, no shell; the binary is validated by executable()
        if verify.returncode != 0:
            failures.append(f"verify-backup of the upgraded database failed:\n{verify.stdout}{verify.stderr}")
        else:
            print("upgrade: verify-backup passed on the upgraded database")

    if failures:
        print(f"upgrade {old} → {new}: FAILED")
        for f in failures:
            print("  - " + f)
        print(f"server log: {log}")
        return 1
    print(f"upgrade {old} → {new}: all checks passed")
    return 0


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    sub = parser.add_subparsers(dest="cmd", required=True)
    r = sub.add_parser("run")
    r.add_argument("--old", required=True, type=executable)
    r.add_argument("--new", required=True, type=executable)
    r.add_argument("--workdir", default="upgrade-run")
    r.add_argument("--port", type=int, default=16767)
    r.add_argument("--reference", help="also save the old release's database here")
    for name in ("seed", "check"):
        p = sub.add_parser(name)
        p.add_argument("--host", default="127.0.0.1")
        p.add_argument("--port", type=int, default=16767)
    args = parser.parse_args()
    try:
        if args.cmd == "run":
            return run(args)
        if args.cmd == "seed":
            seed(args.host, args.port)
            return 0
        failures = check(args.host, args.port)
        for f in failures:
            print("  - " + f)
        return 1 if failures else 0
    except IrcError as exc:
        print(f"upgrade: {exc}", file=sys.stderr)
        return 1


if __name__ == "__main__":
    sys.exit(main())
