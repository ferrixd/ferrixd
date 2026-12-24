#!/usr/bin/env python3
"""Smoke test of a ferrixd binary, on whatever platform this runs.

    smoke.py path/to/ferrixd [--expect-version X.Y.Z]

Starts the binary on loopback ports with a scratch database and checks that
it: reports its version; accepts IRC logins over TLS (with an account) and in
plaintext;
delivers messages; answers `ferrixd ctl`; shuts down cleanly (exit status 0);
and still has the messages after a restart. Standard library only.
"""

import argparse
import base64
import os
import secrets
import shutil
import signal
import socket
import ssl
import subprocess  # nosec B404  -- runs only the binary the operator names
import sys
import tempfile
import time
from pathlib import Path

WINDOWS = os.name == "nt"
# Emulated CPUs are slow: generous, and only waited for on failure.
TIMEOUT = 60
TOKEN = secrets.token_urlsafe(16)
PASSWORD = secrets.token_urlsafe(16)


def free_port():
    with socket.socket() as s:
        s.bind(("127.0.0.1", 0))
        return s.getsockname()[1]


class Client:
    """A minimal IRC client."""

    def __init__(self, port, nick, tls, account=False):
        self.nick = nick
        self.buffer = b""
        sock = socket.create_connection(("127.0.0.1", port), timeout=TIMEOUT)
        if tls:
            context = ssl.create_default_context()
            context.minimum_version = ssl.TLSVersion.TLSv1_2
            context.check_hostname = False
            context.verify_mode = ssl.CERT_NONE  # a self-signed test certificate
            sock = context.wrap_socket(sock, server_hostname="localhost")
        self.sock = sock
        self.send("CAP REQ :batch server-time message-tags draft/chathistory" + (" sasl" if account else ""))
        if account:
            self.send("AUTHENTICATE PLAIN")
            self.wait("AUTHENTICATE +")
            self.send("AUTHENTICATE " + base64.b64encode(f"\0{nick}\0{PASSWORD}".encode()).decode())
            self.wait(" 903 ")
        self.send(f"NICK {nick}")
        self.send(f"USER {nick} 0 * :smoke")
        self.send("CAP END")
        self.wait(" 001 ")

    def send(self, line):
        self.sock.sendall(line.encode() + b"\r\n")

    def wait(self, needle):
        """Read until a line contains `needle`; return all lines read."""
        lines = []
        deadline = time.monotonic() + TIMEOUT
        while time.monotonic() < deadline:
            while b"\n" in self.buffer:
                raw, self.buffer = self.buffer.split(b"\n", 1)
                line = raw.decode("utf-8", "replace").rstrip("\r")
                if line.startswith("PING"):
                    self.send("PONG" + line[4:])
                lines.append(line)
                if needle in line:
                    return lines
            data = self.sock.recv(4096)
            if not data:
                break
            self.buffer += data
        raise AssertionError(f"{self.nick}: no {needle!r} in {lines}")

    def close(self):
        self.sock.close()


class Server:
    def __init__(self, binary, scratch):
        self.binary, self.scratch = binary, scratch
        self.tls, self.plain, self.control = free_port(), free_port(), free_port()
        self.config = scratch / "ferrixd.toml"
        database = (scratch / "ferrixd.db").as_posix()
        cmd = [binary, "hash-password"]
        password_hash = subprocess.run(cmd, input=PASSWORD + "\n", capture_output=True, text=True, timeout=TIMEOUT, check=True).stdout.strip()  # nosec B603  # nosemgrep  -- argument list, no shell; runs the binary under test
        self.config.write_text(
            f"""
[server]
name = "smoke.test"
network = "Smoke"
tls_bind = "127.0.0.1:{self.tls}"
plain_bind = "127.0.0.1:{self.plain}"
[tls]
self_signed_dev = true
[control]
bind = "127.0.0.1:{self.control}"
token_env = "FERRIXD_CTL_TOKEN"
[persistence]
path = "{database}"
[[accounts]]
name = "alice"
password_hash = "{password_hash}"
""",
            encoding="utf-8",
        )
        self.env = {**os.environ, "FERRIXD_CTL_TOKEN": TOKEN}
        self.process = None

    def run(self, *args):
        """Run a subcommand to its end; its output."""
        cmd = [self.binary, *args]
        result = subprocess.run(cmd, env=self.env, capture_output=True, text=True, encoding="utf-8", errors="replace", timeout=TIMEOUT, check=False)  # nosec B603  # nosemgrep  -- argument list, no shell; runs the binary under test
        if result.returncode != 0:
            raise AssertionError(f"ferrixd {' '.join(args)}: exit {result.returncode}\n{result.stdout}{result.stderr}")
        return result.stdout

    def ctl(self, *args):
        return self.run("-c", str(self.config), "ctl", "--addr", f"127.0.0.1:{self.control}", "--json", *args)

    def start(self):
        cmd = [self.binary, "-c", str(self.config)]
        with (self.scratch / "server.log").open("ab") as log:
            self.process = subprocess.Popen(cmd, env=self.env, stdout=log, stderr=log)  # nosec B603  # nosemgrep  -- argument list, no shell; runs the binary under test
        deadline = time.monotonic() + TIMEOUT
        while True:
            if self.process.poll() is not None:
                raise AssertionError(f"the server ended at the start with {self.process.returncode}")
            try:
                socket.create_connection(("127.0.0.1", self.tls), timeout=1).close()
                return
            except OSError:
                if time.monotonic() > deadline:
                    raise AssertionError("the server does not listen") from None
                time.sleep(0.1)

    def stop(self, by_signal):
        """Stop the server; it must end by itself with status 0."""
        if by_signal:
            self.process.send_signal(signal.SIGTERM)
        else:
            self.ctl("drain")
        status = self.process.wait(timeout=TIMEOUT)
        if status != 0:
            raise AssertionError(f"the server ended with status {status}")

    def fate(self):
        """How the server is doing, for the report of a failure."""
        if not self.process:
            return "was not started"
        try:
            status = self.process.wait(timeout=5)
        except subprocess.TimeoutExpired:
            return "is still running"
        return f"was killed by signal {-status}" if status < 0 else f"ended with status {status}"

    def kill(self):
        if self.process and self.process.poll() is None:
            self.process.kill()
            self.process.wait()


def step(text):
    print(f"ok  {text}", flush=True)


def smoke(server, expected):
    version = server.run("--version").strip()
    if expected and expected not in version.split():
        raise AssertionError(f"--version says {version!r}, expected {expected}")
    step(version)
    server.run("-c", str(server.config), "check")
    step("configuration check")

    server.start()
    step("start")
    alice, bob = Client(server.tls, "alice", tls=True, account=True), Client(server.plain, "bob", tls=False)
    step("IRC login: TLS with SASL, and plaintext")
    for client in (alice, bob):
        client.send("JOIN #smoke")
        client.wait(" 366 ")
    # Only a registered channel, with its history, outlives its last member.
    alice.send("REGISTER #smoke")
    alice.send("PRIVMSG #smoke :over the channel \u00e4\u20ac")
    bob.wait("PRIVMSG #smoke :over the channel \u00e4\u20ac")
    bob.send("PRIVMSG alice :in private")
    alice.wait("PRIVMSG alice :in private")
    step("channel and private messages")
    if '"clients"' not in server.ctl("status"):
        raise AssertionError("ctl status has no client count")
    step("ferrixd ctl")
    alice.close()
    bob.close()
    server.stop(by_signal=not WINDOWS)
    step("clean shutdown" + ("" if WINDOWS else " on SIGTERM"))

    server.start()
    alice = Client(server.tls, "alice", tls=True, account=True)
    alice.send("JOIN #smoke")
    alice.wait(" 366 ")
    alice.send("CHATHISTORY LATEST #smoke * 10")
    # The history arrives as a batch; its end has a `BATCH -`.
    history = alice.wait("BATCH -")
    if not any("over the channel \u00e4\u20ac" in line for line in history):
        raise AssertionError(f"the message did not survive the restart: {history}")
    step("SQLite persistence across a restart")
    alice.close()
    server.stop(by_signal=False)
    step("clean shutdown by ferrixd ctl drain")


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("binary")
    parser.add_argument("--expect-version")
    args = parser.parse_args()
    if WINDOWS:
        sys.stdout.reconfigure(encoding="utf-8")
    scratch = Path(tempfile.mkdtemp(prefix="ferrixd-smoke-"))
    server = None
    try:
        server = Server(str(Path(args.binary).resolve()), scratch)
        smoke(server, args.expect_version)
    except Exception as err:  # noqa: BLE001 - every failure ends the same way
        print(f"FAILED: {type(err).__name__}: {err}", flush=True)
        if server:
            print(f"the server {server.fate()}", flush=True)
        log = scratch / "server.log"
        if log.exists():
            print("--- server log ---\n" + log.read_text("utf-8", "replace")[-8000:], flush=True)
        return 1
    finally:
        if server:
            server.kill()
        shutil.rmtree(scratch, ignore_errors=True)
    print("smoke test passed")
    return 0


if __name__ == "__main__":
    sys.exit(main())
