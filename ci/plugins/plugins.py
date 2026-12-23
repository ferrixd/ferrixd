#!/usr/bin/env python3
"""Build every example plugin, install it the documented way and use it.

    plugins.py run --binary target/release/ferrixd [--workdir DIR] [--sdk-demos DIR]
    plugins.py lint

`lint` checks the formatting, runs clippy and the unit tests of every crate
in examples/plugins/ (the project template included).

`run`

1. builds them for wasm32-unknown-unknown and copies module and manifest into
   one plugin directory, as their README files say;
2. has `ferrixd plugin inspect` look at each: no problems, no notes;
3. starts the server with all of them and talks to it over IRC: every plugin
   has to do what it is for, and none may trap;
4. with `--sdk-demos`, loads each module of the plugin SDK's released demo
   plugins (one per language) and checks what those do.

Exit status 0 means everything worked.
"""

from __future__ import annotations

import argparse
import http.server
import importlib
import json
import shutil
import subprocess  # nosec B404  -- runs cargo and the binary the caller names
import sys
import threading
import tomllib
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path
from typing import ClassVar

REPO = Path(__file__).resolve().parents[2]
EXAMPLES = REPO / "examples/plugins"
WASM = "wasm32-unknown-unknown"
sys.path.insert(0, str(REPO / "ci/upgrade"))
upgrade = importlib.import_module("upgrade")
_irc = importlib.import_module("ircclient")
Client, IrcError, parse, wait_for_port = _irc.Client, _irc.IrcError, _irc.parse, _irc.wait_for_port

CONFIG = """\
[server]
name = "plugins.ferrixd.local"
network = "plugins"
tls_bind = "127.0.0.1:{tls}"
plain_bind = "127.0.0.1:{plain}"

[tls]
self_signed_dev = true

[control]
socket = "{socket}"

[plugins]
dir = "{plugins}"
"""

EXAMPLE_CONFIG = """
[plugins.grants]
greeter = ["send_notice"]
my-plugin = ["send_message"]
llm-assistant = ["bot", "http"]

[plugins.config.word-filter]
words = "casino, lottery"
reason = "No advertising, please"

[plugins.config.greeter]
channels = "#lobby"
message = "Welcome to {{channel}}, {{nick}}!"

[plugins.http]
llm-assistant = ["127.0.0.1:{api}"]

[plugins.bots.llm-assistant]
nick = "helper"
channels = ["#lobby"]

[plugins.config.llm-assistant]
model = "test"
api_key = "secret"
endpoint = "http://127.0.0.1:{api}/v1/chat/completions"
"""

DEMO_CONFIG = """
[plugins.grants]
{name} = ["send_notice", "send_message"]
"""


def crates() -> list[Path]:
    found = sorted(p.parent for p in EXAMPLES.glob("*/Cargo.toml"))
    if not found:
        raise SystemExit(f"no plugins in {EXAMPLES}")
    return found


def command(args: list[str], cwd: Path) -> str:
    """Run `args`; return the output, or raise with it."""
    done = subprocess.run(args, cwd=cwd, capture_output=True, text=True, check=False)  # nosec B603  # nosemgrep  -- argument list, no shell
    if done.returncode != 0:
        raise IrcError(f"{cwd.name}: {' '.join(args)} failed:\n{done.stdout}{done.stderr}")
    return done.stdout


def prepare(crate: Path) -> None:
    """Fetch what the crate needs that cargo cannot (the template's SDK)."""
    if (crate / "setup.sh").exists():
        command(["./setup.sh"], crate)


def lint(crate: Path) -> str:
    prepare(crate)
    command(["cargo", "fmt", "--check"], crate)
    command(["cargo", "clippy", "--all-targets", "--", "-D", "warnings"], crate)
    command(["cargo", "clippy", "--target", WASM, "--", "-D", "warnings"], crate)
    command(["cargo", "test"], crate)
    return f"{crate.name}: formatting, clippy and tests passed"


def build(crate: Path, dest: Path) -> str:
    """Build `crate` and install it into `dest`; return the plugin's name."""
    prepare(crate)
    command(["cargo", "build", "--release", "--target", WASM], crate)
    [manifest] = crate.glob("*.plugin.toml")
    name = manifest.name.removesuffix(".plugin.toml")
    says, package = tomllib.loads(manifest.read_text()), tomllib.loads((crate / "Cargo.toml").read_text())["package"]
    if any(says[key] != package[key] for key in ("name", "version")):
        raise IrcError(f"{crate.name}: name or version differ between the manifest and Cargo.toml")
    module = crate / "target" / WASM / "release" / f"{name.replace('-', '_')}.wasm"
    shutil.copy(module, dest / f"{name}.wasm")
    shutil.copy(manifest, dest)
    return name


class Api(http.server.BaseHTTPRequestHandler):
    """Stands in for the chat API the llm-assistant asks."""

    requests: ClassVar[list[tuple[str, dict]]] = []

    def do_POST(self) -> None:
        body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        self.requests.append((self.headers["Authorization"], body))
        answer = json.dumps({"choices": [{"message": {"content": "Forty-two."}}]}).encode()
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(answer)))
        self.end_headers()
        self.wfile.write(answer)

    def log_message(self, *args) -> None:
        pass


def said(client: Client, text: str, verb: str = "PRIVMSG") -> None:
    """Wait for a `verb` whose text is `text`."""
    client.wait(lambda t, s, c, p: c == verb and p[-1] == text, f"{verb} {text!r}")


def blocked(client: Client, reason: str) -> None:
    lines = client.wait(lambda t, s, c, p: c in ("FAIL", "NOTICE") and p[-1].endswith(reason), f"the block {reason!r}")
    if "MSG_BLOCKED" not in lines[-1]:
        raise IrcError(f"not a blocked message: {lines[-1]}")


def use_examples(port: int) -> None:
    alice, bob = (Client("127.0.0.1", port, nick) for nick in ("alice", "bob"))
    for client in (alice, bob):
        client.register(["message-tags", "standard-replies", "echo-message"])
        client.send("JOIN #lobby")
        said(client, f"Welcome to #lobby, {client.nick}!", "NOTICE")  # greeter
        client.wait_numeric("366")

    alice.send("PRIVMSG #lobby :come to my Casino!")  # word-filter
    blocked(alice, "No advertising, please")
    alice.send("PRIVMSG #lobby :occasionally")
    said(bob, "occasionally")
    if any("Casino" in line for line in bob.log):
        raise IrcError("bob got the blocked message")

    alice.send("PRIVMSG #lobby :!ping 1")  # template
    said(bob, "pong 1")

    alice.send("PRIVMSG #lobby :helper: what is the answer?")  # llm-assistant
    said(bob, "Forty-two.")
    auth, body = Api.requests[-1]
    if auth != "Bearer secret" or "alice asks: what is the answer?" not in body["messages"][-1]["content"]:
        raise IrcError(f"unexpected API request: {auth} {body}")

    alice.send("PART #lobby")  # greeter: only the first time
    alice.wait(lambda t, s, c, p: c == "PART", "PART")
    alice.send("JOIN #lobby")
    again = alice.wait_numeric("366")
    if any("Welcome to" in line for line in again):
        raise IrcError("greeted twice")
    for client in (alice, bob):
        client.quit()


def use_demo(port: int) -> None:
    """What examples/README.md of the plugin SDK says its demo does."""
    alice, bob = (Client("127.0.0.1", port, nick) for nick in ("alice", "bob"))
    for client in (alice, bob):
        client.register(["message-tags", "standard-replies", "echo-message"])
        client.send("JOIN #lobby")
        said(client, f"Welcome to #lobby, {client.nick}!", "NOTICE")
        client.wait_numeric("366")
    alice.send("PRIVMSG #lobby :well, darn")
    blocked(alice, "watch your language, alice")
    alice.send("PRIVMSG #lobby :!shout hello")
    said(bob, "HELLO")
    alice.send("PRIVMSG #lobby :!whoami")
    said(alice, "you are alice, account none", "NOTICE")
    alice.send("PRIVMSG #lobby :!members")
    bob.wait(lambda t, s, c, p: c == "PRIVMSG" and p[-1].startswith("2 members, first: "), "!members")
    alice.send("PRIVMSG #lobby :!dice")
    bob.wait(lambda t, s, c, p: c == "PRIVMSG" and p[-1].startswith("alice rolled "), "!dice")
    for client in (alice, bob):
        client.quit()


def inspect(binary: str, module: Path) -> dict:
    report = json.loads(command([binary, "plugin", "inspect", "--json", str(module)], module.parent))
    if report["notes"]:
        raise IrcError(f"{module.name}: {report['notes']}")
    return report


def serve(binary: str, workdir: Path, port: int, config: str, names: list[str], use) -> None:
    """Start a server on `workdir`/plugins, `use` it, and check its counters."""
    text = CONFIG.format(tls=port + 30, plain=port, socket=workdir / "ctl.sock", plugins=workdir / "plugins")
    path = workdir / "ferrixd.toml"
    path.write_text(text + config)
    log = workdir / "server.log"
    proc = upgrade.start(binary, path, workdir, log)
    try:
        wait_for_port("127.0.0.1", port)
        use(port)
        cmd = [binary, "ctl", "--socket", str(workdir / "ctl.sock"), "--json", "plugins"]
        stats = {p["name"]: p for p in json.loads(command(cmd, workdir))}
        if sorted(stats) != sorted(names):
            raise IrcError(f"loaded {sorted(stats)}, installed {sorted(names)}")
        trapped = [name for name, p in stats.items() if p["traps"]]
        if trapped:
            raise IrcError(f"plugins trapped: {trapped}")
    except Exception as exc:
        raise IrcError(f"{exc}\nserver log:\n{log.read_text()[-4000:]}") from exc
    finally:
        upgrade.stop(proc)


def run(args: argparse.Namespace) -> None:
    plugins = args.workdir / "examples/plugins"
    plugins.mkdir(parents=True)
    with ThreadPoolExecutor() as pool:
        names = list(pool.map(lambda c: build(c, plugins), crates()))
    for name in names:
        report = inspect(args.binary, plugins / f"{name}.wasm")
        manifest = report["manifest"]
        if sorted(manifest["capabilities"]) != report["needs"]:
            raise IrcError(f"{name}: requests {manifest['capabilities']}, needs {report['needs']}")
        print(f"plugins: {name} {manifest['version']} built, uses ABI {report['min_abi']}")

    api = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Api)
    threading.Thread(target=api.serve_forever, daemon=True).start()
    config = EXAMPLE_CONFIG.format(api=api.server_address[1])
    serve(args.binary, args.workdir / "examples", args.port, config, names, use_examples)
    print(f"plugins: {', '.join(names)} work")

    demos = sorted(args.sdk_demos.glob("*.wasm")) if args.sdk_demos else []
    if args.sdk_demos and not demos:
        raise IrcError(f"no modules in {args.sdk_demos}")

    def demo(item: tuple[int, Path]) -> str:
        index, module = item
        workdir = args.workdir / module.stem
        (workdir / "plugins").mkdir(parents=True)
        shutil.copy(module, workdir / "plugins")
        inspect(args.binary, workdir / "plugins" / module.name)
        config = DEMO_CONFIG.format(name=module.stem)
        serve(args.binary, workdir, args.port + 1 + index, config, [module.stem], use_demo)
        return module.stem

    with ThreadPoolExecutor(max_workers=4) as pool:
        for name in pool.map(demo, enumerate(demos)):
            print(f"plugins: the SDK's {name} works")


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    sub = parser.add_subparsers(dest="cmd", required=True)
    sub.add_parser("lint")
    r = sub.add_parser("run")
    r.add_argument("--binary", required=True, type=_irc.executable)
    r.add_argument("--workdir", default="plugins-run", type=_irc.new_dir, help="a new or empty directory")
    r.add_argument("--port", type=int, default=16867)
    r.add_argument("--sdk-demos", type=lambda p: Path(p).resolve(), help="directory with the SDK's demo_*.wasm")
    args = parser.parse_args()
    try:
        if args.cmd == "lint":
            with ThreadPoolExecutor() as pool:
                for line in pool.map(lint, crates()):
                    print(f"plugins: {line}")
        else:
            run(args)
    except IrcError as exc:
        print(f"plugins: FAILED: {exc}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
