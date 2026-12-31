//! Federation consistency: three and four servers, joined by real mutual-TLS
//! links through a proxy that can be cut, must hold the same network state
//! after every partition and reconnect.
//!
//! Each test drives real clients against the `serve` loop and then compares
//! **everything a server knows about the network** (users, channels, members
//! and their status, modes, lists, topics, timestamps) between all servers,
//! rather than single replies.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

#[path = "../src/test_secret.rs"]
mod test_secret;

use std::collections::{BTreeMap, BTreeSet};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use test_secret::pw;

use base64::Engine;
use ferrix_protocol::Limits;
use ferrixd::account::AccountStore;
use ferrixd::bans::BanKind;
use ferrixd::casemap::CaseMapping;
use ferrixd::config::{LinkConfig, LinkProtocol, TlsConfig};
use ferrixd::connection::ConnContext;
use ferrixd::state::{Server, ServerInfo};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, DuplexStream, ReadHalf, WriteHalf};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinHandle;

/// How long the network may take to converge after its links are up.
const CONVERGE: Duration = Duration::from_secs(20);

// ---------------------------------------------------------------------------
// The network under test
// ---------------------------------------------------------------------------

struct Node {
    server: Arc<Server>,
    ctx: ConnContext,
    dir: tempfile::TempDir,
    cert: PathBuf,
    key: PathBuf,
    fingerprint: String,
    addr: SocketAddr,
}

impl Node {
    fn tls(&self) -> TlsConfig {
        TlsConfig {
            cert: Some(self.cert.clone()),
            key: Some(self.key.clone()),
            self_signed_dev: false,
            dev_hostnames: Vec::new(),
            reload_interval_secs: 0,
            acme: None,
            hsts_max_age_secs: None,
            post_quantum: Default::default(),
        }
    }

    /// Append `extra` to the configuration file, and `REHASH`.
    fn add_config(&self, extra: &str) {
        let path = self.dir.path().join("ferrixd.toml");
        let text = std::fs::read_to_string(&path).unwrap();
        std::fs::write(&path, text + extra).unwrap();
        self.server.rehash().expect("REHASH");
    }

    /// `services = ["services.test"]` in this node's link block for `peer`.
    fn trust_services_behind(&self, peer: &Node) {
        let path = self.dir.path().join("ferrixd.toml");
        let text = std::fs::read_to_string(&path).unwrap();
        let block = format!("[[links]]\nname = \"{}\"\n", peer.server.info.name);
        assert!(text.contains(&block));
        let trusting = format!("{block}services = [\"services.test\"]\n");
        std::fs::write(&path, text.replace(&block, &trusting)).unwrap();
        self.server.rehash().expect("REHASH");
    }
}

/// A link between two nodes, running through a proxy: cutting it closes both
/// TCP connections without either server being told, as a dead route does.
struct Cable {
    a: usize,
    b: usize,
    tasks: Vec<JoinHandle<()>>,
}

struct Net {
    nodes: Vec<Node>,
    cables: Vec<Cable>,
    port: u16,
}

impl Net {
    /// `n` unlinked servers `s0.test` (SID `10A`), `s1.test` (`20B`), …
    async fn new(n: usize) -> Self {
        let mut nodes = Vec::new();
        let mut listeners = Vec::new();
        for i in 0..n {
            let name = format!("s{i}.test");
            let dir = tempfile::Builder::new()
                .prefix("ferrixd-fed-")
                .tempdir()
                .unwrap();
            let generated =
                ferrixd::tls::generate_self_signed_pem(&["localhost".to_owned()]).unwrap();
            let (cert, key) = (dir.path().join("cert.pem"), dir.path().join("key.pem"));
            std::fs::write(&cert, &generated.cert_pem).unwrap();
            std::fs::write(&key, &generated.key_pem).unwrap();
            let server = Server::new(ServerInfo {
                name,
                sid: format!("{}0{}", i + 1, char::from(b'A' + u8::try_from(i).unwrap())),
                network: "FedNet".to_owned(),
                description: format!("node {i}"),
                icon: None,
                version: "ferrixd-test".to_owned(),
                created: "2026-12-22 00:00:00 UTC".to_owned(),
                casemapping: CaseMapping::Ascii,
                chantypes: "#&".to_owned(),
                motd: Vec::new(),
                history_len: 200,
                history_max_targets: 1000,
                max_channels: 50,
                cloak_key: None,
                sts: None,
            });
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            nodes.push(Node {
                ctx: ConnContext {
                    server: server.clone(),
                    limits: Limits::default(),
                    max_line: 8704,
                    registration_timeout: Duration::from_secs(5),
                    max_clients_per_ip: 100,
                    sendq_lines: 4096,
                    recv_burst: 1000,
                    recv_rate: 1000,
                    recv_queue: 256,
                    ping_interval: Duration::from_secs(120),
                },
                server,
                dir,
                cert,
                key,
                fingerprint: generated.fingerprint,
                addr: listener.local_addr().unwrap(),
            });
            listeners.push(listener);
        }
        // Everyone may link with everyone; which links exist is the test's
        // choice.
        for (i, listener) in listeners.into_iter().enumerate() {
            let node = &nodes[i];
            let mut text = format!(
                "[server]\nname = \"{}\"\nnetwork = \"FedNet\"\ntls_bind = \"127.0.0.1:0\"\n\
                 [tls]\ncert = {:?}\nkey = {:?}\n",
                node.server.info.name,
                node.cert.display().to_string(),
                node.key.display().to_string(),
            );
            for (j, peer) in nodes.iter().enumerate() {
                if i != j {
                    text.push_str(&format!(
                        "[[links]]\nname = \"{}\"\nfingerprint = \"{}\"\npassword = \"s3cret\"\n",
                        peer.server.info.name, peer.fingerprint
                    ));
                }
            }
            let path = node.dir.path().join("ferrixd.toml");
            std::fs::write(&path, text).unwrap();
            node.server.set_config_path(path);
            node.server.rehash().expect("REHASH");
            // Not in the file, so only after the `REHASH`.
            let hash = AccountStore::hash_password(pw("operpw"), "root").unwrap();
            node.server.opers.upsert_password("root", hash);
            let tls = ferrixd::tls::SharedServerTls::new(
                ferrixd::tls::build_server_config(&node.tls()).unwrap(),
            );
            tokio::spawn(ferrixd::link::run_link_listener(
                listener,
                tls,
                node.server.clone(),
            ));
        }
        Self {
            nodes,
            cables: Vec::new(),
            port: 20_000,
        }
    }

    /// Link `a` (dialling) with `b`, and wait until both have the link.
    async fn link(&mut self, a: usize, b: usize) {
        let proxy = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let proxy_addr = proxy.local_addr().unwrap();
        let target = self.nodes[b].addr;
        let carry = tokio::spawn(async move {
            if let Ok((mut near, _)) = proxy.accept().await
                && let Ok(mut far) = TcpStream::connect(target).await
            {
                let _ = tokio::io::copy_bidirectional(&mut near, &mut far).await;
            }
        });
        let peer = LinkConfig {
            name: self.nodes[b].server.info.name.clone(),
            connect: Some((proxy_addr).into()),
            fingerprint: self.nodes[b].fingerprint.clone(),
            password: "s3cret".to_owned(),
            protocol: LinkProtocol::Ferrix,
            ..Default::default()
        };
        let client = ferrixd::tls::build_link_client_config(&self.nodes[a].tls()).unwrap();
        let server = self.nodes[a].server.clone();
        let dial = tokio::spawn(async move {
            let _ = ferrixd::link::connect_now(peer, server, client).await;
        });
        self.cables.push(Cable {
            a,
            b,
            tasks: vec![carry, dial],
        });
        let (x, y) = (&self.nodes[a].server, &self.nodes[b].server);
        wait_for("the link to come up", || {
            x.direct_link(&y.info.name).is_some() && y.direct_link(&x.info.name).is_some()
        })
        .await;
    }

    /// Cut the link between `a` and `b` and wait until both noticed.
    async fn cut(&mut self, a: usize, b: usize) {
        let at = self
            .cables
            .iter()
            .position(|c| (c.a, c.b) == (a, b) || (c.a, c.b) == (b, a))
            .expect("no such link");
        // Only the carrier dies; the dialling server finds out by itself.
        self.cables.remove(at).tasks[0].abort();
        let (x, y) = (&self.nodes[a].server, &self.nodes[b].server);
        wait_for("both ends to drop the link", || {
            x.direct_link(&y.info.name).is_none() && y.direct_link(&x.info.name).is_none()
        })
        .await;
    }

    /// A registered client on server `node`.
    async fn client(&mut self, node: usize, nick: &str) -> Conn {
        self.port += 1;
        let mut conn = Conn::spawn(self.nodes[node].ctx.clone(), self.port);
        conn.send(&format!("NICK {nick}")).await;
        conn.send(&format!("USER {nick} 0 * :Real {nick}")).await;
        conn.expect(" 001 ").await;
        conn
    }

    /// A client on server `node` logged in as `account` (its nick, too).
    async fn sasl_client(&mut self, node: usize, account: &str, password: &str) -> Conn {
        self.port += 1;
        let mut conn = Conn::spawn(self.nodes[node].ctx.clone(), self.port);
        conn.send("CAP REQ :sasl").await;
        conn.expect("ACK").await;
        conn.send(&format!("NICK {account}")).await;
        conn.send(&format!("USER {account} 0 * :Real {account}"))
            .await;
        conn.send("AUTHENTICATE PLAIN").await;
        conn.expect("AUTHENTICATE +").await;
        let payload =
            base64::engine::general_purpose::STANDARD.encode(format!("\0{account}\0{password}"));
        conn.send(&format!("AUTHENTICATE {payload}")).await;
        conn.expect(" 903 ").await;
        conn.send("CAP END").await;
        conn.expect(" 001 ").await;
        conn
    }

    /// Wait until every server in `group` holds the same state, and return it.
    async fn converged_in(&self, group: &[usize]) -> View {
        let deadline = tokio::time::Instant::now() + CONVERGE;
        loop {
            let views: Vec<View> = group.iter().map(|&i| view(&self.nodes[i].server)).collect();
            if views.windows(2).all(|w| w[0] == w[1]) {
                // Equal once may be a coincidence mid-burst: equal and
                // unchanged a little later is not.
                tokio::time::sleep(Duration::from_millis(100)).await;
                if group
                    .iter()
                    .all(|&i| view(&self.nodes[i].server) == views[0])
                {
                    return views[0].clone();
                }
            }
            if tokio::time::Instant::now() > deadline {
                let mut text = String::new();
                for (slot, &i) in group.iter().enumerate().skip(1) {
                    text.push_str(&diff(group[0], &views[0], i, &views[slot]));
                }
                panic!("the network did not converge:\n{text}");
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    }

    async fn converged(&self) -> View {
        let all: Vec<usize> = (0..self.nodes.len()).collect();
        self.converged_in(&all).await
    }
}

async fn wait_for(what: &str, mut cond: impl FnMut() -> bool) {
    for _ in 0..1000 {
        if cond() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("timed out waiting for {what}");
}

/// One network's state as one server sees it: `kind name` → description.
type View = BTreeMap<String, String>;

/// Everything `server` knows that all servers have to agree on.
fn view(server: &Arc<Server>) -> View {
    let mut out = View::new();
    let mut nick_of: BTreeMap<String, String> = BTreeMap::new();
    let mut user = |uid: String, nick: &str, rest: String| {
        nick_of.insert(uid.clone(), nick.to_owned());
        out.insert(format!("user {nick}"), format!("{uid} {rest}"));
    };
    for entry in server.clients_snapshot() {
        let d = entry.data.lock();
        if d.registered {
            user(
                server.local_uid(entry.id),
                &d.nick,
                format!(
                    "{}@{} account={:?} away={:?} oper={} invisible={} bot={} :{}",
                    d.user, d.host, d.account, d.away, d.oper, d.invisible, d.bot, d.realname
                ),
            );
        }
    }
    for u in server.remote_users_snapshot() {
        user(
            u.uid.clone(),
            &u.nick,
            format!(
                "{}@{} account={:?} away={:?} oper={} invisible={} bot={} :{}",
                u.user, u.host, u.account, u.away, u.oper, u.invisible, u.bot, u.realname
            ),
        );
    }
    for account in server.accounts.managed_records() {
        out.insert(
            format!("account {}", account.display),
            format!(
                "id={:?} created={} updated={} verified={} email={:?} profile={:?}",
                account.id,
                account.created_ms,
                account.updated_ms,
                account.verified,
                account.email,
                account.profile
            ),
        );
    }
    for channel in server.channels_snapshot() {
        let d = channel.data.lock();
        if d.name.starts_with('&') {
            continue;
        }
        let mut members = BTreeSet::new();
        for (id, m) in &d.members {
            let uid = server.local_uid(*id);
            members.insert(format!(
                "{uid}:{}{}",
                u8::from(m.prefix.op),
                u8::from(m.prefix.voice)
            ));
        }
        for (uid, m) in &d.remote_members {
            members.insert(format!(
                "{uid}:{}{}",
                u8::from(m.prefix.op),
                u8::from(m.prefix.voice)
            ));
        }
        let list = |bans: &[ferrixd::state::Ban]| -> Vec<String> {
            let mut masks: Vec<String> = bans.iter().map(|b| b.mask.clone()).collect();
            masks.sort();
            masks
        };
        out.insert(format!("{} members", d.name), format!("{members:?}"));
        out.insert(
            format!("{} modes", d.name),
            format!("{:?}", d.modes.render(true)),
        );
        out.insert(
            format!("{} lists", d.name),
            format!(
                "b={:?} e={:?} I={:?}",
                list(&d.bans),
                list(&d.exceptions),
                list(&d.invex)
            ),
        );
        out.insert(
            format!("{} topic", d.name),
            format!(
                "{:?}",
                d.topic
                    .as_ref()
                    .map(|t| (t.text.clone(), t.set_by.clone(), t.set_at))
            ),
        );
        out.insert(format!("{} created", d.name), d.created_at.to_string());
    }
    out
}

fn diff(i: usize, a: &View, j: usize, b: &View) -> String {
    let keys: BTreeSet<&String> = a.keys().chain(b.keys()).collect();
    keys.into_iter()
        .filter(|k| a.get(*k) != b.get(*k))
        .map(|k| {
            format!(
                "  {k}\n    s{i}: {}\n    s{j}: {}\n",
                a.get(k).map_or("-", String::as_str),
                b.get(k).map_or("-", String::as_str)
            )
        })
        .collect()
}

// ---------------------------------------------------------------------------
// Clients
// ---------------------------------------------------------------------------

struct Conn {
    writer: WriteHalf<DuplexStream>,
    reader: BufReader<ReadHalf<DuplexStream>>,
}

impl Conn {
    fn spawn(ctx: ConnContext, port: u16) -> Self {
        let (client, server) = tokio::io::duplex(1024 * 1024);
        let peer = format!("127.0.0.1:{port}").parse().unwrap();
        tokio::spawn(ferrixd::connection::serve(
            server, peer, ctx, None, false, None,
        ));
        let (rd, writer) = tokio::io::split(client);
        Self {
            writer,
            reader: BufReader::new(rd),
        }
    }

    async fn send(&mut self, line: &str) {
        self.writer
            .write_all(format!("{line}\r\n").as_bytes())
            .await
            .unwrap();
    }

    async fn expect(&mut self, needle: &str) -> String {
        let mut acc = String::new();
        loop {
            let mut line = String::new();
            let n = tokio::time::timeout(Duration::from_secs(10), self.reader.read_line(&mut line))
                .await
                .unwrap_or_else(|_| panic!("timed out waiting for {needle:?}; got:\n{acc}"))
                .expect("read error");
            assert!(n != 0, "EOF before {needle:?}; got:\n{acc}");
            acc.push_str(&line);
            if line.contains(needle) {
                return acc;
            }
        }
    }

    /// Send `line` and wait until the server has processed it; returns what
    /// arrived in between.
    async fn run(&mut self, line: &str) -> String {
        self.send(line).await;
        self.send("PING :sync-barrier").await;
        self.expect("sync-barrier").await
    }

    /// Send `line`, unless the server has closed the connection.
    async fn send_if_open(&mut self, line: &str) {
        let _ = self
            .writer
            .write_all(format!("{line}\r\n").as_bytes())
            .await;
    }

    /// Wait until the server has processed what was sent, or has closed the
    /// connection over a nick collision (and for no other reason).
    async fn settle_or_collide(&mut self) {
        self.send_if_open("PING :sync-barrier").await;
        let mut last = String::new();
        loop {
            let mut line = String::new();
            let n = tokio::time::timeout(Duration::from_secs(10), self.reader.read_line(&mut line))
                .await
                .expect("neither an answer nor the end")
                .expect("read error");
            if n == 0 {
                assert!(last.contains("Nick collision"), "closed after {last:?}");
                return;
            }
            if line.contains("sync-barrier") {
                return;
            }
            last = line;
        }
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

/// Users, memberships, status, topics, modes and lists reach a server two
/// hops away, in the burst and live, and a partition removes exactly the
/// users behind it.
#[tokio::test]
async fn three_servers_agree_through_a_partition_and_a_reconnect() {
    let mut net = Net::new(3).await;
    let mut alice = net.client(0, "alice").await;
    alice.run("JOIN #hall").await;
    alice.run("TOPIC #hall :before linking").await;
    alice.run("MODE #hall +iklb key 25 *!*@bad.example").await;

    // The burst carries it over two hops.
    net.link(0, 1).await;
    net.link(1, 2).await;
    let state = net.converged().await;
    assert!(state["#hall topic"].contains("before linking"), "{state:?}");
    assert!(state["#hall lists"].contains("bad.example"), "{state:?}");

    // Live changes from the far end.
    alice.run("MODE #hall -ik key").await;
    let mut carol = net.client(2, "carol").await;
    net.converged().await;
    carol.run("JOIN #hall").await;
    carol.run("AWAY :lunch").await;
    net.converged().await;
    alice.run("MODE #hall +ov carol carol").await;
    net.converged().await;
    carol.run("TOPIC #hall :from the far end").await;
    carol.send(&format!("OPER root {}", pw("operpw"))).await;
    carol.expect(" 381 ").await;
    let mut bob = net.client(1, "bob").await;
    bob.run("JOIN #hall").await;
    let whole = net.converged().await;
    assert!(whole["#hall topic"].contains("from the far end"));
    assert!(whole["user carol"].contains("away=Some(\"lunch\")"));
    assert!(whole["user carol"].contains("oper=true"));

    // s2 is cut off: both sides keep only their own users.
    net.cut(1, 2).await;
    let left = net.converged_in(&[0, 1]).await;
    assert!(left.contains_key("user alice") && !left.contains_key("user carol"));
    let right = net.converged_in(&[2]).await;
    assert!(right.contains_key("user carol") && !right.contains_key("user bob"));
    alice.expect("QUIT :*.net *.split").await;

    // The same servers over another path: the state is whole again.
    net.link(2, 0).await;
    assert_eq!(net.converged().await, whole);

    // And messages reach everyone once.
    alice.run("PRIVMSG #hall :hello after the split").await;
    for conn in [&mut bob, &mut carol] {
        conn.expect("hello after the split").await;
        assert!(!conn.run("PING x").await.contains("hello after the split"));
    }
}

/// `+l` counts the whole channel, an operator's invitation lifts it on the
/// invited user's server, and mutes and `+C` hold wherever their target is.
#[tokio::test]
async fn limits_invites_mutes_and_no_ctcp_hold_across_links() {
    let mut net = Net::new(3).await;
    net.link(0, 1).await;
    net.link(1, 2).await;
    let mut alice = net.client(0, "alice").await;
    alice.run("JOIN #hall").await;
    net.converged().await;
    let mut bob = net.client(1, "bob").await;
    bob.run("JOIN #hall").await;
    net.converged().await;
    // Two members on two servers, neither of them s2.
    alice.run("MODE #hall +l 2").await;
    net.converged().await;
    let mut carol = net.client(2, "carol").await;
    net.converged().await;
    assert!(carol.run("JOIN #hall").await.contains(" 471 "));
    // A member's invitation is not enough, an operator's is.
    bob.run("INVITE carol #hall").await;
    carol.expect("INVITE carol").await;
    assert!(carol.run("JOIN #hall").await.contains(" 471 "));
    alice.run("INVITE carol #hall").await;
    carol.expect("INVITE carol").await;
    assert!(carol.run("JOIN #hall").await.contains("JOIN #hall"));
    net.converged().await;

    alice.run("MODE #hall +bC ~m:carol").await;
    let state = net.converged().await;
    assert!(state["#hall lists"].contains("~m:carol!*@*"), "{state:?}");
    assert!(carol.run("PRIVMSG #hall :hi").await.contains(" 404 "));
    let refused = bob.run("PRIVMSG #hall :\x01VERSION\x01").await;
    assert!(refused.contains(" 404 "), "{refused}");

    // Both are in a burst, too.
    net.cut(1, 2).await;
    net.converged_in(&[0, 1]).await;
    net.link(2, 0).await;
    net.converged().await;
    assert!(carol.run("PRIVMSG #hall :hi").await.contains(" 404 "));
}

/// `+M` holds on every server: an account or voice from another one counts,
/// and a server that links later enforces it, too.
#[tokio::test]
async fn an_account_needed_to_speak_holds_across_links() {
    let mut net = Net::new(3).await;
    net.link(0, 1).await;
    let mut alice = net.client(0, "alice").await;
    alice.run("JOIN #hall").await;
    alice
        .run(&format!("REGISTER zoe * {}", pw("secret-pass-1")))
        .await;
    alice.run("MODE #hall +M").await;
    net.converged_in(&[0, 1]).await;
    net.link(1, 2).await;
    net.converged().await;
    let mut zoe = net.sasl_client(2, "zoe", pw("secret-pass-1")).await;
    let mut eve = net.client(2, "eve").await;
    let mut dan = net.client(1, "dan").await;
    for conn in [&mut zoe, &mut eve, &mut dan] {
        assert!(conn.run("JOIN #hall").await.contains(" 366 "));
    }
    net.converged().await;
    for conn in [&mut eve, &mut dan] {
        let refused = conn.run("PRIVMSG #hall :from a guest").await;
        assert!(refused.contains(" 404 "), "{refused}");
    }
    assert!(!zoe.run("PRIVMSG #hall :from zoe").await.contains(" 404 "));
    let seen = alice.expect("from zoe").await;
    assert!(!seen.contains("from a guest"), "{seen}");

    alice.run("MODE #hall +v eve").await;
    net.converged().await;
    assert!(!eve.run("PRIVMSG #hall :with voice").await.contains(" 404 "));
    alice.expect("with voice").await;
    alice.run("MODE #hall -M").await;
    net.converged().await;
    assert!(!dan.run("PRIVMSG #hall :all").await.contains(" 404 "));
}

/// `+c` holds on every server, also on one that links later.
#[tokio::test]
async fn no_colors_hold_across_links() {
    let mut net = Net::new(3).await;
    net.link(0, 1).await;
    let mut alice = net.client(0, "alice").await;
    alice.run("JOIN #hall").await;
    alice.run("MODE #hall +c").await;
    net.converged_in(&[0, 1]).await;
    net.link(1, 2).await;
    net.converged().await;
    for (node, nick) in [(1, "bob"), (2, "carol")] {
        let mut conn = net.client(node, nick).await;
        conn.run("JOIN #hall").await;
        net.converged().await;
        for command in ["PRIVMSG", "NOTICE"] {
            let refused = conn.run(&format!("{command} #hall :\x0304red")).await;
            assert!(refused.contains(" 404 "), "{refused}");
            conn.run(&format!("{command} #hall :\x02bold {nick}")).await;
            let seen = alice.expect(&format!("\x02bold {nick}")).await;
            assert!(!seen.contains("red"), "{seen}");
        }
    }
    alice.run("MODE #hall -c").await;
    net.converged().await;
    let mut dan = net.client(2, "dan").await;
    dan.run("JOIN #hall").await;
    dan.run("PRIVMSG #hall :\x0304red").await;
    alice.expect("\x0304red").await;
}

/// `+R` holds for senders on other servers, also on one that links later and
/// one that is not linked directly, and lets the same people through.
#[tokio::test]
async fn private_messages_need_an_account_across_links() {
    let mut net = Net::new(3).await;
    net.link(0, 1).await;
    let mut zed = net.client(0, "zed").await;
    zed.run(&format!("REGISTER zoe * {}", pw("secret-pass-1")))
        .await;
    zed.run("MODE zed +R").await;
    net.converged_in(&[0, 1]).await;
    net.link(1, 2).await;
    net.converged().await;
    let mut zoe = net.sasl_client(2, "zoe", pw("secret-pass-1")).await;
    let mut eve = net.client(2, "eve").await;
    let mut dan = net.client(1, "dan").await;
    net.converged().await;
    for conn in [&mut eve, &mut dan] {
        for command in ["PRIVMSG", "NOTICE"] {
            let refused = conn.run(&format!("{command} zed :from a guest")).await;
            assert!(refused.contains(" 486 "), "{refused}");
        }
    }
    let sent = zoe.run("PRIVMSG zed :from zoe").await;
    assert!(!sent.contains(" 486 "), "{sent}");
    let seen = zed.expect("from zoe").await;
    assert!(!seen.contains("from a guest"), "{seen}");

    // Introduced with the mode, and rid of it later.
    zed.run("MODE zed -R").await;
    net.converged().await;
    eve.run("PRIVMSG zed :now").await;
    zed.expect("now").await;
    zed.run("MODE zed +R").await;
    net.converged().await;
    assert!(eve.run("PRIVMSG zed :hi").await.contains(" 486 "));
}

/// A server from before 1.17 in the middle does not remember which users are
/// bots of plugins. One that links to it later is told by the bot's own.
#[tokio::test]
async fn a_plugin_bot_is_one_also_behind_a_server_that_does_not_know() {
    let mut net = Net::new(3).await;
    let _warden = net.client(0, "warden").await;
    let mut ann = net.client(0, "ann").await;
    let home = net.nodes[0].server.clone();
    let entry = home.find_client("warden").unwrap();
    entry.data.lock().of_server = true;
    net.link(0, 1).await;
    net.converged_in(&[0, 1]).await;
    let middle = net.nodes[1].server.clone();
    let there = middle.find_remote_user("warden").unwrap();
    assert!(there.of_server);
    middle.remote_umode(&there.uid, "-S");

    net.link(1, 2).await;
    let far = net.nodes[2].server.clone();
    wait_for("the far server to know what the bot is", || {
        far.find_remote_user("warden").is_some_and(|w| w.of_server)
    })
    .await;
    net.converged().await;
    // Nobody else becomes one by that.
    ann.run("PING :x").await;
    assert!(!far.find_remote_user("ann").unwrap().of_server);
    let mut zed = net.client(2, "zed").await;
    zed.run("MODE zed +R").await;
    net.converged().await;
    assert!(ann.run("PRIVMSG zed :hi").await.contains(" 486 "));
}

/// A ban has the same end on every server, also on one that links later, and
/// each member is told once that it ended.
#[tokio::test]
async fn bans_end_across_links() {
    let mut net = Net::new(3).await;
    net.link(0, 1).await;
    let mut alice = net.client(0, "alice").await;
    alice.run("JOIN #hall").await;
    net.converged_in(&[0, 1]).await;
    let end = |secs| ferrixd::state::now_unix() + secs;
    let mute = ferrixd::timedban::with_end(end(4), "~m:carol!*@*");
    let long = ferrixd::timedban::with_end(end(600), "dan!*@*");
    alice.run(&format!("MODE #hall +bb {mute} {long}")).await;
    net.converged_in(&[0, 1]).await;
    net.link(1, 2).await;
    net.converged().await;
    let mut bob = net.client(1, "bob").await;
    let mut carol = net.client(2, "carol").await;
    bob.run("JOIN #hall").await;
    carol.run("JOIN #hall").await;
    let state = net.converged().await;
    assert!(state["#hall lists"].contains(&mute), "{state:?}");
    assert!(carol.run("PRIVMSG #hall :hi").await.contains(" 404 "));

    // Another end replaces the first everywhere.
    let longer = ferrixd::timedban::with_end(end(900), "dan!*@*");
    alice.run(&format!("MODE #hall +b {longer}")).await;
    carol
        .expect(&format!("MODE #hall -b+b {long} {longer}"))
        .await;
    net.converged().await;

    for node in &net.nodes {
        ferrixd::state::spawn_ban_timer(&node.server);
    }
    tokio::time::sleep(Duration::from_secs(5)).await;
    let state = net.converged().await;
    let lists = format!(r#"b=["{longer}"] e=[] I=[]"#);
    assert_eq!(state["#hall lists"], lists, "{state:?}");
    for conn in [&mut alice, &mut bob, &mut carol] {
        let seen = conn.run("PING x").await;
        let ended = format!("MODE #hall -b {mute}\r\n");
        assert_eq!(seen.matches(&ended).count(), 1, "{seen}");
    }
    assert!(!carol.run("PRIVMSG #hall :hi").await.contains(" 404 "));
}

/// While two servers are apart, a mask gets another end, or none, on one of
/// them. Both keep the later one when they are linked again.
#[tokio::test]
async fn of_two_ends_the_later_one_wins_after_a_split() {
    let mut net = Net::new(2).await;
    net.link(0, 1).await;
    let mut alice = net.client(0, "alice").await;
    let mut bob = net.client(1, "bob").await;
    alice.run("JOIN #hall").await;
    net.converged().await;
    bob.run("JOIN #hall").await;
    net.converged().await;
    alice.run("MODE #hall +o bob").await;
    net.converged().await;
    net.cut(0, 1).await;
    let at =
        |secs, mask: &str| ferrixd::timedban::with_end(ferrixd::state::now_unix() + secs, mask);
    let (soon, late) = (at(600, "a!*@*"), at(900, "a!*@*"));
    let timed = at(600, "b!*@*");
    alice.run(&format!("MODE #hall +bb {soon} b")).await;
    bob.run(&format!("MODE #hall +bb {late} {timed}")).await;
    net.link(0, 1).await;
    let state = net.converged().await;
    let lists = &state["#hall lists"];
    assert!(
        lists.contains(&late) && lists.contains("\"b!*@*\""),
        "{lists}"
    );
    assert!(!lists.contains(&soon) && !lists.contains(&timed), "{lists}");
}

/// A profile changed on one server reaches those who subscribed to its keys
/// on another, through a shared channel or `MONITOR`.
#[tokio::test]
async fn profile_changes_are_announced_across_links() {
    let mut net = Net::new(2).await;
    net.link(0, 1).await;
    let mut setup = net.client(0, "setup").await;
    setup
        .run(&format!("REGISTER zoe * {}", pw("secret-pass-1")))
        .await;
    net.converged().await;
    let mut zoe = net.sasl_client(0, "zoe", pw("secret-pass-1")).await;
    zoe.run("JOIN #hall").await;
    net.converged().await;
    let mut bob = net.client(1, "bob").await;
    let mut eve = net.client(1, "eve").await;
    for conn in [&mut bob, &mut eve] {
        conn.run("CAP REQ :draft/metadata-3 batch").await;
        conn.run("METADATA * SUB display-name").await;
    }
    bob.run("JOIN #hall").await;
    eve.run("MONITOR + zoe").await;
    zoe.run("METADATA * SET display-name :Zoe Z.").await;
    bob.expect(" 761 bob zoe display-name * :Zoe Z.").await;
    eve.expect(" 761 eve zoe display-name * :Zoe Z.").await;
    zoe.run("METADATA * SET display-name").await;
    bob.expect(" 766 bob zoe display-name :").await;
}

/// Encrypted messages, keys and handshakes work between users of different
/// servers, and a handshake sent while the servers were apart arrives after.
#[tokio::test]
async fn end_to_end_encryption_spans_the_network() {
    let mut net = Net::new(3).await;
    for node in &net.nodes {
        node.server.keys.set_config(ferrixd::config::E2eeConfig {
            enabled: true,
            ..Default::default()
        });
    }
    net.link(0, 1).await;
    net.link(1, 2).await;
    let mut setup = net.client(0, "setup").await;
    for name in ["alice", "bob"] {
        let mut c = net.client(0, &format!("{name}-new")).await;
        c.run(&format!("NICK {name}")).await;
        c.run(&format!("REGISTER * * {}", pw("secret-pass-1")))
            .await;
        c.send("QUIT").await;
        c.expect("ERROR").await;
    }
    net.converged().await;
    let mut alice = net.sasl_client(0, "alice", pw("secret-pass-1")).await;
    let mut bob = net.sasl_client(2, "bob", pw("secret-pass-1")).await;
    for c in [&mut alice, &mut bob] {
        c.run("CAP REQ :message-tags ferrix.chat/e2ee").await;
    }
    net.converged().await;

    // Keys too long for a link line: elsewhere there are no one-time ones,
    // and what was published here is still there after that.
    let long = |c: char| c.to_string().repeat(4000);
    let (last, once) = (long('L'), long('O'));
    let b64 = base64::engine::general_purpose::URL_SAFE_NO_PAD;
    let bundle = b64.encode(format!(
        r#"{{"identity_key":"SWQ","signed_prekey":"{last}","signature":"U2ln","prekeys":["{once}"]}}"#
    ));
    alice.run("KEYS DEVICES bob").await;
    for piece in bundle.as_bytes().chunks(4000) {
        let piece = std::str::from_utf8(piece).unwrap();
        bob.send(&format!("@+ferrix.chat/data={piece} KEYS DATA"))
            .await;
    }
    bob.send("KEYS PUBLISH phone @").await;
    bob.expect("KEYS PUBLISHED phone 1").await;
    alice.expect("KEYS CHANGED bob").await;
    alice.send("KEYS FETCH bob phone").await;
    alice.expect("KEYS BUNDLE bob phone 2/2").await;
    assert_eq!(net.nodes[2].server.keys.prekeys_left("bob", "phone"), 1);

    // A handshake in several link lines, and its acknowledgement.
    bob.run("KEYS MAIL phone").await;
    let welcome = "W".repeat(30_000);
    let send = async |c: &mut Conn| {
        c.send("KEYS TO bob/phone").await;
        for piece in welcome.as_bytes().chunks(4000) {
            let piece = std::str::from_utf8(piece).unwrap();
            c.send(&format!("@+ferrix.chat/data={piece} KEYS DATA"))
                .await;
        }
        c.send("KEYS SEND").await;
        c.expect("KEYS SENT").await;
    };
    send(&mut alice).await;
    bob.expect("KEYS WAITING phone").await;
    let waiting = |net: &Net, i: usize| {
        let device = ("bob".to_owned(), "phone".to_owned());
        net.nodes[i].server.mailbox.waiting(&device, usize::MAX).0
    };
    let letter = waiting(&net, 2).remove(0);
    assert_eq!(&*letter.content, welcome);
    assert_eq!(letter.sender, "alice");
    bob.run(&format!("KEYS ACK phone {}", letter.id)).await;
    wait_for("the acknowledgement to reach every server", || {
        (0..3).all(|i| waiting(&net, i).is_empty())
    })
    .await;

    // More recipients than fit a link line.
    let many: Vec<_> = (0..200)
        .map(|i| (format!("{i:020}"), "d".repeat(64)))
        .collect();
    let (id, count) = net.nodes[0]
        .server
        .send_key_mail("alice", "AAAA", many.clone());
    assert_eq!(count, 200);
    wait_for("the handshake to reach the last server", || {
        net.nodes[2].server.mailbox.get(&id).is_some()
    })
    .await;
    assert_eq!(net.nodes[2].server.mailbox.get(&id).unwrap().1, many);

    // Sent while bob's server is away, it comes with the burst; and what bob
    // acknowledged meanwhile does not come back.
    net.cut(1, 2).await;
    send(&mut alice).await;
    net.link(1, 2).await;
    bob.expect("KEYS WAITING phone").await;
    assert_eq!(waiting(&net, 2).len(), 1);
    net.cut(1, 2).await;
    let id = waiting(&net, 2)[0].id.clone();
    bob.run(&format!("KEYS ACK phone {id}")).await;
    assert_eq!(waiting(&net, 0).len(), 1);
    net.link(1, 2).await;
    wait_for("the late acknowledgement", || {
        (0..3).all(|i| waiting(&net, i).is_empty())
    })
    .await;

    // Messages: the ciphertext arrives, the text next to it does not, and a
    // channel that requires encryption does so everywhere.
    alice.run("JOIN #hall").await;
    net.converged().await;
    bob.run("JOIN #hall").await;
    setup.run("JOIN #hall").await;
    alice.run("MODE #hall +E").await;
    let state = net.converged().await;
    assert!(state["#hall modes"].contains('E'), "{state:?}");
    let sealed = format!("1:AAEAAh{}", "A".repeat(60));
    for target in ["#hall", "bob"] {
        alice
            .run(&format!(
                "@+ferrix.chat/e2ee={sealed} PRIVMSG {target} :the text"
            ))
            .await;
        let got = bob.expect(&format!("PRIVMSG {target}")).await;
        assert!(got.contains(&sealed) && !got.contains("the text"), "{got}");
        assert!(got.contains(ferrixd::e2ee::FALLBACK_TEXT), "{got}");
    }
    assert!(bob.run("PRIVMSG #hall :plain").await.contains(" 404 "));
    // An older server would let it through: it is not shown here.
    net.nodes[0]
        .server
        .find_channel("#hall")
        .unwrap()
        .data
        .lock()
        .modes
        .encrypted = false;
    alice.run("PRIVMSG #hall :let through").await;
    alice
        .run(&format!("@+ferrix.chat/e2ee={sealed} PRIVMSG bob :x"))
        .await;
    let got = bob.expect("PRIVMSG bob").await;
    assert!(!got.contains("let through"), "{got}");
    for node in &net.nodes[1..] {
        let kept = format!(
            "{:?}",
            node.server
                .history
                .latest("#hall", &ferrixd::history::Selector::Latest, 50, true)
        );
        assert!(kept.contains(&sealed) || node.server.info.name == "s1.test");
        assert!(!kept.contains("let through") && !kept.contains("the text"));
    }
}

/// An encrypted message for an account that is away waits on every server:
/// nobody knows where the account logs in. So does its deletion.
#[tokio::test]
async fn an_encrypted_message_waits_wherever_the_account_logs_in() {
    let mut net = Net::new(3).await;
    for node in &net.nodes {
        node.server.keys.set_config(ferrixd::config::E2eeConfig {
            enabled: true,
            ..Default::default()
        });
    }
    net.link(0, 1).await;
    net.link(1, 2).await;
    for name in ["alice", "bob"] {
        let mut c = net.client(0, &format!("{name}-new")).await;
        c.run(&format!("NICK {name}")).await;
        c.run(&format!("REGISTER * * {}", pw("secret-pass-1")))
            .await;
        if name == "bob" {
            c.run("CAP REQ ferrix.chat/e2ee").await;
            c.run(r#"KEYS PUBLISH phone :{"identity_key":"SWQ","signed_prekey":"U1BL","signature":"U2ln"}"#)
                .await;
        }
        c.send("QUIT").await;
        c.expect("ERROR").await;
    }
    net.converged().await;
    wait_for("the keys to arrive", || {
        net.nodes
            .iter()
            .all(|n| !n.server.keys.devices("bob").is_empty())
    })
    .await;
    let caps = "CAP REQ :message-tags server-time batch account-tag echo-message \
                draft/chathistory draft/message-redaction ferrix.chat/e2ee";
    let mut alice = net.sasl_client(0, "alice", pw("secret-pass-1")).await;
    alice.run(caps).await;
    net.converged().await;
    let sealed = |mark: &str| format!("1:AAEAAh{mark}{}", "A".repeat(60));
    let mut ids = Vec::new();
    for (mark, command) in [("one", "PRIVMSG"), ("two", "NOTICE")] {
        alice
            .send(&format!(
                "@+ferrix.chat/e2ee={} {command} bob :hidden",
                sealed(mark)
            ))
            .await;
        let echo = alice.expect(&format!("{command} bob")).await;
        let line = echo
            .lines()
            .find(|l| l.contains(&sealed(mark)))
            .unwrap()
            .to_owned();
        let id = line.split("msgid=").nth(1).unwrap();
        ids.push(id.split([';', ' ']).next().unwrap().to_owned());
    }
    // Plain text is not kept for anybody.
    assert!(alice.run("PRIVMSG bob :plain").await.contains(" 401 "));
    let key = ferrixd::history::pair_key("a:alice", "a:bob");
    let servers: Vec<_> = net.nodes.iter().map(|n| n.server.clone()).collect();
    let kept = |node: usize| {
        servers[node]
            .history
            .latest(&key, &ferrixd::history::Selector::Latest, 50, true)
    };
    wait_for("the messages to arrive", || {
        (0..3).all(|n| kept(n).len() == 2)
    })
    .await;
    for node in 1..3 {
        for (here, there) in kept(node).iter().zip(kept(0).iter()) {
            assert_eq!(format!("{here:?}"), format!("{there:?}"));
        }
    }
    let mut bob = net.sasl_client(2, "bob", pw("secret-pass-1")).await;
    bob.run(caps).await;
    let got = bob.run("CHATHISTORY LATEST alice * 10").await;
    for (mark, id) in [("one", &ids[0]), ("two", &ids[1])] {
        assert!(got.contains(&sealed(mark)) && got.contains(id), "{got}");
    }
    assert!(got.contains("account=alice"), "{got}");
    assert!(
        !got.contains("hidden") && got.contains(ferrixd::e2ee::FALLBACK_TEXT),
        "{got}"
    );
    bob.send("QUIT").await;
    bob.expect("ERROR").await;
    net.converged().await;

    // Taken back while nobody is there: gone everywhere.
    alice.run(&format!("REDACT bob {}", ids[0])).await;
    wait_for("the deletion to arrive", || {
        (0..3).all(|n| kept(n).iter().map(|m| &m.msgid).eq([&ids[1]]))
    })
    .await;

    // Taken back from one who is there under another nick, two servers away.
    let mut bob = net.sasl_client(2, "bob", pw("secret-pass-1")).await;
    bob.run(caps).await;
    bob.run("NICK robert").await;
    net.converged().await;
    alice
        .send(&format!(
            "@+ferrix.chat/e2ee={} PRIVMSG bob :hidden",
            sealed("three")
        ))
        .await;
    alice.expect(&sealed("three")).await;
    let got = bob.expect(&sealed("three")).await;
    let id = got.split("msgid=").last().unwrap();
    let id = id.split([';', ' ']).next().unwrap().to_owned();
    alice.run(&format!("REDACT bob {id}")).await;
    bob.expect(&format!("REDACT robert {id}")).await;

    // Also if that server has it no more: other messages took its place. (It
    // is as long as real ones are, and still one message.)
    let long = format!("1:AAEAAh{}", "A".repeat(1200));
    alice
        .send(&format!("@+ferrix.chat/e2ee={long} PRIVMSG bob :hidden"))
        .await;
    let sent = alice.expect(&long).await;
    let id = sent.split("msgid=").last().unwrap();
    let id = id.split([';', ' ']).next().unwrap().to_owned();
    bob.expect(&long).await;
    let last = servers[2].history.find(&key, &id).unwrap();
    for n in 0..servers[2].info.history_len {
        let mut other = (*last).clone();
        other.msgid = format!("other-{n}");
        servers[2].history.record(&key, std::sync::Arc::new(other));
    }
    assert!(servers[2].history.find(&key, &id).is_none());
    alice.run(&format!("REDACT bob {id}")).await;
    net.converged().await;
    let got = bob.run("PING x").await;
    assert_eq!(got.matches(" REDACT ").count(), 1, "{got}");
    assert!(got.contains(&format!("REDACT robert {id}\r\n")), "{got}");
}

/// Log a registered connection in to `account`.
async fn log_in(conn: &mut Conn, account: &str, password: &str) {
    conn.run("CAP REQ :sasl").await;
    conn.send("AUTHENTICATE PLAIN").await;
    conn.expect("AUTHENTICATE +").await;
    let payload =
        base64::engine::general_purpose::STANDARD.encode(format!("\0{account}\0{password}"));
    conn.send(&format!("AUTHENTICATE {payload}")).await;
    conn.expect(" 903 ").await;
}

/// A password reset on one server logs the account out on every one.
#[tokio::test]
async fn a_password_reset_ends_sessions_on_other_servers() {
    let mut net = Net::new(3).await;
    net.link(0, 1).await;
    net.link(1, 2).await;
    let accounts = &net.nodes[0].server.accounts;
    accounts
        .register(
            "zoe",
            pw("old password"),
            Some("z@example.test".to_owned()),
            None,
        )
        .unwrap();
    net.nodes[0].server.sync_account("zoe");
    net.converged().await;
    let mut there = net.sasl_client(2, "zoe", pw("old password")).await;
    let config = ferrixd::config::RegistrationConfig {
        verification: ferrixd::config::VerificationMode::Command,
        command: vec!["/bin/true".to_owned()],
        ..Default::default()
    };
    net.nodes[0].server.registration.set_config(config);
    let created = net.nodes[0].server.accounts.info("zoe").unwrap().key;
    let resets = &net.nodes[0].server.registration.resets;
    assert!(resets.issue("zoe", created, "THECODE1"));

    let mut here = net.client(0, "somebody").await;
    here.run(&format!(
        "ACCOUNT RESET zoe THECODE1 :{}",
        pw("new password")
    ))
    .await;
    there.expect(" 901 ").await;
    there.run("NICK guest").await;
    net.converged().await;
    let again = net.sasl_client(1, "zoe", pw("new password")).await;
    net.converged().await;
    drop(again);
    // Only the reset did that: a later change leaves the sessions alone.
    let gone = net.nodes[2].server.clone();
    wait_for("the nick to be free", || {
        gone.find_remote_user("zoe").is_none()
    })
    .await;
    let mut there = net.sasl_client(2, "zoe", pw("new password")).await;
    net.nodes[0].server.sync_account("zoe");
    net.converged().await;
    assert!(there.run("WHOIS zoe").await.contains(" 330 "));

    // A reset while the servers are split does it once they are linked.
    net.cut(0, 1).await;
    let resets = &net.nodes[0].server.registration.resets;
    assert!(resets.issue("zoe", created, "THECODE2"));
    here.run(&format!("ACCOUNT RESET zoe THECODE2 :{}", pw("password 3")))
        .await;
    assert!(there.run("WHOIS zoe").await.contains(" 330 "));
    net.link(0, 1).await;
    there.expect(" 901 ").await;
}

/// An account of the central login is one on every server, and nowhere has
/// another way in.
#[tokio::test]
async fn an_account_of_the_central_login_is_one_everywhere() {
    let mut net = Net::new(3).await;
    net.link(0, 1).await;
    let first = net.nodes[0].server.clone();
    first.accounts.register_external("zoe").unwrap();
    first.sync_account("zoe");
    // A server that comes later learns of it, too.
    net.link(1, 2).await;
    net.converged().await;
    let key = first.accounts.external_account("zoe").unwrap().1;
    for node in &net.nodes {
        let accounts = &node.server.accounts;
        let (_, there) = accounts.external_account("zoe").expect("external");
        assert!(there == key, "{}", node.server.info.name);
        assert!(accounts.record("zoe").unwrap().password_hash.is_none());
        assert!(accounts.verify_password("zoe", pw("any")).is_err());
    }
}

/// Upload tokens from before an account went to the central login end on
/// every server, not only where the operator said so.
#[tokio::test]
async fn a_handover_to_the_central_login_ends_tokens_everywhere() {
    let mut net = Net::new(2).await;
    net.link(0, 1).await;
    let (first, other) = (net.nodes[0].server.clone(), net.nodes[1].server.clone());
    first
        .accounts
        .register("zoe", pw("zoe"), None, None)
        .unwrap();
    first.sync_account("zoe");
    net.converged().await;
    let key = other.accounts.info("zoe").unwrap().key;
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64;
    let upload = ferrixd::passkey::TokenScope::Upload;
    for on in ["on", "off"] {
        let (token, _) = other.web_tokens.issue("zoe", key, now).unwrap();
        // Any other change leaves it alone.
        first.sync_account("zoe");
        net.converged().await;
        assert!(other.web_tokens.check_for(&token, upload).is_some());
        let args = ["external", "zoe", on].map(str::to_owned);
        let options = ferrixd::control::Options::default();
        ferrixd::control::execute(&first, "account", &args, options)
            .await
            .unwrap();
        net.converged().await;
        assert!(other.web_tokens.check_for(&token, upload).is_none(), "{on}");
    }
}

/// Two servers that are not linked have the same name registered at the very
/// same time. Once they are linked, one of the two accounts has the name, the
/// same one everywhere, and the other one is gone.
#[tokio::test]
async fn accounts_registered_at_the_same_time_become_one_on_every_server() {
    let mut net = Net::new(3).await;
    net.link(1, 2).await;
    let passwords = [pw("the first one"), pw("the other one")];
    let mut made = Vec::new();
    for (node, password) in passwords.into_iter().enumerate() {
        let server = &net.nodes[node].server;
        server.set_multiclient_policy(ferrixd::config::MulticlientConfig {
            enabled: true,
            rejoin: true,
            ..Default::default()
        });
        let accounts = &server.accounts;
        accounts.register("zoe", password, None, None).unwrap();
        let mut record = accounts.record("zoe").unwrap();
        (record.created_ms, record.updated_ms) = (1_000, 1_000);
        assert!(server.drop_account("zoe", None, false));
        accounts.restore_record(record);
        server.sync_account("zoe");
        let key = accounts.info("zoe").unwrap().key;
        server.remember_account_channels("zoe", key, vec![format!("#of-{node}")]);
        made.push(accounts.record("zoe").unwrap());
    }
    net.converged_in(&[1, 2]).await;
    let (winner, loser) = if made[0].id > made[1].id {
        (0, 1)
    } else {
        (1, 0)
    };

    net.link(0, 1).await;
    net.converged().await;
    for node in &net.nodes {
        let accounts = &node.server.accounts;
        let record = accounts.record("zoe").unwrap();
        assert_eq!(record.id, made[winner].id, "{}", node.server.info.name);
        assert_eq!(record.password_hash, made[winner].password_hash);
        let login = |i: usize| accounts.verify_password("zoe", passwords[i]).is_ok();
        assert!(login(winner) && !login(loser), "{}", node.server.info.name);
    }
    // What was noted for the other one is gone, and not for this one.
    let server = &net.nodes[loser].server;
    let old = server.take_account_channels("zoe", made[loser].key());
    assert!(old.is_empty());
    let left = |node: usize| {
        let server = &net.nodes[node].server;
        let key = server.accounts.info("zoe").unwrap().key;
        server.take_account_channels("zoe", key)
    };
    assert!(left(loser).is_empty());
    assert_eq!(left(winner), [format!("#of-{winner}")]);
    // Nor does a later change of it make it one of the other's logins.
    let mine = made[loser].key();
    let accounts = &net.nodes[winner].server.accounts;
    accounts.update_managed("zoe", |r| r.email = Some("z@example.test".to_owned()));
    net.nodes[winner].server.sync_account("zoe");
    net.converged().await;
    for node in &net.nodes {
        let now = node.server.accounts.record("zoe").unwrap();
        assert_eq!(now.email.as_deref(), Some("z@example.test"));
        assert_ne!(now.key(), mine);
    }
}

/// The deletion of an account that is still on its way when another account
/// has the name on the next server is not for that one. (Servers before 1.17
/// do not say which one it is for.)
#[tokio::test]
async fn a_late_deletion_spares_another_account_of_the_name() {
    let mut net = Net::new(3).await;
    net.link(0, 1).await;
    net.link(1, 2).await;
    for (case, other_ms, legacy, spared) in [
        ("another", Some(2_000), false, true),
        ("another of the same time", Some(1_000), false, true),
        ("the same", None, false, false),
        ("from an older server", Some(2_000), true, false),
    ] {
        let first = &net.nodes[0].server;
        let make = |created_ms: u64| {
            let accounts = &first.accounts;
            let password = pw("secret-pass-1");
            accounts.register("zoe", password, None, None).unwrap();
            let mut record = accounts.record("zoe").unwrap();
            assert!(first.drop_account("zoe", None, false));
            (record.created_ms, record.updated_ms) = (created_ms, created_ms);
            record
        };
        let deleted = make(1_000);
        let there = other_ms.map_or_else(|| deleted.clone(), make);
        first.accounts.restore_record(deleted);
        // (Not announced: the first server has not heard of it yet.)
        for node in &net.nodes[1..] {
            node.server.accounts.restore_record(there.clone());
        }
        if legacy {
            assert!(first.drop_account("zoe", None, false));
            let line = format!("SACCTDEL zoe {}\r\n", ferrixd::state::now_millis());
            first.propagate_to_links(&line.into());
        } else {
            assert!(first.drop_account("zoe", None, true));
        }
        // Sent after the deletion on the same links: once this account is
        // everywhere, the deletion was there, too.
        let mark = format!("mark-{}", case.replace(' ', "-"));
        let password = pw("secret-pass-1");
        first
            .accounts
            .register(&mark, password, None, None)
            .unwrap();
        first.sync_account(&mark);
        for node in &net.nodes[1..] {
            wait_for("the deletion", || node.server.accounts.exists(&mark)).await;
        }
        for node in &net.nodes[1..] {
            let accounts = &node.server.accounts;
            let id = accounts.record("zoe").map(|r| r.id);
            let name = &node.server.info.name;
            assert_eq!(id, spared.then_some(there.id), "{case} {name}");
            node.server.drop_account("zoe", None, false);
        }
    }
}

/// A profile comes and goes with its user on another server: at a join, a
/// login, a logout, and when a link brings many users at once.
#[tokio::test]
async fn profiles_follow_remote_joins_logins_and_bursts() {
    let mut net = Net::new(2).await;
    net.link(0, 1).await;
    let mut zoe = net.client(0, "zoe").await;
    zoe.run("CAP REQ :draft/metadata-3 batch").await;
    zoe.run(&format!("REGISTER zoe * {}", pw("secret-pass-1")))
        .await;
    zoe.run("METADATA * SET display-name :Zoe").await;
    let mut bob = net.client(1, "bob").await;
    bob.run("CAP REQ :draft/metadata-3 batch").await;
    bob.run("METADATA * SUB display-name").await;
    bob.run("JOIN #hall").await;
    net.converged().await;

    zoe.run("JOIN #hall").await;
    let joined = bob.expect(" 761 bob zoe display-name * :Zoe").await;
    assert!(joined.contains("JOIN #hall"), "{joined}");

    // Another session of the account, a guest until it logs in.
    let mut lola = net.client(0, "lola").await;
    lola.run("JOIN #hall").await;
    net.converged().await;
    assert!(!bob.run("PING x").await.contains("display-name"));
    log_in(&mut lola, "zoe", pw("secret-pass-1")).await;
    bob.expect(" 761 bob lola display-name * :Zoe").await;

    // A session on bob's own server changes the profile of the others.
    let mut here = net.client(1, "here").await;
    log_in(&mut here, "zoe", pw("secret-pass-1")).await;
    here.run("METADATA * SET display-name :Zed").await;
    let changed = bob.run("PING x").await;
    for nick in ["zoe", "lola"] {
        let row = format!(" 761 bob {nick} display-name * :Zed");
        assert_eq!(changed.matches(&row).count(), 1, "{changed}");
    }
    net.converged().await;

    // A new link brings both back: one request for everything at the end.
    net.cut(0, 1).await;
    net.converged_in(&[1]).await;
    bob.run("PING x").await;
    net.link(0, 1).await;
    net.converged().await;
    let burst = bob.expect(" 774 bob *ALL 0 :").await;
    assert!(burst.contains("JOIN #hall"), "{burst}");
    assert!(!burst.contains(" 761 "), "{burst}");
    assert!(!bob.run("PING y").await.contains(" 774 "));

    net.nodes[0].server.logout_local_sessions("zoe");
    bob.expect(" 766 bob lola display-name :").await;
}

/// `WHOIS` and `WHO` name a remote user's server, however far away it is, and
/// `WHO` marks a remote operator.
#[tokio::test]
async fn remote_users_are_shown_with_their_server_s_name() {
    let mut net = Net::new(3).await;
    net.link(0, 1).await;
    net.link(1, 2).await;
    let mut alice = net.client(0, "alice").await;
    alice.run("JOIN #hall").await;
    alice.send(&format!("OPER root {}", pw("operpw"))).await;
    alice.expect(" 381 ").await;
    let mut bob = net.client(1, "bob").await;
    let mut carol = net.client(2, "carol").await;
    net.converged().await;
    for (conn, nick) in [(&mut bob, "bob"), (&mut carol, "carol")] {
        let whois = conn.run("WHOIS alice").await;
        assert!(
            whois.contains(&format!(" 312 {nick} alice s0.test :node 0")),
            "{whois}"
        );
        let who = conn.run("WHO alice").await;
        assert!(who.contains(" s0.test alice H*"), "{who}");
    }
}

/// Both halves change the same channel during a split: every server has to
/// settle on the same topic, key, limit, modes and lists.
#[tokio::test]
async fn conflicting_changes_during_a_split_converge() {
    let mut net = Net::new(3).await;
    net.link(0, 1).await;
    net.link(1, 2).await;
    let mut alice = net.client(0, "alice").await;
    alice.run("JOIN #c").await;
    net.converged().await;
    let mut carol = net.client(2, "carol").await;
    carol.run("JOIN #c").await;
    net.converged().await;
    alice.run("MODE #c +o carol").await;
    net.converged().await;

    net.cut(0, 1).await;
    alice.run("TOPIC #c :left").await;
    alice.run("MODE #c +kl aaa 10").await;
    alice.run("MODE #c -n+m").await;
    alice.run("MODE #c +b *!*@left.example").await;
    carol.run("TOPIC #c :right").await;
    carol.run("MODE #c +kl zzz 20").await;
    carol.run("MODE #c +b *!*@right.example").await;

    net.link(0, 1).await;
    let state = net.converged().await;
    assert!(state["#c lists"].contains("left.example"));
    assert!(state["#c lists"].contains("right.example"));
    // Equal channel timestamps merge: a flag set on either side stays set.
    assert!(state["#c modes"].contains("mn"), "{}", state["#c modes"]);
}

/// The same channel created independently on both halves: the older one wins,
/// and nothing of the younger one's authority survives on any server.
#[tokio::test]
async fn the_older_channel_wins_everywhere() {
    let mut net = Net::new(3).await;
    net.link(1, 2).await;
    let mut old = net.client(0, "old").await;
    old.run("JOIN #dup").await;
    old.run("MODE #dup +b *!*@old.example").await;
    let mut young = net.client(2, "young").await;
    young.run("JOIN #dup").await;
    young.run("MODE #dup +ikl sesame 5").await;
    young.run("MODE #dup +b *!*@young.example").await;
    // Creation times have one-second resolution; make the order explicit.
    let folded = net.nodes[0].server.fold("#dup");
    let channel = net.nodes[0].server.find_channel(&folded).unwrap();
    channel.data.lock().created_at -= 100;

    net.link(0, 1).await;
    let state = net.converged().await;
    let uid = |nick: &str| {
        state[&format!("user {nick}")]
            .split(' ')
            .next()
            .unwrap()
            .to_owned()
    };
    assert!(state["#dup members"].contains(&format!("{}:10", uid("old"))));
    assert!(state["#dup members"].contains(&format!("{}:00", uid("young"))));
    assert_eq!(state["#dup modes"], r#"("+nt", [])"#);
    assert!(!state["#dup lists"].contains("young.example"), "{state:?}");
    assert!(state["#dup lists"].contains("old.example"), "{state:?}");
}

/// A default mode an operator switched off (`-nt`) stays off on servers that
/// learn the channel from a burst.
#[tokio::test]
async fn a_cleared_default_mode_survives_the_burst() {
    let mut net = Net::new(3).await;
    let mut alice = net.client(0, "alice").await;
    alice.run("JOIN #open").await;
    alice.run("MODE #open -nt").await;
    net.link(0, 1).await;
    net.link(1, 2).await;
    let state = net.converged().await;
    assert_eq!(state["#open modes"], r#"("+", [])"#);
}

/// A registered channel comes back with its saved modes and topic: the other
/// servers, which hold no registration, have to learn them, whichever side
/// the first member joins on.
#[tokio::test]
async fn a_registered_channel_s_saved_state_reaches_the_others() {
    let mut net = Net::new(3).await;
    net.link(0, 1).await;
    net.link(1, 2).await;
    net.nodes[0]
        .server
        .accounts
        .set_password("alice", pw("pw"))
        .unwrap();
    let mut alice = net.sasl_client(0, "alice", pw("pw")).await;
    alice.run("JOIN #reg").await;
    let reply = alice.run("REGISTER #reg").await;
    assert!(
        !reply.contains("FAIL") && !reply.contains(" 421 "),
        "{reply}"
    );
    alice.run("TOPIC #reg :kept").await;
    alice.run("MODE #reg +sm-nt").await;
    alice.run("MODE #reg +b mallory!*@*").await;
    alice.run("MODE #reg +e ~a:bob").await;
    alice.run("PART #reg").await;
    let mut carol = net.client(2, "carol").await;
    carol.run("JOIN #reg").await;
    let state = net.converged().await;
    assert!(state["#reg topic"].contains("kept"), "{state:?}");
    // `-nt` too: the `+nt` carol's server gave the channel was no choice.
    assert_eq!(state["#reg modes"], r#"("+ms", [])"#, "{state:?}");
    let lists = r#"b=["mallory!*@*"] e=["~a:bob"] I=[]"#;
    assert_eq!(state["#reg lists"], lists, "{state:?}");
    carol.run("PART #reg").await;
    net.converged().await;
    alice.run("JOIN #reg").await;
    let state = net.converged().await;
    assert!(state["#reg topic"].contains("kept"), "{state:?}");
    assert_eq!(state["#reg modes"], r#"("+ms", [])"#, "{state:?}");
    assert_eq!(state["#reg lists"], lists, "{state:?}");
    // The ban holds on every server.
    let mut mallory = net.client(2, "mallory").await;
    let reply = mallory.run("JOIN #reg").await;
    assert!(reply.contains(" 474 "), "{reply}");
}

/// The server a user is on may not know that a channel is registered, and
/// makes the first to join its operator. The one with the registration takes
/// that back everywhere, unless the account has a right to it.
#[tokio::test]
async fn joining_an_empty_registered_channel_elsewhere_makes_no_operator() {
    let mut net = Net::new(3).await;
    net.link(0, 1).await;
    net.link(1, 2).await;
    for node in [0, 2] {
        for account in ["alice", "bob", "dave"] {
            net.nodes[node]
                .server
                .accounts
                .set_password(account, pw("pw"))
                .unwrap();
        }
    }
    let mut alice = net.sasl_client(0, "alice", pw("pw")).await;
    alice.run("JOIN #reg").await;
    alice.run("REGISTER #reg").await;
    alice.run("CHANNEL #reg ACCESS ADD bob OP").await;
    alice.run("PART #reg").await;
    net.converged().await;

    // Neither a guest nor an account without access.
    let mut carol = net.client(2, "carol").await;
    let mut dave = net.sasl_client(2, "dave", pw("pw")).await;
    for conn in [&mut carol, &mut dave] {
        conn.run("JOIN #reg").await;
        let state = net.converged().await;
        assert!(state["#reg members"].contains(":00"), "{state:?}");
        assert!(!state["#reg members"].contains(":10"), "{state:?}");
        let reply = conn.run("MODE #reg +m").await;
        assert!(reply.contains(" 482 "), "{reply}");
        conn.run("PART #reg").await;
        net.converged().await;
    }

    // Who has access keeps the status.
    let mut bob = net.sasl_client(2, "bob", pw("pw")).await;
    bob.run("JOIN #reg").await;
    let state = net.converged().await;
    assert!(state["#reg members"].contains(":10"), "{state:?}");

    // An operator the channel got meanwhile stays one when the server with
    // the registration comes back.
    carol.run("JOIN #reg").await;
    bob.run("MODE #reg +o carol").await;
    net.converged().await;
    net.cut(0, 1).await;
    net.link(0, 1).await;
    let state = net.converged().await;
    assert_eq!(state["#reg members"].matches(":10").count(), 2, "{state:?}");
    assert!(net.nodes[0].server.channel_founder("#reg").is_some());
}

/// The same after a split: `+nt` nobody touched on one half, `-nt` set on
/// the other. Both halves have to come to the same, whoever bursts first.
#[tokio::test]
async fn untouched_defaults_converge_after_a_split() {
    for cleared_on in [0, 2] {
        let mut net = Net::new(3).await;
        net.link(0, 1).await;
        net.link(1, 2).await;
        let mut op = net.client(cleared_on, "op").await;
        op.run("JOIN #d").await;
        net.converged().await;
        let mut other = net.client(2 - cleared_on, "other").await;
        other.run("JOIN #d").await;
        net.converged().await;
        net.cut(0, 1).await;
        op.run("MODE #d -nt").await;
        net.link(0, 1).await;
        net.converged().await;
    }
}

/// The same nick taken on both halves: every server keeps the same holder.
#[tokio::test]
async fn nick_collisions_leave_one_holder_everywhere() {
    let mut net = Net::new(4).await;
    net.link(0, 1).await;
    net.link(2, 3).await;
    // Colliding pairs at every distance from the healed link, joined to a
    // channel, so that memberships of the losers have to go too.
    let mut conns = Vec::new();
    for (node, nick) in [
        (0, "near"),
        (3, "near"),
        (1, "edge"),
        (2, "edge"),
        (0, "mixed"),
        (2, "mixed"),
    ] {
        let mut conn = net.client(node, nick).await;
        conn.run("JOIN #n").await;
        conns.push(conn);
    }
    net.link(1, 2).await;
    let state = net.converged().await;
    for nick in ["near", "edge", "mixed"] {
        let uid = state[&format!("user {nick}")].split(' ').next().unwrap();
        // SIDs ascend with the node number: the left half's users win.
        assert!(uid.starts_with("10A") || uid.starts_with("20B"));
        assert!(state["#n members"].contains(uid));
    }
    assert_eq!(state["#n members"].matches(':').count(), 3, "{state:?}");
}

/// A small deterministic generator (SplitMix64): a failing seed reproduces.
struct Rng(u64);

impl Rng {
    fn next(&mut self, below: usize) -> usize {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        usize::try_from((z ^ (z >> 31)) % u64::try_from(below).unwrap()).unwrap()
    }
}

/// Random operations on four servers while links are cut and re-made in
/// random places: after each heal every server holds the same state.
async fn random_partitions(seed: u64) {
    let mut rng = Rng(seed);
    let mut net = Net::new(4).await;
    let mut edges = vec![(0, 1), (1, 2), (2, 3)];
    for &(a, b) in &edges {
        net.link(a, b).await;
    }
    let mut clients = Vec::new();
    for i in 0..8 {
        let mut conn = net.client(i % 4, &format!("u{i}")).await;
        conn.send(&format!("OPER root {}", pw("operpw"))).await;
        conn.expect(" 381 ").await;
        clients.push(conn);
    }
    net.converged().await;
    for round in 0..4 {
        // Cut one link: a tree falls into exactly two parts.
        let (a, b) = edges.remove(rng.next(edges.len()));
        net.cut(a, b).await;
        for step in 0..30 {
            let who = rng.next(clients.len());
            let chan = format!("#r{}", rng.next(3));
            let line = match rng.next(12) {
                0..=2 => format!("JOIN {chan}"),
                3 => format!("PART {chan}"),
                4 => format!("TOPIC {chan} :topic {round}.{step}"),
                5 => format!("MODE {chan} +k key{}", rng.next(50)),
                6 => format!("MODE {chan} +l {}", 20 + rng.next(50)),
                7 => format!("MODE {chan} +b *!*@h{}.example", rng.next(20)),
                8 => format!(
                    "MODE {chan} {}{}",
                    ["+", "-"][rng.next(2)],
                    ["m", "s", "n", "t"][rng.next(4)]
                ),
                9 => format!("MODE {chan} +v u{}", rng.next(8)),
                10 => format!("NICK n{}", rng.next(6)),
                _ => [format!("AWAY :gone {step}"), "AWAY".to_owned()][rng.next(2)].clone(),
            };
            clients[who].send_if_open(&line).await;
        }
        // A nick change may collide on this side of the cut as well.
        for conn in &mut clients {
            conn.settle_or_collide().await;
        }
        // Heal through a random link between the two parts.
        let mut left = BTreeSet::from([a]);
        while let Some(&(x, y)) = edges
            .iter()
            .find(|(x, y)| left.contains(x) != left.contains(y))
        {
            left.extend([x, y]);
        }
        let right: Vec<usize> = (0..4).filter(|n| !left.contains(n)).collect();
        let left: Vec<usize> = left.into_iter().collect();
        let (x, y) = (left[rng.next(left.len())], right[rng.next(right.len())]);
        net.link(x, y).await;
        edges.push((x, y));
        net.converged().await;
        for (i, conn) in clients.iter_mut().enumerate() {
            let alive = net.nodes[i % 4]
                .server
                .clients_snapshot()
                .iter()
                .any(|c| c.data.lock().realname == format!("Real u{i}"));
            if !alive {
                net.port += 1;
                *conn = Conn::spawn(net.nodes[i % 4].ctx.clone(), net.port);
                conn.send(&format!("NICK r{round}x{i}")).await;
                conn.send(&format!("USER u{i} 0 * :Real u{i}")).await;
                conn.expect(" 001 ").await;
                conn.send(&format!("OPER root {}", pw("operpw"))).await;
                conn.expect(" 381 ").await;
            }
        }
        net.converged().await;
    }
}

#[tokio::test]
async fn random_partitions_converge_seed_1() {
    random_partitions(1).await;
}

#[tokio::test]
async fn random_partitions_converge_seed_2() {
    random_partitions(2).await;
}

#[tokio::test]
async fn random_partitions_converge_seed_3() {
    random_partitions(3).await;
}

#[tokio::test]
async fn random_partitions_converge_seed_4() {
    random_partitions(4).await;
}

#[tokio::test]
async fn remote_users_are_as_visible_as_local_ones() {
    let mut net = Net::new(3).await;
    net.link(0, 1).await;
    net.link(1, 2).await;
    let mut alice = net.client(0, "alice").await;
    let mut carol = net.client(2, "carol").await;
    carol.run("JOIN #m").await;
    carol.run("MODE carol +i").await;
    net.converged().await;
    wait_for("carol to be invisible on s0", || {
        net.nodes[0]
            .server
            .find_remote_user("carol")
            .is_some_and(|u| u.invisible)
    })
    .await;

    for query in ["WHO *", "WHO #m", "NAMES #m"] {
        let seen = alice.run(query).await;
        assert!(!seen.contains("carol"), "{query}: {seen}");
    }
    let whois = alice.run("WHOIS carol").await;
    assert!(whois.contains(" 319 ") && whois.contains("@#m"), "{whois}");
    let host = alice.run("USERHOST carol").await;
    assert!(host.contains("carol=+"), "{host}");
    alice.run("JOIN #m").await;
    let who = alice.run("WHO #m").await;
    let row = who.lines().find(|l| l.contains("carol")).expect("carol");
    assert!(row.contains(" :2 "), "two links away: {row}");
}

#[tokio::test]
async fn a_lifted_gline_ends_on_linked_servers() {
    let mut net = Net::new(2).await;
    net.link(0, 1).await;
    let (a, b) = (net.nodes[0].server.clone(), net.nodes[1].server.clone());
    a.place_ban(BanKind::Gline, "spam!*@*", "no spam", "alice", Some(3600));
    let listed = |s: &Arc<Server>| {
        s.bans_snapshot(Some(BanKind::Gline))
            .iter()
            .any(|ban| ban.mask == "spam!*@*" && ban.expires_at.is_some())
    };
    wait_for("the G-Line on s1, with its end", || listed(&b)).await;
    a.lift_ban(BanKind::Gline, "spam!*@*", "alice");
    wait_for("the end of the G-Line on s1", || !listed(&b)).await;
}

#[tokio::test]
async fn an_operator_changes_modes_for_a_remote_member() {
    let mut net = Net::new(2).await;
    net.link(0, 1).await;
    let mut alice = net.client(0, "alice").await;
    let mut bob = net.client(1, "bob").await;
    alice.run("JOIN #m").await;
    net.converged().await;
    bob.run("JOIN #m").await;
    net.converged().await;
    let hash = AccountStore::hash_password(pw("pw"), "root").unwrap();
    net.nodes[1].server.opers.upsert_password("root", hash);
    bob.run(&format!("OPER root {}", pw("pw"))).await;
    let done = bob.run("SAMODE #m -o+o alice bob").await;
    assert!(done.contains("-o+o alice bob"), "{done}");
    alice.expect("-o+o alice bob").await;
    net.converged().await;
}

#[tokio::test]
async fn a_stopping_server_splits_with_its_reason() {
    let mut net = Net::new(2).await;
    net.link(0, 1).await;
    let mut alice = net.client(0, "alice").await;
    let mut bob = net.client(1, "bob").await;
    alice.run("JOIN #m").await;
    net.converged().await;
    bob.run("JOIN #m").await;
    net.converged().await;
    net.nodes[1]
        .server
        .close_connections("Server shutting down", Duration::from_secs(5))
        .await;
    let quit = alice.expect("QUIT").await;
    assert!(quit.contains("bob"), "{quit}");
    let a = net.nodes[0].server.clone();
    wait_for("the link to end", || a.link_count() == 0).await;
}

/// Users were lost here with 1.16.1.
#[tokio::test]
async fn random_partitions_converge_seed_102() {
    random_partitions(102).await;
}

/// A user stayed who was gone here with 1.16.1.
#[tokio::test]
async fn random_partitions_converge_seed_109() {
    random_partitions(109).await;
}

/// Ban lists differed here with 1.16.1.
#[tokio::test]
async fn random_partitions_converge_seed_125() {
    random_partitions(125).await;
}

/// Creation times differed here with 1.16.1.
#[tokio::test]
async fn random_partitions_converge_seed_157() {
    random_partitions(157).await;
}

/// Two servers behind a third corrected each other for ever here while
/// crossing changes were settled by the smaller SID of each link.
#[tokio::test]
async fn random_partitions_converge_seed_116() {
    random_partitions(116).await;
}

/// A TS6 server `hub.test` (`42X`) as a test plays it, linked over real TLS.
struct Ts6Peer {
    lines: tokio::io::Lines<BufReader<ReadHalf<tokio_rustls::client::TlsStream<TcpStream>>>>,
    writer: WriteHalf<tokio_rustls::client::TlsStream<TcpStream>>,
    _dir: tempfile::TempDir,
}

impl Ts6Peer {
    /// Link it to `node`, whose `[[links]]` block for it gets `extra`.
    async fn link(node: &Node, extra: &str) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let made = ferrixd::tls::generate_self_signed_pem(&["hub.test".to_owned()]).unwrap();
        let (cert, key) = (dir.path().join("cert.pem"), dir.path().join("key.pem"));
        std::fs::write(&cert, &made.cert_pem).unwrap();
        std::fs::write(&key, &made.key_pem).unwrap();
        node.add_config(&format!(
            "[[links]]\nname = \"hub.test\"\nfingerprint = \"{}\"\npassword = \"s3cret\"\n\
             protocol = \"ts6\"\n{extra}",
            made.fingerprint
        ));
        let config = ferrixd::tls::build_link_client_config(&TlsConfig {
            cert: Some(cert),
            key: Some(key),
            ..node.tls()
        })
        .unwrap();
        let stream = TcpStream::connect(node.addr).await.unwrap();
        let name = "hub.test".try_into().unwrap();
        let stream = tokio_rustls::TlsConnector::from(config)
            .connect(name, stream)
            .await
            .unwrap();
        let (rd, writer) = tokio::io::split(stream);
        let mut peer = Self {
            lines: BufReader::new(rd).lines(),
            writer,
            _dir: dir,
        };
        for line in [
            "PASS s3cret TS 6 :42X",
            "CAPAB :QS EX CHW IE KLN GLN KNOCK TB UNKLN CLUSTER ENCAP SERVICES RSFNC SAVE EUID EOPMOD BAN MLOCK",
            "SERVER hub.test 1 :a hub",
            "SVINFO 6 6 0 :1700000000",
            ":42X SID services.test 2 00S :services",
            ":42X SID other.test 2 66E :no services",
        ] {
            peer.send(line).await;
        }
        let server = node.server.clone();
        wait_for("the services to be known", || {
            server.server_name_of_sid("66E").is_some()
        })
        .await;
        peer
    }

    async fn send(&mut self, line: &str) {
        self.writer
            .write_all(format!("{line}\r\n").as_bytes())
            .await
            .unwrap();
        self.writer.flush().await.unwrap();
    }

    /// Everything sent until a line with `what`.
    async fn expect(&mut self, what: &str) -> String {
        let mut got = String::new();
        loop {
            let line = tokio::time::timeout(Duration::from_secs(10), self.lines.next_line())
                .await
                .unwrap_or_else(|_| panic!("no {what:?} in:\n{got}"))
                .unwrap()
                .unwrap_or_else(|| panic!("closed before {what:?}:\n{got}"));
            got.push_str(&line);
            got.push('\n');
            if line.contains(what) {
                return got;
            }
        }
    }

    /// The TS6 UID of `nick`, from its introduction.
    async fn uid_of(&mut self, nick: &str) -> String {
        let got = self.expect(&format!(" EUID {nick} ")).await;
        let line = got.lines().last().unwrap();
        line.split(' ').nth(9).unwrap().to_owned()
    }

    /// Everything sent before has been handled.
    async fn sync(&mut self) -> String {
        self.send(":42X PING hub.test :1SY").await;
        self.expect(" PONG ").await
    }
}

/// Services behind a TS6 server log users of every server in and out, if the
/// link names them. The users see it as any login, and so does everybody.
#[tokio::test]
async fn named_services_log_users_of_the_whole_network_in() {
    let mut net = Net::new(2).await;
    net.nodes[0].trust_services_behind(&net.nodes[1]);
    net.link(0, 1).await;
    let mut hub = Ts6Peer::link(&net.nodes[1], "services = [\"services.test\"]\n").await;

    let mut alice = net.client(1, "alice").await;
    let mut remote = net.client(0, "remote").await;
    let mut bob = net.client(0, "bob").await;
    bob.run("CAP REQ :account-notify account-tag").await;
    for conn in [&mut alice, &mut remote, &mut bob] {
        conn.run("JOIN #hall").await;
    }
    let (alice_uid, remote_uid) = (hub.uid_of("alice").await, hub.uid_of("remote").await);
    net.converged().await;

    for (conn, uid, nick) in [
        (&mut alice, &alice_uid, "alice"),
        (&mut remote, &remote_uid, "remote"),
    ] {
        hub.send(&format!(":00S ENCAP * SU {uid} :Ali")).await;
        let got = conn.expect(" 900 ").await;
        assert!(got.contains(" Ali@services.test :You are now"), "{got}");
        let got = bob.expect(" ACCOUNT ").await;
        assert!(got.contains(&format!(":{nick}!")), "{got}");
        assert!(got.contains(" ACCOUNT Ali@services.test"), "{got}");
        conn.send("PRIVMSG #hall :hello").await;
        let got = bob.expect("PRIVMSG #hall").await;
        assert!(got.contains("account=Ali@services.test"), "{got}");
        let whois = bob.run(&format!("WHOIS {nick}")).await;
        assert!(
            whois.contains(" Ali@services.test :is logged in"),
            "{whois}"
        );
        // It is no account of ours: nothing is registered, and what needs a
        // record says so.
        let got = conn.run("ACCOUNT TOKEN").await;
        assert!(got.contains("ACCOUNT_REQUIRED"), "{got}");
        assert!(got.contains("belongs to services"), "{got}");
        assert!(!conn.run("ISUPPORT").await.contains(" 901 "));
    }
    net.converged().await;
    // The services hear their own names.
    let got = hub.sync().await;
    assert!(!got.contains("@services.test"), "{got}");

    for (conn, uid) in [(&mut alice, &alice_uid), (&mut remote, &remote_uid)] {
        hub.send(&format!(":00S ENCAP * SU {uid}")).await;
        conn.expect(" 901 ").await;
        let got = bob.expect(" ACCOUNT ").await;
        assert!(got.contains(" ACCOUNT *"), "{got}");
    }
    net.converged().await;
}

/// Nobody but the services named may do that, on neither server, and they
/// cannot be made to log anybody in to an account of this network.
#[tokio::test]
async fn services_get_no_further_than_their_own_accounts() {
    let mut net = Net::new(2).await;
    let accounts = &net.nodes[1].server.accounts;
    accounts
        .register("carol", pw("secret"), None, None)
        .unwrap();
    // Server 0 does not trust services behind server 1.
    net.link(0, 1).await;
    let mut hub = Ts6Peer::link(&net.nodes[1], "services = [\"services.test\"]\n").await;
    let mut alice = net.client(1, "alice").await;
    let mut carol = net.sasl_client(1, "carol", pw("secret")).await;
    let _remote = net.client(0, "remote").await;
    let alice_uid = hub.uid_of("alice").await;
    let got = hub.expect(" EUID carol ").await;
    let line = got.lines().last().unwrap().to_owned();
    // An account of ours is none of the services'.
    assert!(line.contains(" +carol "), "{line}");
    let carol_uid = line.split(' ').nth(9).unwrap().to_owned();
    let remote_uid = hub.uid_of("remote").await;
    let account = |net: &Net, node: usize, nick: &str| {
        let client = net.nodes[node].server.find_client(nick).unwrap();
        client.data.lock().account.clone()
    };

    // Another server behind the link, the hub itself, a server that does not
    // exist: none of them is named.
    for source in ["66E", "42X", "77Z"] {
        for uid in [&alice_uid, &carol_uid, &remote_uid] {
            hub.send(&format!(":{source} ENCAP * SU {uid} :mallory"))
                .await;
            hub.send(&format!(":{source} ENCAP * SU {uid}")).await;
        }
    }
    // The services themselves: not over a login to an account of ours, not
    // under a name that is no plain one, and not on server 0.
    hub.send(&format!(":00S ENCAP * SU {carol_uid} :mallory"))
        .await;
    hub.send(&format!(":00S ENCAP * SU {carol_uid}")).await;
    hub.send(&format!(":00S ENCAP * SU {alice_uid} :x@y")).await;
    hub.send(&format!(":00S ENCAP * SU {remote_uid} :mallory"))
        .await;
    hub.sync().await;
    alice.run("ISUPPORT").await;
    carol.run("ISUPPORT").await;
    net.converged().await;
    assert_eq!(account(&net, 1, "alice"), None);
    assert_eq!(account(&net, 1, "carol").as_deref(), Some("carol"));
    assert_eq!(account(&net, 0, "remote"), None);

    // Their account of the same name is another one.
    hub.send(&format!(":00S ENCAP * SU {alice_uid} :carol"))
        .await;
    alice.expect(" 900 ").await;
    assert_eq!(
        account(&net, 1, "alice").as_deref(),
        Some("carol@services.test")
    );
    // A login of the user's own replaces it, and stays.
    log_in(&mut alice, "carol", pw("secret")).await;
    hub.send(&format!(":00S ENCAP * SU {alice_uid}")).await;
    hub.sync().await;
    alice.run("ISUPPORT").await;
    assert_eq!(account(&net, 1, "alice").as_deref(), Some("carol"));

    // Taken out of the configuration, they are nobody at once.
    let dora = net.client(1, "dora").await;
    let dora_uid = hub.uid_of("dora").await;
    let path = net.nodes[1].dir.path().join("ferrixd.toml");
    let text = std::fs::read_to_string(&path).unwrap();
    std::fs::write(&path, text.replace("services = [\"services.test\"]\n", "")).unwrap();
    net.nodes[1].server.rehash().expect("REHASH");
    hub.send(&format!(":00S ENCAP * SU {dora_uid} :dora")).await;
    hub.sync().await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(account(&net, 1, "dora"), None);
    drop(dora);
}
