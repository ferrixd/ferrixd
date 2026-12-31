"""Networks of real IRC servers for the interoperability checks.

A `Network` is a chain of servers, each a separate process, joined by links
that run through a small TCP proxy so that a test can cut and restore them.
A server is a ferrixd binary of any release (`Ferrixd`) or a solanum install
(`Solanum`), which can have Atheme services behind it (`Atheme`). What a server believes about the network is read the way a user
would read it, over IRC (`Network.view`), so the same comparison works for
all of them.
"""

from __future__ import annotations

import hashlib
import importlib
import secrets
import shutil
import signal
import socket
import ssl
import subprocess  # nosec B404  -- runs only the binaries the operator names
import sys
import threading
import time
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent.parent / "upgrade"))
_irc = importlib.import_module("ircclient")
Client, IrcError, parse, wait_for_port = _irc.Client, _irc.IrcError, _irc.parse, _irc.wait_for_port

PASSWORD = secrets.token_hex(16)  # of the links, new in every run
OPER = ("root", "operpw")
ACCOUNT = ("acc", "accpw")
HOST = "127.0.0.1"

_ports_lock = threading.Lock()
_ports: list[int] = []
_claim: list[socket.socket] = []


def free_port() -> int:
    """A port nobody listens on, handed out once. Outside the range outgoing
    connections use (32768 and up on Linux): with many chains running, one of
    those would now and then take the port before the server binds it. Another
    run on this machine would do the same, so each claims 1000 ports for
    itself, by listening on the first of them until it ends."""
    with _ports_lock:
        if not _claim:
            for first in range(12000, 32000, 1000):
                claim = socket.socket()
                try:
                    claim.bind((HOST, first))
                    claim.listen()
                except OSError:
                    claim.close()
                    continue
                _claim.append(claim)
                _ports.extend(range(first + 1, first + 1000))
                break
        while _ports:
            port = _ports.pop(0)
            with socket.socket() as s:
                try:
                    s.bind((HOST, port))
                except OSError:
                    continue
            return port
    raise IrcError("no free port between 12000 and 32000")


class Proxy:
    """Forwards one port to another until it is cut."""

    def __init__(self, target: int):
        self.target = target
        self.up = True
        self.pairs: list[socket.socket] = []
        self.lock = threading.Lock()
        self.port = free_port()
        self.listener = socket.create_server((HOST, self.port))
        threading.Thread(target=self._accept, daemon=True).start()

    def _accept(self) -> None:
        while True:
            try:
                conn, _ = self.listener.accept()
            except OSError:
                return
            with self.lock:
                if not self.up:
                    conn.close()
                    continue
                try:
                    out = socket.create_connection((HOST, self.target), timeout=5)
                except OSError:
                    conn.close()
                    continue
                out.settimeout(None)
                self.pairs += [conn, out]
            for a, b in ((conn, out), (out, conn)):
                threading.Thread(target=self._pump, args=(a, b), daemon=True).start()

    @staticmethod
    def _pump(src: socket.socket, dst: socket.socket) -> None:
        try:
            while data := src.recv(65536):
                dst.sendall(data)
        except OSError:
            pass
        for s in (src, dst):
            try:
                s.shutdown(socket.SHUT_RDWR)
            except OSError:
                pass

    def cut(self) -> None:
        with self.lock:
            self.up = False
            for s in self.pairs:
                try:
                    s.shutdown(socket.SHUT_RDWR)
                except OSError:
                    pass
            self.pairs = []

    def restore(self) -> None:
        with self.lock:
            self.up = True


class Server:
    """One server process. `links` holds (peer, port to dial or None)."""

    kind = ""

    def __init__(self, name: str, sid: str, workdir: Path):
        self.name, self.sid = name, sid
        self.dir = workdir / name
        self.dir.mkdir(parents=True)
        self.port, self.link_port = free_port(), free_port()
        self.links: list[tuple[Server, int | None]] = []
        # Name of the services server a ferrixd trusts, by peer.
        self.trusted: dict[str, str] = {}
        self.proc: subprocess.Popen | None = None
        self.cert, self.key = self.dir / "cert.pem", self.dir / "key.pem"
        openssl = shutil.which("openssl")
        if not openssl:
            raise RuntimeError("openssl is needed to make the servers' certificates")
        subprocess.run(  # nosec B603
            [openssl, "req", "-x509", "-newkey", "rsa:2048", "-nodes", "-days", "2", "-subj", f"/CN={name}"]
            + ["-addext", f"subjectAltName=DNS:{name}", "-keyout", str(self.key), "-out", str(self.cert)],
            check=True,
            capture_output=True,
        )
        der = ssl.PEM_cert_to_DER_cert(self.cert.read_text())
        self.fingerprint = hashlib.sha256(der).hexdigest()

    def configure(self) -> None:
        raise NotImplementedError

    def command(self) -> list[str]:
        raise NotImplementedError

    @property
    def log(self) -> Path:
        return self.dir / "server.log"

    def start(self) -> None:
        self.configure()
        with self.log.open("ab") as out:
            self.proc = subprocess.Popen(  # nosec B603
                self.command(), cwd=self.dir, stdout=out, stderr=subprocess.STDOUT
            )
        wait_for_port(HOST, self.port)
        if not self.alive():
            raise IrcError(f"{self.name} exited: {self.log.read_text(errors='replace')[-2000:]}")

    def stop(self) -> None:
        if self.proc:
            self.proc.send_signal(signal.SIGTERM)
            try:
                self.proc.wait(10)
            except subprocess.TimeoutExpired:
                self.proc.kill()
                self.proc.wait()
            self.proc = None

    def alive(self) -> bool:
        return self.proc is not None and self.proc.poll() is None


class Ferrixd(Server):
    kind = "ferrixd"

    def __init__(self, name: str, sid: str, workdir: Path, binary: str):
        super().__init__(name, sid, workdir)
        self.binary = binary
        out = subprocess.run([binary, "--version"], check=True, capture_output=True, text=True)  # nosec B603
        self.version = tuple(int(x) for x in out.stdout.split()[-1].split("-")[0].split("."))

    def label(self) -> str:
        return ".".join(map(str, self.version))

    def configure(self) -> None:
        lines = [
            "[server]",
            f'name = "{self.name}"',
            'network = "interop"',
            f'sid = "{self.sid}"',
            'casemapping = "rfc1459"',
            f'tls_bind = "{HOST}:{free_port()}"',
            f'plain_bind = "{HOST}:{self.port}"',
            f'link_bind = "{HOST}:{self.link_port}"',
            "[tls]",
            f'cert = "{self.cert}"',
            f'key = "{self.key}"',
            "[limits]",
            "max_clients_per_ip = 1000",
            "recv_burst = 10000",
            "recv_rate = 10000",
            "[[operators]]",
            f'name = "{OPER[0]}"',
            f'password = "{OPER[1]}"',
            "[[accounts]]",
            f'name = "{ACCOUNT[0]}"',
            f'password = "{ACCOUNT[1]}"',
        ]
        for peer, dial in self.links:
            lines += ["[[links]]", f'name = "{peer.name}"', f'fingerprint = "{peer.fingerprint}"']
            lines += [f'password = "{PASSWORD}"']
            if dial:
                lines.append(f'connect = "{HOST}:{dial}"')
            if peer.kind != "ferrixd":
                lines.append('protocol = "ts6"')
            if peer.name in self.trusted:
                lines.append(f'services = ["{self.trusted[peer.name]}"]')
        (self.dir / "ferrixd.toml").write_text("\n".join(lines) + "\n")

    def command(self) -> list[str]:
        return [self.binary, "-c", "ferrixd.toml", "--log", "info"]


class Solanum(Server):
    """solanum, installed under `prefix` (see ci/ts6/build-solanum.sh). It
    refuses to run as root."""

    kind = "solanum"
    version = (0,)

    def __init__(self, name: str, sid: str, workdir: Path, prefix: str):
        super().__init__(name, sid, workdir)
        self.binary = str(Path(prefix) / "bin" / "solanum")
        self.plain_link_port = free_port()
        self.services: Atheme | None = None

    def label(self) -> str:
        return "solanum"

    def configure(self) -> None:
        links = ""
        for peer, dial in self.links:
            flags = "ssl, topicburst" + (", autoconn" if dial else "")
            links += f"""
connect "{peer.name}" {{
    host = "{HOST}";
    send_password = "{PASSWORD}";
    accept_password = "{PASSWORD}";
    fingerprint = "{peer.fingerprint}";
    port = {dial or 1};
    class = "server";
    flags = {flags};
}};
"""
        if self.services:
            links += f"""
connect "{self.services.name}" {{
    host = "{HOST}"; send_password = "{PASSWORD}"; accept_password = "{PASSWORD}";
    port = 1; class = "server";
}};
service {{ name = "{self.services.name}"; }};
"""
        (self.dir / "ircd.conf").write_text(
            f"""
loadmodule "extensions/extb_account";
loadmodule "extensions/chm_noctcp";
serverinfo {{
    name = "{self.name}"; sid = "{self.sid}"; description = "solanum"; network_name = "interop";
    ssl_cert = "{self.cert}"; ssl_private_key = "{self.key}";
    ssld_count = 1; default_max_clients = 200; nicklen = 31;
}};
admin {{ name = "ci"; description = "ci"; email = "ci@invalid"; }};
log {{ fname_serverlog = "{self.dir}/serverlog"; fname_operlog = "{self.dir}/operlog"; }};
class "users" {{
    ping_time = 2 minutes; number_per_ident = 100; number_per_ip = 100; number_per_ip_global = 100;
    max_number = 200; sendq = 1 megabyte;
}};
class "server" {{
    ping_time = 2 minutes; connectfreq = 5 seconds; max_number = 10; max_autoconn = 10; sendq = 4 megabytes;
}};
listen {{ host = "{HOST}"; port = {self.port}, {self.plain_link_port}; sslport = {self.link_port}; }};
auth {{ user = "*@*"; class = "users"; flags = exceed_limit, flood_exempt; }};
privset "all" {{ privs = oper:general, oper:kill, oper:routing, oper:wallops, oper:operwall, oper:admin; }};
operator "{OPER[0]}" {{ user = "*@*"; password = "{OPER[1]}"; flags = ~encrypted; privset = "all"; }};
exempt {{ ip = "127.0.0.0/8"; }};
channel {{
    use_invex = yes; use_except = yes; burst_topicwho = yes; channel_target_change = no;
    autochanmodes = "+nt"; default_split_user_count = 0; default_split_server_count = 0;
}};
serverhide {{ flatten_links = no; }};
general {{
    disable_auth = yes; certfp_method = sha256; throttle_count = 1000; default_umodes = "+w";
    anti_nick_flood = no; away_interval = 0; burst_away = yes; ts_warn_delta = 30 seconds; ts_max_delta = 5 minutes;
}};
{links}"""
        )

    def command(self) -> list[str]:
        d = self.dir
        return [self.binary, "-foreground", "-configfile", f"{d}/ircd.conf", "-logfile", f"{d}/ircd.log"] + [
            "-pidfile",
            f"{d}/ircd.pid",
            "-banfile",
            f"{d}/ban.db",
        ]


class Atheme:
    """Atheme services, installed under `prefix` (see ci/ts6/build-atheme.sh)
    and linked to the solanum `uplink`. They refuse to run as root."""

    MODULES = (
        *("backend/opensex", "crypto/pbkdf2v2", "protocol/charybdis"),
        *("nickserv/main", "nickserv/register", "nickserv/identify", "nickserv/logout", "nickserv/info"),
    )

    def __init__(self, name: str, sid: str, workdir: Path, prefix: str, uplink: Solanum):
        self.name, self.sid, self.uplink = name, sid, uplink
        self.dir = workdir / name
        self.dir.mkdir(parents=True)
        self.prefix = Path(prefix)
        self.proc: subprocess.Popen | None = None
        uplink.services = self

    def start(self) -> None:
        modules = "".join(f'loadmodule "modules/{m}";\n' for m in self.MODULES)
        (self.dir / "atheme.conf").write_text(
            f"""{modules}
serverinfo {{
    name = "{self.name}"; desc = "services"; numeric = "{self.sid}"; recontime = 1; netname = "interop";
    hidehostsuffix = "users.invalid"; adminname = "ci"; adminemail = "ci@invalid"; registeremail = "ci@invalid";
    mta = "/bin/true"; loglevel = {{ error; info; admin; network; }}; maxlogins = 10; maxusers = 10; auth = none; commit_interval = 5;
}};
uplink "{self.uplink.name}" {{
    host = "{HOST}"; port = {self.uplink.plain_link_port};
    send_password = "{PASSWORD}"; receive_password = "{PASSWORD}";
}};
nickserv {{ nick = "NickServ"; user = "NickServ"; host = "{self.name}"; real = "accounts"; }};
"""
        )
        d = self.dir
        with (d / "atheme.log").open("ab") as out:
            self.proc = subprocess.Popen(  # nosec B603
                [str(self.prefix / "bin" / "atheme-services"), "-n", "-c", f"{d}/atheme.conf"]
                + ["-l", f"{d}/services.log", "-p", f"{d}/atheme.pid"],
                cwd=self.prefix,  # it loads its modules from there
                stdout=out,
                stderr=subprocess.STDOUT,
            )

    def stop(self) -> None:
        if self.proc:
            self.proc.kill()
            self.proc.wait()
            self.proc = None


class Network:
    """A chain of servers. `dialled_by[i]` is the index of the server that
    dials the link between servers i and i + 1."""

    def __init__(self, servers: list[Server], dialled_by: list[int]):
        self.servers = servers
        self.dialled_by = dialled_by
        self.proxies: list[Proxy] = []
        self.clients: list[Client] = []
        self.observers: list[Client] = []
        for i, dialler in enumerate(dialled_by):
            acceptor = 2 * i + 1 - dialler
            proxy = Proxy(servers[acceptor].link_port)
            proxy.up = False
            self.proxies.append(proxy)
            servers[dialler].links.append((servers[acceptor], proxy.port))
            servers[acceptor].links.append((servers[dialler], None))

    def start(self) -> None:
        for s in self.servers:
            s.start()
        # One per server, in every channel compared: `view` asks through it.
        self.observers = [self.client(i, f"obs{i}") for i in range(len(self.servers))]

    def stop(self) -> None:
        for c in self.clients:
            c.quit()
        for p in self.proxies:
            p.cut()
            p.listener.close()
        for s in self.servers:
            s.stop()

    def client(self, server: int, nick: str, **kw) -> Client:
        c = Client(HOST, self.servers[server].port, nick)
        c.register(**kw)
        self.clients.append(c)
        return c

    def leave(self, client: Client) -> None:
        client.quit()
        self.clients.remove(client)

    # -- links -------------------------------------------------------------
    def linked(self) -> set[str]:
        """Names of the servers the first server sees."""
        c = self.observers[0]
        c.send("LINKS")
        return {parse(line)[3][1] for line in c.wait_numeric("365") if parse(line)[2] == "364"}

    def cut(self, link: int) -> None:
        self.proxies[link].cut()

    def restore(self, links: list[int]) -> None:
        """Bring links back. The dial loops retry after up to 30 s;
        `CONNECT` (since 1.1.0) shortens that."""
        for link in links:
            self.proxies[link].restore()
            dialler = self.servers[self.dialled_by[link]]
            acceptor = self.servers[2 * link + 1 - self.dialled_by[link]]
            if dialler.kind == "ferrixd" and dialler.version < (1, 1, 0):
                continue
            c = self.client(self.dialled_by[link], f"con{link}{len(self.clients)}")
            c.send(f"OPER {OPER[0]} {OPER[1]}")
            c.wait_numeric("381")
            c.send(f"CONNECT {acceptor.name}")
            c.send("PING :sent")
            c.wait(lambda t, s, cmd, p: cmd == "PONG", "PONG")
            self.leave(c)

    # -- state -------------------------------------------------------------
    def view(self, server: int, channels: list[str], nicks: list[str]) -> dict:
        """What `server` tells its users about these channels and users."""
        c = self.observers[server]
        names = {s.sid: s.name for s in self.servers}
        out: dict = {}
        for name in channels:
            state: dict = {"members": set(), "modes": None, "topic": None}
            for query, end in (
                (f"NAMES {name}", "366"),
                (f"MODE {name}", "329"),
                (f"TOPIC {name}", ("333", "331")),
                (f"MODE {name} +b", "368"),
                (f"MODE {name} +e", "349"),
                (f"MODE {name} +I", "347"),
            ):
                c.send(query)
                ends = (end,) if isinstance(end, str) else end
                for line in c.wait_numeric(*ends, "403", "442", "482"):
                    _, _, cmd, p = parse(line)
                    if cmd == "353":
                        state["members"] |= {_by_status(m) for m in p[3].split()}
                    elif cmd == "324":
                        state["modes"] = _mode_set(p[2:])
                    elif cmd == "332":
                        state["topic"] = p[2]
                    elif cmd in ("367", "348", "346"):
                        state.setdefault(cmd, set()).add(p[2].replace("$a:", "~a:"))
            state["members"] = {m for m in state["members"] if not m.lstrip("@+").startswith("obs")}
            out[name] = state
        for nick in nicks:
            c.send(f"WHOIS {nick}")
            user: dict = {}
            for line in c.wait_numeric("318"):
                _, _, cmd, p = parse(line)
                if cmd == "311":
                    user["mask"] = (p[1], p[2], p[3], p[5])
                elif cmd == "312":
                    # Releases before 1.12 show the SID.
                    user["server"] = names.get(p[2], p[2])
                elif cmd == "330":
                    user["account"] = p[2]
                elif cmd == "313":
                    user["oper"] = True
                elif cmd == "301":
                    user["away"] = p[2]
            out[nick] = user
        return out

    def converge(self, channels: list[str], nicks: list[str], timeout: float = 20.0) -> dict:
        """Wait until every server gives the same view, and return it."""
        deadline = time.monotonic() + timeout
        while True:
            views = [self.view(i, channels, nicks) for i in range(len(self.servers))]
            if all(v == views[0] for v in views):
                return views[0]
            if time.monotonic() > deadline:
                raise IrcError("servers disagree:\n" + "\n".join(_differences(self.servers, views)))
            time.sleep(0.3)

    def until(self, what: str, condition, timeout: float = 20.0) -> None:
        deadline = time.monotonic() + timeout
        while not condition():
            if time.monotonic() > deadline:
                raise IrcError(f"timed out: {what}")
            time.sleep(0.3)


def _by_status(name: str) -> str:
    """A NAMES entry with its highest prefix only."""
    nick = name.lstrip("@+").split("!")[0]
    return (name[0] if name[0] in "@+" else "") + nick


def _mode_set(params: list[str]) -> frozenset[str]:
    """`+ntkl key 5` as {n, t, k, l=5}: ferrixd does not show the key."""
    args = dict(zip([c for c in params[0] if c in "kl"], params[1:]))
    return frozenset(f"l={args['l']}" if c == "l" else c for c in params[0].lstrip("+"))


def _differences(servers: list[Server], views: list[dict]) -> list[str]:
    out = []
    for key in views[0]:
        values = [v[key] for v in views]
        if any(v != values[0] for v in values):
            out += [f"  {key} on {s.name} ({s.label()}): {v}" for s, v in zip(servers, values)]
    return out
