#!/usr/bin/env python3
"""Interoperability check: servers that differ must form one network.

    interop.py versions --new BINARY --old BINARY… [--out REPORT.json]
    interop.py ts6 --new BINARY --solanum PREFIX --atheme PREFIX [--out REPORT.json]

`versions` links this build with each older release, `ts6` with solanum. For
each partner P it runs two chains of three servers, `new – P – new` and
`P – new – P`, so that both dial, accept and relay for others, and on each:

- links them with users and channels already present on every server, and
  compares what all of them say afterwards (users, accounts, operators,
  channel members, status, modes, key, topic, ban lists);
- changes everything live, from every server, comparing again;
- sends channel messages and direct messages between all servers;
- cuts a link, changes the same channel differently on both sides, restores
  the link and compares again;
- uses the features only some servers know, and checks who sees what.

`ts6` also runs `new – new – solanum` with Atheme services behind solanum, and
lets NickServ log users of all three servers in and out.

It prints a table and exits 0 only if every check passed. `--out` writes the
results as JSON; the documentation's compatibility tables come from it.
"""

from __future__ import annotations

import argparse
import importlib
import json
import os
import sys
import tempfile
import traceback
from collections.abc import Callable
from concurrent.futures import Future, ThreadPoolExecutor
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
net = importlib.import_module("net")
Client, IrcError, Network, parse = net.Client, net.IrcError, net.Network, net.parse
executable = importlib.import_module("ircclient").executable

SIDS = ["1AA", "2BB", "3CC"]
CHECKS = ["link", "burst", "live", "messages", "partition", "features"]

FEATURE_CAPS = [
    "message-tags",
    "batch",
    "server-time",
    "echo-message",
    "setname",
    "draft/message-redaction",
    "draft/channel-rename",
]
# The oldest release that carries a feature. It works for a user if every
# server on the path to them does; a TS6 server never does.
FEATURES = {
    "reaction (TAGMSG)": (1, 0, 0),
    "redaction (REDACT)": (1, 0, 0),
    "realname change (SETNAME)": (1, 0, 0),
    "channel rename (RENAME)": (1, 0, 0),
}


def expect(client: Client, what: str, predicate, timeout: float = 10.0) -> list[str]:
    return client.wait(predicate, what, timeout)


def says(command: str, *params: str):
    """A predicate: `command` whose parameters start with `params`."""
    return lambda t, s, c, p: c == command and p[: len(params)] == list(params)


def sync(client: Client) -> None:
    """Everything `client` sent before has been handled by its server."""
    client.send("PING :sync")
    client.wait(lambda t, s, c, p: c == "PONG" and p[-1] == "sync", "PONG")


def require(ok: object, found: object) -> None:
    """Fail the check, showing what was `found`. Unlike assert, also with -O."""
    if not ok:
        raise IrcError(str(found))


class Run:
    """The checks on one network, sharing its users."""

    def __init__(self, network: Network):
        self.n = network
        self.users: list[Client] = []
        self.channels = ["#shared", "#keyed"]
        self.nicks = ["user0", "user1", "user2"]
        self.realname = ""
        self.seen: dict[str, str] = {}

    def link(self) -> None:
        """Every server gets a user, a channel of its own and members in the
        channels they will share; then the links come up."""
        n = self.n
        for i in range(3):
            native = n.servers[i].kind == "ferrixd"
            caps = FEATURE_CAPS if native else []
            sasl = net.ACCOUNT if native else None
            self.users.append(n.client(i, f"user{i}", caps=caps, sasl=sasl))
        u = self.users
        u[0].send("OPER root operpw")
        u[0].wait_numeric("381")
        u[2].send("AWAY :before the link")
        u[2].wait_numeric("306")
        for i, user in enumerate(u):
            for line in (
                "JOIN #shared",
                f"JOIN #own{i}",
                f"MODE #own{i} +msb *!*@own{i}.example",
                f"MODE #own{i} +l 4{i}",
                f"TOPIC #own{i} :topic of {i}",
            ):
                user.send(line)
            sync(user)
            n.observers[i].send("JOIN #shared")
            n.observers[i].send(f"JOIN #own{i}")
            sync(n.observers[i])
            self.channels.append(f"#own{i}")
        u[0].send("JOIN #keyed")
        u[0].send("MODE #keyed +kIe sesame *!*@trusted.example *!*@exempt.example")
        account_ban = "~a:troll" if n.servers[0].kind == "ferrixd" else "$a:troll"
        u[0].send(f"MODE #keyed +bb {account_ban} *!*@bad.example")
        sync(u[0])
        n.restore([0, 1])
        n.until("three linked servers", lambda: len(n.linked()) == 3, 45)

    def sees(self, channel: str, nick: str) -> bool:
        """Whether user0's server has `nick` in `channel`."""
        self.users[0].send(f"NAMES {channel}")
        lines = [parse(x) for x in self.users[0].wait_numeric("366")]
        return any(nick in p[3].split() for _, _, c, p in lines if c == "353" and p[2] == channel)

    def key_is(self, channel: str, key: str) -> None:
        """`channel` has this key on every server. ferrixd shows a key to
        nobody, so someone has to try the door."""
        for i in range(3):
            c = self.n.client(i, f"guest{i}")
            for attempt, numeric in (("wrong", "475"), (key, "366")):
                c.send(f"JOIN {channel} {attempt}")
                got = parse(c.wait_numeric("366", "475", "471", "473", "474")[-1])[2]
                require(got == numeric, f"JOIN {channel} {attempt} on {self.n.servers[i].name}: {got}")
            self.n.leave(c)

    def burst(self) -> None:
        n = self.n
        for i, observer in enumerate(n.observers):
            for channel in self.channels:
                observer.send(f"JOIN {channel} sesame")
            sync(observer)
        # solanum shows +e and +I lists to operators only.
        for i in range(3):
            n.until(f"obs{i} in #keyed", lambda i=i: self.sees("#keyed", f"obs{i}"))
        self.users[0].send("MODE #keyed +ooo obs0 obs1 obs2")
        sync(self.users[0])
        view = n.converge(self.channels, self.nicks)
        self.realname = view["user0"]["mask"][3]
        require(view["user2"].get("away") == "before the link", view["user2"])
        require(view["user0"].get("oper"), view["user0"])
        for i in (i for i in range(3) if n.servers[i].kind == "ferrixd"):
            require(view[f"user{i}"].get("account") == net.ACCOUNT[0], view[f"user{i}"])
        for i in range(3):
            own = view[f"#own{i}"]
            require(own["topic"] == f"topic of {i}", own)
            require(own["modes"] == {"n", "t", "m", "s", f"l=4{i}"}, own)
            require(own["367"] == {f"*!*@own{i}.example"}, own)
            require(own["members"] == {f"@user{i}"}, own)
        keyed = view["#keyed"]
        require(keyed["modes"] == {"n", "t", "k"}, keyed)
        self.key_is("#keyed", "sesame")
        require(keyed["367"] == {"~a:troll!*@*", "*!*@bad.example"} or keyed["367"] == {
            "~a:troll",
            "*!*@bad.example",
        }, keyed)
        require(keyed["346"] == {"*!*@trusted.example"}, keyed)
        require(keyed["348"] == {"*!*@exempt.example"}, keyed)

    def live(self) -> None:
        n, u = self.n, self.users
        for user in u:
            for channel in ("#live", "#own0", "#own1", "#own2"):
                user.send(f"JOIN {channel}")
            user.send("JOIN #keyed sesame")
            sync(user)
            # Known everywhere before the next one joins: someone who joins
            # a channel their server has not heard of creates it, as an op.
            n.converge(["#live"], [])
        for o in n.observers:
            o.send("JOIN #live")
            sync(o)
        self.channels.append("#live")
        view = n.converge(self.channels, self.nicks)
        require(view["#live"]["members"] == {"@user0", "user1", "user2"}, view["#live"])
        require(view["#live"]["modes"] == {"n", "t"}, view["#live"])
        # Each server's user in turn holds the channel and changes it.
        for i in range(3):
            j, k = (i + 1) % 3, (i + 2) % 3
            for line in (
                f"MODE #live +ib-t *!*@live{i}.example",
                f"MODE #live +klm key{i} 2{i}",
                f"TOPIC #live :live topic {i}",
                f"MODE #live +v user{k}",
                f"MODE #live +o user{j}",
            ):
                u[i].send(line)
            # Once its own server has applied it all, agreement is on the
            # end of it, not on a step in between.
            sync(u[i])
            view = n.converge(["#live"], [])["#live"]
            require(view["topic"] == f"live topic {i}", view)
            require(view["modes"] == {"n", "i", "m", "k", f"l=2{i}"}, view)
            require(f"@user{j}" in view["members"], view)
            u[i].send(f"MODE #live -iklm+t key{i}")
            u[i].send(f"MODE #live -vo user{k} user{i}")
            sync(u[i])
            view = n.converge(["#live"], [])["#live"]
            require(view["modes"] == {"n", "t"}, view)
            require(view["367"] == {f"*!*@live{x}.example" for x in range(i + 1)}, view)
            require(view["members"] == {f"@user{j}", f"user{i}", f"user{k}"}, view)
        # user0 holds #live again. A kick, a part, a nick change and back.
        u[0].send("KICK #live user1 :bye")
        expect(u[1], "the kick", says("KICK", "#live", "user1", "bye"))
        u[2].send("PART #live :leaving")
        expect(u[0], "the part", lambda t, s, c, p: c == "PART" and s.startswith("user2!"))
        for i, user in enumerate(u):
            user.send(f"NICK moved{i}")
            user.send(f"AWAY :away {i}")
            sync(user)
        moved = [f"moved{i}" for i in range(3)]
        view = n.converge(self.channels, moved)
        require(view["#live"]["members"] == {"@moved0"}, view["#live"])
        require([view[m].get("away") for m in moved] == ["away 0", "away 1", "away 2"], view)
        for i, user in enumerate(u):
            user.send(f"NICK user{i}")
            user.send("AWAY")
            sync(user)
        u[0].send("MODE user0 -o")
        sync(u[0])
        view = n.converge(self.channels, self.nicks)
        require(not view["user0"].get("oper") and "away" not in view["user1"], view)
        # An invitation crosses, and lets its target in.
        u[0].send("MODE #live +i")
        u[0].send("INVITE user2 #live")
        expect(u[2], "the invitation", lambda t, s, c, p: c == "INVITE" and p[-1] == "#live")
        u[2].send("JOIN #live")
        n.until("user2 in #live", lambda: "user2" in n.converge(["#live"], [])["#live"]["members"])

    def messages(self) -> None:
        u = self.users
        for i, sender in enumerate(u):
            for command in ("PRIVMSG", "NOTICE"):
                sender.send(f"{command} #shared :{command} from {i}")
            for j, receiver in enumerate(u):
                if i == j:
                    continue
                sender.send(f"PRIVMSG user{j} :direct {i} to {j}")
                for command in ("PRIVMSG", "NOTICE"):
                    text = f"{command} from {i}"
                    got = expect(receiver, text, says(command, "#shared", text))
                    require(parse(got[-1])[1].startswith(f"user{i}!"), got[-1])
                text = f"direct {i} to {j}"
                got = expect(receiver, text, says("PRIVMSG", f"user{j}", text))
                require(parse(got[-1])[1].startswith(f"user{i}!"), got[-1])
        # To the channel's operators only: user0 is one of #own0.
        u[0].send("MODE #own0 -m+v user1")
        sync(u[0])
        self.n.converge(["#own0"], [])
        u[1].send("PRIVMSG @#own0 :ops only")
        u[1].send("PRIVMSG #own0 :everyone")
        expect(u[0], "a message to ops", says("PRIVMSG", "@#own0", "ops only"))
        got = expect(u[2], "a message to everyone", says("PRIVMSG", "#own0", "everyone"))
        require("ops only" not in "".join(got), got)

    def partition(self) -> None:
        """The same channel changes on both sides of a cut."""
        n, u = self.n, self.users
        channels = ["#shared", "#own0", "#own1", "#own2", "#keyed"]
        n.converge(channels, self.nicks)
        ops = {i for i in range(3) if f"@user{i}" in n.view(0, ["#shared"], [])["#shared"]["members"]}
        for i in range(3):
            if i not in ops:
                u[min(ops)].send(f"MODE #shared +o user{i}")
        n.until(
            "three operators",
            lambda: n.converge(["#shared"], [])["#shared"]["members"] == {"@user0", "@user1", "@user2"},
        )
        n.converge(channels, self.nicks)
        n.cut(0)
        for i, gone in ((0, "user2!"), (2, "user0!")):
            expect(u[i], "the split", lambda t, s, c, p, gone=gone: c == "QUIT" and s.startswith(gone), 30)
        n.until("a split", lambda: "user2" not in str(n.view(0, ["#shared"], [])))
        for i, key, limit in ((0, "alpha", 30), (2, "omega", 20)):
            for line in (
                f"MODE #shared +kl {key} {limit}",
                f"MODE #shared +b *!*@side{i}.example",
                f"TOPIC #shared :topic of side {i}",
                "NICK same",
            ):
                u[i].send(line)
            sync(u[i])
            # Topics are ordered by the second they were set in.
            net.time.sleep(1.1)
        u[0].send("NICK user0")
        u[2].send("NICK user2")
        sync(u[0])
        sync(u[2])
        n.restore([0])
        n.until("three linked servers", lambda: len(n.linked()) == 3, 45)
        view = n.converge(channels, self.nicks, 30)["#shared"]
        require(view["members"] == {"@user0", "@user1", "@user2"}, view)
        require(view["modes"] == {"n", "t", "k", "l=30"}, view)
        self.key_is("#shared", "omega")
        require(view["367"] == {"*!*@side0.example", "*!*@side2.example"}, view)
        require(view["topic"] == "topic of side 2", view)
        u[0].send("PRIVMSG #shared :together again")
        expect(u[2], "a message after the reconnect", says("PRIVMSG", "#shared", "together again"))

    def refused(self, i: int, line: str) -> bool:
        """Whether user `i`'s own server refuses this message to a channel."""
        self.users[i].send(line)
        self.users[i].send("PING :said")
        got = self.users[i].wait(lambda t, s, c, p: c == "PONG" and p[-1] == "said", "PONG", 10)
        return any(parse(x)[2] in ("404", "492") for x in got)

    def silence(self) -> None:
        """A mute (`~m:` here, a quiet on solanum) and `+C`, set on each
        server, hold for a user of the next one."""
        n, u = self.n, self.users
        for i, op in enumerate(u):
            j, channel = (i + 1) % 3, f"#quiet{i}"
            op.send(f"JOIN {channel}")
            sync(op)
            n.until(f"{channel} everywhere", lambda c=channel, i=i, j=j: f"@user{i}" in n.view(j, [c], [])[c]["members"])
            u[j].send(f"JOIN {channel}")
            sync(u[j])
            n.converge([channel], [])
            letter, prefix = ("b", "~m:") if n.servers[i].kind == "ferrixd" else ("q", "")
            speak, ctcp = f"PRIVMSG {channel} :may I", f"PRIVMSG {channel} :\x01VERSION\x01"
            require(not self.refused(j, speak) and not self.refused(j, ctcp), "refused without a mute")
            op.send(f"MODE {channel} +{letter} {prefix}user{j}!*@*")
            n.until(f"user{j} muted by user{i}", lambda j=j, x=speak: self.refused(j, x))
            op.send(f"MODE {channel} -{letter} {prefix}user{j}!*@*")
            n.until(f"user{j} speaking again", lambda j=j, x=speak: not self.refused(j, x))
            op.send(f"MODE {channel} +C")
            n.until(f"no CTCP from user{j}", lambda j=j, x=ctcp: self.refused(j, x))
            require(not self.refused(j, speak), "+C stopped an ordinary message")

    def features(self) -> None:
        """Uses what only some servers support; `seen` has who saw it."""
        if any(s.kind == "solanum" for s in self.n.servers):
            self.silence()
        n, u = self.n, self.users
        native = [i for i in range(3) if n.servers[i].kind == "ferrixd"]
        sender = max(native, key=lambda i: (n.servers[i].version, -i))
        others = [i for i in native if i != sender]
        seen = self.seen
        u[sender].send("PRIVMSG #shared :to be redacted")
        line = expect(u[sender], "the echo", says("PRIVMSG", "#shared", "to be redacted"))[-1]
        msgid = parse(line)[0]["msgid"]
        for i in range(3):
            if i != sender:
                expect(u[i], "the message", says("PRIVMSG", "#shared", "to be redacted"))
        probes = {
            "reaction (TAGMSG)": (
                f"@+draft/react=👍;+draft/reply={msgid} TAGMSG #shared",
                lambda t, s, c, p: c == "TAGMSG" and t.get("+draft/react") == "👍" and t.get("+draft/reply") == msgid,
            ),
            "redaction (REDACT)": (f"REDACT #shared {msgid} :oops", says("REDACT", "#shared", msgid)),
            "realname change (SETNAME)": ("SETNAME :A New Name", says("SETNAME", "A New Name")),
            "channel rename (RENAME)": ("RENAME #own0 #renamed :why", says("RENAME", "#own0", "#renamed")),
        }
        for name, probe in probes.items():
            line: str = probe[0]
            arrived: Callable[..., bool] = probe[1]
            if name.startswith("channel rename") and sender != 0:
                continue  # user0 founded it
            u[sender].send(line)
            u[sender].send(f"PRIVMSG #shared :after {name}")
            for i in range(3):
                if i == sender:
                    continue
                got = expect(u[i], f"the message after {name}", says("PRIVMSG", "#shared", f"after {name}"))
                works = any(arrived(*parse(x)) for x in got)
                path = n.servers[min(i, sender) : max(i, sender) + 1]
                wanted = all(s.kind == "ferrixd" and s.version >= FEATURES[name] for s in path)
                require(works == wanted, f"{name} at {n.servers[i].name}: {works}, expected {wanted}")
                seen[f"{name} {sender}→{i}"] = "works" if works else "not carried"
        # Where SETNAME was not carried the name would differ for good.
        u[sender].send(f"SETNAME :{self.realname}")
        sync(u[sender])
        # Multiline: one message where it is known, its lines elsewhere.
        if n.servers[sender].version >= (1, 9, 1):
            c = n.client(sender, "multi", caps=["batch", "message-tags", "draft/multiline"])
            c.send("JOIN #shared omega")
            c.wait_numeric("366")
            for line in (
                "BATCH +m draft/multiline #shared",
                "@batch=m PRIVMSG #shared :line one",
                "@batch=m PRIVMSG #shared :line two",
                "BATCH -m",
            ):
                c.send(line)
            for i in [*others, *(x for x in range(3) if x not in native)]:
                expect(u[i], "the first line", says("PRIVMSG", "#shared", "line one"))
                expect(u[i], "the second line", says("PRIVMSG", "#shared", "line two"))
                seen[f"multiline {sender}→{i}"] = "every line arrives"
            c.send("QUIT :done")
            for i in range(3):
                expect(u[i], "the quit", lambda t, s, cmd, p: cmd == "QUIT" and s.startswith("multi!"))
        # After all that the servers still agree, over links that held.
        n.converge(["#shared", "#keyed", "#own1", "#own2"], self.nicks)


def run_chain(servers: list, dialled_by: list[int]) -> dict:
    network = Network(servers, dialled_by)
    out: dict = {"chain": " – ".join(s.label() for s in servers), "checks": {}, "ok": True}
    run = Run(network)
    try:
        for name in CHECKS:
            try:
                if name == "link":
                    network.start()
                getattr(run, name)()
                dead = [s.name for s in servers if not s.alive()]
                require(not dead, f"servers exited: {dead}")
                out["checks"][name] = "passed"
                if run.seen:
                    out["features"] = run.seen
            except (IrcError, OSError) as exc:
                out["checks"][name] = f"failed: {exc}"
                out["ok"] = False
                where = traceback.extract_tb(exc.__traceback__)
                lines = ", ".join(f"{f.name}:{f.lineno}" for f in where)
                print(f"{out['chain']}: {name} failed at {lines}: {exc}", flush=True)
                break  # the later checks build on the earlier ones
    finally:
        network.stop()
    return out


def run_services(new: str, solanum: str, atheme: str, workdir: Path) -> dict:
    """Atheme behind solanum logs users in who are on ferrixd servers that
    name it in `services`, one and two links away. Their own accounts stay."""
    here = workdir / "services"
    first, second = (net.Ferrixd(f"s{i}.test", SIDS[i], here, new) for i in range(2))
    hub = net.Solanum("s2.test", SIDS[2], here, solanum)
    services = net.Atheme("services.test", "00S", here, atheme, hub)
    first.trusted[second.name] = second.trusted[hub.name] = services.name
    n = Network([first, second, hub], [0, 1])
    out: dict = {"chain": f"{first.label()} – {second.label()} – solanum – Atheme", "checks": {}, "ok": True}

    def account(i: int, nick: str) -> str | None:
        return n.view(i, [], [nick])[nick].get("account")

    def shows(nick: str, here: str | None, there: str | None) -> None:
        for i, wanted in enumerate((here, here, there)):
            n.until(f"{nick} as {wanted} on server {i}", lambda i=i, w=wanted: account(i, nick) == w)

    try:
        n.start()
        services.start()
        n.restore([0, 1])
        n.until("three linked servers and the services", lambda: len(n.linked()) == 4, 45)
        password = net.secrets.token_hex(8)
        # Atheme keeps its accounts under its prefix: new names in every run.
        names = [f"serv{i}{net.secrets.token_hex(3)}" for i in range(3)]
        for i in range(3):
            nick = names[i]
            c = n.client(i, nick)
            shown = f"{nick}@{services.name}" if i < 2 else nick
            for command, numeric in (
                (f"REGISTER {password} {nick}@example.org", "900"),
                ("LOGOUT", "901"),
                (f"IDENTIFY {nick} {password}", "900"),
            ):
                c.send(f"PRIVMSG NickServ :{command}")
                got = parse(c.wait_numeric(numeric)[-1])[3]
                require(numeric == "901" or got[2] == shown, got)
                logged_in = numeric == "900"
                shows(nick, f"{nick}@{services.name}" if logged_in else None, nick if logged_in else None)
        # An account of ferrixd is none of theirs, whatever its name: they do
        # not know it, and have solanum log the user out. Here they stay.
        own = n.client(0, "own", sasl=net.ACCOUNT)
        shows("own", net.ACCOUNT[0], None)
        own.send(f"PRIVMSG NickServ :IDENTIFY {names[0]} {password}")
        own.wait(lambda t, s, c, p: c == "NOTICE" and s.startswith("NickServ!"), "NickServ's answer")
        sync(own)
        require(account(0, "own") == net.ACCOUNT[0], account(0, "own"))
        # An exception for it lets in nobody of theirs. For solanum, `^` is the
        # upper case of `~`, so a mark in front could be somebody's name.
        thief = n.client(2, f"^{net.ACCOUNT[0]}")
        # (One of the two: Atheme may know the account from the last run, so
        # the password has to be the same.)
        password = net.ACCOUNT[1] * 2
        for command in (f"REGISTER {password} thief@example.org", f"IDENTIFY {password}"):
            thief.send(f"PRIVMSG NickServ :{command}")
        thief.wait_numeric("900")
        for line in ("JOIN #ours", f"MODE #ours +iI ~a:{net.ACCOUNT[0]}", f"PRIVMSG {thief.nick} :closed"):
            own.send(line)
        expect(thief, "the end of what was sent before", says("PRIVMSG"))
        thief.send("JOIN #ours")
        thief.wait_numeric("473")
        require(all(s.alive() for s in n.servers), "a server exited")
        out["checks"]["services"] = "passed"
    except (IrcError, OSError) as exc:
        out["checks"]["services"] = f"failed: {exc}"
        out["ok"] = False
        print(f"{out['chain']}: services failed: {exc}", flush=True)
    finally:
        services.stop()
        n.stop()
    return out


def chains(new: str, partner, workdir: Path, pool: ThreadPoolExecutor) -> list[Future]:
    """Both chains with `partner(name, sid, dir)` against this build."""
    results = []
    for index, layout in enumerate(("NPN", "PNP")):
        here = workdir / f"chain{index}"
        servers = [
            partner(f"s{i}.test", SIDS[i], here)
            if who == "P"
            else net.Ferrixd(f"s{i}.test", SIDS[i], here, new)
            for i, who in enumerate(layout)
        ]
        # The outer servers dial the middle one; on the second link the
        # middle one dials, so each kind does both.
        results.append(pool.submit(run_chain, servers, [0, 1]))
    return results


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    sub = ap.add_subparsers(dest="mode", required=True)
    for mode in ("versions", "ts6"):
        p = sub.add_parser(mode)
        p.add_argument("--new", required=True, type=executable, help="the ferrixd build under test")
        p.add_argument("--workdir", type=Path, help="keep configurations and logs here")
        p.add_argument("--out", type=Path, help="write the results as JSON")
        p.add_argument("--jobs", type=int, default=4, help="chains to run at the same time (default 4)")
        if mode == "versions":
            p.add_argument("--old", required=True, nargs="+", type=executable, help="older ferrixd binaries")
        else:
            p.add_argument("--solanum", required=True, help="prefix solanum is installed under")
            p.add_argument("--atheme", required=True, help="prefix Atheme is installed under")
    args = ap.parse_args()

    # The checks mostly wait, for the servers and their dial loops.
    with (
        tempfile.TemporaryDirectory(prefix="interop-") as scratch,
        ThreadPoolExecutor(args.jobs) as pool,
    ):
        workdir = (args.workdir or Path(scratch)).resolve()
        running = {}
        if args.mode == "versions":
            for i, old in enumerate(args.old):

                def partner(name, sid, here, old=old):
                    return net.Ferrixd(name, sid, here, old)

                running[i] = chains(args.new, partner, workdir / f"old{i}", pool)
        else:

            def solanum(name, sid, here):
                return net.Solanum(name, sid, here, args.solanum)

            running[0] = chains(args.new, solanum, workdir, pool)
            services = pool.submit(run_services, args.new, args.solanum, args.atheme, workdir)
        # The partner is the outer server of the second chain.
        results = {}
        for futures in running.values():
            runs = [f.result() for f in futures]
            results[runs[1]["chain"].split(" – ")[0]] = runs
        if args.mode == "ts6":
            results["Atheme"] = [services.result()]

    table = [f"| Partner | Chain | {' | '.join(CHECKS)} |", "|" + " --- |" * (len(CHECKS) + 2)]
    for partner_label, runs in results.items():
        for r in runs:
            if "services" in r["checks"]:
                continue  # below: another set of checks
            cells = [r["checks"].get(c, "not run").split(":")[0] for c in CHECKS]
            table.append(f"| {partner_label} | {r['chain']} | {' | '.join(cells)} |")
    if args.mode == "ts6":
        r = results["Atheme"][0]
        table += ["", f"Services, {r['chain']}: {r['checks']['services'].split(':')[0]}"]
    print("\n" + "\n".join(table))
    if summary := os.environ.get("GITHUB_STEP_SUMMARY"):
        with open(summary, "a", encoding="utf-8") as out:
            out.write("\n".join(["## Federation interoperability", "", *table, ""]))
    if args.out:
        args.out.write_text(json.dumps(results, ensure_ascii=False, indent=2) + "\n")
    return 0 if all(r["ok"] for runs in results.values() for r in runs) else 1


if __name__ == "__main__":
    sys.exit(main())
