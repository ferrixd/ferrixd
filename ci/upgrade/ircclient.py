"""A minimal, dependency-free IRC client for the upgrade and restore checks.

Only what the scripts in this directory need: capability negotiation, SASL
PLAIN, sending lines and waiting for a reply that matches a predicate. Every
wait has a deadline, so a server that hangs fails the check instead of the
job.
"""

from __future__ import annotations

import argparse
import base64
import os
import socket
import time
from pathlib import Path


class IrcError(RuntimeError):
    pass


def executable(path: str) -> str:
    """argparse type for a binary to run: an existing executable regular
    file, returned as its resolved absolute path."""
    resolved = Path(path).resolve()
    if not resolved.is_file() or not os.access(resolved, os.X_OK):
        raise argparse.ArgumentTypeError(f"not an executable file: {path}")
    return str(resolved)


def new_dir(path: str) -> Path:
    """argparse type for a directory to fill: a new or empty one, so that a
    mistyped path never costs anyone their files."""
    resolved = Path(path).resolve()
    if resolved.exists() and (not resolved.is_dir() or any(resolved.iterdir())):
        raise argparse.ArgumentTypeError(f"not a new or empty directory (remove it first, or name another): {path}")
    return resolved


def parse(line: str) -> tuple[dict[str, str], str, str, list[str]]:
    """Split a line into (tags, source, command, params)."""
    tags: dict[str, str] = {}
    if line.startswith("@"):
        raw, line = line[1:].split(" ", 1)
        for item in raw.split(";"):
            key, _, value = item.partition("=")
            tags[key] = value
    source = ""
    if line.startswith(":"):
        source, line = line[1:].split(" ", 1)
    if " :" in line:
        head, trailing = line.split(" :", 1)
        params = head.split() + [trailing]
    else:
        params = line.split()
    command = params.pop(0) if params else ""
    return tags, source, command, params


class Client:
    def __init__(self, host: str, port: int, nick: str, timeout: float = 15.0):
        self.nick = nick
        self.timeout = timeout
        self.sock = socket.create_connection((host, port), timeout=timeout)
        self.buf = b""
        self.log: list[str] = []

    # -- I/O -------------------------------------------------------------
    def send(self, line: str) -> None:
        self.sock.sendall(line.encode() + b"\r\n")

    def recv_line(self, deadline: float) -> str:
        while b"\r\n" not in self.buf:
            left = deadline - time.monotonic()
            if left <= 0:
                raise IrcError(f"{self.nick}: timed out; last lines: {self.log[-8:]}")
            self.sock.settimeout(left)
            try:
                chunk = self.sock.recv(65536)
            except TimeoutError as exc:
                raise IrcError(f"{self.nick}: timed out; last lines: {self.log[-8:]}") from exc
            if not chunk:
                raise IrcError(f"{self.nick}: connection closed; last lines: {self.log[-8:]}")
            self.buf += chunk
        raw, self.buf = self.buf.split(b"\r\n", 1)
        line = raw.decode("utf-8", "replace")
        self.log.append(line)
        if line.startswith("PING "):
            self.send("PONG " + line[5:])
        return line

    def wait(self, predicate, what: str, timeout: float | None = None) -> list[str]:
        """Read until `predicate(tags, source, command, params)` holds; return
        every line read, the matching one last."""
        deadline = time.monotonic() + (timeout or self.timeout)
        seen = []
        while True:
            try:
                line = self.recv_line(deadline)
            except IrcError as exc:
                raise IrcError(f"waiting for {what}: {exc}") from exc
            seen.append(line)
            tags, source, command, params = parse(line)
            if command in ("FAIL",) and not predicate(tags, source, command, params):
                raise IrcError(f"waiting for {what}: {line}")
            if predicate(tags, source, command, params):
                return seen

    def wait_numeric(self, *numerics: str, timeout: float | None = None) -> list[str]:
        return self.wait(lambda t, s, c, p: c in numerics, "/".join(numerics), timeout)

    # -- history ---------------------------------------------------------
    def read_batch(self, what: str, kind: str | None = None) -> list[tuple[str, str]]:
        """Read one batch reply (of type `kind`, if given) to its end; return
        the (msgid, text) of every PRIVMSG in it."""
        page: list[tuple[str, str]] = []
        batch = None
        deadline = time.monotonic() + self.timeout
        while True:
            tags, _, command, params = parse(self.recv_line(deadline))
            if command == "FAIL":
                raise IrcError(f"{what}: {params}")
            if command == "BATCH":
                if params[0].startswith("+") and kind in (None, *params[1:2]):
                    batch = params[0][1:]
                elif batch and params[0] == "-" + batch:
                    return page
            elif command == "PRIVMSG" and batch and tags.get("batch") == batch:
                page.append((tags.get("msgid", ""), params[-1]))

    def history(self, target: str) -> list[tuple[str, str]]:
        """The (msgid, text) of `target`'s whole history, oldest first: pages
        of `CHATHISTORY LATEST`, then `BEFORE msgid=…`, until one comes back
        short."""
        out: list[tuple[str, str]] = []
        selector = f"LATEST {target} *"
        while True:
            self.send(f"CHATHISTORY {selector} 100")
            page = self.read_batch(f"CHATHISTORY {target}", "chathistory")
            out = page + out
            if len(page) < 100 or not page[0][0]:
                return out
            selector = f"BEFORE {target} msgid={page[0][0]}"

    # -- registration ----------------------------------------------------
    def register(
        self,
        caps: list[str] | None = None,
        sasl: tuple[str, str] | None = None,
    ) -> list[str]:
        """Negotiate `caps` (and SASL PLAIN with `sasl`), register, and
        return the lines up to the end of the MOTD."""
        caps = list(caps or [])
        if sasl:
            caps.append("sasl")
        if caps:
            self.send("CAP LS 302")
        self.send(f"NICK {self.nick}")
        self.send(f"USER {self.nick} 0 * :ferrixd upgrade check")
        if caps:
            self.wait(lambda t, s, c, p: c == "CAP" and len(p) > 1 and p[1] == "LS" and p[-2:-1] != ["*"], "CAP LS")
            self.send("CAP REQ :" + " ".join(caps))
            acked = self.wait(lambda t, s, c, p: c == "CAP" and p[1] in ("ACK", "NAK"), "CAP ACK")
            if parse(acked[-1])[2] == "CAP" and parse(acked[-1])[3][1] == "NAK":
                raise IrcError(f"{self.nick}: capabilities refused: {acked[-1]}")
            if sasl:
                account, password = sasl
                self.send("AUTHENTICATE PLAIN")
                self.wait(lambda t, s, c, p: c == "AUTHENTICATE", "AUTHENTICATE +")
                payload = base64.b64encode(f"\0{account}\0{password}".encode()).decode()
                self.send(f"AUTHENTICATE {payload}")
                result = self.wait_numeric("903", "904", "905", "906")
                if parse(result[-1])[2] != "903":
                    raise IrcError(f"{self.nick}: SASL failed: {result[-1]}")
            self.send("CAP END")
        return self.wait_numeric("376", "422", timeout=30)

    def quit(self) -> None:
        try:
            self.send("QUIT :done")
            self.sock.close()
        except OSError:
            pass


def wait_for_port(host: str, port: int, timeout: float = 30.0) -> None:
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        try:
            socket.create_connection((host, port), timeout=1).close()
            return
        except OSError:
            time.sleep(0.2)
    raise IrcError(f"nothing listens on {host}:{port} after {timeout}s")
