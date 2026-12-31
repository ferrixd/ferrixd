//! End-to-end integration tests for the IRC server.
//!
//! Clients are driven over in-memory duplex streams (and one real TLS stream),
//! exercising registration, channels, messaging, and error paths against the
//! actual `serve` loop and shared state.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

#[path = "../src/test_secret.rs"]
mod test_secret;

use std::sync::Arc;
use std::time::Duration;
use test_secret::pw;

use base64::Engine;
use ferrix_protocol::Limits;
use ferrixd::account::AccountStore;
use ferrixd::bans::{BanKind, ServerBan};
use ferrixd::casemap::CaseMapping;
use ferrixd::config::Config;
use ferrixd::connection::ConnContext;
use ferrixd::state::{Server, ServerInfo};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, DuplexStream, ReadHalf, WriteHalf};

/// A test context seeded with one password account (PLAIN + SCRAM credentials).
fn test_context_with_account(name: &str, password: &str) -> ConnContext {
    let ctx = test_context();
    ctx.server.accounts.set_password(name, password).unwrap();
    ctx
}

/// A test context seeded with one IRC-operator credential.
fn test_context_with_oper(name: &str, password: &str) -> ConnContext {
    let ctx = test_context();
    let hash = AccountStore::hash_password(password, name).unwrap();
    ctx.server.opers.upsert_password(name, hash);
    ctx
}

/// base64-encode a SASL PLAIN payload `\0<authcid>\0<password>`.
fn plain_payload(authcid: &str, password: &str) -> String {
    let raw = format!("\0{authcid}\0{password}");
    base64::engine::general_purpose::STANDARD.encode(raw.as_bytes())
}

/// A fresh, isolated server context for one test.
fn test_context() -> ConnContext {
    let server = Server::new(ServerInfo {
        name: "irc.test".to_owned(),
        sid: "42T".to_owned(),
        network: "TestNet".to_owned(),
        description: "test server".into(),
        icon: None,
        version: "ferrixd-test".to_owned(),
        created: "2026-07-08 00:00:00 UTC".to_owned(),
        casemapping: CaseMapping::Ascii,
        chantypes: "#&+".to_owned(),
        motd: Vec::new(),
        history_len: 500,
        history_max_targets: 50_000,
        max_channels: 50,
        cloak_key: None,
        sts: None,
    });
    // Accounts here have short passwords.
    server
        .registration
        .set_config(ferrixd::config::RegistrationConfig {
            min_password_length: 1,
            ..Default::default()
        });
    ConnContext {
        server,
        limits: Limits::default(),
        max_line: 8704,
        registration_timeout: Duration::from_secs(5),
        max_clients_per_ip: 100,
        sendq_lines: 1024,
        recv_burst: 200,
        recv_rate: 200,
        recv_queue: 256,
        ping_interval: Duration::from_secs(120),
    }
}

/// Read lines until one contains `needle`, returning everything read.
async fn read_until<R: AsyncBufReadExt + Unpin>(reader: &mut R, needle: &str) -> String {
    let mut acc = String::new();
    loop {
        let mut line = String::new();
        let n = tokio::time::timeout(Duration::from_secs(3), reader.read_line(&mut line))
            .await
            .unwrap_or_else(|_| panic!("timed out waiting for {needle:?}; got:\n{acc}"))
            .expect("read error");
        assert!(n != 0, "EOF before finding {needle:?}; got:\n{acc}");
        acc.push_str(&line);
        if line_matches(&line, needle) {
            return acc;
        }
    }
}

/// Whether `line` is what `needle` waits for. A bare three-digit needle is a
/// numeric and must be the line's command — a substring match would also hit
/// timestamps (`317 RPL_WHOISIDLE` carries a Unix signon time, which contains
/// e.g. "318" for ~17 minutes at a time). Anything else is a substring match.
fn line_matches(line: &str, needle: &str) -> bool {
    if needle.len() == 3 && needle.bytes().all(|b| b.is_ascii_digit()) {
        let mut words = line.split_ascii_whitespace();
        let mut word = words.next();
        if word.is_some_and(|w| w.starts_with('@')) {
            word = words.next();
        }
        if word.is_some_and(|w| w.starts_with(':')) {
            word = words.next();
        }
        return word == Some(needle);
    }
    line.contains(needle)
}

/// A test client connected to the server over a duplex stream.
struct Conn {
    writer: WriteHalf<DuplexStream>,
    reader: BufReader<ReadHalf<DuplexStream>>,
    _task: tokio::task::JoinHandle<()>,
}

impl Conn {
    fn spawn(ctx: ConnContext, port: u16) -> Self {
        Self::spawn_with(ctx, port, false)
    }

    /// Like [`Conn::spawn`], with an explicit TLS-secured flag (sts tests).
    fn spawn_with(ctx: ConnContext, port: u16, secure: bool) -> Self {
        Self::spawn_from(ctx, &format!("127.0.0.1:{port}"), secure)
    }

    /// Like [`Conn::spawn`], from an arbitrary source address.
    fn spawn_from(ctx: ConnContext, peer: &str, secure: bool) -> Self {
        Self::spawn_tls(ctx, peer, None, secure, None)
    }

    /// Like [`Conn::spawn_from`], with what TLS said about the client: the
    /// fingerprint of its certificate and the key exchange.
    fn spawn_tls(
        ctx: ConnContext,
        peer: &str,
        certificate: Option<&str>,
        secure: bool,
        kx: Option<&str>,
    ) -> Self {
        let (client, server) = tokio::io::duplex(64 * 1024);
        let peer = peer.parse().unwrap();
        let (certificate, kx) = (certificate.map(str::to_owned), kx.map(str::to_owned));
        let task = tokio::spawn(ferrixd::connection::serve(
            server,
            peer,
            ctx,
            certificate,
            secure,
            kx,
        ));
        let (rd, writer) = tokio::io::split(client);
        Self {
            writer,
            reader: BufReader::new(rd),
            _task: task,
        }
    }

    async fn send(&mut self, line: &str) {
        self.writer.write_all(line.as_bytes()).await.unwrap();
        self.writer.write_all(b"\r\n").await.unwrap();
    }

    async fn expect(&mut self, needle: &str) -> String {
        read_until(&mut self.reader, needle).await
    }

    /// Round-trip a PING and return everything received before its PONG —
    /// lets a test assert that something was *not* delivered.
    async fn sync(&mut self) -> String {
        self.send("PING :sync-barrier").await;
        self.expect("sync-barrier").await
    }

    /// Complete registration and wait for the welcome numeric.
    async fn register(&mut self, nick: &str) -> String {
        self.send(&format!("NICK {nick}")).await;
        self.send(&format!("USER {nick} 0 * :Real {nick}")).await;
        self.expect("001").await
    }

    /// Register while negotiating the given space-separated capabilities.
    async fn register_caps(&mut self, nick: &str, caps: &str) -> String {
        self.send(&format!("CAP REQ :{caps}")).await;
        self.expect("ACK").await;
        self.send(&format!("NICK {nick}")).await;
        self.send(&format!("USER {nick} 0 * :Real {nick}")).await;
        self.send("CAP END").await;
        self.expect("001").await
    }
}

#[tokio::test]
async fn registration_yields_welcome_burst() {
    let mut alice = Conn::spawn(test_context(), 1001);
    let welcome = alice.register("alice").await;
    assert!(welcome.contains("001"), "no RPL_WELCOME: {welcome}");
    assert!(
        welcome.contains("Welcome to the TestNet Network, alice!~alice@127.0.0.1"),
        "unexpected welcome text: {welcome}"
    );
    // The rest of the burst (004 MYINFO, 005 ISUPPORT — now several lines) follows.
    let isupport = alice.expect("CASEMAPPING=ascii").await;
    assert!(
        isupport.contains("CASEMAPPING=ascii"),
        "no ISUPPORT: {isupport}"
    );
}

#[tokio::test]
async fn two_clients_can_chat_in_a_channel() {
    let ctx = test_context();
    let mut alice = Conn::spawn(ctx.clone(), 2001);
    let mut bob = Conn::spawn(ctx.clone(), 2002);
    alice.register("alice").await;
    bob.register("bob").await;

    // Alice creates the channel (becomes op) and sees her own JOIN + NAMES.
    alice.send("JOIN #room").await;
    let names = alice.expect("End of /NAMES").await;
    assert!(names.contains("@alice"), "creator should be op: {names}");

    // Bob joins; Alice must observe Bob's JOIN.
    bob.send("JOIN #room").await;
    bob.expect("End of /NAMES").await;
    let seen = alice.expect("JOIN").await;
    assert!(seen.contains("bob"), "alice did not see bob join: {seen}");

    // Alice speaks; Bob receives it, Alice does not get an echo.
    alice.send("PRIVMSG #room :hello bob").await;
    let msg = bob.expect("hello bob").await;
    assert!(msg.contains("PRIVMSG #room"), "bad delivery: {msg}");
    assert!(
        msg.contains(":alice!~alice@127.0.0.1"),
        "missing source prefix: {msg}"
    );
}

#[tokio::test]
async fn part_and_quit_are_broadcast() {
    let ctx = test_context();
    let mut alice = Conn::spawn(ctx.clone(), 3001);
    let mut bob = Conn::spawn(ctx.clone(), 3002);
    alice.register("alice").await;
    bob.register("bob").await;
    alice.send("JOIN #room").await;
    alice.expect("End of /NAMES").await;
    bob.send("JOIN #room").await;
    bob.expect("End of /NAMES").await;
    alice.expect("JOIN").await; // bob's join

    // Bob parts; Alice sees the PART.
    bob.send("PART #room :bye").await;
    let part = alice.expect("PART").await;
    assert!(part.contains("bob"), "no PART broadcast: {part}");

    // Bob rejoins then quits; Alice sees the QUIT.
    bob.send("JOIN #room").await;
    alice.expect("JOIN").await;
    bob.send("QUIT :leaving").await;
    let quit = alice.expect("QUIT").await;
    assert!(quit.contains("bob"), "no QUIT broadcast: {quit}");
    assert!(quit.contains("leaving"), "quit reason missing: {quit}");
}

#[tokio::test]
async fn duplicate_nick_is_refused() {
    let ctx = test_context();
    let mut alice = Conn::spawn(ctx.clone(), 4001);
    alice.register("alice").await;

    let mut clash = Conn::spawn(ctx.clone(), 4002);
    clash.send("NICK alice").await;
    clash.send("USER x 0 * :X").await;
    let err = clash.expect("433").await;
    assert!(err.contains("alice"), "expected ERR_NICKNAMEINUSE: {err}");
}

#[tokio::test]
async fn channel_op_can_set_topic_but_others_cannot() {
    let ctx = test_context();
    let mut alice = Conn::spawn(ctx.clone(), 5001);
    let mut bob = Conn::spawn(ctx.clone(), 5002);
    alice.register("alice").await;
    bob.register("bob").await;
    alice.send("JOIN #room").await;
    alice.expect("End of /NAMES").await;
    bob.send("JOIN #room").await;
    bob.expect("End of /NAMES").await;
    alice.expect("JOIN").await;

    // Alice (op) sets the topic; both see the TOPIC broadcast.
    alice.send("TOPIC #room :welcome all").await;
    let t = bob.expect("TOPIC").await;
    assert!(t.contains("welcome all"), "topic not broadcast: {t}");

    // Bob (not op, +t default) is refused.
    bob.send("TOPIC #room :hijack").await;
    let denied = bob.expect("482").await;
    assert!(
        denied.contains("#room"),
        "expected ERR_CHANOPRIVSNEEDED: {denied}"
    );
}

#[tokio::test]
async fn malformed_line_does_not_drop_connection() {
    let mut alice = Conn::spawn(test_context(), 6001);
    alice.register("alice").await;
    alice.send("@@@garbage nonsense").await;
    alice.send("PING :still-here").await;
    let pong = alice.expect("PONG").await;
    assert!(
        pong.contains("still-here"),
        "connection died after garbage: {pong}"
    );
}

#[tokio::test]
async fn tls_registration_end_to_end() {
    use tokio::net::{TcpListener, TcpStream};
    use tokio_rustls::TlsConnector;

    let tls_config = ferrixd::tls::build_server_config(&ferrixd::config::TlsConfig {
        cert: None,
        key: None,
        self_signed_dev: true,
        dev_hostnames: vec!["localhost".to_owned()],
        reload_interval_secs: 0,
        acme: None,
        hsts_max_age_secs: None,
        post_quantum: Default::default(),
    })
    .expect("server TLS config");
    // run_tls takes the hot-swappable holder (REHASH cert rotation).
    let shared_tls = ferrixd::tls::SharedServerTls::new(tls_config);

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let ctx = test_context();
    tokio::spawn(ferrixd::listener::run_tls(
        listener,
        shared_tls,
        ctx,
        Duration::from_secs(5),
    ));

    let connector = TlsConnector::from(Arc::new(danger::client_config()));
    let tcp = TcpStream::connect(addr).await.unwrap();
    let domain = rustls::pki_types::ServerName::try_from("localhost").unwrap();
    let tls = connector.connect(domain, tcp).await.expect("handshake");
    let (rd, mut wr) = tokio::io::split(tls);
    let mut reader = BufReader::new(rd);

    wr.write_all(b"NICK secure\r\nUSER secure 0 * :Sec\r\n")
        .await
        .unwrap();
    let welcome = read_until(&mut reader, "001").await;
    assert!(welcome.contains("secure"), "no welcome over TLS: {welcome}");
}

#[tokio::test]
async fn cap_negotiation_gates_registration() {
    let mut c = Conn::spawn(test_context(), 7001);
    c.send("CAP LS 302").await;
    let ls = c.expect(" LS :").await;
    assert!(ls.contains("sasl=PLAIN,EXTERNAL"), "no sasl in LS: {ls}");
    assert!(ls.contains("server-time"), "no server-time in LS: {ls}");

    c.send("CAP REQ :server-time echo-message").await;
    let ack = c.expect("ACK").await;
    assert!(ack.contains("server-time"), "REQ not ACKed: {ack}");

    // NICK+USER arrive but registration must wait for CAP END.
    c.send("NICK alice").await;
    c.send("USER alice 0 * :Alice").await;
    c.send("CAP END").await;
    let welcome = c.expect("001").await;
    assert!(
        welcome.contains("alice"),
        "no welcome after CAP END: {welcome}"
    );
}

#[tokio::test]
async fn unknown_cap_is_naked() {
    let mut c = Conn::spawn(test_context(), 7011);
    c.send("CAP REQ :server-time bogus-cap").await;
    let nak = c.expect("NAK").await;
    assert!(nak.contains("bogus-cap"), "unknown cap should NAK: {nak}");
}

#[tokio::test]
async fn server_time_and_echo_message() {
    let ctx = test_context();
    let mut a = Conn::spawn(ctx.clone(), 7101);
    let mut b = Conn::spawn(ctx.clone(), 7102);

    a.send("CAP REQ :server-time echo-message").await;
    a.expect("ACK").await;
    a.send("NICK alice").await;
    a.send("USER alice 0 * :A").await;
    a.send("CAP END").await;
    a.expect("001").await;

    b.register("bob").await;

    a.send("JOIN #r").await;
    a.expect("End of /NAMES").await;
    b.send("JOIN #r").await;
    b.expect("End of /NAMES").await;
    a.expect("JOIN").await; // bob joined

    a.send("PRIVMSG #r :hi").await;
    // Alice has echo-message + server-time: she gets her own message, tagged.
    let echo = a.expect("PRIVMSG").await;
    assert!(echo.contains("@time="), "no server-time on echo: {echo}");
    // Bob negotiated nothing: he gets the message without tags.
    let recv = b.expect("PRIVMSG").await;
    assert!(
        !recv.contains("@time="),
        "bob should not get server-time: {recv}"
    );
    assert!(recv.contains(":alice!"), "missing source: {recv}");
}

#[tokio::test]
async fn sasl_plain_login_then_whois_account() {
    let mut c = Conn::spawn(test_context_with_account("alice", pw("hunter2")), 7201);
    c.send("CAP REQ :sasl").await;
    c.expect("ACK").await;
    c.send("AUTHENTICATE PLAIN").await;
    c.expect("AUTHENTICATE +").await;
    c.send(&format!(
        "AUTHENTICATE {}",
        plain_payload("alice", pw("hunter2"))
    ))
    .await;
    let ok = c.expect("903").await;
    assert!(ok.contains("900"), "no RPL_LOGGEDIN: {ok}");

    c.send("NICK alice").await;
    c.send("USER alice 0 * :Alice").await;
    c.send("CAP END").await;
    c.expect("001").await;

    c.send("WHOIS alice").await;
    let whois = c.expect("End of /WHOIS").await;
    assert!(whois.contains("330"), "no RPL_WHOISACCOUNT: {whois}");
}

#[tokio::test]
async fn sasl_plain_wrong_password_fails() {
    let mut c = Conn::spawn(test_context_with_account("alice", pw("hunter2")), 7211);
    c.send("CAP REQ :sasl").await;
    c.expect("ACK").await;
    c.send("AUTHENTICATE PLAIN").await;
    c.expect("AUTHENTICATE +").await;
    c.send(&format!(
        "AUTHENTICATE {}",
        plain_payload("alice", pw("wrong"))
    ))
    .await;
    let fail = c.expect("904").await;
    assert!(fail.contains("904"), "expected ERR_SASLFAIL: {fail}");
}

#[tokio::test]
async fn sasl_reauthenticate_mid_session_switches_account() {
    // Two accounts on one server: alice logs in during registration, then
    // re-authenticates as bob after registration (IRCv3 SASL 3.2 reauth).
    let ctx = test_context_with_account("alice", pw("pw-alice"));
    ctx.server
        .accounts
        .set_password("bob", pw("pw-bob"))
        .unwrap();
    let mut c = Conn::spawn(ctx, 7221);

    c.send("CAP REQ :sasl").await;
    c.expect("ACK").await;
    c.send("AUTHENTICATE PLAIN").await;
    c.expect("AUTHENTICATE +").await;
    c.send(&format!(
        "AUTHENTICATE {}",
        plain_payload("alice", pw("pw-alice"))
    ))
    .await;
    c.expect("903").await;
    c.send("NICK alice").await;
    c.send("USER alice 0 * :Alice").await;
    c.send("CAP END").await;
    c.expect("001").await;

    // Mid-session: re-authenticate as bob without reconnecting.
    c.send("AUTHENTICATE PLAIN").await;
    c.expect("AUTHENTICATE +").await;
    c.send(&format!(
        "AUTHENTICATE {}",
        plain_payload("bob", pw("pw-bob"))
    ))
    .await;
    let ok = c.expect("903").await;
    assert!(ok.contains("900"), "no RPL_LOGGEDIN on reauth: {ok}");
    assert!(ok.contains("bob"), "reauth did not report bob: {ok}");

    // WHOIS now reflects the new account.
    c.send("WHOIS alice").await;
    let whois = c.expect("End of /WHOIS").await;
    assert!(whois.contains("330"), "no RPL_WHOISACCOUNT: {whois}");
    assert!(
        whois.contains("bob"),
        "WHOIS still shows old account: {whois}"
    );
}

#[tokio::test]
async fn sasl_reauthenticate_failure_keeps_existing_login() {
    // A failed mid-session reauth must leave the original login untouched.
    let ctx = test_context_with_account("alice", pw("pw-alice"));
    ctx.server
        .accounts
        .set_password("bob", pw("pw-bob"))
        .unwrap();
    let mut c = Conn::spawn(ctx, 7222);

    c.send("CAP REQ :sasl").await;
    c.expect("ACK").await;
    c.send("AUTHENTICATE PLAIN").await;
    c.expect("AUTHENTICATE +").await;
    c.send(&format!(
        "AUTHENTICATE {}",
        plain_payload("alice", pw("pw-alice"))
    ))
    .await;
    c.expect("903").await;
    c.send("NICK alice").await;
    c.send("USER alice 0 * :Alice").await;
    c.send("CAP END").await;
    c.expect("001").await;

    // Wrong password for bob: the attempt fails.
    c.send("AUTHENTICATE PLAIN").await;
    c.expect("AUTHENTICATE +").await;
    c.send(&format!(
        "AUTHENTICATE {}",
        plain_payload("bob", pw("wrong"))
    ))
    .await;
    c.expect("904").await;

    // The original alice login is still in effect.
    c.send("WHOIS alice").await;
    let whois = c.expect("End of /WHOIS").await;
    assert!(whois.contains("330"), "no RPL_WHOISACCOUNT: {whois}");
    // Validate the account parameter in the 330 reply line (not just presence of "alice").
    let account_line = whois
        .lines()
        .find(|line| line.contains(" 330 "))
        .expect("330 line missing");
    assert!(
        account_line.ends_with(" alice :is logged in as"),
        "WHOIS does not name alice as the account"
    );
}

#[tokio::test]
async fn extended_join_shows_account_and_realname() {
    let ctx = test_context_with_account("alice", pw("pw"));
    let mut a = Conn::spawn(ctx.clone(), 7301);
    a.send("CAP REQ :sasl").await;
    a.expect("ACK").await;
    a.send("AUTHENTICATE PLAIN").await;
    a.expect("AUTHENTICATE +").await;
    a.send(&format!(
        "AUTHENTICATE {}",
        plain_payload("alice", pw("pw"))
    ))
    .await;
    a.expect("903").await;
    a.send("NICK alice").await;
    a.send("USER alice 0 * :Alice Real").await;
    a.send("CAP END").await;
    a.expect("001").await;

    let mut b = Conn::spawn(ctx.clone(), 7302);
    b.send("CAP REQ :extended-join").await;
    b.expect("ACK").await;
    b.send("NICK bob").await;
    b.send("USER bob 0 * :Bob").await;
    b.send("CAP END").await;
    b.expect("001").await;
    b.send("JOIN #r").await;
    b.expect("End of /NAMES").await;

    // Alice joins; Bob (extended-join) sees her account and realname.
    a.send("JOIN #r").await;
    a.expect("End of /NAMES").await;
    let seen = b.expect("JOIN").await;
    assert!(
        seen.contains("alice :Alice Real"),
        "extended-join missing account/realname: {seen}"
    );
}

#[tokio::test]
async fn excess_flood_disconnects() {
    let mut ctx = test_context();
    ctx.recv_burst = 5;
    ctx.recv_rate = 1;
    ctx.recv_queue = 20;
    let mut c = Conn::spawn(ctx, 7401);
    c.register("alice").await;

    for i in 0..40 {
        c.send(&format!("PING :{i}")).await;
    }
    let got = c.expect("Excess Flood").await;
    assert!(got.contains("Excess Flood"), "flood not throttled: {got}");
}

#[tokio::test]
async fn kick_removes_member_and_broadcasts() {
    let ctx = test_context();
    let mut a = Conn::spawn(ctx.clone(), 8001);
    let mut b = Conn::spawn(ctx.clone(), 8002);
    a.register("alice").await;
    b.register("bob").await;
    a.send("JOIN #r").await;
    a.expect("End of /NAMES").await;
    b.send("JOIN #r").await;
    b.expect("End of /NAMES").await;
    a.expect("JOIN").await;

    a.send("KICK #r bob :behave").await;
    let kick = b.expect("KICK").await;
    assert!(kick.contains("bob") && kick.contains("behave"), "{kick}");

    // Bob is no longer a member: a channel message is now refused (+n).
    b.send("PRIVMSG #r :hi").await;
    let denied = b.expect("404").await;
    assert!(denied.contains("404"), "bob still in channel: {denied}");
}

/// A client that joins again as soon as it sees the KICK must not be taken
/// for a member still, whose JOIN needs no answer.
#[tokio::test]
async fn a_kicked_client_hears_of_it_once_it_is_out() {
    let ctx = test_context();
    // Alice's connection is held up below, which must not stop the others'.
    let own = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()
        .unwrap();
    let mut a = {
        let _own = own.enter();
        Conn::spawn(ctx.clone(), 8003)
    };
    let mut b = Conn::spawn(ctx.clone(), 8004);
    let mut c = Conn::spawn(ctx.clone(), 8005);
    for (conn, nick) in [(&mut a, "alice"), (&mut b, "bob"), (&mut c, "carol")] {
        conn.register(nick).await;
        conn.send("JOIN #r").await;
        conn.expect("End of /NAMES").await;
    }

    // Hold the KICK up just before it takes the member out.
    let (held, is_held) = std::sync::mpsc::channel();
    let (release, released) = std::sync::mpsc::channel::<()>();
    let server = ctx.server.clone();
    let holder = std::thread::spawn(move || {
        server.relay_ordered(|| {
            held.send(()).unwrap();
            let _ = released.recv();
        });
    });
    is_held.recv().unwrap();
    a.send("KICK #r bob").await;
    c.expect("KICK #r bob").await;
    let early = b.sync().await;
    release.send(()).unwrap();
    holder.join().unwrap();
    assert!(!early.contains("KICK"), "told too early: {early}");

    b.expect("KICK #r bob").await;
    b.send("JOIN #r").await;
    b.expect("End of /NAMES").await;
    own.shutdown_background();
}

#[tokio::test]
async fn invite_bypasses_invite_only() {
    let ctx = test_context();
    let mut a = Conn::spawn(ctx.clone(), 8101);
    let mut b = Conn::spawn(ctx.clone(), 8102);
    a.register("alice").await;
    b.register("bob").await;
    a.send("JOIN #r").await;
    a.expect("End of /NAMES").await;
    a.send("MODE #r +i").await;
    a.expect("MODE").await;

    // Bob is refused until invited.
    b.send("JOIN #r").await;
    assert!(b.expect("473").await.contains("473"), "expected +i refusal");

    a.send("INVITE bob #r").await;
    assert!(a.expect("341").await.contains("341"), "no RPL_INVITING");
    assert!(b.expect("INVITE").await.contains("#r"), "bob got no INVITE");

    b.send("JOIN #r").await;
    assert!(
        b.expect("End of /NAMES").await.contains("bob"),
        "invited bob could not join"
    );
}

#[tokio::test]
async fn channel_ban_blocks_join() {
    let ctx = test_context();
    let mut a = Conn::spawn(ctx.clone(), 8201);
    let mut b = Conn::spawn(ctx.clone(), 8202);
    a.register("alice").await;
    b.register("bob").await;
    a.send("JOIN #r").await;
    a.expect("End of /NAMES").await;
    a.send("MODE #r +b bob!*@*").await;
    a.expect("MODE").await;

    b.send("JOIN #r").await;
    let denied = b.expect("474").await;
    assert!(denied.contains("474"), "ban not enforced: {denied}");
}

#[tokio::test]
async fn a_banned_member_cannot_speak_until_voiced() {
    let ctx = test_context();
    let mut a = Conn::spawn(ctx.clone(), 8203);
    let mut b = Conn::spawn(ctx.clone(), 8204);
    // Alice takes message-tags, so a TAGMSG that got through would reach her.
    a.register_caps("alice", "message-tags").await;
    b.register("bob").await;
    a.send("JOIN #r").await;
    a.expect("End of /NAMES").await;
    b.send("JOIN #r").await;
    b.expect("End of /NAMES").await;
    a.expect("JOIN").await;
    a.send("MODE #r +b bob!*@*").await;
    b.expect("MODE #r +b").await;

    b.send("PRIVMSG #r :still here").await;
    let denied = b.expect("404").await;
    assert!(denied.contains("(+b)"), "{denied}");
    b.send("@+typing=active TAGMSG #r").await;
    b.expect("404").await;

    // Voice lifts it; so does an exception.
    a.send("MODE #r +v bob").await;
    b.expect("MODE #r +v").await;
    b.send("PRIVMSG #r :voiced").await;
    // Everything Alice got up to the voiced line: neither refused message.
    let seen = a.expect("voiced").await;
    assert!(!seen.contains("still here"), "{seen}");
    assert!(!seen.contains("TAGMSG"), "{seen}");
    a.send("MODE #r -v bob").await;
    b.expect("MODE #r -v").await;
    a.send("MODE #r +e bob!*@*").await;
    b.expect("MODE #r +e").await;
    b.send("PRIVMSG #r :excepted").await;
    a.expect("excepted").await;
}

#[tokio::test]
async fn oper_can_kill_a_user() {
    let ctx = test_context_with_oper("admin", pw("secret"));
    let mut a = Conn::spawn(ctx.clone(), 8301);
    let mut b = Conn::spawn(ctx.clone(), 8302);
    a.register("alice").await;
    b.register("bob").await;

    a.send(&format!("OPER admin {}", pw("secret"))).await;
    assert!(a.expect("381").await.contains("381"), "OPER failed");

    a.send("KILL bob :bad behaviour").await;
    let err = b.expect("ERROR").await;
    assert!(err.contains("Killed"), "bob not killed: {err}");
}

#[tokio::test]
async fn oper_kline_blocks_registration() {
    let ctx = test_context_with_oper("admin", pw("secret"));
    let mut a = Conn::spawn(ctx.clone(), 8401);
    a.register("alice").await;
    a.send(&format!("OPER admin {}", pw("secret"))).await;
    a.expect("381").await;
    a.send("KLINE bad!*@* :no bad clients").await;
    a.expect("Added K-Line").await;

    // A new client whose mask matches cannot register.
    let mut b = Conn::spawn(ctx.clone(), 8402);
    b.send("NICK bad").await;
    b.send("USER bad 0 * :Bad").await;
    let err = b.expect("ERROR").await;
    assert!(err.contains("K-Lined"), "K-Line not enforced: {err}");
}

#[tokio::test]
async fn chathistory_latest_returns_a_batch() {
    let ctx = test_context();
    let mut a = Conn::spawn(ctx.clone(), 9001);
    a.register("alice").await;
    a.send("JOIN #r").await;
    a.expect("End of /NAMES").await;
    a.send("PRIVMSG #r :first").await;
    a.send("PRIVMSG #r :second").await;
    a.send("PRIVMSG #r :third").await;

    let mut b = Conn::spawn(ctx.clone(), 9002);
    b.send("CAP REQ :batch draft/chathistory message-tags server-time")
        .await;
    b.expect("ACK").await;
    b.send("NICK bob").await;
    b.send("USER bob 0 * :Bob").await;
    b.send("CAP END").await;
    b.expect("001").await;
    b.send("JOIN #r").await;
    b.expect("End of /NAMES").await;

    b.send("CHATHISTORY LATEST #r * 10").await;
    let hist = b.expect("BATCH -").await;
    assert!(hist.contains("BATCH +"), "no batch open: {hist}");
    assert!(
        hist.contains("chathistory #r"),
        "wrong batch type/target: {hist}"
    );
    assert!(
        hist.contains("first") && hist.contains("second") && hist.contains("third"),
        "missing messages: {hist}"
    );
    assert!(hist.contains("msgid="), "no msgid tag: {hist}");
    assert!(
        hist.contains("@batch="),
        "no @batch tag on replayed messages: {hist}"
    );
}

#[tokio::test]
async fn live_message_carries_msgid() {
    let ctx = test_context();
    let mut a = Conn::spawn(ctx.clone(), 9101);
    a.register("alice").await;
    let mut b = Conn::spawn(ctx.clone(), 9102);
    b.send("CAP REQ :message-tags").await;
    b.expect("ACK").await;
    b.send("NICK bob").await;
    b.send("USER bob 0 * :B").await;
    b.send("CAP END").await;
    b.expect("001").await;
    a.send("JOIN #r").await;
    a.expect("End of /NAMES").await;
    b.send("JOIN #r").await;
    b.expect("End of /NAMES").await;
    a.expect("JOIN").await;

    a.send("PRIVMSG #r :hi bob").await;
    let recv = b.expect("PRIVMSG").await;
    assert!(recv.contains("msgid="), "no msgid on live message: {recv}");
}

#[tokio::test]
async fn chathistory_non_member_gets_standard_reply() {
    let mut a = Conn::spawn(test_context(), 9201);
    a.send("CAP REQ :standard-replies").await;
    a.expect("ACK").await;
    a.send("NICK alice").await;
    a.send("USER alice 0 * :A").await;
    a.send("CAP END").await;
    a.expect("001").await;

    a.send("CHATHISTORY LATEST #nope * 10").await;
    let fail = a.expect("FAIL").await;
    assert!(
        fail.contains("CHATHISTORY") && fail.contains("INVALID_TARGET"),
        "expected FAIL CHATHISTORY INVALID_TARGET: {fail}"
    );
}

#[tokio::test]
async fn metadata_set_get_list_on_self() {
    let mut a = Conn::spawn(test_context(), 9301);
    a.send("CAP REQ :draft/metadata-2 standard-replies").await;
    a.expect("ACK").await;
    a.send("NICK alice").await;
    a.send("USER alice 0 * :A").await;
    a.send("CAP END").await;
    a.expect("001").await;

    a.send("METADATA * SET display-name :Alice A").await;
    let set = a.expect("761").await;
    assert!(
        set.contains("display-name") && set.contains("Alice A"),
        "SET echo: {set}"
    );

    a.send("METADATA * GET display-name").await;
    assert!(a.expect("761").await.contains("Alice A"), "GET failed");

    a.send("METADATA * LIST").await;
    let list = a.sync().await;
    assert!(list.contains("display-name"), "LIST missing key: {list}");
}

#[tokio::test]
async fn metadata_on_channel_requires_op() {
    let ctx = test_context();
    let mut a = Conn::spawn(ctx.clone(), 9401);
    let mut b = Conn::spawn(ctx.clone(), 9402);
    a.register("alice").await; // creates #r as op
    b.send("CAP REQ :draft/metadata-2 standard-replies").await;
    b.expect("ACK").await;
    b.send("NICK bob").await;
    b.send("USER bob 0 * :B").await;
    b.send("CAP END").await;
    b.expect("001").await;
    a.send("JOIN #r").await;
    a.expect("End of /NAMES").await;
    b.send("JOIN #r").await;
    b.expect("End of /NAMES").await;

    // Bob (not op) cannot set channel metadata.
    b.send("METADATA #r SET url :http://x").await;
    let denied = b.expect("FAIL").await;
    assert!(
        denied.contains("KEY_NO_PERMISSION"),
        "non-op should be denied: {denied}"
    );
    // Also when removing a key that is not set: the permission check comes
    // first, so a non-op cannot probe which keys exist.
    b.send("METADATA #r SET topicurl").await;
    let denied = b.expect("FAIL").await;
    assert!(denied.contains("KEY_NO_PERMISSION"), "{denied}");

    // A secret channel's metadata is not shown to outsiders, who must not
    // even learn that it exists.
    a.send("JOIN #hidden").await;
    a.expect("End of /NAMES").await;
    a.send("MODE #hidden +s").await;
    a.expect("MODE").await;
    a.send("METADATA #hidden SET url :https://secret.example")
        .await;
    a.send("METADATA #hidden GET url").await;
    a.expect("secret.example").await;
    // Each reply read whole (through a PONG): a denial followed by the
    // value would still leak it.
    b.send("METADATA #hidden GET url").await;
    let hidden = b.expect("FAIL").await + &b.sync().await;
    assert!(
        hidden.contains("INVALID_TARGET") && !hidden.contains("secret.example"),
        "{hidden}"
    );
    b.send("METADATA #hidden LIST").await;
    let listed = b.expect("FAIL").await + &b.sync().await;
    assert!(
        listed.contains("INVALID_TARGET") && !listed.contains("secret.example"),
        "{listed}"
    );
    // Nor its modes or ban list.
    a.send("MODE #hidden +b evil!*@*").await;
    a.expect("MODE #hidden +b").await;
    for query in ["MODE #hidden", "MODE #hidden b", "MODE #hidden +o bob"] {
        b.send(query).await;
        // Through the barrier: a later line must not leak either.
        let reply = b.expect("#hidden").await + &b.sync().await;
        // Neither the mode list (324), the ban list (367/368) nor a mode
        // change may come with the denial.
        assert!(
            reply.contains(" 403 ")
                && !reply.contains("evil")
                && ![" 324 ", " 367 ", " 368 ", " MODE #hidden "]
                    .iter()
                    .any(|leak| reply.contains(leak)),
            "{query}: {reply}"
        );
    }
    // Nor its topic.
    a.send("TOPIC #hidden :plans for the heist").await;
    a.expect("TOPIC #hidden").await;
    b.send("TOPIC #hidden").await;
    let topic = b.expect("#hidden").await + &b.sync().await;
    assert!(
        topic.contains(" 403 ") && !topic.contains("heist"),
        "{topic}"
    );
}

#[tokio::test]
async fn labeled_response_tags_the_reply() {
    let mut a = Conn::spawn(test_context(), 9501);
    a.send("CAP REQ :labeled-response").await;
    a.expect("ACK").await;
    a.send("NICK alice").await;
    a.send("USER alice 0 * :A").await;
    a.send("CAP END").await;
    a.expect("001").await;

    a.send("@label=abc WHOIS alice").await;
    let resp = a.expect("label=abc").await;
    assert!(resp.contains("label=abc"), "response not labeled: {resp}");
}

#[tokio::test]
async fn list_shows_public_channels() {
    let ctx = test_context();
    let mut a = Conn::spawn(ctx.clone(), 9601);
    a.register("alice").await;
    a.send("JOIN #public").await;
    a.expect("End of /NAMES").await;
    a.send("LIST").await;
    let list = a.expect("323").await;
    assert!(
        list.contains("#public") && list.contains(" 322 "),
        "bad LIST: {list}"
    );
}

#[tokio::test]
async fn isupport_advertises_expanded_tokens() {
    let mut a = Conn::spawn(test_context(), 9750);
    a.register("alice").await;
    // ISUPPORT spans several 005 lines; NETWORK= is the last token, so reading up
    // to it captures every chunk.
    let isupport = a.expect("NETWORK=").await;
    for token in [
        "MODES=",
        "CHANLIMIT=#&+:",
        "CHANTYPES=#&+",
        "UTF8ONLY",
        "CHATHISTORY=",
        "SAFELIST",
        "EXTBAN=~,a",
    ] {
        assert!(
            isupport.contains(token),
            "ISUPPORT missing {token}: {isupport}"
        );
    }
    // Pushed after NETWORK=, possibly on a later 005 line.
    if !isupport.contains("ferrix.chat/MULTILINE-COST=0.1") {
        a.expect("ferrix.chat/MULTILINE-COST=0.1").await;
    }
}

#[tokio::test]
async fn info_and_query_commands_respond() {
    let ctx = test_context();
    let mut a = Conn::spawn(ctx.clone(), 9801);
    a.register("alice").await;

    a.send("VERSION").await;
    a.expect(" 351 ").await;
    a.send("TIME").await;
    a.expect(" 391 ").await;
    a.send("ADMIN").await;
    a.expect(" 259 ").await;
    a.send("INFO").await;
    a.expect(" 374 ").await;

    a.send("USERHOST alice").await;
    let uh = a.expect(" 302 ").await;
    assert!(uh.contains("alice=+"), "bad USERHOST: {uh}");

    a.send("ISON alice bob").await;
    let ison = a.expect(" 303 ").await;
    assert!(
        ison.contains("alice") && !ison.contains("bob"),
        "bad ISON: {ison}"
    );
}

#[tokio::test]
async fn channel_limit_is_enforced() {
    // A context with a tiny per-client channel cap.
    let server = Server::new(ServerInfo {
        name: "irc.test".to_owned(),
        sid: "42T".to_owned(),
        network: "TestNet".to_owned(),
        description: "test server".into(),
        icon: None,
        version: "ferrixd-test".to_owned(),
        created: "c".to_owned(),
        casemapping: CaseMapping::Ascii,
        chantypes: "#&+".to_owned(),
        motd: Vec::new(),
        history_len: 500,
        history_max_targets: 50_000,
        max_channels: 2,
        cloak_key: None,
        sts: None,
    });
    let ctx = ConnContext {
        server,
        limits: Limits::default(),
        max_line: 8704,
        registration_timeout: Duration::from_secs(5),
        max_clients_per_ip: 100,
        sendq_lines: 1024,
        recv_burst: 200,
        recv_rate: 200,
        recv_queue: 256,
        ping_interval: Duration::from_secs(120),
    };
    let mut a = Conn::spawn(ctx, 9820);
    a.register("alice").await;
    a.send("JOIN #a").await;
    a.expect("End of /NAMES").await;
    a.send("JOIN #b").await;
    a.expect("End of /NAMES").await;
    // The third join exceeds the cap → ERR_TOOMANYCHANNELS (405).
    a.send("JOIN #c").await;
    let err = a.expect(" 405 ").await;
    assert!(err.contains("#c"), "expected ERR_TOOMANYCHANNELS: {err}");
}

#[tokio::test]
async fn whox_returns_requested_fields() {
    let ctx = test_context();
    let mut a = Conn::spawn(ctx.clone(), 9940);
    a.register("alice").await;
    a.send("JOIN #w").await;
    a.expect("End of /NAMES").await;

    // WHOX: querytype 42, fields t,c,u,h,n,f,a,r.
    a.send("WHO #w %tcuhnfar,42").await;
    let r = a.expect(" 354 ").await;
    assert!(r.contains(" 42 "), "querytype not echoed: {r}");
    assert!(
        r.contains("#w") && r.contains("alice"),
        "WHOX fields missing: {r}"
    );
    a.expect(" 315 ").await; // End of WHO

    // Legacy WHO (no %) still returns the classic 352.
    a.send("WHO #w").await;
    let legacy = a.expect(" 352 ").await;
    assert!(legacy.contains("alice"), "legacy WHO broken: {legacy}");
}

#[tokio::test]
async fn who_mask_respects_invisibility() {
    let ctx = test_context();
    let mut a = Conn::spawn(ctx.clone(), 9944);
    a.register("alice").await;
    let mut b = Conn::spawn(ctx.clone(), 9945);
    b.register("bobby").await;

    // A mask WHO finds bobby by glob; `WHO 0` lists everyone visible.
    a.send("WHO bob*").await;
    let masked = a.expect(" 315 ").await;
    assert!(masked.contains("bobby"), "mask WHO missed bobby: {masked}");
    a.send("WHO 0").await;
    let all = a.expect(" 315 ").await;
    assert!(
        all.contains("alice") && all.contains("bobby"),
        "WHO 0 incomplete: {all}"
    );

    // Once bobby goes invisible (+i), a stranger no longer sees him…
    b.send("MODE bobby +i").await;
    b.expect("MODE").await;
    a.send("WHO bob*").await;
    let hidden = a.expect(" 315 ").await;
    assert!(
        !hidden.contains("bobby"),
        "invisible user leaked through mask WHO: {hidden}"
    );

    // …but sharing a channel makes him visible again.
    a.send("JOIN #shared").await;
    a.expect("End of /NAMES").await;
    b.send("JOIN #shared").await;
    b.expect("End of /NAMES").await;
    a.send("WHO bob*").await;
    let shared = a.expect(" 315 ").await;
    assert!(
        shared.contains("bobby"),
        "co-member hidden despite shared channel: {shared}"
    );
}

#[tokio::test]
async fn monitor_notifies_on_presence_change() {
    let ctx = test_context();
    let mut a = Conn::spawn(ctx.clone(), 9920);
    a.register("alice").await;

    // Monitor bob while he is offline → RPL_MONOFFLINE (731).
    a.send("MONITOR + bob").await;
    let off = a.expect(" 731 ").await;
    assert!(off.contains("bob"), "expected MONOFFLINE: {off}");

    // Bob connects → alice gets RPL_MONONLINE (730) with his mask.
    let mut b = Conn::spawn(ctx.clone(), 9921);
    b.register("bob").await;
    let on = a.expect(" 730 ").await;
    assert!(on.contains("bob!"), "expected MONONLINE with mask: {on}");

    // MONITOR L lists him.
    a.send("MONITOR L").await;
    let l = a.expect(" 733 ").await; // RPL_ENDOFMONLIST, preceded by 732
    assert!(l.contains("bob"), "MONLIST missing bob: {l}");

    // Bob quits → alice gets RPL_MONOFFLINE again.
    b.send("QUIT :bye").await;
    let off2 = a.expect(" 731 ").await;
    assert!(off2.contains("bob"), "expected MONOFFLINE on quit: {off2}");
}

#[tokio::test]
async fn ban_exception_overrides_ban() {
    let ctx = test_context();
    let mut op = Conn::spawn(ctx.clone(), 9900);
    let mut u = Conn::spawn(ctx.clone(), 9901);
    op.register("op").await;
    u.register("user").await;

    op.send("JOIN #x").await;
    op.expect("End of /NAMES").await;
    op.send("MODE #x +b *!*@*").await; // ban everyone
    op.expect("MODE #x").await;

    // The banned user cannot join.
    u.send("JOIN #x").await;
    u.expect(" 474 ").await; // ERR_BANNEDFROMCHAN

    // Add a matching +e exception; the same user can now join.
    op.send("MODE #x +e *!*@127.0.0.1").await;
    op.expect("MODE #x").await;
    // The exception list is readable.
    op.send("MODE #x e").await;
    let elist = op.expect(" 349 ").await;
    assert!(
        elist.contains("*!*@127.0.0.1"),
        "exception not listed: {elist}"
    );

    u.send("JOIN #x").await;
    u.expect("End of /NAMES").await; // success despite the +b
}

#[tokio::test]
async fn user_modes_and_wallops() {
    let ctx = test_context_with_oper("admin", pw("secret"));
    let mut op = Conn::spawn(ctx.clone(), 9880);
    let mut u = Conn::spawn(ctx.clone(), 9881);
    op.register("admin").await;
    u.register("user").await;

    // The user sets +i and +w, then queries their modes.
    u.send("MODE user +iw").await;
    let echo = u.expect("MODE user").await;
    assert!(echo.contains("+iw"), "unexpected umode echo: {echo}");
    u.send("MODE user").await;
    let umodeis = u.expect(" 221 ").await;
    assert!(
        umodeis.contains('i') && umodeis.contains('w'),
        "RPL_UMODEIS wrong: {umodeis}"
    );

    // An operator's WALLOPS reaches the +w user.
    op.send(&format!("OPER admin {}", pw("secret"))).await;
    op.expect("381").await;
    op.send("WALLOPS :maintenance in 5 minutes").await;
    let w = u.expect("WALLOPS").await;
    assert!(
        w.contains("maintenance in 5 minutes") && w.contains(":admin!"),
        "WALLOPS not delivered to +w user: {w}"
    );
}

#[tokio::test]
async fn tagmsg_relays_client_tags_only_to_message_tags_recipients() {
    let ctx = test_context();
    let mut a = Conn::spawn(ctx.clone(), 9840);
    let mut b = Conn::spawn(ctx.clone(), 9841);
    let mut c = Conn::spawn(ctx.clone(), 9842);
    a.register_caps("alice", "message-tags").await;
    b.register_caps("bob", "message-tags").await;
    c.register("carol").await; // no message-tags

    a.send("JOIN #tag").await;
    a.expect("End of /NAMES").await;
    b.send("JOIN #tag").await;
    b.expect("End of /NAMES").await;
    c.send("JOIN #tag").await;
    c.expect("End of /NAMES").await;

    a.send("@+typing=active TAGMSG #tag").await;
    let got = b.expect("TAGMSG").await;
    assert!(
        got.contains("+typing=active"),
        "bob missing client tag: {got}"
    );
    assert!(got.contains(":alice!"), "TAGMSG missing source: {got}");

    // Carol has no message-tags: she must not receive the TAGMSG. Prove it by
    // sending a normal message next — her next line must be the PRIVMSG.
    a.send("PRIVMSG #tag :hello").await;
    let carol_line = c.expect("hello").await;
    assert!(
        !carol_line.contains("TAGMSG"),
        "carol without message-tags received a TAGMSG: {carol_line}"
    );
}

#[tokio::test]
async fn account_notify_announces_login_to_capable_members() {
    let ctx = test_context();
    let mut a = Conn::spawn(ctx.clone(), 9860);
    let mut b = Conn::spawn(ctx.clone(), 9861);
    a.register("alice").await;
    b.register_caps("bob", "account-notify").await;

    a.send("JOIN #acc").await;
    a.expect("End of /NAMES").await;
    b.send("JOIN #acc").await;
    b.expect("End of /NAMES").await;
    a.expect("JOIN").await; // bob's join

    // Alice self-registers an account; bob (account-notify) is told.
    a.send("REGISTER * * s3cret").await;
    let acct = b.expect("ACCOUNT").await;
    assert!(
        acct.contains(":alice!") && acct.contains("ACCOUNT alice"),
        "bad ACCOUNT notification: {acct}"
    );
}

#[tokio::test]
async fn a_password_at_the_advertised_limit_fits_register() {
    let ctx = test_context();
    let mut a = Conn::spawn(ctx.clone(), 12203);
    a.register("alicepw").await;
    let password = "p".repeat(ferrixd::cap::MAX_PASSWORD_LEN);
    a.send(&format!("REGISTER alicepw * {password}")).await;
    let reply = a.expect("REGISTER").await;
    assert!(reply.contains("SUCCESS"), "{reply}");
}

#[tokio::test]
async fn secret_channel_membership_hidden_from_nonmembers() {
    let ctx = test_context();
    let mut alice = Conn::spawn(ctx.clone(), 9701);
    let mut bob = Conn::spawn(ctx.clone(), 9702);
    alice.register("alice").await;
    bob.register("bob").await;

    alice.send("JOIN #hush").await;
    alice.expect("End of /NAMES").await;
    alice.send("MODE #hush +s").await;
    alice.expect("MODE #hush").await;

    // A non-member NAMES must reveal nothing but the terminator (no 353, no nick).
    bob.send("NAMES #hush").await;
    let names = bob.expect(" 366 ").await;
    assert!(
        !names.contains("alice") && !names.contains(" 353 "),
        "secret channel leaked membership via NAMES: {names}"
    );

    // A non-member WHO must reveal nothing but the terminator (no 352, no nick).
    bob.send("WHO #hush").await;
    let who = bob.expect(" 315 ").await;
    assert!(
        !who.contains("alice") && !who.contains(" 352 "),
        "secret channel leaked membership via WHO: {who}"
    );

    // A member still sees the listing.
    alice.send("NAMES #hush").await;
    let seen = alice.expect(" 366 ").await;
    assert!(
        seen.contains("alice"),
        "member cannot see their own secret channel: {seen}"
    );
}

#[tokio::test]
async fn direct_message_history_is_recorded() {
    let ctx = test_context();
    let mut a = Conn::spawn(ctx.clone(), 9701);
    let mut b = Conn::spawn(ctx.clone(), 9702);
    a.register("alice").await;
    b.register("bob").await;
    a.send("PRIVMSG bob :hey bob").await;
    b.expect("hey bob").await;

    b.send("CAP REQ :batch draft/chathistory message-tags server-time")
        .await;
    b.expect("ACK").await;
    b.send("CHATHISTORY LATEST alice * 10").await;
    let hist = b.expect("BATCH -").await;
    assert!(hist.contains("hey bob"), "DM missing from history: {hist}");
}

#[tokio::test]
async fn dm_history_is_filed_by_identity_not_nick() {
    // A guest named "carol" chats with alice; later someone logs in to the
    // account "carol". The account must not see the guest's conversation.
    let ctx = test_context_with_account("carol", pw("pw"));
    let mut a = Conn::spawn(ctx.clone(), 9703);
    let mut guest = Conn::spawn(ctx.clone(), 9704);
    a.register("alice").await;
    guest.register("carol").await;
    guest.send("PRIVMSG alice :guest secret").await;
    a.expect("guest secret").await;
    guest.send("QUIT").await;
    guest.expect("ERROR").await;

    let mut owner = Conn::spawn(ctx.clone(), 9705);
    sasl_register(&mut owner, "carol", pw("pw"), "carol").await;
    owner
        .send("CAP REQ :batch draft/chathistory message-tags server-time")
        .await;
    owner.expect("ACK").await;
    owner.send("CHATHISTORY LATEST alice * 10").await;
    let hist = owner.expect("BATCH -").await;
    assert!(
        !hist.contains("guest secret"),
        "the account saw a guest's DMs: {hist}"
    );
    // alice, who took part, still has the conversation (under the guest).
    a.send("CAP REQ :batch draft/chathistory message-tags server-time")
        .await;
    a.expect("ACK").await;
    owner.send("PRIVMSG alice :hello as the account").await;
    a.expect("hello as the account").await;
    a.send("CHATHISTORY LATEST carol * 10").await;
    let hist = a.expect("BATCH -").await;
    assert!(hist.contains("hello as the account"), "{hist}");
    assert!(!hist.contains("guest secret"), "{hist}");
}

#[tokio::test]
async fn multiline_batch_is_delivered() {
    let ctx = test_context();
    let mut a = Conn::spawn(ctx.clone(), 9801);
    let mut b = Conn::spawn(ctx.clone(), 9802);
    a.register("alice").await;
    b.register("bob").await;
    a.send("JOIN #r").await;
    a.expect("End of /NAMES").await;
    b.send("JOIN #r").await;
    b.expect("End of /NAMES").await;
    a.expect("JOIN").await;

    a.send("CAP REQ :batch draft/multiline").await;
    a.expect("ACK").await;
    a.send("BATCH +ml draft/multiline #r").await;
    a.send("@batch=ml PRIVMSG #r :line one").await;
    a.send("@batch=ml PRIVMSG #r :line two").await;
    a.send("BATCH -ml").await;

    let got = b.expect("line two").await;
    assert!(
        got.contains("line one") && got.contains("line two"),
        "multiline not delivered: {got}"
    );
}

#[tokio::test]
async fn multiline_without_batch_arrives_as_plain_lines() {
    // A client that negotiated draft/multiline but not batch cannot read
    // a BATCH line, so it gets the message one line at a time.
    let ctx = test_context();
    let mut a = Conn::spawn(ctx.clone(), 12330);
    let mut b = Conn::spawn(ctx.clone(), 12331);
    a.register("alice").await;
    b.register("bob").await;
    b.send("CAP REQ :draft/multiline").await;
    b.expect("ACK").await;
    a.send("JOIN #r").await;
    a.expect("End of /NAMES").await;
    b.send("JOIN #r").await;
    b.expect("End of /NAMES").await;
    a.expect("JOIN").await;

    a.send("CAP REQ :batch draft/multiline").await;
    a.expect("ACK").await;
    a.send("BATCH +ml draft/multiline #r").await;
    a.send("@batch=ml PRIVMSG #r :line one").await;
    a.send("@batch=ml PRIVMSG #r :line two").await;
    a.send("BATCH -ml").await;
    a.send("BATCH +dm draft/multiline bob").await;
    a.send("@batch=dm PRIVMSG bob :direct one").await;
    a.send("@batch=dm PRIVMSG bob :direct two").await;
    a.send("BATCH -dm").await;

    let got = b.expect("direct two").await;
    assert!(
        got.contains("line one") && got.contains("line two") && got.contains("direct one"),
        "multiline not delivered: {got}"
    );
    assert!(!got.contains("BATCH"), "batch framing without batch: {got}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[expect(
    clippy::await_holding_lock,
    reason = "the test holds a history order while the server works around it"
)]
async fn a_multiline_batch_ends_under_its_channel_s_new_name() {
    // The channel is renamed after the batch's lines went out, before it is
    // committed: it is closed (and stored) under the new name.
    let ctx = test_context();
    // A new name whose order lock comes after the old one's: the rename then
    // holds the old name's while it waits for the new one's.
    let before = "#before";
    let after = (0..)
        .map(|i| format!("#after{i}"))
        .find(|name| {
            Server::history_order_stripe_of(name) > Server::history_order_stripe_of(before)
        })
        .expect("a later stripe");
    let caps = "batch draft/multiline draft/channel-rename message-tags";
    let mut op = Conn::spawn(ctx.clone(), 12334);
    let mut a = Conn::spawn(ctx.clone(), 12332);
    let mut b = Conn::spawn(ctx.clone(), 12333);
    op.register_caps("opal", caps).await;
    a.register_caps("alice", caps).await;
    b.register_caps("bob", caps).await;
    for conn in [&mut op, &mut a, &mut b] {
        conn.send(&format!("JOIN {before}")).await;
        conn.expect("End of /NAMES").await;
    }

    let held = ctx.server.history_order(&after);
    op.send(&format!("RENAME {before} {after}")).await;
    // The rename holds the old name's order, waiting for the new one's.
    wait_for("the rename to hold the old name", || {
        ctx.server.history_order_is_held(before)
    })
    .await;
    a.send(&format!("BATCH +ml draft/multiline {before}")).await;
    a.send(&format!("@batch=ml PRIVMSG {before} :line one"))
        .await;
    a.send("BATCH -ml").await;
    // Its lines went out; its commit waits for the old name's order. No
    // recipient can tell: a batch reaches them only once it is closed, and
    // a task woken by the blocked one may wait on its worker thread.
    wait_for("the batch's lines to go out", || {
        ctx.server.multiline_commits_waiting() == 1
    })
    .await;
    drop(held);

    // The batch is closed (its commit found the channel under its new
    // name), not dropped with its old one.
    let got = b.expect("BATCH -").await;
    assert!(got.contains(":line one"), "{got}");
    a.send("PING :done").await;
    let sender = a.expect("done").await;
    assert!(!sender.contains(" 401 "), "{sender}");
    let stored = ctx.server.history.latest(
        &ctx.server.fold(&after),
        &ferrixd::history::Selector::Latest,
        10,
        true,
    );
    assert!(
        stored
            .iter()
            .any(|m| m.text == "line one" && m.target == after),
        "not stored under the new name"
    );
}

/// A plugin that replaces every channel message with `len` bytes of `a`.
fn growing_plugin(len: usize) -> ferrixd::plugin::PluginHost {
    let wat_src = format!(
        r#"(module
          (import "ferrix" "set_text" (func $set_text (param i32 i32)))
          (memory (export "memory") 1)
          (data (i32.const 0) "{}")
          (global $next (mut i32) (i32.const 4096))
          (func (export "alloc") (param $size i32) (result i32)
            (local $p i32)
            (local.set $p (global.get $next))
            (global.set $next (i32.add (global.get $next) (local.get $size)))
            (local.get $p))
          (func (export "ferrix_on_message") (param i32 i32) (result i32)
            (call $set_text (i32.const 0) (i32.const {len}))
            (i32.const 0)))"#,
        "a".repeat(len)
    );
    let mut host = ferrixd::plugin::PluginHost::new(ferrixd::plugin::DEFAULT_FUEL);
    host.load_bytes("grower", &wat::parse_str(&wat_src).unwrap())
        .unwrap();
    host
}

#[tokio::test]
async fn a_plugin_rewrite_is_cut_to_fit_the_line() {
    // The longest text a plugin may set, for a long nick in a long channel:
    // the line it makes would pass 512 bytes; it is cut to fit, live, in a
    // multiline batch and on replay.
    let ctx = test_context();
    ctx.server.attach_plugins(growing_plugin(400));
    let nick = "n".repeat(30);
    let channel = format!("#{}", "c".repeat(49));
    let caps = "batch draft/multiline draft/chathistory server-time message-tags";
    let mut a = Conn::spawn(ctx.clone(), 12380);
    a.register_caps(&nick, caps).await;
    let mut b = Conn::spawn(ctx.clone(), 12381);
    b.register_caps("bob", caps).await;
    let mut plain = Conn::spawn(ctx.clone(), 12382);
    plain.register("carol").await;
    for conn in [&mut a, &mut b, &mut plain] {
        conn.send(&format!("JOIN {channel}")).await;
        conn.expect("End of /NAMES").await;
    }
    // A single message first, read on its own.
    a.send(&format!("PRIVMSG {channel} :short")).await;
    let single = plain.expect(&format!("PRIVMSG {channel} :")).await;
    let single = single + &plain.sync().await;
    b.expect(&format!("PRIVMSG {channel} :")).await;
    b.sync().await;
    a.send(&format!("BATCH +m draft/multiline {channel}")).await;
    a.send(&format!("@batch=m PRIVMSG {channel} :one")).await;
    a.send(&format!("@batch=m PRIVMSG {channel} :two")).await;
    a.send("BATCH -m").await;
    let live = b.expect("BATCH -").await;
    let fallback = plain.expect(&format!("PRIVMSG {channel} :")).await;
    let fallback = fallback + &plain.sync().await;
    b.send(&format!("CHATHISTORY LATEST {channel} * 10")).await;
    let replay = b.expect("BATCH -").await;
    let replay = replay + &b.sync().await;
    // The batch's two lines, each at least one piece.
    for (got, least) in [(&single, 1), (&live, 2), (&fallback, 2), (&replay, 2)] {
        let lines: Vec<&str> = got
            .split("\r\n")
            .filter(|l| l.contains(&format!("PRIVMSG {channel} :aaa")))
            .collect();
        assert!(lines.len() >= least, "{got}");
        for line in lines {
            // The line without its tags, and its CRLF.
            let body = if line.starts_with('@') {
                line.split_once(' ').map_or(line, |(_, rest)| rest)
            } else {
                line
            };
            assert!(body.len() + 2 <= 512, "{} bytes: {body}", body.len() + 2);
        }
    }
}

#[tokio::test]
async fn register_creates_and_logs_in_account() {
    let mut a = Conn::spawn(test_context(), 9901);
    a.register("alice").await;
    // An empty password would make an account anyone can log into.
    a.send("REGISTER * * :").await;
    let refused = a.expect("REGISTER").await;
    assert!(refused.contains("FAIL REGISTER WEAK_PASSWORD"), "{refused}");
    a.send("REGISTER * * s3cret").await;
    let reply = a.expect("REGISTER").await;
    assert!(
        reply.contains("SUCCESS") && reply.contains("alice"),
        "REGISTER failed: {reply}"
    );

    a.send("WHOIS alice").await;
    let whois = a.expect("End of /WHOIS").await;
    assert!(
        whois.contains("330"),
        "account not set after REGISTER: {whois}"
    );
}

#[tokio::test]
async fn whowas_remembers_departed_nicks() {
    let ctx = test_context();
    let mut ghost = Conn::spawn(ctx.clone(), 9911);
    ghost.register("casper").await;
    ghost.send("QUIT :gone").await;
    ghost.expect("ERROR").await;

    let mut a = Conn::spawn(ctx.clone(), 9912);
    a.register("alice").await;
    a.send("WHOWAS casper").await;
    let reply = a.expect("End of WHOWAS").await;
    assert!(reply.contains("314"), "no RPL_WHOWASUSER: {reply}");
    assert!(reply.contains("casper"), "wrong nick in WHOWAS: {reply}");

    a.send("WHOWAS nobody").await;
    let reply = a.expect("End of WHOWAS").await;
    assert!(reply.contains("406"), "no ERR_WASNOSUCHNICK: {reply}");
}

#[tokio::test]
async fn nick_change_records_whowas() {
    let ctx = test_context();
    let mut a = Conn::spawn(ctx.clone(), 9913);
    a.register("early").await;
    a.send("NICK late").await;
    a.expect("NICK").await;
    a.send("WHOWAS early").await;
    let reply = a.expect("End of WHOWAS").await;
    assert!(reply.contains("314"), "old nick not in WHOWAS: {reply}");
}

#[tokio::test]
async fn help_lists_topics_and_details() {
    let mut a = Conn::spawn(test_context(), 9921);
    a.register("alice").await;
    a.send("HELP").await;
    let index = a.expect("End of /HELP").await;
    assert!(index.contains("704"), "no RPL_HELPSTART: {index}");
    assert!(index.contains("JOIN"), "JOIN missing from index: {index}");

    a.send("HELPOP").await;
    assert!(a.expect("End of /HELP").await.contains(" 704 "));
    a.send("HELPOP nope").await;
    assert!(a.sync().await.contains(" 524 "));

    a.send("HELP JOIN").await;
    let topic = a.expect("End of /HELP").await;
    assert!(topic.contains("JOIN <#chan>"), "no JOIN usage: {topic}");

    a.send("HELP NOPE").await;
    let miss = a.expect("524").await;
    assert!(miss.contains("NOPE"), "524 lacks subject: {miss}");
}

#[tokio::test]
async fn links_lists_this_server() {
    let mut a = Conn::spawn(test_context(), 9931);
    a.register("alice").await;
    a.send("LINKS").await;
    let reply = a.expect("End of /LINKS").await;
    assert!(reply.contains("364"), "no RPL_LINKS row: {reply}");
    assert!(
        reply.contains("irc.test"),
        "self missing from LINKS: {reply}"
    );
}

#[tokio::test]
async fn stats_uptime_public_bans_gated() {
    let ctx = test_context_with_oper("admin", pw("secret"));
    let mut a = Conn::spawn(ctx.clone(), 9941);
    a.register("alice").await;

    a.send("STATS u").await;
    let uptime = a.expect("End of /STATS").await;
    assert!(uptime.contains("242"), "no RPL_STATSUPTIME: {uptime}");

    // K-Line listing requires oper.
    a.send("STATS k").await;
    let denied = a.expect("481").await;
    assert!(denied.contains("481"), "STATS k not gated: {denied}");

    a.send(&format!("OPER admin {}", pw("secret"))).await;
    a.expect("381").await;
    a.send("KLINE spam!*@* :flood").await;
    a.expect("Added K-Line").await;
    a.send("STATS k").await;
    let klines = a.expect("End of /STATS").await;
    assert!(
        klines.contains("216") && klines.contains("spam!*@*"),
        "K-Line missing from STATS k: {klines}"
    );
}

#[tokio::test]
async fn knock_notifies_channel_ops() {
    let ctx = test_context();
    let mut a = Conn::spawn(ctx.clone(), 9951);
    let mut b = Conn::spawn(ctx.clone(), 9952);
    a.register("alice").await;
    b.register("bob").await;

    a.send("JOIN #priv").await;
    a.expect("End of /NAMES").await;

    // Knocking on an open channel is refused.
    b.send("KNOCK #priv").await;
    let open = b.expect("713").await;
    assert!(open.contains("Channel is open"), "no ERR_CHANOPEN: {open}");

    a.send("MODE #priv +i").await;
    a.expect("+i").await;

    b.send("KNOCK #priv").await;
    let delivered = b.expect("711").await;
    assert!(
        delivered.contains("KNOCK has been delivered"),
        "no RPL_KNOCKDLVR: {delivered}"
    );
    let knock = a.expect("710").await;
    assert!(
        knock.contains("bob") && knock.contains("asked for an invite"),
        "op did not see the knock: {knock}"
    );

    // A second knock right after is throttled, from anyone.
    let mut c = Conn::spawn(ctx.clone(), 9953);
    c.register("carol").await;
    c.send("KNOCK #priv").await;
    c.expect(" 712 ").await;

    // A secret channel does not answer outsiders' knocks at all.
    a.send("MODE #priv +s").await;
    a.expect("+s").await;
    c.send("KNOCK #priv").await;
    c.expect(" 403 ").await;
}

#[tokio::test]
async fn invite_with_no_args_lists_pending_invites() {
    let ctx = test_context();
    let mut a = Conn::spawn(ctx.clone(), 9961);
    let mut b = Conn::spawn(ctx.clone(), 9962);
    a.register("alice").await;
    b.register("bob").await;

    a.send("JOIN #inner").await;
    a.expect("End of /NAMES").await;
    a.send("MODE #inner +i").await;
    a.expect("+i").await;
    a.send("INVITE bob #inner").await;
    b.expect("INVITE").await;

    b.send("INVITE").await;
    let list = b.expect("End of /INVITE list").await;
    assert!(list.contains("#inner"), "pending invite missing: {list}");
}

#[tokio::test]
async fn pass_gates_registration_when_configured() {
    let ctx = test_context();
    ctx.server.set_client_password(Some("letmein".to_owned()));

    // No PASS: refused with 464 and disconnected.
    let mut bad = Conn::spawn(ctx.clone(), 9971);
    bad.send("NICK eve").await;
    bad.send("USER eve 0 * :Eve").await;
    let refused = bad.expect("ERROR").await;
    assert!(refused.contains("464"), "no ERR_PASSWDMISMATCH: {refused}");

    // Correct PASS: registration completes.
    let mut good = Conn::spawn(ctx.clone(), 9972);
    good.send("PASS letmein").await;
    good.register("alice").await;
}

#[tokio::test]
async fn whois_shows_operator_and_kill_guards_servers() {
    let ctx = test_context_with_oper("admin", pw("secret"));
    let mut a = Conn::spawn(ctx.clone(), 9981);
    a.register("alice").await;
    a.send(&format!("OPER admin {}", pw("secret"))).await;
    a.expect("381").await;

    a.send("WHOIS alice").await;
    let whois = a.expect("End of /WHOIS").await;
    assert!(whois.contains("313"), "no RPL_WHOISOPERATOR: {whois}");

    a.send("KILL irc.test :nope").await;
    let guarded = a.expect("483").await;
    assert!(
        guarded.contains("can't kill a server"),
        "no ERR_CANTKILLSERVER: {guarded}"
    );
}

#[tokio::test]
async fn list_supports_elist_filters() {
    let ctx = test_context();
    let mut a = Conn::spawn(ctx.clone(), 9991);
    let mut b = Conn::spawn(ctx.clone(), 9992);
    a.register("alice").await;
    b.register("bob").await;

    a.send("JOIN #big").await;
    a.expect("End of /NAMES").await;
    b.send("JOIN #big").await;
    b.expect("End of /NAMES").await;
    a.send("JOIN #small").await;
    a.expect("End of /NAMES").await;

    // More than one member: only #big qualifies.
    a.send("LIST >1").await;
    let big = a.expect("End of /LIST").await;
    assert!(big.contains("#big"), "#big missing from LIST >1: {big}");
    assert!(!big.contains("#small"), "#small wrongly in LIST >1: {big}");

    // Name mask.
    a.send("LIST *mall").await;
    let small = a.expect("End of /LIST").await;
    assert!(
        small.contains("#small"),
        "#small missing from mask: {small}"
    );
    assert!(
        !small.contains("#big"),
        "#big wrongly in mask list: {small}"
    );

    // Negated mask.
    a.send("LIST !*mall").await;
    let notsmall = a.expect("End of /LIST").await;
    assert!(
        notsmall.contains("#big"),
        "#big missing from !mask: {notsmall}"
    );
    assert!(
        !notsmall.contains("#small"),
        "#small wrongly in !mask list: {notsmall}"
    );
}

#[tokio::test]
async fn statusmsg_reaches_only_prefixed_members() {
    let ctx = test_context();
    let mut op = Conn::spawn(ctx.clone(), 9901);
    let mut plain = Conn::spawn(ctx.clone(), 9902);
    let mut sender = Conn::spawn(ctx.clone(), 9903);
    op.register("opal").await;
    plain.register("pat").await;
    sender.register("sam").await;

    // opal creates the channel (and is op); pat and sam join unprefixed.
    op.send("JOIN #status").await;
    op.expect("End of /NAMES").await;
    plain.send("JOIN #status").await;
    plain.expect("End of /NAMES").await;
    sender.send("JOIN #status").await;
    sender.expect("End of /NAMES").await;
    op.expect("sam").await; // both joins observed

    sender.send("PRIVMSG @#status :ops only").await;
    let got = op.expect("ops only").await;
    assert!(
        got.contains("@#status"),
        "STATUSMSG target rewritten: {got}"
    );

    // The unprefixed member must not see it; the next line it reads is the
    // regular channel message sent afterwards.
    sender.send("PRIVMSG #status :for everyone").await;
    let next = plain.expect("PRIVMSG").await;
    assert!(
        next.contains("for everyone") && !next.contains("ops only"),
        "statusmsg leaked to unprefixed member: {next}"
    );
}

// ------------------------------------------------------------- new caps ---

#[tokio::test]
async fn sts_is_advertised_per_connection_security() {
    let mut ctx = test_context();
    let mut info = ctx.server.info.clone();
    info.sts = Some(ferrixd::config::StsConfig {
        port: 6697,
        duration: 300,
        preload: true,
    });
    ctx.server = Server::new(info);

    // A plaintext connection is told the TLS port to upgrade to.
    let mut plain = Conn::spawn(ctx.clone(), 9911);
    plain.send("CAP LS 302").await;
    let ls = plain.expect(" LS :").await;
    assert!(ls.contains("sts=port=6697"), "no sts upgrade token: {ls}");

    // A TLS connection is told to persist the policy.
    let mut secure = Conn::spawn_with(ctx.clone(), 9912, true);
    secure.send("CAP LS 302").await;
    let ls = secure.expect(" LS :").await;
    assert!(
        ls.contains("sts=duration=300,preload"),
        "no sts duration token: {ls}"
    );
    // sts must not be REQable.
    secure.send("CAP REQ :sts").await;
    secure.expect("NAK").await;
}

#[tokio::test]
async fn extended_monitor_forwards_away_and_account_events() {
    let ctx = test_context();
    let mut watcher = Conn::spawn(ctx.clone(), 9921);
    let mut target = Conn::spawn(ctx.clone(), 9922);
    watcher
        .register_caps("watcher", "extended-monitor away-notify setname")
        .await;
    target.register("tara").await;

    watcher.send("MONITOR + tara").await;
    watcher.expect("730").await; // RPL_MONONLINE — tara is online

    // No shared channel — only extended-monitor can deliver these.
    target.send("AWAY :fishing").await;
    let away = watcher.expect("AWAY").await;
    assert!(
        away.contains(":tara!~tara@127.0.0.1 AWAY :fishing"),
        "watcher did not get AWAY: {away}"
    );

    target.send("SETNAME :Tara Renamed").await;
    let setname = watcher.expect("SETNAME").await;
    assert!(
        setname.contains("SETNAME :Tara Renamed"),
        "watcher did not get SETNAME: {setname}"
    );
}

#[tokio::test]
async fn read_marker_is_monotonic_and_replies() {
    let ctx = test_context();
    let mut alice = Conn::spawn(ctx.clone(), 9931);
    alice.register_caps("alice", "draft/read-marker").await;

    // Unset marker reads back as `*`.
    alice.send("MARKREAD #room").await;
    let unset = alice.expect("MARKREAD").await;
    assert!(unset.contains("MARKREAD #room *"), "expected *: {unset}");

    // Set, read back, and refuse to move backwards.
    alice
        .send("MARKREAD #room timestamp=2026-07-14T10:00:00.000Z")
        .await;
    alice.expect("timestamp=2026-07-14T10:00:00.000Z").await;
    alice
        .send("MARKREAD #room timestamp=2026-07-14T09:00:00.000Z")
        .await;
    let still = alice.expect("MARKREAD").await;
    assert!(
        still.contains("timestamp=2026-07-14T10:00:00.000Z"),
        "marker moved backwards: {still}"
    );

    // Garbage timestamps FAIL.
    alice.send("MARKREAD #room timestamp=yesterday").await;
    alice.expect("INVALID_PARAMS").await;
}

#[tokio::test]
async fn event_playback_gates_join_part_replay() {
    let ctx = test_context();
    let mut alice = Conn::spawn(ctx.clone(), 9941);
    let mut bob = Conn::spawn(ctx.clone(), 9942);
    alice.register("alice").await;
    bob.register("bob").await;
    alice.send("JOIN #hist").await;
    alice.expect("End of /NAMES").await;
    bob.send("JOIN #hist").await;
    bob.expect("End of /NAMES").await;
    alice.expect("JOIN").await;
    alice.send("PRIVMSG #hist :the message").await;
    bob.expect("the message").await;
    bob.send("PART #hist :done here").await;
    alice.expect("PART").await;

    // A capable client sees JOIN/PART events in replay…
    let mut eve = Conn::spawn(ctx.clone(), 9943);
    eve.register_caps("eve", "batch draft/chathistory draft/event-playback")
        .await;
    eve.send("JOIN #hist").await;
    eve.expect("End of /NAMES").await;
    eve.send("CHATHISTORY LATEST #hist * 50").await;
    let replay = eve.expect("BATCH -").await;
    assert!(replay.contains("the message"), "message missing: {replay}");
    assert!(
        replay.contains("JOIN #hist"),
        "join event not replayed: {replay}"
    );
    assert!(
        replay.contains("PART #hist :done here"),
        "part event not replayed: {replay}"
    );

    // …a plain client only gets messages.
    let mut carl = Conn::spawn(ctx.clone(), 9944);
    carl.register_caps("carl", "batch draft/chathistory").await;
    carl.send("JOIN #hist").await;
    carl.expect("End of /NAMES").await;
    carl.send("CHATHISTORY LATEST #hist * 50").await;
    let replay = carl.expect("BATCH -").await;
    assert!(replay.contains("the message"), "message missing: {replay}");
    assert!(
        !replay.contains("PART #hist"),
        "events leaked without the cap: {replay}"
    );
}

#[tokio::test]
async fn a_registered_channel_replays_history_after_an_empty_period() {
    let ctx = test_context();
    let mut alice = Conn::spawn(ctx.clone(), 12202);
    alice
        .register_caps("alice", "batch draft/chathistory")
        .await;
    for chan in ["#keep", "#gone"] {
        alice.send(&format!("JOIN {chan}")).await;
        alice.expect("End of /NAMES").await;
    }
    assert!(ctx.server.register_channel("#keep", "alice"));
    for chan in ["#keep", "#gone"] {
        alice.send(&format!("PRIVMSG {chan} :said in {chan}")).await;
        alice.send(&format!("PART {chan}")).await;
        alice.expect("PART").await;
        alice.send(&format!("JOIN {chan}")).await;
        alice.expect("End of /NAMES").await;
        alice.send(&format!("CHATHISTORY LATEST {chan} * 50")).await;
        let replay = alice.expect("BATCH -").await;
        assert_eq!(
            replay.contains(&format!("said in {chan}")),
            chan == "#keep",
            "{chan}: {replay}"
        );
    }
}

#[tokio::test]
async fn redact_deletes_from_history_and_notifies() {
    let ctx = test_context();
    let mut op = Conn::spawn(ctx.clone(), 9951);
    let mut bob = Conn::spawn(ctx.clone(), 9952);
    op.register_caps("opal", "message-tags draft/message-redaction")
        .await;
    bob.register_caps(
        "bob",
        "message-tags draft/message-redaction batch draft/chathistory",
    )
    .await;
    op.send("JOIN #mod").await;
    op.expect("End of /NAMES").await;
    bob.send("JOIN #mod").await;
    bob.expect("End of /NAMES").await;
    op.expect("JOIN").await;

    // Bob speaks; the op reads the msgid off the delivered tags.
    bob.send("PRIVMSG #mod :accidental secret").await;
    let seen = op.expect("accidental secret").await;
    let line = seen
        .lines()
        .find(|l| l.contains("accidental secret"))
        .unwrap();
    let msgid = line
        .split(';')
        .flat_map(|part| part.split('@'))
        .find_map(|part| part.strip_prefix("msgid="))
        .map(|rest| rest.split_whitespace().next().unwrap())
        .expect("delivered message carries a msgid");

    // A non-author non-op cannot redact — but the channel op can.
    op.send(&format!("REDACT #mod {msgid} :cleanup")).await;
    let redact = bob.expect("REDACT").await;
    assert!(
        redact.contains(&format!("REDACT #mod {msgid} :cleanup")),
        "bob did not see the redaction: {redact}"
    );

    // The message is gone from replay.
    bob.send("CHATHISTORY LATEST #mod * 50").await;
    let replay = bob.expect("BATCH -").await;
    assert!(
        !replay.contains("accidental secret"),
        "redacted message still replayed: {replay}"
    );

    // Redacting an unknown msgid FAILs.
    op.send("REDACT #mod 42T-ffffffffffffffff").await;
    op.expect("UNKNOWN_MSGID").await;
}

#[tokio::test]
async fn rename_moves_channel_and_resyncs_noncap_members() {
    let ctx = test_context();
    let mut op = Conn::spawn(ctx.clone(), 9961);
    let mut bob = Conn::spawn(ctx.clone(), 9962);
    op.register_caps("opal", "draft/channel-rename").await;
    bob.register("bob").await;
    op.send("JOIN #before").await;
    op.expect("End of /NAMES").await;
    bob.send("JOIN #before").await;
    bob.expect("End of /NAMES").await;
    op.expect("JOIN").await;

    op.send("RENAME #before #after :fresh start").await;
    let seen = op.expect("RENAME").await;
    assert!(
        seen.contains("RENAME #before #after :fresh start"),
        "op did not see RENAME: {seen}"
    );
    // The cap-less member is resynced via PART/JOIN + NAMES.
    let resync = bob.expect("End of /NAMES").await;
    assert!(
        resync.contains("PART #before") && resync.contains("JOIN #after"),
        "bob was not resynced: {resync}"
    );

    // The channel now answers to the new name only, membership intact.
    op.send("PRIVMSG #after :works").await;
    let got = bob.expect("works").await;
    assert!(got.contains("PRIVMSG #after"), "bad delivery: {got}");
    op.send("PRIVMSG #before :dead").await;
    op.expect("401").await;

    // A rename onto an existing channel is refused.
    bob.send("JOIN #taken").await;
    bob.expect("End of /NAMES").await;
    op.send("RENAME #after #taken").await;
    op.expect("CHANNEL_NAME_IN_USE").await;

    // …and so is a rename onto a registered name nobody is in right now:
    // it would take over that channel's registration and stored history.
    assert!(ctx.server.register_channel("#founded", "someone"));
    op.send("RENAME #after #founded").await;
    op.expect("CHANNEL_NAME_IN_USE").await;
    assert!(ctx.server.find_channel("#founded").is_none());
}

#[tokio::test]
async fn a_recreated_channel_does_not_inherit_the_old_channels_history() {
    let ctx = test_context();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("history.db");
    let (_, sink) = ferrixd::persist::open(&path.display().to_string(), 100).unwrap();
    ctx.server.history.attach_persistence(sink);
    ctx.server
        .attach_search(ferrixd::search::SearchIndex::open(&path, 50).unwrap());

    let mut alice = Conn::spawn(ctx.clone(), 9963);
    alice.register("alice").await;
    alice.send("JOIN #private").await;
    alice.expect("End of /NAMES").await;
    alice.send("MODE #private +sk hunter2").await;
    alice.expect("MODE").await;
    alice.send("PRIVMSG #private :the vault code is 0451").await;
    alice.send("PART #private").await;
    alice.expect("PART").await;
    assert!(ctx.server.find_channel("#private").is_none());
    ctx.server.history.flush_barrier().unwrap().await.unwrap();
    // The old message is on disk (so the clean-up below is exercised).
    let rows_with = |needle: &str| -> i64 {
        rusqlite::Connection::open(&path)
            .unwrap()
            .query_row(
                "SELECT COUNT(*) FROM history WHERE folded = '#private' AND body LIKE ?1",
                [format!("%{needle}%")],
                |row| row.get(0),
            )
            .unwrap()
    };
    assert_eq!(rows_with("0451"), 1);
    // A restart reloads the persisted rows into memory.
    ctx.server.history.load(
        "#private",
        std::sync::Arc::new(ferrixd::history::StoredMessage {
            withheld_from: None,
            tags: None,
            bot: false,
            msgid: "reloaded".to_owned(),
            time_ms: 1,
            source: "alice!a@h".to_owned(),
            account: None,
            kind: ferrixd::history::MessageKind::PrivMsg,
            target: "#private".to_owned(),
            text: "the vault code is 0451".to_owned(),
        }),
    );

    // The channel is gone; mallory creates a new one under the same name.
    let mut mallory = Conn::spawn(ctx.clone(), 9964);
    mallory
        .register_caps("mallory", "soju.im/search batch draft/chathistory")
        .await;
    mallory.send("JOIN #private").await;
    mallory.expect("End of /NAMES").await;
    mallory.send("CHATHISTORY LATEST #private * 100").await;
    let replay = mallory.expect("BATCH -").await;
    assert!(!replay.contains("0451"), "{replay}");
    ctx.server.history.flush_barrier().unwrap().await.unwrap();
    mallory.send("SEARCH text=vault").await;
    let found = mallory.expect("BATCH -").await;
    assert!(!found.contains("0451"), "{found}");
    assert_eq!(rows_with("0451"), 0, "the old row is erased on disk");

    // The new channel's own history works as before.
    mallory.send("PRIVMSG #private :fresh").await;
    mallory.send("PING sync").await;
    mallory.expect("PONG").await;
    ctx.server.history.flush_barrier().unwrap().await.unwrap();
    mallory.send("SEARCH text=fresh").await;
    let own = mallory.expect("BATCH -").await;
    assert!(own.contains(":fresh"), "{own}");
}

// ------------------------------------------------- audit-backlog fixes ---

#[tokio::test]
async fn labeled_response_labels_the_echo_instead_of_acking() {
    let ctx = test_context();
    let mut alice = Conn::spawn(ctx.clone(), 9971);
    alice
        .register_caps(
            "alice",
            "labeled-response echo-message message-tags batch server-time",
        )
        .await;
    alice.send("JOIN #lab").await;
    alice.expect("End of /NAMES").await;

    // The echo itself must carry the label — and there must be no bare ACK.
    alice
        .send("@label=abc PRIVMSG #lab :hello with a label")
        .await;
    let echoed = alice.expect("hello with a label").await;
    assert!(
        echoed.contains("label=abc"),
        "echo was not labeled: {echoed}"
    );
    assert!(
        !echoed.contains(" ACK"),
        "a labeled echo must not also produce an ACK: {echoed}"
    );
}

#[tokio::test]
async fn advertised_limits_are_enforced() {
    let ctx = test_context();
    let mut alice = Conn::spawn(ctx.clone(), 9972);
    alice.register("alice").await;
    alice.send("JOIN #lim").await;
    alice.expect("End of /NAMES").await;

    // TOPICLEN=390: a longer topic is truncated, not stored whole.
    let long_topic = "t".repeat(500);
    alice.send(&format!("TOPIC #lim :{long_topic}")).await;
    let topic = alice.expect("TOPIC #lim").await;
    let set = topic
        .lines()
        .find(|l| l.contains("TOPIC #lim"))
        .and_then(|l| l.split(':').nth(2))
        .unwrap_or_default();
    assert_eq!(set.len(), 390, "topic was not truncated to TOPICLEN");

    // MODES=6: only the first six changes of one MODE command apply.
    alice
        .send("MODE #lim +bbbbbbbb a1!*@* a2!*@* a3!*@* a4!*@* a5!*@* a6!*@* a7!*@* a8!*@*")
        .await;
    alice.expect("MODE #lim").await;
    alice.send("MODE #lim b").await;
    let bans = alice.expect("End of channel ban list").await;
    let count = bans.lines().filter(|l| l.contains(" 367 ")).count();
    assert_eq!(count, 6, "MODES=6 was not enforced: {bans}");
}

#[tokio::test]
async fn join_zero_parts_every_channel() {
    let ctx = test_context();
    let mut alice = Conn::spawn(ctx.clone(), 9973);
    let mut bob = Conn::spawn(ctx.clone(), 9974);
    alice.register("alice").await;
    bob.register("bob").await;
    for chan in ["#one", "#two"] {
        alice.send(&format!("JOIN {chan}")).await;
        alice.expect("End of /NAMES").await;
        bob.send(&format!("JOIN {chan}")).await;
        bob.expect("End of /NAMES").await;
        alice.expect("JOIN").await;
    }

    alice.send("JOIN 0").await;
    // JOIN 0 parts every channel, but the order of the PART messages follows
    // the server's (non-deterministic) channel iteration order. Read PART lines
    // until both channels have been seen instead of assuming #two arrives last.
    let mut seen = String::new();
    while !(seen.contains("PART #one") && seen.contains("PART #two")) {
        seen.push_str(&bob.expect("PART #").await);
    }
}

#[tokio::test]
async fn kick_accepts_comma_lists() {
    let ctx = test_context();
    let mut op = Conn::spawn(ctx.clone(), 9975);
    let mut bob = Conn::spawn(ctx.clone(), 9976);
    let mut carl = Conn::spawn(ctx.clone(), 9977);
    op.register("opal").await;
    bob.register("bob").await;
    carl.register("carl").await;
    op.send("JOIN #k").await;
    op.expect("End of /NAMES").await;
    for c in [&mut bob, &mut carl] {
        c.send("JOIN #k").await;
        c.expect("End of /NAMES").await;
    }
    op.expect("carl").await;

    op.send("KICK #k bob,carl :out").await;
    let kicks = op.expect("KICK #k carl").await;
    assert!(
        kicks.contains("KICK #k bob") && kicks.contains("KICK #k carl"),
        "comma-list KICK did not kick both: {kicks}"
    );
}

/// `TARGMAX` is what `KICK` and `NAMES` do: the targets up to it are served,
/// the others ignored.
#[tokio::test]
async fn targmax_is_enforced() {
    let ctx = test_context();
    let mut op = Conn::spawn(ctx.clone(), 9978);
    let welcome = op.register("opal").await + &op.sync().await;
    assert!(
        welcome.contains(
            "TARGMAX=JOIN:,KICK:4,LIST:,NAMES:10,NOTICE:1,PART:,PRIVMSG:1,TAGMSG:1,WHOIS:"
        ),
        "{welcome}"
    );
    op.send("JOIN #k,#l").await;
    op.sync().await;
    let mut users = Vec::new();
    for i in 1..=5 {
        let mut user = Conn::spawn(ctx.clone(), 9980 + i);
        user.register(&format!("u{i}")).await;
        user.send("JOIN #k").await;
        user.sync().await;
        users.push(user);
    }

    // Two channels, one terminator, naming the list as it was sent.
    op.sync().await;
    op.send("NAMES #k,#l,#none").await;
    let names = op.sync().await;
    assert!(names.contains(" 353 opal = #k :"), "{names}");
    assert!(names.contains(" 353 opal = #l :@opal"), "{names}");
    assert_eq!(names.matches(" 366 ").count(), 1, "{names}");
    assert!(names.contains(" 366 opal #k,#l,#none :"), "{names}");
    // One channel is still named as it is spelled there.
    op.send("NAMES #K").await;
    assert!(op.sync().await.contains(" 366 opal #k :"));
    // The eleventh is not looked at.
    op.send("NAMES #1,#2,#3,#4,#5,#6,#7,#8,#9,#10,#k").await;
    let names = op.sync().await;
    assert!(!names.contains(" 353 "), "{names}");
    assert!(names.contains("#9,#10 :"), "{names}");

    op.send("KICK #k u1,u2,u3,u4,u5 :out").await;
    let kicks = op.sync().await;
    assert_eq!(kicks.matches(" KICK #k ").count(), 4, "{kicks}");
    assert!(!kicks.contains("u5"), "{kicks}");
}

#[tokio::test]
async fn an_operators_invite_lifts_the_limit_once() {
    let ctx = test_context();
    let mut op = Conn::spawn(ctx.clone(), 9986);
    let mut member = Conn::spawn(ctx.clone(), 9987);
    let mut bob = Conn::spawn(ctx.clone(), 9988);
    op.register("opal").await;
    member.register("mel").await;
    bob.register("bob").await;
    op.send("JOIN #full").await;
    op.sync().await;
    member.send("JOIN #full").await;
    member.sync().await;
    op.send("MODE #full +l 2").await;
    op.sync().await;

    bob.send("JOIN #full").await;
    assert!(bob.sync().await.contains(" 471 "));
    // Any member may invite without +i, but only an operator set the limit.
    member.send("INVITE bob #full").await;
    member.sync().await;
    bob.send("JOIN #full").await;
    assert!(bob.sync().await.contains(" 471 "));

    // The key and bans still apply; a refused attempt keeps the invitation.
    op.send("INVITE bob #full").await;
    op.send("MODE #full +kb key bob!*@*").await;
    op.sync().await;
    bob.send("JOIN #full key").await;
    assert!(bob.sync().await.contains(" 474 "));
    op.send("MODE #full -b bob!*@*").await;
    op.sync().await;
    bob.send("JOIN #full").await;
    assert!(bob.sync().await.contains(" 475 "));
    // A member's later invitation does not weaken the operator's.
    member.send("INVITE bob #full").await;
    member.sync().await;
    bob.send("JOIN #full key").await;
    assert!(bob.sync().await.contains("JOIN #full"));

    // It was good for one join.
    bob.send("PART #full").await;
    bob.send("JOIN #full key").await;
    // bob's place is free again only if the limit counts bob: 2 of 2 are in.
    assert!(bob.sync().await.contains(" 471 "));
}

#[tokio::test]
async fn a_mute_silences_without_keeping_out() {
    let ctx = test_context_with_account("bob", pw("secret"));
    let mut op = Conn::spawn(ctx.clone(), 9990);
    let mut bob = Conn::spawn(ctx.clone(), 9991);
    op.register("opal").await;
    bob.send("CAP REQ :sasl batch draft/multiline message-tags")
        .await;
    bob.expect("ACK").await;
    bob.send("NICK bob").await;
    bob.send("USER bob 0 * :Bob").await;
    bob.send("AUTHENTICATE PLAIN").await;
    bob.expect("AUTHENTICATE +").await;
    bob.send(&format!(
        "AUTHENTICATE {}",
        plain_payload("bob", pw("secret"))
    ))
    .await;
    bob.expect(" 903 ").await;
    bob.send("CAP END").await;
    bob.sync().await;
    op.send("JOIN #m").await;
    op.send("MODE #m +b ~m:bob").await;
    let mode = op.sync().await;
    assert!(mode.contains("MODE #m +b ~m:bob!*@*"), "{mode}");

    // Joining works, every way of speaking does not.
    bob.send("JOIN #m").await;
    assert!(bob.sync().await.contains("JOIN #m"));
    op.sync().await;
    for line in [
        "PRIVMSG #m :hi",
        "PRIVMSG @#m :hi",
        "@+typing=active TAGMSG #m",
    ] {
        bob.send(line).await;
        let refused = bob.sync().await;
        assert!(refused.contains(" 404 bob #m "), "{line}: {refused}");
    }
    bob.send("BATCH +1 draft/multiline #m").await;
    bob.send("@batch=1 PRIVMSG #m :hi").await;
    bob.send("BATCH -1").await;
    assert_eq!(bob.sync().await.matches(" 404 ").count(), 1);
    bob.send("NOTICE #m :hi").await;
    assert!(!bob.sync().await.contains(" 404 "));
    assert!(!op.sync().await.contains("hi"));

    // Voice, an exception from mutes, and a plain exception each lift it.
    for (lift, back) in [
        ("+v bob", "-v bob"),
        ("+e ~m:*!*@*", "-e ~m:*!*@*"),
        ("+e bob", "-e bob"),
    ] {
        op.send(&format!("MODE #m {lift}")).await;
        op.sync().await;
        bob.send("PRIVMSG #m :now").await;
        assert!(!bob.sync().await.contains(" 404 "), "{lift}");
        assert!(op.sync().await.contains("PRIVMSG #m :now"), "{lift}");
        op.send(&format!("MODE #m {back}")).await;
        op.sync().await;
        bob.send("PRIVMSG #m :now").await;
        assert!(bob.sync().await.contains(" 404 "), "{back}");
    }

    // By account; and an exception from mutes does not let a banned user in.
    op.send("MODE #m -b+b ~m:bob ~m:~a:b*").await;
    op.sync().await;
    bob.send("PRIVMSG #m :hi").await;
    assert!(bob.sync().await.contains(" 404 "));
    op.send("MODE #m -b+be ~m:~a:b* bob ~m:bob").await;
    op.sync().await;
    bob.send("PRIVMSG #m :hi").await;
    assert!(!bob.sync().await.contains(" 404 "));
    bob.send("PART #m").await;
    bob.send("JOIN #m").await;
    assert!(bob.sync().await.contains(" 474 "));

    // Nothing to mute, mutes of mutes, and +I are refused.
    for bad in ["+b ~m:", "+b ~m:~m:x", "+I ~m:x"] {
        op.send(&format!("MODE #m {bad}")).await;
        let refused = op.sync().await;
        assert!(refused.contains(" 696 opal #m "), "{bad}: {refused}");
    }
}

#[tokio::test]
async fn no_ctcp_lets_only_actions_through() {
    let ctx = test_context();
    let mut op = Conn::spawn(ctx.clone(), 9994);
    let mut bob = Conn::spawn(ctx.clone(), 9995);
    op.register("opal").await;
    bob.register_caps("bob", "batch draft/multiline message-tags")
        .await;
    op.send("JOIN #c").await;
    op.sync().await;
    bob.send("JOIN #c").await;
    bob.sync().await;
    op.send("MODE #c +C").await;
    assert!(op.sync().await.contains("MODE #c +C"));

    for line in [
        "PRIVMSG #c :\x01VERSION\x01",
        "PRIVMSG @#c :\x01VERSION\x01",
        "PRIVMSG #c :\x01",
        "PRIVMSG #c :\x01ACTIONS\x01",
    ] {
        bob.send(line).await;
        let refused = bob.sync().await;
        assert!(
            refused.contains(" 404 bob #c :Cannot send to channel (+C)"),
            "{refused}"
        );
    }
    // An answer is dropped, but never answered itself.
    bob.send("NOTICE #c :\x01VERSION x\x01").await;
    assert!(!bob.sync().await.contains(" 404 "));
    // Hidden behind the first line of a batch.
    bob.send("BATCH +1 draft/multiline #c").await;
    bob.send("@batch=1 PRIVMSG #c :fine").await;
    bob.send("@batch=1 PRIVMSG #c :\x01VERSION\x01").await;
    bob.send("BATCH -1").await;
    assert_eq!(bob.sync().await.matches(" 404 ").count(), 1);

    bob.send("PRIVMSG #c :\x01ACTION waves\x01").await;
    bob.send("PRIVMSG opal :\x01VERSION\x01").await;
    assert!(!bob.sync().await.contains(" 404 "));
    let got = op.sync().await;
    assert_eq!(got.matches("PRIVMSG #c").count(), 1, "{got}");
    assert!(got.contains("ACTION waves") && got.contains("PRIVMSG opal :\x01VERSION"));
    assert!(!got.contains("NOTICE"), "{got}");
}

#[tokio::test]
async fn multiline_enforces_limits_and_delivers_a_batch() {
    let ctx = test_context();
    let mut alice = Conn::spawn(ctx.clone(), 9978);
    let mut bob = Conn::spawn(ctx.clone(), 9979);
    alice
        .register_caps("alice", "draft/multiline batch message-tags")
        .await;
    bob.register_caps("bob", "draft/multiline batch message-tags")
        .await;
    alice.send("JOIN #ml").await;
    alice.expect("End of /NAMES").await;
    bob.send("JOIN #ml").await;
    bob.expect("End of /NAMES").await;
    alice.expect("JOIN").await;

    // A capable recipient gets a real batch around the lines.
    alice.send("BATCH +ml draft/multiline #ml").await;
    alice.send("@batch=ml PRIVMSG #ml :line one").await;
    alice.send("@batch=ml PRIVMSG #ml :line two").await;
    alice.send("BATCH -ml").await;
    let seen = bob.expect("BATCH -").await;
    assert!(
        seen.contains("BATCH +") && seen.contains("draft/multiline #ml"),
        "no multiline batch was opened: {seen}"
    );
    assert!(
        seen.contains("line one") && seen.contains("line two"),
        "batch lines missing: {seen}"
    );

    // Exceeding max-lines fails the batch instead of silently truncating.
    alice.send("BATCH +big draft/multiline #ml").await;
    for i in 0..101 {
        alice
            .send(&format!("@batch=big PRIVMSG #ml :flood {i}"))
            .await;
    }
    alice.expect("MULTILINE_MAX_LINES").await;
}

#[tokio::test]
async fn metadata_subscribers_are_notified() {
    let ctx = test_context();
    let mut alice = Conn::spawn(ctx.clone(), 9980);
    let mut bob = Conn::spawn(ctx.clone(), 9981);
    alice.register_caps("alice", "draft/metadata-2").await;
    bob.register_caps("bob", "draft/metadata-2").await;
    alice.send("JOIN #meta").await;
    alice.expect("End of /NAMES").await;
    bob.send("JOIN #meta").await;
    bob.expect("End of /NAMES").await;
    alice.expect("JOIN").await;

    bob.send("METADATA * SUB avatar").await;
    bob.expect("770").await; // RPL_METADATASUBOK

    alice.send("METADATA * SET avatar :https://ex/a.png").await;
    let event = bob.expect("METADATA").await;
    assert!(
        event.contains("METADATA alice avatar") && event.contains("https://ex/a.png"),
        "subscriber was not notified: {event}"
    );

    bob.send("METADATA * SUBS").await;
    let subs = bob.sync().await;
    assert!(subs.contains("avatar"), "SUBS did not list the key: {subs}");
}

#[tokio::test]
async fn silence_drops_private_messages_from_matching_masks() {
    let ctx = test_context();
    let mut alice = Conn::spawn(ctx.clone(), 9982);
    let mut mallory = Conn::spawn(ctx.clone(), 9983);
    let mut bob = Conn::spawn(ctx.clone(), 9984);
    alice.register("alice").await;
    mallory.register("mallory").await;
    bob.register("bob").await;

    alice.send("SILENCE +mallory!*@*").await;
    alice.expect("271").await; // RPL_SILELIST

    mallory.send("PRIVMSG alice :you cannot ignore me").await;
    bob.send("PRIVMSG alice :but I get through").await;
    // The next message alice sees is bob's — mallory's was dropped entirely.
    let seen = alice.expect("PRIVMSG").await;
    assert!(
        seen.contains("but I get through") && !seen.contains("cannot ignore me"),
        "SILENCE did not drop the message: {seen}"
    );
}

#[tokio::test]
async fn chathistory_targets_lists_dm_partners() {
    let ctx = test_context();
    let mut alice = Conn::spawn(ctx.clone(), 9985);
    let mut bob = Conn::spawn(ctx.clone(), 9986);
    alice
        .register_caps("alice", "batch draft/chathistory server-time")
        .await;
    bob.register("bob").await;

    bob.send("PRIVMSG alice :a direct message").await;
    alice.expect("a direct message").await;

    alice.send("CHATHISTORY TARGETS * * 50").await;
    let targets = alice.expect("CHATHISTORY TARGETS").await;
    assert!(
        targets.contains("TARGETS bob"),
        "the DM partner was not listed: {targets}"
    );
}

// ------------------------------------------------------------------------
// IRCv3 additions: bot-mode, no-implicit-names, pre-away, extended-isupport,
// network-icon, WEBIRC, and the WebSocket transport.
// ------------------------------------------------------------------------

/// A test context whose network advertises an icon URL (draft/network-icon).
fn test_context_with_icon(icon: &str) -> ConnContext {
    let mut ctx = test_context();
    let server = Server::new(ServerInfo {
        name: "irc.test".to_owned(),
        sid: "42T".to_owned(),
        network: "TestNet".to_owned(),
        description: "test server".into(),
        icon: Some(icon.to_owned()),
        version: "ferrixd-test".to_owned(),
        created: "2026-07-08 00:00:00 UTC".to_owned(),
        casemapping: CaseMapping::Ascii,
        chantypes: "#&+".to_owned(),
        motd: Vec::new(),
        history_len: 500,
        history_max_targets: 50_000,
        max_channels: 50,
        cloak_key: None,
        sts: None,
    });
    ctx.server = server;
    ctx
}

#[tokio::test]
async fn bot_mode_shows_in_whois_who_and_message_tag() {
    let ctx = test_context();
    let mut bot = Conn::spawn(ctx.clone(), 9600);
    let mut watcher = Conn::spawn(ctx.clone(), 9601);
    bot.register("botty").await;
    watcher.register_caps("watcher", "message-tags").await;

    // Declare the bot; the change is echoed back.
    bot.send("MODE botty +B").await;
    bot.expect("MODE botty").await;

    // WHOIS carries RPL_WHOISBOT (335).
    watcher.send("WHOIS botty").await;
    let whois = watcher.expect("End of /WHOIS").await;
    assert!(whois.contains(" 335 "), "no RPL_WHOISBOT: {whois}");

    // The bot creates a channel (becomes op); WHO shows the bot flag `B`.
    bot.send("JOIN #c").await;
    bot.expect("End of /NAMES").await;
    watcher.send("JOIN #c").await;
    watcher.expect("End of /NAMES").await;
    watcher.send("WHO #c").await;
    let who = watcher.expect(" 315 ").await;
    let botline = who
        .lines()
        .find(|l| l.contains(" 352 ") && l.contains("botty"))
        .unwrap_or_else(|| panic!("no WHO row for botty: {who}"));
    assert!(botline.contains("HB"), "no bot flag in WHO row: {botline}");

    // A message from the bot carries a bare `@bot` tag for message-tags clients.
    bot.send("PRIVMSG #c :beep").await;
    let msg = watcher.expect("beep").await;
    let line = msg
        .lines()
        .rev()
        .find(|l| l.contains("PRIVMSG"))
        .unwrap_or_else(|| panic!("no PRIVMSG line: {msg}"));
    let tag_section = line
        .strip_prefix('@')
        .unwrap_or_else(|| panic!("PRIVMSG not tagged: {line}"))
        .split(' ')
        .next()
        .unwrap();
    assert!(
        tag_section.split(';').any(|t| t == "bot"),
        "no @bot tag: {line}"
    );
}

#[tokio::test]
async fn no_implicit_names_suppresses_join_names_burst() {
    let ctx = test_context();
    let mut alice = Conn::spawn(ctx, 9610);
    alice.register_caps("alice", "no-implicit-names").await;

    // A PING/PONG barrier flushes everything the JOIN produced.
    alice.send("JOIN #x").await;
    alice.send("PING :sync").await;
    let after_join = alice.expect("PONG").await;
    assert!(after_join.contains("JOIN"), "no JOIN echo: {after_join}");
    assert!(
        !after_join.contains(" 353 ") && !after_join.contains(" 366 "),
        "implicit NAMES was not suppressed: {after_join}"
    );

    // An explicit NAMES still works.
    alice.send("NAMES #x").await;
    let names = alice.expect(" 366 ").await;
    assert!(
        names.contains(" 353 ") && names.contains("alice"),
        "explicit NAMES missing the member list: {names}"
    );
}

#[tokio::test]
async fn pre_away_is_accepted_before_registration() {
    let ctx = test_context();
    let mut alice = Conn::spawn(ctx, 9620);
    alice.send("CAP REQ :draft/pre-away").await;
    alice.expect("ACK").await;

    // AWAY before registration is accepted (RPL_NOWAWAY, target `*`).
    alice.send("AWAY :back soon").await;
    alice.expect(" 306 ").await;

    alice.send("NICK alice").await;
    alice.send("USER alice 0 * :Alice").await;
    alice.send("CAP END").await;
    alice.expect(" 001 ").await;

    // The away status survived into the registered session.
    alice.send("WHOIS alice").await;
    let whois = alice.expect("End of /WHOIS").await;
    assert!(
        whois.contains("back soon"),
        "pre-registration AWAY was lost: {whois}"
    );
}

#[tokio::test]
async fn extended_isupport_arrives_before_welcome() {
    let ctx = test_context();
    let mut alice = Conn::spawn(ctx, 9630);
    alice.send("CAP REQ :draft/extended-isupport").await;
    alice.expect("ACK").await;
    alice.send("NICK alice").await;
    alice.send("USER alice 0 * :Alice").await;
    alice.send("CAP END").await;

    // `expect` stops at the first line containing " 001 ". With the cap, ISUPPORT
    // is delivered during negotiation — i.e. BEFORE RPL_WELCOME — so it appears
    // in the accumulated text; without it, 005 would only follow 001.
    let before_welcome = alice.expect(" 001 ").await;
    assert!(
        before_welcome.contains(" 005 ") && before_welcome.contains("CASEMAPPING"),
        "ISUPPORT was not sent before RPL_WELCOME: {before_welcome}"
    );
}

#[tokio::test]
async fn network_icon_advertised_in_isupport() {
    let ctx = test_context_with_icon("https://example.org/icon.svg");
    let mut alice = Conn::spawn(ctx, 9640);
    alice.register("alice").await;
    let isupport = alice.expect("draft/ICON").await;
    assert!(
        isupport.contains("draft/ICON=https://example.org/icon.svg"),
        "network icon not advertised: {isupport}"
    );
}

#[tokio::test]
async fn bot_isupport_token_present() {
    let ctx = test_context();
    let mut alice = Conn::spawn(ctx, 9645);
    alice.register("alice").await;
    let isupport = alice.expect("CASEMAPPING").await;
    assert!(
        isupport.contains("BOT=B"),
        "no BOT ISUPPORT token: {isupport}"
    );
}

#[tokio::test]
async fn webirc_rewrites_apparent_host() {
    let ctx = test_context();
    ctx.server
        .set_webirc_gateways(vec![ferrixd::config::WebircConfig {
            name: "gw".to_owned(),
            password: "s3cret".to_owned(),
            hosts: vec!["127.0.0.1".to_owned()],
        }]);
    let mut bob = Conn::spawn(ctx, 9650);

    // WEBIRC must be the first command; it rewrites host and IP.
    bob.send("WEBIRC s3cret gw client.example.test 198.51.100.7")
        .await;
    let welcome = bob.register("bob").await;
    assert!(
        welcome.contains("bob!~bob@client.example.test"),
        "WEBIRC host was not applied: {welcome}"
    );

    // The real (spoofed) IP is visible to the user themself via RPL_WHOISACTUALLY.
    bob.send("WHOIS bob").await;
    let whois = bob.expect("End of /WHOIS").await;
    assert!(
        whois.contains("198.51.100.7"),
        "WEBIRC IP was not applied: {whois}"
    );
}

#[tokio::test]
async fn webirc_reads_every_flag() {
    let ctx = test_context();
    ctx.server
        .set_webirc_gateways(vec![ferrixd::config::WebircConfig {
            name: "gw".to_owned(),
            password: "s3cret".to_owned(),
            hosts: vec!["127.0.0.*".to_owned()],
        }]);
    // In one parameter, as gateways send them, and in several.
    for (n, (flags, secure)) in [
        (":secure remote-port=1", true),
        (":remote-port=1 local-port=2 secure", true),
        ("remote-port=1 secure", true),
        (":remote-port=1", false),
    ]
    .into_iter()
    .enumerate()
    {
        let mut conn = Conn::spawn(ctx.clone(), 13230 + u16::try_from(n).unwrap());
        conn.send(&format!(
            "WEBIRC s3cret gw host.example 198.51.100.7 {flags}"
        ))
        .await;
        let nick = format!("web{n}");
        conn.register(&nick).await;
        let whois = reply(&mut conn, &format!("WHOIS {nick}")).await;
        assert_eq!(whois.contains(" 671 "), secure, "{flags}: {whois}");
    }
}

#[tokio::test]
async fn webirc_host_that_would_break_hostmasks_falls_back_to_the_ip() {
    let ctx = test_context();
    ctx.server
        .set_webirc_gateways(vec![ferrixd::config::WebircConfig {
            name: "gw".to_owned(),
            password: "s3cret".to_owned(),
            hosts: vec!["127.0.0.1".to_owned()],
        }]);
    let mut bob = Conn::spawn(ctx, 9651);
    bob.send("WEBIRC s3cret gw evil!x@trusted.example 198.51.100.8")
        .await;
    let welcome = bob.register("bob").await;
    assert!(welcome.contains("bob!~bob@198.51.100.8"), "{welcome}");
}

#[tokio::test]
async fn webirc_rejected_when_not_first_command() {
    let ctx = test_context();
    ctx.server
        .set_webirc_gateways(vec![ferrixd::config::WebircConfig {
            name: "gw".to_owned(),
            password: "s3cret".to_owned(),
            hosts: vec!["127.0.0.1".to_owned()],
        }]);
    let mut bob = Conn::spawn(ctx, 9657);
    // Any earlier traffic — even a numeric the server ignores — closes the
    // first-command window; the following WEBIRC must be refused.
    bob.send("001 x").await;
    bob.send("WEBIRC s3cret gw client.example.test 198.51.100.7")
        .await;
    let err = bob.expect("ERROR").await;
    assert!(
        err.contains("out of sequence"),
        "WEBIRC after another command was not refused: {err}"
    );
}

#[tokio::test]
async fn webirc_rejects_wrong_password() {
    let ctx = test_context();
    ctx.server
        .set_webirc_gateways(vec![ferrixd::config::WebircConfig {
            name: "gw".to_owned(),
            password: "s3cret".to_owned(),
            hosts: vec!["127.0.0.1".to_owned()],
        }]);
    let mut bob = Conn::spawn(ctx, 9655);
    bob.send("WEBIRC wrong gw client.example.test 198.51.100.7")
        .await;
    // A bad gateway secret closes the connection with an ERROR.
    let err = bob.expect("ERROR").await;
    assert!(
        err.contains("WEBIRC authentication failed"),
        "expected auth failure ERROR: {err}"
    );
}

/// A minimal RFC 6455 client used to drive the server's WebSocket transport
/// without pulling in a WebSocket crate. Each IRC line is one masked text frame;
/// server frames arrive unmasked.
struct WsTestClient<S> {
    io: S,
}

impl<S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin> WsTestClient<S> {
    /// Perform the client handshake and assert the server's `Sec-WebSocket-Accept`.
    async fn connect(io: S, subprotocol: &str) -> Self {
        Self::connect_path(io, "/", subprotocol).await
    }

    /// [`Self::connect`] to a given request path.
    async fn connect_path(io: S, path: &str, subprotocol: &str) -> Self {
        Self::connect_with(io, path, subprotocol, "").await
    }

    /// [`Self::connect_path`] with `more` header lines.
    async fn connect_with(mut io: S, path: &str, subprotocol: &str, more: &str) -> Self {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        // "dGhlIHNhbXBsZSBub25jZQ==" → RFC 6455's worked-example accept value.
        let request = format!(
            "GET {path} HTTP/1.1\r\nHost: localhost\r\nUpgrade: websocket\r\n\
             Connection: Upgrade\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\
             Sec-WebSocket-Version: 13\r\nSec-WebSocket-Protocol: {subprotocol}\r\n{more}\r\n"
        );
        io.write_all(request.as_bytes()).await.unwrap();

        let mut resp = Vec::new();
        let mut byte = [0u8; 1];
        loop {
            let n = tokio::time::timeout(std::time::Duration::from_secs(5), io.read(&mut byte))
                .await
                .expect("WebSocket handshake timed out")
                .unwrap();
            assert!(n == 1, "EOF during handshake response");
            resp.push(byte[0]);
            if resp.ends_with(b"\r\n\r\n") {
                break;
            }
        }
        let resp = String::from_utf8_lossy(&resp);
        assert!(resp.contains("101 Switching Protocols"), "no 101: {resp}");
        assert!(
            resp.contains("Sec-WebSocket-Accept: s3pPLMBiTxaQ9kYGzzhZRbK+xOo="),
            "wrong Sec-WebSocket-Accept: {resp}"
        );
        assert!(
            resp.contains(&format!("Sec-WebSocket-Protocol: {subprotocol}")),
            "subprotocol not echoed: {resp}"
        );
        Self { io }
    }

    /// Send one IRC line as a masked WebSocket text frame.
    async fn send_line(&mut self, line: &str) {
        use tokio::io::AsyncWriteExt;
        let payload = line.as_bytes();
        assert!(payload.len() < 126, "test lines stay in the 7-bit length");
        let mask = [0x21u8, 0x43, 0x65, 0x87];
        let mut frame = vec![0x81u8, 0x80 | payload.len() as u8];
        frame.extend_from_slice(&mask);
        frame.extend(payload.iter().enumerate().map(|(i, b)| b ^ mask[i % 4]));
        self.io.write_all(&frame).await.unwrap();
    }

    /// Read one server frame, returning `(opcode, payload)`.
    async fn recv_frame(&mut self) -> (u8, Vec<u8>) {
        use tokio::io::AsyncReadExt;
        let mut header = [0u8; 2];
        self.io.read_exact(&mut header).await.unwrap();
        let opcode = header[0] & 0x0f;
        let masked = header[1] & 0x80 != 0;
        let len7 = (header[1] & 0x7f) as usize;
        let len = if len7 < 126 {
            len7
        } else if len7 == 126 {
            let mut l = [0u8; 2];
            self.io.read_exact(&mut l).await.unwrap();
            u16::from_be_bytes(l) as usize
        } else {
            let mut l = [0u8; 8];
            self.io.read_exact(&mut l).await.unwrap();
            u64::from_be_bytes(l) as usize
        };
        let mask = if masked {
            let mut m = [0u8; 4];
            self.io.read_exact(&mut m).await.unwrap();
            Some(m)
        } else {
            None
        };
        let mut payload = vec![0u8; len];
        self.io.read_exact(&mut payload).await.unwrap();
        if let Some(m) = mask {
            for (i, b) in payload.iter_mut().enumerate() {
                *b ^= m[i % 4];
            }
        }
        (opcode, payload)
    }
}

#[tokio::test]
async fn websocket_transport_registers_and_delivers() {
    let ctx = test_context();
    let max_line = ctx.max_line;
    let (client_io, server_io) = tokio::io::duplex(64 * 1024);
    let peer = "127.0.0.1:9660".parse().unwrap();
    tokio::spawn(async move {
        let ws = ferrixd::websocket::accept(server_io, max_line)
            .await
            .expect("ws handshake");
        ferrixd::connection::serve(ws, peer, ctx, None, false, None).await;
    });

    let mut client = WsTestClient::connect(client_io, "text.ircv3.net").await;

    // Each IRC line is one WebSocket message, with no trailing CRLF.
    client.send_line("NICK alice").await;
    client.send_line("USER alice 0 * :Alice").await;

    // Read framed messages until RPL_WELCOME comes back over the socket.
    let mut saw_welcome = false;
    for _ in 0..50 {
        let (opcode, payload) = tokio::time::timeout(Duration::from_secs(3), client.recv_frame())
            .await
            .expect("ws read timeout");
        if opcode == 0x1 || opcode == 0x2 {
            let text = String::from_utf8_lossy(&payload);
            assert!(
                !text.ends_with('\n') && !text.ends_with('\r'),
                "WebSocket frame must not carry CRLF: {text:?}"
            );
            if text.contains(" 001 ") {
                saw_welcome = true;
                break;
            }
        }
    }
    assert!(saw_welcome, "no RPL_WELCOME received over WebSocket");
}

/// Permissive certificate verifier for the test client only.
mod danger {
    use std::sync::Arc;

    use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
    use rustls::crypto::CryptoProvider;
    use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
    use rustls::{ClientConfig, DigitallySignedStruct, Error, SignatureScheme};

    #[derive(Debug)]
    struct AcceptAny(Arc<CryptoProvider>);

    impl ServerCertVerifier for AcceptAny {
        fn verify_server_cert(
            &self,
            _end_entity: &CertificateDer<'_>,
            _intermediates: &[CertificateDer<'_>],
            _server_name: &ServerName<'_>,
            _ocsp_response: &[u8],
            _now: UnixTime,
        ) -> Result<ServerCertVerified, Error> {
            Ok(ServerCertVerified::assertion())
        }

        fn verify_tls12_signature(
            &self,
            message: &[u8],
            cert: &CertificateDer<'_>,
            dss: &DigitallySignedStruct,
        ) -> Result<HandshakeSignatureValid, Error> {
            rustls::crypto::verify_tls12_signature(
                message,
                cert,
                dss,
                &self.0.signature_verification_algorithms,
            )
        }

        fn verify_tls13_signature(
            &self,
            message: &[u8],
            cert: &CertificateDer<'_>,
            dss: &DigitallySignedStruct,
        ) -> Result<HandshakeSignatureValid, Error> {
            rustls::crypto::verify_tls13_signature(
                message,
                cert,
                dss,
                &self.0.signature_verification_algorithms,
            )
        }

        fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
            self.0.signature_verification_algorithms.supported_schemes()
        }
    }

    pub(crate) fn client_config() -> ClientConfig {
        // Deprecated for lacking post-quantum key exchange (see pqtls::provider);
        // a plain test client does not need it.
        #[allow(deprecated)]
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        ClientConfig::builder_with_provider(provider.clone())
            .with_safe_default_protocol_versions()
            .expect("protocol versions")
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(AcceptAny(provider)))
            .with_no_client_auth()
    }
}

// ---------------------------------------------------------------------------
// RFC 2811 channel types and modes (#52)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn local_and_modeless_channels_follow_rfc2811() {
    let ctx = test_context();
    let mut a = Conn::spawn(ctx.clone(), 9900);
    a.register("alice").await;

    // `&` channels are ordinary channels locally: the creator is opped.
    a.send("JOIN &ops").await;
    let names = a.expect("366").await;
    assert!(names.contains("@alice"), "creator not opped: {names}");

    // `+` channels have no operators and accept no mode changes.
    a.send("JOIN +lobby").await;
    let names = a.expect("366").await;
    assert!(names.contains(" :alice"), "modeless NAMES: {names}");
    assert!(!names.contains("@alice"), "modeless channel opped: {names}");
    a.send("MODE +lobby +m").await;
    let reply = a.expect("477").await;
    assert!(reply.contains("doesn't support modes"), "{reply}");
    a.send("MODE +lobby").await;
    let modes = a.expect("324").await;
    assert!(modes.contains("+lobby +t"), "modeless modes: {modes}");
    // ... so nobody can change its topic.
    a.send("TOPIC +lobby :hello").await;
    a.expect("482").await;
}

#[tokio::test]
async fn chantypes_config_limits_accepted_prefixes() {
    let mut ctx = test_context();
    // Rebuild the server with only `#` channels enabled.
    let mut info = ctx.server.info.clone();
    info.chantypes = "#".to_owned();
    ctx.server = Server::new(info);
    let mut a = Conn::spawn(ctx, 9901);
    let welcome = a.register("alice").await;
    let _ = welcome;
    let isupport = a.expect("NETWORK=").await;
    assert!(isupport.contains("CHANTYPES=# "), "{isupport}");
    a.send("JOIN &local").await;
    a.expect("403").await;
    a.send("JOIN +modeless").await;
    a.expect("403").await;
}

#[tokio::test]
async fn quiet_channels_hide_membership_and_need_an_oper() {
    let ctx = test_context_with_oper("root", pw("pw"));
    let mut a = Conn::spawn(ctx.clone(), 9902);
    a.register("alice").await;
    a.send("JOIN #q").await;
    a.expect("366").await;
    // A channel operator who is not an IRC operator cannot set +q.
    a.send("MODE #q +q").await;
    a.expect("482").await;
    a.send(&format!("OPER root {}", pw("pw"))).await;
    a.expect("381").await;
    a.send("MODE #q +q").await;
    a.expect("MODE #q +q").await;

    let mut b = Conn::spawn(ctx.clone(), 9903);
    b.register("bob").await;
    b.send("JOIN #q").await;
    let names = b.expect("366").await;
    assert!(!names.contains("alice"), "quiet NAMES leaked: {names}");
    b.send("PART #q").await;
    b.expect("PART #q").await;
    let seen = a.sync().await;
    assert!(!seen.contains("bob"), "quiet channel leaked bob: {seen}");
}

#[tokio::test]
async fn anonymous_mode_is_local_only_and_masks_members() {
    let ctx = test_context();
    let mut a = Conn::spawn(ctx.clone(), 9904);
    a.register_caps("alice", "message-tags").await;
    a.send("JOIN #net").await;
    a.expect("366").await;
    a.send("MODE #net +a").await;
    a.expect("472").await;

    a.send("JOIN &anon").await;
    a.expect("366").await;
    a.send("MODE &anon +a").await;
    a.expect("MODE &anon +a").await;

    let mut b = Conn::spawn(ctx.clone(), 9905);
    b.register("bob").await;
    b.send("JOIN &anon").await;
    let names = b.expect("366").await;
    assert!(!names.contains("alice"), "anonymous NAMES leaked: {names}");
    let join = a.expect("JOIN &anon").await;
    assert!(
        join.contains(":anonymous!anonymous@anonymous. JOIN &anon"),
        "{join}"
    );
    b.send("PRIVMSG &anon :who am i").await;
    let msg = a.expect("who am i").await;
    assert!(
        msg.contains(":anonymous!anonymous@anonymous. PRIVMSG &anon :who am i"),
        "{msg}"
    );
    assert!(!msg.contains("bob"), "{msg}");
    // Typing notices and reactions are anonymous too.
    b.send("CAP REQ :message-tags").await;
    b.expect("ACK").await;
    b.send("@+typing=active TAGMSG &anon").await;
    let typing = a.expect("TAGMSG &anon").await;
    assert!(
        typing.contains(":anonymous!anonymous@anonymous. TAGMSG &anon"),
        "TAGMSG leaked the sender: {typing}"
    );
    // A mode change names neither the operator nor the member.
    a.send("MODE &anon +v bob").await;
    a.expect("MODE &anon +v").await;
    let mode = b.expect("MODE &anon").await;
    assert!(
        mode.contains(":anonymous!anonymous@anonymous. MODE &anon +v anonymous"),
        "MODE leaked: {mode}"
    );
    // Nobody may pose as the anonymous identity.
    b.send("NICK Anonymous").await;
    b.expect("432").await;
    // A nick change does not leak through the anonymous channel.
    b.send("NICK robert").await;
    b.expect("NICK").await;
    let seen = a.sync().await;
    assert!(!seen.contains("robert"), "nick change leaked: {seen}");
}

#[tokio::test]
async fn private_channels_hide_topic_and_membership_from_outsiders() {
    let ctx = test_context();
    let mut a = Conn::spawn(ctx.clone(), 9906);
    a.register("alice").await;
    a.send("JOIN #priv").await;
    a.expect("366").await;
    a.send("TOPIC #priv :secret plans").await;
    a.expect("TOPIC #priv").await;
    a.send("MODE #priv +p").await;
    a.expect("MODE #priv +p").await;
    a.send("NAMES #priv").await;
    let names = a.expect("366").await;
    assert!(names.contains(" * #priv "), "private NAMES symbol: {names}");

    let mut c = Conn::spawn(ctx.clone(), 9907);
    c.register("carol").await;
    c.send("LIST").await;
    let list = c.expect("323").await;
    assert!(list.contains("#priv"), "private channel unlisted: {list}");
    assert!(!list.contains("secret plans"), "topic leaked: {list}");
    c.send("WHOIS alice").await;
    let whois = c.expect("318").await;
    assert!(!whois.contains("#priv"), "WHOIS leaked: {whois}");
    c.send("NAMES #priv").await;
    let names = c.expect("366").await;
    assert!(!names.contains("alice"), "NAMES leaked: {names}");
}

// ---------------------------------------------------------------------------
// RFC 2812 completeness: SERVICE/SERVLIST/SQUERY, TRACE, SUMMON/USERS (#53)
// ---------------------------------------------------------------------------

fn context_with_service() -> ConnContext {
    let ctx = test_context_with_oper("root", pw("pw"));
    ctx.server
        .services
        .set_configs(vec![ferrixd::config::ServiceConfig {
            name: "stats".to_owned(),
            password: "svcpw".to_owned(),
            hosts: vec!["127.0.0.*".to_owned()],
        }]);
    ctx
}

#[tokio::test]
async fn services_register_list_and_receive_squery() {
    let ctx = context_with_service();

    // Wrong password: refused and disconnected.
    let mut bad = Conn::spawn(ctx.clone(), 9910);
    bad.send("PASS nope").await;
    bad.send("SERVICE stats * * 0 0 :Stats").await;
    bad.expect("464").await;

    let mut svc = Conn::spawn(ctx.clone(), 9911);
    svc.send("PASS svcpw").await;
    svc.send("SERVICE stats * * 0 0 :Network statistics").await;
    let welcome = svc.expect("004").await;
    assert!(
        welcome.contains("383 stats :You are service stats"),
        "{welcome}"
    );
    // Services may not act like users.
    svc.send("JOIN #x").await;
    svc.expect("481").await;

    let mut a = Conn::spawn(ctx.clone(), 9912);
    a.register("alice").await;
    a.send("SERVLIST").await;
    let list = a.expect("235").await;
    assert!(
        list.contains("234 alice stats irc.test * 0 0 :Network statistics"),
        "{list}"
    );
    a.send("SQUERY stats :uptime").await;
    let got = svc.expect("SQUERY").await;
    assert!(
        got.contains(":alice!~alice@127.0.0.1 SQUERY stats :uptime"),
        "{got}"
    );
    // ... and may answer like any client.
    svc.send("NOTICE alice :up 3 days").await;
    a.expect("up 3 days").await;
    a.send("SQUERY nobody :hi").await;
    a.expect("408").await;
    // A service is not a user: WHO does not list it, and its name is taken.
    a.send("WHO *").await;
    let who = a.expect("315").await;
    assert!(!who.contains("stats"), "{who}");
    a.send("NICK stats").await;
    a.expect("433").await;

    // When it leaves, it is gone from SERVLIST.
    svc.send("QUIT").await;
    svc.expect("ERROR").await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    a.send("SERVLIST").await;
    let list = a.expect("235").await;
    assert!(!list.contains(" 234 "), "{list}");
}

#[tokio::test]
async fn trace_shows_operators_details_and_summon_users_are_disabled() {
    let ctx = context_with_service();
    let mut a = Conn::spawn(ctx.clone(), 9913);
    a.register("alice").await;
    let mut b = Conn::spawn(ctx.clone(), 9914);
    b.register("bob").await;

    // A plain user sees no other users.
    b.send("TRACE").await;
    let trace = b.expect("262").await;
    assert!(!trace.contains(" 205 "), "{trace}");
    assert!(
        trace.contains("262 bob irc.test ferrixd-test :End of TRACE"),
        "{trace}"
    );

    a.send(&format!("OPER root {}", pw("pw"))).await;
    a.expect("381").await;
    a.send("TRACE").await;
    let trace = a.expect("262").await;
    assert!(trace.contains("204 alice Oper opers alice"), "{trace}");
    assert!(trace.contains("205 alice User users bob"), "{trace}");
    // bob now sees the operator, still not plain users.
    b.send("TRACE").await;
    let trace = b.expect("262").await;
    assert!(trace.contains("204 bob Oper opers alice"), "{trace}");
    // A single local target, and an unknown one.
    a.send("TRACE bob").await;
    let one = a.expect("262").await;
    assert!(one.contains("205 alice User users bob"), "{one}");
    a.send("TRACE no.such.server").await;
    a.expect("402").await;

    b.send("SUMMON alice").await;
    b.expect("445").await;
    b.send("USERS").await;
    b.expect("446").await;
    // RESTART is operator-only.
    b.send("RESTART").await;
    b.expect("481").await;
}

// ---------------------------------------------------------------------------
// Nick delay and account nick reservation (#41)
// ---------------------------------------------------------------------------

/// Log in over SASL PLAIN and register as `nick`.
async fn sasl_register(c: &mut Conn, account: &str, password: &str, nick: &str) -> String {
    c.send("CAP REQ :sasl").await;
    c.expect("ACK").await;
    c.send("AUTHENTICATE PLAIN").await;
    c.expect("AUTHENTICATE +").await;
    c.send(&format!(
        "AUTHENTICATE {}",
        plain_payload(account, password)
    ))
    .await;
    c.expect("903").await;
    c.send(&format!("NICK {nick}")).await;
    c.send(&format!("USER {nick} 0 * :{nick}")).await;
    c.send("CAP END").await;
    c.expect("001").await
}

#[tokio::test]
async fn ping_timeout_holds_the_nick_for_its_account() {
    let mut ctx = test_context_with_account("alice", pw("hunter2"));
    ctx.ping_interval = Duration::from_millis(150);
    ctx.server.nicks.set_policy(ferrixd::config::NickConfig {
        delay_secs: 60,
        ..Default::default()
    });

    // alice logs in, then stops answering PINGs.
    let mut a = Conn::spawn(ctx.clone(), 9920);
    sasl_register(&mut a, "alice", pw("hunter2"), "alice").await;
    a.expect("Ping timeout").await;
    tokio::time::sleep(Duration::from_millis(100)).await;

    // An impersonator cannot take the nick during the hold...
    let mut m = Conn::spawn(ctx.clone(), 9921);
    m.send("NICK alice").await;
    let reply = m.expect("437").await;
    assert!(reply.contains("temporarily unavailable"), "{reply}");

    // ... but the owner's account can. (Assert on the welcome alone: this
    // context's short ping interval would time the client out again.)
    let mut back = Conn::spawn(ctx.clone(), 9922);
    let welcome = sasl_register(&mut back, "alice", pw("hunter2"), "alice").await;
    assert!(welcome.contains(" 001 alice "), "{welcome}");
}

#[tokio::test]
async fn reserved_account_nicks_rename_squatters_after_the_grace() {
    let ctx = test_context_with_account("alice", pw("hunter2"));
    ctx.server.nicks.set_policy(ferrixd::config::NickConfig {
        reserve_account_nicks: true,
        reservation_grace_secs: 1,
        ..Default::default()
    });
    let mut m = Conn::spawn(ctx.clone(), 9923);
    m.send("NICK alice").await;
    m.send("USER m 0 * :m").await;
    let welcome = m.expect("001").await;
    let warned = if welcome.contains("reserved") {
        welcome
    } else {
        m.expect("reserved").await
    };
    assert!(warned.contains("within 1 seconds"), "{warned}");
    let renamed = m.expect(" NICK ").await;
    assert!(
        renamed.contains(":alice!") && renamed.contains("NICK :Guest"),
        "{renamed}"
    );
}

#[tokio::test]
async fn account_owner_reclaims_a_reserved_nick_immediately() {
    let ctx = test_context_with_account("alice", pw("hunter2"));
    ctx.server.nicks.set_policy(ferrixd::config::NickConfig {
        reserve_account_nicks: true,
        reservation_grace_secs: 300,
        ..Default::default()
    });
    let mut m = Conn::spawn(ctx.clone(), 9924);
    m.register("alice").await;

    let mut owner = Conn::spawn(ctx.clone(), 9925);
    sasl_register(&mut owner, "alice", pw("hunter2"), "alice_").await;
    owner.send("NICK alice").await;
    owner.expect("Reclaiming alice").await;
    let got = owner.expect("NICK :alice").await;
    assert!(got.contains(":alice_!"), "{got}");
    let lost = m.expect("reclaimed by its account owner").await;
    assert!(lost.contains("NICK :Guest"), "{lost}");
}

// ---------------------------------------------------------------------------
// DNSBL checks at connect (#42)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn dnsbl_rejects_listed_addresses_and_marks_others() {
    use ferrixd::config::{DnsblAction, DnsblConfig, DnsblList};
    use std::net::{IpAddr, Ipv4Addr};

    let ctx = test_context_with_oper("root", pw("pw"));
    let list = |zone: &str, action| DnsblList {
        zone: zone.to_owned(),
        codes: vec![],
        action,
        ban_secs: 60,
        reason: "Listed in {zone} ({ip})".to_owned(),
        timeout_ms: 500,
    };
    ctx.server.dnsbl.set_config(DnsblConfig {
        lists: vec![
            list("block.test", DnsblAction::Reject),
            list("mark.test", DnsblAction::Mark),
        ],
        ..DnsblConfig::default()
    });
    ctx.server
        .dnsbl
        .set_resolver(std::sync::Arc::new(|name: String| {
            Box::pin(async move {
                match name.as_str() {
                    "4.3.2.1.block.test" | "8.7.6.5.mark.test" => {
                        Ok(vec![IpAddr::V4(Ipv4Addr::new(127, 0, 0, 2))])
                    }
                    _ => Err(std::io::Error::other("NXDOMAIN")),
                }
            })
        }));

    let mut bad = Conn::spawn_from(ctx.clone(), "1.2.3.4:5000", false);
    let refused = bad.expect("ERROR").await;
    assert!(
        refused.contains("Closing Link: Listed in block.test (1.2.3.4)"),
        "{refused}"
    );

    let mut marked = Conn::spawn_from(ctx.clone(), "5.6.7.8:5000", false);
    marked.register("marked").await;

    // Loopback is never looked up.
    let mut op = Conn::spawn(ctx.clone(), 9930);
    op.register("op").await;
    op.send(&format!("OPER root {}", pw("pw"))).await;
    op.expect("381").await;
    op.send("WHOIS marked").await;
    let whois = op.expect("318").await;
    assert!(
        whois.contains("320 op marked :is listed in DNSBL mark.test"),
        "{whois}"
    );

    let lookups = ctx
        .server
        .metrics
        .labelled
        .get("dnsbl_lookups_total", "block.test");
    assert_eq!(lookups, 2, "loopback must not be looked up");
    assert_eq!(
        ctx.server
            .metrics
            .labelled
            .get("dnsbl_hits_total", "block.test"),
        1
    );
}

// ---------------------------------------------------------------------------
// Account self-service (#39) and e-mail verification (#38)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn self_service_password_cert_email_and_drop() {
    let ctx = test_context_with_account("configured", pw("seedpw"));
    let mut a = Conn::spawn(ctx.clone(), 9940);
    a.register_caps("alice", "standard-replies").await;
    a.send(&format!("REGISTER * * {}", pw("pw1"))).await;
    a.expect("REGISTER SUCCESS alice").await;

    a.send(&format!("ACCOUNT PASSWORD wrong {}", pw("pw2")))
        .await;
    a.expect("INVALID_PASSWORD").await;
    a.send(&format!("ACCOUNT PASSWORD {} {}", pw("pw1"), pw("pw2")))
        .await;
    a.expect("PASSWORD_CHANGED").await;

    // The new password works for SASL, the old one no longer does.
    let mut b = Conn::spawn(ctx.clone(), 9941);
    b.send("CAP REQ :sasl").await;
    b.expect("ACK").await;
    b.send("AUTHENTICATE PLAIN").await;
    b.expect("AUTHENTICATE +").await;
    b.send(&format!(
        "AUTHENTICATE {}",
        plain_payload("alice", pw("pw1"))
    ))
    .await;
    b.expect("904").await;
    let mut c = Conn::spawn(ctx.clone(), 9942);
    sasl_register(&mut c, "alice", pw("pw2"), "alice2").await;
    c.send("CAP REQ :standard-replies").await;
    c.expect("ACK").await;
    // Guessing the current password is bounded per connection.
    for _ in 0..5 {
        c.send("ACCOUNT DROP guess").await;
        c.expect("INVALID_PASSWORD").await;
    }
    c.send(&format!("ACCOUNT DROP {}", pw("pw2"))).await;
    c.expect("Too many failed attempts").await;
    assert!(ctx.server.accounts.exists("alice"));

    let fp = "ab".repeat(32);
    a.send(&format!("ACCOUNT CERT ADD {fp}")).await;
    a.expect("CERT_ADDED").await;
    a.send("ACCOUNT CERT LIST").await;
    let list = a.expect("CERT_END").await;
    assert!(list.contains(&fp), "{list}");
    a.send("ACCOUNT CERT ADD xyz").await;
    a.expect("INVALID_CERT").await;

    a.send("ACCOUNT EMAIL alice@example.test").await;
    a.expect("EMAIL_CHANGED").await;
    a.send("ACCOUNT INFO").await;
    let info = a.expect("certfp").await;
    assert!(info.contains("alice@example.test"), "{info}");
    assert!(info.contains("self-registered"), "{info}");

    // Config-seeded accounts are read-only from IRC.
    let mut d = Conn::spawn(ctx.clone(), 9943);
    sasl_register(&mut d, "configured", pw("seedpw"), "cfg").await;
    d.send(&format!("ACCOUNT PASSWORD {} new", pw("seedpw")))
        .await;
    d.expect("ACCOUNT_READONLY").await;

    a.send("ACCOUNT DROP nope").await;
    a.expect("INVALID_PASSWORD").await;
    a.send(&format!("ACCOUNT DROP {}", pw("pw2"))).await;
    a.expect("DROPPED").await;
    a.expect("901").await;
    // The other session logged in to the account is logged out too.
    c.expect("901").await;
    assert!(!ctx.server.accounts.exists("alice"));
    // ... and the name is free again.
    a.send("REGISTER * * pw3").await;
    a.expect("REGISTER SUCCESS alice").await;
}

#[tokio::test]
async fn registration_requires_email_verification_when_configured() {
    let ctx = test_context();
    let dir = tempfile::tempdir().unwrap();
    let out = dir.path().join("code.txt");
    ctx.server
        .registration
        .set_config(ferrixd::config::RegistrationConfig {
            verification: ferrixd::config::VerificationMode::Command,
            min_password_length: 1,
            command: vec![
                "/bin/sh".to_owned(),
                "-c".to_owned(),
                format!("printf %s \"$FERRIXD_CODE\" > {}", out.display()),
            ],
            ..Default::default()
        });

    let mut c = Conn::spawn(ctx.clone(), 9944);
    c.send("CAP LS 302").await;
    let ls = c.expect(" LS :").await;
    assert!(ls.contains("email-required"), "{ls}");
    c.send("CAP REQ :standard-replies sasl").await;
    c.expect("ACK").await;
    // Before registration completes (`before-connect`).
    c.send(&format!("REGISTER bob * {}", pw("pw"))).await;
    c.expect("INVALID_EMAIL").await;
    c.send(&format!("REGISTER bob bob@example.test {}", pw("pw")))
        .await;
    c.expect("VERIFICATION_REQUIRED bob").await;

    // Unverified: SASL refuses the account.
    c.send("AUTHENTICATE PLAIN").await;
    c.expect("AUTHENTICATE +").await;
    c.send(&format!("AUTHENTICATE {}", plain_payload("bob", pw("pw"))))
        .await;
    c.expect("904").await;

    let mut code = String::new();
    for _ in 0..50 {
        if let Ok(text) = std::fs::read_to_string(&out)
            && !text.is_empty()
        {
            code = text;
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(code.len(), 8, "code was not delivered");
    c.send("VERIFY bob WRONGCODE").await;
    c.expect("INVALID_CODE").await;
    c.send(&format!("VERIFY bob {}", code.to_lowercase())).await;
    c.expect("VERIFY SUCCESS bob").await;
    c.send("NICK bob").await;
    c.send("USER bob 0 * :bob").await;
    c.send("CAP END").await;
    c.expect("001").await;
    c.send("WHOIS bob").await;
    let whois = c.expect("318").await;
    assert!(whois.contains("330 bob bob bob"), "{whois}");
}

async fn sasl_as(conn: &mut Conn, account: &str, password: &str) {
    conn.send("AUTHENTICATE PLAIN").await;
    conn.expect("AUTHENTICATE +").await;
    conn.send(&format!(
        "AUTHENTICATE {}",
        plain_payload(account, password)
    ))
    .await;
    conn.expect(" 903 ").await;
}

/// The text a delivery command wrote to `path`, once it did.
async fn delivered(path: &std::path::Path) -> String {
    for _ in 0..60 {
        if let Ok(text) = std::fs::read_to_string(path)
            && text.ends_with('\n')
        {
            std::fs::remove_file(path).unwrap();
            return text.trim().to_owned();
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("nothing was delivered");
}

/// Codes are delivered by writing `<purpose> <account> <address> <code>` to
/// a file.
fn deliver_to(path: &std::path::Path) -> ferrixd::config::RegistrationConfig {
    ferrixd::config::RegistrationConfig {
        verification: ferrixd::config::VerificationMode::Command,
        command: vec![
            "/bin/sh".to_owned(),
            "-c".to_owned(),
            format!(
                "echo \"$FERRIXD_PURPOSE $FERRIXD_ACCOUNT $FERRIXD_EMAIL $FERRIXD_CODE\" > {}",
                path.display()
            ),
        ],
        ..Default::default()
    }
}

#[tokio::test]
async fn a_forgotten_password_is_reset_by_e_mail() {
    let ctx = test_context();
    let dir = tempfile::tempdir().unwrap();
    let out = dir.path().join("mail");
    let accounts = &ctx.server.accounts;
    accounts
        .register(
            "alice",
            pw("old password"),
            Some("a@example.test".to_owned()),
            None,
        )
        .unwrap();

    // Without a way to send mail there is no reset.
    let mut c = Conn::spawn(ctx.clone(), 13240);
    c.send("ACCOUNT RESET alice").await;
    c.expect("RESET_UNAVAILABLE").await;
    ctx.server.registration.set_config(deliver_to(&out));

    let mut thief = client(&ctx, 13241, "thief", "sasl", &[]).await;
    sasl_as(&mut thief, "alice", pw("old password")).await;
    let token = accounts
        .issue_login_token("alice", accounts.info("alice").unwrap().key, 3_600_000)
        .unwrap()
        .token;

    // The answer does not tell which accounts there are, and it works
    // before the connection is registered.
    c.send("ACCOUNT RESET nobody").await;
    let unknown = c.expect("RESET_REQUESTED").await;
    c.send("ACCOUNT RESET alice").await;
    let known = c.expect("RESET_REQUESTED").await;
    assert_eq!(known.replace("alice", "nobody"), unknown);
    let mail = delivered(&out).await;
    let code = mail
        .strip_prefix("reset alice a@example.test ")
        .expect(&mail)
        .to_owned();

    c.send(&format!(
        "ACCOUNT RESET alice WRONGONE :{}",
        pw("new password")
    ))
    .await;
    c.expect("INVALID_CODE").await;
    c.send(&format!(
        "ACCOUNT RESET nobody WRONGONE :{}",
        pw("new password")
    ))
    .await;
    c.expect("INVALID_CODE").await;
    c.send(&format!("ACCOUNT RESET alice {code} :short")).await;
    c.expect("WEAK_PASSWORD").await;
    assert!(
        accounts
            .verify_password("alice", pw("old password"))
            .is_ok()
    );
    c.send(&format!(
        "ACCOUNT RESET alice {code} :{}",
        pw("new password")
    ))
    .await;
    c.expect("PASSWORD_CHANGED").await;

    assert!(
        accounts
            .verify_password("alice", pw("new password"))
            .is_ok()
    );
    assert!(
        accounts
            .verify_password("alice", pw("old password"))
            .is_err()
    );
    // Whoever was in is out, and so are the tokens.
    thief.expect(" 901 ").await;
    assert!(accounts.login_token_holder("alice", &token).is_none());
    // The code is spent.
    c.send(&format!("ACCOUNT RESET alice {code} :other password"))
        .await;
    c.expect("INVALID_CODE").await;
}

#[tokio::test]
async fn password_resets_are_limited() {
    let ctx = test_context();
    let dir = tempfile::tempdir().unwrap();
    let out = dir.path().join("mail");
    ctx.server.registration.set_config(deliver_to(&out));
    ctx.server
        .accounts
        .register(
            "alice",
            pw("old password"),
            Some("a@example.test".to_owned()),
            None,
        )
        .unwrap();
    // Three mails an hour for an account, whoever asks; nothing tells that
    // the fourth is not sent.
    for i in 0..4 {
        let mut c = Conn::spawn_from(ctx.clone(), &format!("192.0.2.{i}:9"), true);
        c.send("ACCOUNT RESET alice").await;
        c.expect("RESET_REQUESTED").await;
        if i < 3 {
            delivered(&out).await;
        }
    }
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(!out.exists(), "a fourth mail was sent");
    // Five requests an hour from an address.
    let mut c = Conn::spawn_from(ctx.clone(), "192.0.2.77:9", true);
    for i in 0..5 {
        c.send(&format!("ACCOUNT RESET nobody{i}")).await;
        c.expect("RESET_REQUESTED").await;
    }
    c.send("ACCOUNT RESET nobody").await;
    c.expect("TEMPORARILY_UNAVAILABLE").await;
}

#[tokio::test]
async fn a_new_password_has_a_minimum_length() {
    let ctx = test_context_with_oper("root", pw("pw"));
    ctx.server.accounts.set_password("old", pw("pw")).unwrap();
    ctx.server
        .registration
        .set_config(ferrixd::config::RegistrationConfig::default());
    let mut a = Conn::spawn(ctx.clone(), 13242);
    a.send("CAP LS 302").await;
    let ls = a.expect(" LS :").await;
    a.send("CAP REQ :standard-replies").await;
    a.expect("ACK").await;
    assert!(ls.contains("min-password-length=8"), "{ls}");
    a.send("REGISTER alice * 1234567").await;
    let refused = a.expect("REGISTER WEAK_PASSWORD alice").await;
    assert!(refused.contains("at least 8 characters"), "{refused}");
    // Characters, not bytes.
    a.send("REGISTER alice * ääää").await;
    a.expect("REGISTER WEAK_PASSWORD alice").await;
    a.send("REGISTER alice * 12345678").await;
    a.expect("REGISTER SUCCESS alice").await;
    a.send("CAP END").await;
    a.register("alice").await;
    a.send("ACCOUNT PASSWORD 12345678 short").await;
    a.expect("ACCOUNT WEAK_PASSWORD alice").await;
    a.send(&format!("OPER root {}", pw("pw"))).await;
    a.expect(" 381 ").await;
    a.send("ACCOUNT SET alice PASSWORD short").await;
    a.expect("ACCOUNT WEAK_PASSWORD alice").await;
    // An account from before the limit still logs in.
    let mut old = client(&ctx, 13243, "old", "sasl", &[]).await;
    sasl_as(&mut old, "old", pw("pw")).await;
}

// ---------------------------------------------------------------------------
// Server-side message search (#48)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn search_finds_visible_messages_only() {
    let ctx = test_context();
    // Without an index the cap is neither offered nor grantable.
    let mut plain = Conn::spawn(ctx.clone(), 9950);
    plain.send("CAP LS 302").await;
    let ls = plain.expect(" LS :").await;
    assert!(!ls.contains("soju.im/search"), "{ls}");
    plain.send("CAP REQ :soju.im/search").await;
    plain.expect("NAK").await;

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("history.db");
    let (_, sink) = ferrixd::persist::open(&path.display().to_string(), 100).unwrap();
    ctx.server.history.attach_persistence(sink);
    ctx.server
        .attach_search(ferrixd::search::SearchIndex::open(&path, 50).unwrap());

    let mut a = Conn::spawn(ctx.clone(), 9951);
    a.register_caps("alice", "soju.im/search batch server-time")
        .await;
    let mut b = Conn::spawn(ctx.clone(), 9952);
    b.register("bob").await;
    let mut c = Conn::spawn(ctx.clone(), 9953);
    c.register_caps("carol", "soju.im/search batch").await;
    for conn in [&mut a, &mut b] {
        conn.send("JOIN #rust").await;
        conn.expect("366").await;
    }
    b.send("PRIVMSG #rust :the borrow checker strikes again")
        .await;
    b.send("PRIVMSG #rust :unrelated chatter").await;
    b.send("PRIVMSG alice :can I borrow your laptop?").await;
    a.expect("laptop").await;
    // Persistence is write-behind: wait until those rows are committed.
    ctx.server.history.flush_barrier().unwrap().await.unwrap();

    a.send("SEARCH text=borrow").await;
    let batch = a.expect("BATCH -").await;
    assert!(
        batch.contains("BATCH +") && batch.contains("soju.im/search"),
        "{batch}"
    );
    assert!(
        batch.contains("PRIVMSG #rust :the borrow checker strikes again"),
        "{batch}"
    );
    assert!(
        batch.contains("PRIVMSG alice :can I borrow your laptop?"),
        "{batch}"
    );
    assert!(!batch.contains("unrelated"), "{batch}");
    assert!(batch.contains("@batch="), "{batch}");

    a.send("SEARCH in=#rust;from=bob;limit=1").await;
    let one = a.expect("BATCH -").await;
    assert!(
        one.contains("unrelated chatter") && !one.contains("borrow"),
        "{one}"
    );

    // carol is in neither the channel nor the conversation.
    c.send("SEARCH text=borrow").await;
    let none = c.expect("BATCH -").await;
    assert!(!none.contains("@batch="), "{none}");
    c.send("SEARCH in=#rust").await;
    c.expect("INVALID_PARAMS").await;
    c.send("SEARCH bogus=1").await;
    c.expect("INVALID_PARAMS").await;
}

// ---------------------------------------------------------------------------
// Control endpoint: drain (#44)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn drain_refuses_newcomers_and_moves_clients_off() {
    let ctx = test_context();
    let mut a = Conn::spawn(ctx.clone(), 9960);
    a.register("alice").await;
    let data = ferrixd::control::execute(
        &ctx.server,
        "drain",
        &[],
        ferrixd::control::Options {
            shutdown_grace: Duration::from_millis(300),
        },
    )
    .await
    .unwrap();
    assert_eq!(data["draining"], true);
    a.expect("server is restarting").await;
    // Newcomers are turned away at once.
    let mut b = Conn::spawn(ctx.clone(), 9961);
    let refused = b.expect("ERROR").await;
    assert!(refused.contains("restarting"), "{refused}");
    // After the grace period the stragglers are disconnected.
    a.expect("Server restarting").await;
    // A second drain is refused.
    assert!(
        ferrixd::control::execute(&ctx.server, "drain", &[], Default::default())
            .await
            .is_err()
    );
}

#[tokio::test]
async fn control_notice_and_announce_reach_local_users() {
    let ctx = test_context();
    let mut a = Conn::spawn(ctx.clone(), 9962);
    a.register("alice").await;
    let mut b = Conn::spawn(ctx.clone(), 9963);
    b.register("bob").await;
    let opts = ferrixd::control::Options::default();
    let one = ferrixd::control::execute(
        &ctx.server,
        "notice",
        &["alice".to_owned(), "just".to_owned(), "you".to_owned()],
        opts,
    )
    .await
    .unwrap();
    assert_eq!(one["noticed"], "alice");
    let line = a.expect("just you").await;
    assert!(line.contains("NOTICE alice"), "{line}");
    let all = ferrixd::control::execute(
        &ctx.server,
        "announce",
        &["restart".to_owned(), "at".to_owned(), "noon".to_owned()],
        opts,
    )
    .await
    .unwrap();
    assert_eq!(all["recipients"], 2);
    a.expect("restart at noon").await;
    b.expect("restart at noon").await;
    let channels = ferrixd::control::execute(&ctx.server, "channels", &[], opts)
        .await
        .unwrap();
    assert!(channels.as_array().unwrap().is_empty());
}

// ---------------------------------------------------------------------------
// Plugin ABI v4: bot pseudo-client + outbound HTTP (#51), network audit (#35)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn plugin_bot_answers_a_mention_through_an_http_round_trip() {
    use std::collections::HashMap;
    use tokio::io::AsyncReadExt;

    // A stand-in for an LLM endpoint.
    let api = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = api.local_addr().unwrap().port();
    tokio::spawn(async move {
        loop {
            let (mut s, _) = api.accept().await.unwrap();
            let mut buf = vec![0u8; 8192];
            let _ = s.read(&mut buf).await;
            let body = "the answer is 42";
            let _ = s
                .write_all(
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{body}",
                        body.len()
                    )
                    .as_bytes(),
                )
                .await;
        }
    });

    let request =
        format!(r#"{{"method":"POST","url":"http://127.0.0.1:{port}/v1/chat","body":"{{}}"}}"#);
    let say = r##"{"target":"#help","text":"the answer is 42"}"##;
    let esc = |s: &str| s.replace('"', "\\\"");
    let wat = format!(
        r##"(module
          (import "ferrix" "http_request" (func $req (param i32 i32) (result i32)))
          (import "ferrix" "bot_say" (func $say (param i32 i32) (result i32)))
          (memory (export "memory") 1)
          (data (i32.const 0) "{}")
          (data (i32.const 1024) "{}")
          (global $next (mut i32) (i32.const 8192))
          (func (export "alloc") (param i32) (result i32) (global.get $next))
          (func (export "ferrix_on_bot_message") (param i32 i32) (result i32)
            (drop (call $req (i32.const 0) (i32.const {})))
            (i32.const 0))
          (func (export "ferrix_on_http_response") (param i32 i32) (result i32)
            (drop (call $say (i32.const 1024) (i32.const {})))
            (i32.const 0)))"##,
        esc(&request),
        esc(say),
        request.len(),
        say.len()
    );
    let ctx = test_context_with_oper("root", pw("pw"));
    let mut host = ferrixd::plugin::PluginHost::new(ferrixd::plugin::DEFAULT_FUEL);
    host.set_grants(&HashMap::from([(
        "llm".to_owned(),
        vec!["http".to_owned(), "bot".to_owned()],
    )]));
    host.set_http_allow(&HashMap::from([(
        "llm".to_owned(),
        vec![format!("127.0.0.1:{port}")],
    )]));
    host.load_bytes("llm", &wat::parse_str(&wat).unwrap())
        .unwrap();
    ctx.server.attach_plugins(host);
    ferrixd::bot::spawn(
        &ctx.server,
        "llm",
        &ferrixd::config::BotConfig {
            nick: "helper".to_owned(),
            realname: "Help bot".to_owned(),
            channels: vec!["#help".to_owned()],
            reconnect: true,
            offered_in: vec![],
        },
    );

    let mut a = Conn::spawn(ctx.clone(), 9970);
    a.register("alice").await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    a.send("JOIN #help").await;
    let names = a.expect("366").await;
    assert!(names.contains("helper"), "bot not in channel: {names}");
    a.send("WHOIS helper").await;
    let whois = a.expect("318").await;
    assert!(whois.contains(" 335 "), "bot-mode missing: {whois}");

    // Unaddressed chatter is ignored; a mention gets an answer.
    a.send("PRIVMSG #help :anyone around?").await;
    a.send("PRIVMSG #help :helper: what is the answer?").await;
    let answer = a.expect("the answer is 42").await;
    assert!(
        answer.contains(":helper!~bot@bot.irc.test PRIVMSG #help :the answer is 42"),
        "{answer}"
    );
    let actions = &ctx.server.metrics.plugin_actions;
    assert_eq!(
        actions
            .get(&("llm".to_owned(), "http"))
            .map(|v| v.load(std::sync::atomic::Ordering::Relaxed)),
        Some(1)
    );
}

/// The capabilities a client needs for the commands of bots.
const BOT_CMDS: &str = "message-tags batch echo-message labeled-response draft/bot-cmds";

fn b64(json: &str) -> String {
    use base64::Engine;
    base64::engine::general_purpose::STANDARD.encode(json)
}

/// Instance of a plugin that no real one comes after.
const LATEST: u64 = u64::MAX;

/// A server whose bot `helper` in #help knows the command `weather`. The
/// plugin sends alice what it is called with, and answers "sunny".
async fn weather_bot() -> ConnContext {
    let ctx = test_context();
    weather_bot_on(&ctx, WEATHER, &[]).await;
    ctx
}

const WEATHER: &str = r#"{"commands":[{"name":"weather","description":"Look it up","contexts":["public","private"],"options":[{"name":"city","type":"string","required":true}]},{"name":"purge","description":"Clean up","contexts":["private"],"requires":{"min-channel-rank":"op"}}]}"#;

/// As [`weather_bot`], with the commands `list` and for the operators of the
/// channels `offered_in`.
async fn weather_bot_on(ctx: &ConnContext, list: &str, offered_in: &[&str]) {
    use std::collections::HashMap;
    let say = r##"{"target":"alice","text":"sunny","reply_to":"m1","notice":true,"channel_context":"#help"}"##;
    let esc = |s: &str| s.replace('"', "\\\"");
    let wat = format!(
        r##"(module
          (import "ferrix" "bot_commands" (func $describe (param i32 i32) (result i32)))
          (import "ferrix" "bot_say" (func $say (param i32 i32) (result i32)))
          (import "ferrix" "send_notice" (func $tell (param i32 i32 i32 i32) (result i32)))
          (memory (export "memory") 1)
          (data (i32.const 0) "{}")
          (data (i32.const 1024) "{}")
          (data (i32.const 2048) "alice")
          (func (export "alloc") (param i32) (result i32) (i32.const 8192))
          (func (export "ferrix_on_bot_status") (param i32 i32) (result i32)
            (drop (call $describe (i32.const 0) (i32.const {})))
            (i32.const 0))
          (func (export "ferrix_on_bot_command") (param $p i32) (param $n i32) (result i32)
            (drop (call $tell (i32.const 2048) (i32.const 5) (local.get $p) (local.get $n)))
            (drop (call $say (i32.const 1024) (i32.const {})))
            (i32.const 0)))"##,
        esc(list),
        esc(say),
        list.len(),
        say.len()
    );
    let mut host = ferrixd::plugin::PluginHost::new(ferrixd::plugin::DEFAULT_FUEL);
    host.set_grants(&HashMap::from([(
        "weather".to_owned(),
        vec!["bot".to_owned(), "send_notice".to_owned()],
    )]));
    host.load_bytes("weather", &wat::parse_str(&wat).unwrap())
        .unwrap();
    ctx.server.attach_plugins(host);
    ferrixd::bot::spawn(
        &ctx.server,
        "weather",
        &ferrixd::config::BotConfig {
            nick: "helper".to_owned(),
            realname: "Help bot".to_owned(),
            channels: vec!["#help".to_owned()],
            reconnect: true,
            offered_in: offered_in.iter().map(|m| (*m).to_owned()).collect(),
        },
    );
    tokio::time::sleep(Duration::from_millis(100)).await;
}

/// A call is checked against what the plugin described. If the plugin is
/// replaced before the call arrives, the new one may allow others to call it.
#[tokio::test]
async fn a_call_checked_for_an_earlier_instance_does_not_reach_the_plugin() {
    let ctx = test_context();
    // (It describes nothing itself: this is no list.)
    weather_bot_on(&ctx, "{}", &[]).await;
    let mut alice = client(&ctx, 9969, "alice", BOT_CMDS, &["#help"]).await;
    let call = b64(r#"{"name":"weather","options":{"city":"Berlin"}}"#);
    for (instance, answer) in [(0, "bot-cmd-error=INVALID_COMMAND"), (LATEST, "sunny")] {
        let list = ferrixd::botcmds::List::parse(WEATHER).unwrap();
        ctx.server.bots.describe("weather", instance, list);
        alice
            .send(&format!("@+draft/bot-cmd={call} TAGMSG #help"))
            .await;
        let got = alice.expect(answer).await;
        if instance == 0 {
            assert!(got.contains("have just changed"), "{got}");
            assert!(!alice.sync().await.contains("sunny"));
        }
    }
}

/// The place to do that is `ferrix_on_load`, before there is a server.
#[test]
fn a_plugin_describes_its_bot_s_commands_while_it_is_loaded() {
    let wat = r#"(module
      (import "ferrix" "bot_commands" (func $describe (param i32 i32) (result i32)))
      (memory (export "memory") 1)
      (data (i32.const 0) "{\"commands\":[{\"name\":\"roll\",\"description\":\"Dice\",\"contexts\":[\"pm\"]}]}")
      (func (export "alloc") (param i32) (result i32) (i32.const 1024))
      (func (export "ferrix_on_load") (param i32 i32) (result i32)
        (call $describe (i32.const 0) (i32.const 69))))"#;
    let mut host = ferrixd::plugin::PluginHost::new(ferrixd::plugin::DEFAULT_FUEL);
    host.set_grants(&std::collections::HashMap::from([(
        "dice".to_owned(),
        vec!["bot".to_owned()],
    )]));
    let ctx = test_context();
    // Also when the bot is away, as it is then.
    let world: std::sync::Weak<dyn ferrixd::plugin::WorldView> = Arc::downgrade(&ctx.server) as _;
    host.set_world(world);
    host.load_bytes("dice", &wat::parse_str(wat).unwrap())
        .unwrap();
    ctx.server.attach_plugins(host);
    assert!(ctx.server.bots.list("dice").is_some_and(|l| l.has("roll")));
}

#[tokio::test]
async fn a_plugin_bot_describes_its_commands_and_gets_checked_calls() {
    let ctx = weather_bot().await;
    let mut alice = client(&ctx, 9972, "alice", BOT_CMDS, &["#help"]).await;
    alice.send("@+draft/bot-cmds-query TAGMSG #help").await;
    let list = alice.expect("+draft/bot-cmds=").await;
    assert!(list.contains(":helper!"), "{list}");
    let value = list
        .rsplit("+draft/bot-cmds=")
        .next()
        .and_then(|v| v.split([';', ' ']).next())
        .unwrap();
    let json = {
        use base64::Engine;
        let bytes = base64::engine::general_purpose::STANDARD.decode(value);
        serde_json::from_slice::<serde_json::Value>(&bytes.unwrap()).unwrap()
    };
    assert_eq!(json["commands"][0]["name"], "weather");

    // Who asked a moment ago may ask again when there are other commands.
    let other = r#"{"commands":[{"name":"other","description":"d","contexts":["pm"]}]}"#;
    let parse = |json: &str| ferrixd::botcmds::List::parse(json).unwrap();
    ctx.server.bots.describe("weather", LATEST, parse(other));
    alice.expect("+draft/bot-cmds-changed").await;
    alice.send("@+draft/bot-cmds-query TAGMSG #help").await;
    let list = alice.expect("+draft/bot-cmds=").await;
    assert!(!list.contains(value), "{list}");
    ctx.server
        .bots
        .describe("weather", LATEST, parse(&json.to_string()));
    alice.expect("+draft/bot-cmds-changed").await;

    // A call that fits reaches the plugin, with what the server knows.
    let call = b64(r#"{"name":"weather","options":{"city":"Berlin"}}"#);
    alice
        .send(&format!("@+draft/bot-cmd={call} TAGMSG #help"))
        .await;
    let event = alice.expect(r#""command":"weather""#).await;
    for part in [
        r#""source":"alice""#,
        r#""context":"public""#,
        r##""channel":"#help""##,
        r#""options":{"city":"Berlin"}"#,
        r#""msgid":"#,
    ] {
        assert!(event.contains(part), "{part}: {event}");
    }
    let answer = alice.expect("sunny").await;
    assert!(
        answer.contains("+reply=m1") && answer.contains("+draft/channel-context=#help"),
        "{answer}"
    );

    // The others get an error and never reach it.
    for (json, target, code) in [
        (r#"{"name":"weather"}"#, "#help", "INVALID_OPTIONS"),
        (r#"{"name":"nope"}"#, "helper", "INVALID_COMMAND"),
        (
            r#"{"name":"weather","options":{"city":"x"}}"#,
            "helper",
            "BAD_CONTEXT",
        ),
        (
            r##"{"name":"purge","channel":"#help"}"##,
            "helper",
            "NOT_PERMITTED",
        ),
        (
            r##"{"name":"purge","channel":"#other"}"##,
            "helper",
            "BAD_CONTEXT",
        ),
    ] {
        alice
            .send(&format!("@+draft/bot-cmd={} TAGMSG {target}", b64(json)))
            .await;
        let got = alice.expect(" NOTICE alice ").await;
        assert!(
            got.contains(&format!("+draft/bot-cmd-error={code};+reply=")),
            "{json}: {got}"
        );
        assert!(!got.contains(r#""command""#), "{got}");
    }

    // In a channel, a name the bot does not know may be another bot's.
    let other = b64(r#"{"name":"nope"}"#);
    alice
        .send(&format!("@+draft/bot-cmd={other} TAGMSG #help"))
        .await;
    alice.send("PING quiet").await;
    let got = alice.expect("PONG").await;
    assert!(!got.contains("bot-cmd-error"), "{got}");
}

/// A plugin comes, is replaced and goes while a client is connected and its
/// bot is in a channel.
#[tokio::test]
async fn a_plugin_is_loaded_replaced_and_unloaded_without_a_restart() {
    use ferrixd::control::{Options, execute};
    // Describes the command `name` when its bot is there, and announces `text`
    // on every tick.
    let module = |name: &str, text: &str| {
        let list = format!(
            r#"{{"commands":[{{"name":"{name}","description":"d","contexts":["public"]}}]}}"#
        );
        let wat = format!(
            r##"(module
              (import "ferrix" "bot_commands" (func $describe (param i32 i32) (result i32)))
              (import "ferrix" "bot_say" (func $say (param i32 i32) (result i32)))
              (memory (export "memory") 1)
              (data (i32.const 0) "{}")
              (data (i32.const 1024) "{}")
              (func (export "alloc") (param i32) (result i32) (i32.const 8192))
              (func (export "ferrix_on_bot_status") (param i32 i32) (result i32)
                (call $describe (i32.const 0) (i32.const {})))
              (func (export "ferrix_on_timer") (param i32 i32) (result i32)
                (call $say (i32.const 1024) (i32.const {}))))"##,
            list.replace('"', "\\\""),
            format!(r##"{{"target":"#help","text":"{text}"}}"##).replace('"', "\\\""),
            list.len(),
            r##"{"target":"#help","text":""}"##.len() + text.len(),
        );
        wat::parse_str(wat).unwrap()
    };
    let dir = empty_dir("plugin-live");
    let mut config: ferrixd::config::PluginsConfig = toml::from_str(
        r##"
        dir = "/unused"
        [grants]
        dice = ["bot"]
        [bots.dice]
        nick = "dicer"
        channels = ["#help"]
        "##,
    )
    .unwrap();
    let ctx = test_context_with_oper("root", pw("pw"));
    let run = async |args: &[&str]| {
        let args: Vec<String> = args.iter().map(|a| (*a).to_owned()).collect();
        execute(&ctx.server, "plugin", &args, Options::default()).await
    };
    let err = run(&["load", "dice"]).await.unwrap_err();
    assert!(err.contains("not configured"), "{err}");

    let mut host = ferrixd::plugin::PluginHost::new(ferrixd::plugin::DEFAULT_FUEL);
    host.configure(&config);
    // The directory comes later: that is no reason to restart either.
    let plugins = dir.path().join("plugins");
    assert!(host.load_dir(&plugins).is_err());
    std::fs::create_dir(&plugins).unwrap();
    let file = plugins.join("dice.wasm");
    let world: std::sync::Weak<dyn ferrixd::plugin::WorldView> = Arc::downgrade(&ctx.server) as _;
    host.set_world(world);
    ctx.server.attach_plugins(host);
    let tick = || {
        if let Some(plugins) = ctx.server.plugins() {
            ctx.server.apply_plugin_actions(plugins.on_timer(1).actions);
        }
    };
    let mut alice = client(&ctx, 9973, "alice", BOT_CMDS, &["#help"]).await;
    let mut op = client(&ctx, 9974, "op", "", &[]).await;
    op.send(&format!("OPER root {}", pw("pw"))).await;
    op.expect(" 381 ").await;

    std::fs::write(&file, module("roll", "first")).unwrap();
    let done = run(&["load", "dice"]).await.unwrap();
    assert_eq!(done["result"], "loaded");
    assert_eq!(done["bot"], true);
    op.expect("Plugin dice: load by the administrator").await;
    alice.expect(":dicer!").await;
    let commands = || ctx.server.bots.list("dice").unwrap();
    for _ in 0..50 {
        if ctx.server.bots.list("dice").is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(commands().has("roll"));
    tick();
    alice.expect(":first").await;

    // A module that is refused leaves the old one at work.
    let no_memory = wat::parse_str(
        r#"(module (memory (export "memory") 1)
          (func (export "alloc") (param i32) (result i32) (i32.const 65536))
          (func (export "ferrix_on_load") (param i32 i32) (result i32) (i32.const 0)))"#,
    )
    .unwrap();
    for refused in [&b"broken"[..], &no_memory] {
        std::fs::write(&file, refused).unwrap();
        assert!(run(&["reload", "dice"]).await.is_err());
    }
    tick();
    alice.expect(":first").await;

    // The bot stays; its commands are those of the new module.
    std::fs::write(&file, module("flip", "second")).unwrap();
    assert_eq!(
        run(&["reload", "dice"]).await.unwrap()["result"],
        "reloaded"
    );
    assert!(commands().has("flip") && !commands().has("roll"));
    tick();
    let mut seen = Vec::new();
    loop {
        let line = alice.expect("").await;
        let last = line.contains(":second");
        seen.push(line);
        if last {
            break;
        }
    }
    assert!(
        !seen
            .iter()
            .any(|l| l.contains(" QUIT ") || l.contains(" JOIN ")),
        "{seen:?}"
    );

    // With another entry in the configuration it is another bot.
    config.bots.get_mut("dice").unwrap().nick = "croupier".to_owned();
    ctx.server.plugin_host().unwrap().configure(&config);
    run(&["reload", "dice"]).await.unwrap();
    let line = alice.expect(" QUIT ").await;
    assert!(line.contains(":dicer!"), "{line}");
    alice.expect(":croupier!").await;

    // Unloaded, nothing of it is left, and it may come again at once.
    for _ in 0..2 {
        let done = run(&["unload", "dice"]).await.unwrap();
        assert_eq!(done["store_saved"], true);
        let line = alice.expect(" QUIT ").await;
        assert!(line.contains(":croupier!"), "{line}");
        assert!(ctx.server.bots.list("dice").is_none());
        assert!(ctx.server.bots.offers(&ctx.server).is_empty());
        assert!(ctx.server.plugins().is_none(), "no timer finds it");
        assert!(run(&["unload", "dice"]).await.is_err());
        run(&["load", "dice"]).await.unwrap();
        alice.expect(":croupier!").await;
    }
}

/// Send `pieces` to `target` in a batch of `draft/bot-cmds`.
async fn send_commands(bot: &mut Conn, target: &str, pieces: &[&str]) {
    bot.send(&format!("BATCH +l draft/bot-cmds {target}")).await;
    for piece in pieces {
        bot.send(&format!("@batch=l;+draft/bot-cmds={piece} TAGMSG {target}"))
            .await;
    }
    bot.send("BATCH -l").await;
}

/// What a client gets of the pieces "aaaa" and "bbbb": them, in one batch.
fn assert_in_one_batch(got: &str) {
    let lines: Vec<&str> = got.lines().filter(|l| l.contains("abot!")).collect();
    let [start, first, second, end] = lines[..] else {
        panic!("{got}");
    };
    let reference = start.split("BATCH +").nth(1).unwrap();
    let reference = reference.strip_suffix(" draft/bot-cmds").unwrap();
    for (line, piece) in [(first, "aaaa"), (second, "bbbb")] {
        assert!(line.contains(&format!("batch={reference};")), "{got}");
        assert!(line.contains(&format!("+draft/bot-cmds={piece}")), "{got}");
        assert!(!line.contains("ferrix.chat/batch"), "{got}");
    }
    assert!(end.ends_with(&format!("BATCH -{reference}")), "{got}");
}

#[tokio::test]
async fn a_long_list_of_commands_arrives_in_one_batch() {
    let (_hub, _leaf, hub_ctx, leaf_ctx) = linked_call_servers("botcmds").await;
    let mut abot = client(&hub_ctx, 13420, "abot", BOT_CMDS, &["#t"]).await;
    let mut here = client(&hub_ctx, 13421, "here", BOT_CMDS, &["#t"]).await;
    let mut there = client(&leaf_ctx, 13422, "there", BOT_CMDS, &["#t"]).await;
    // Has the tags, but cannot read a batch: a piece alone is of no use.
    let mut plain = client(&leaf_ctx, 13423, "plain", "message-tags", &["#t"]).await;
    abot.expect("plain!").await;
    for (nick, conn) in [("here", &mut here), ("there", &mut there)] {
        conn.sync().await;
        send_commands(&mut abot, nick, &["aaaa", "bbbb"]).await;
        assert_in_one_batch(&conn.expect("BATCH -").await);
        // The echo.
        assert_in_one_batch(&abot.expect("BATCH -").await);
    }
    send_commands(&mut abot, "plain", &["aaaa", "bbbb"]).await;
    abot.send("PRIVMSG plain :done").await;
    let got = plain.expect(":done").await;
    assert!(!got.contains("bot-cmds"), "{got}");
}

/// The nick may change hands while the list is on its way.
#[tokio::test]
async fn a_list_of_commands_goes_to_the_user_it_was_opened_for() {
    let ctx = test_context();
    let mut abot = client(&ctx, 9976, "abot", BOT_CMDS, &["#t"]).await;
    let mut bob = client(&ctx, 9977, "bob", BOT_CMDS, &["#t"]).await;
    let mut eve = client(&ctx, 9978, "eve", BOT_CMDS, &["#t"]).await;
    abot.expect("eve!").await;
    let piece = "@batch=l;+draft/bot-cmds=aaaa TAGMSG bob";
    for step in ["renamed", "gone"] {
        let open = if step == "gone" { "robert" } else { "bob" };
        abot.send(&format!("BATCH +l draft/bot-cmds {open}")).await;
        abot.send(&piece.replace("bob", open)).await;
        abot.sync().await;
        if step == "renamed" {
            bob.send("NICK robert").await;
            abot.expect("NICK").await;
            eve.send("NICK bob").await;
            abot.expect("NICK").await;
            abot.send("BATCH -l").await;
            let got = bob.expect("BATCH -").await;
            assert!(got.contains(" TAGMSG robert\r\n"), "{got}");
        } else {
            bob.send("QUIT").await;
            abot.expect("QUIT").await;
            eve.send("NICK robert").await;
            abot.expect("NICK").await;
            abot.send("BATCH -l").await;
            abot.expect(" 401 abot robert ").await;
        }
    }
    abot.send("PRIVMSG robert :done").await;
    let got = eve.expect(":done").await;
    assert!(!got.contains("bot-cmds"), "{got}");
}

#[tokio::test]
async fn a_batch_of_commands_is_checked() {
    let ctx = test_context();
    let mut abot = client(&ctx, 9973, "abot", BOT_CMDS, &["#t"]).await;
    let mut bob = client(&ctx, 9974, "bob", BOT_CMDS, &["#t"]).await;
    abot.expect("bob!").await;
    abot.send("BATCH +c draft/bot-cmds #t").await;
    abot.expect("FAIL BATCH BOT_CMDS_INVALID").await;
    abot.send("BATCH -c").await;
    let long = "a".repeat(3000);
    let too_much: Vec<&str> = std::iter::repeat_n(long.as_str(), 11).collect();
    for pieces in [&[][..], &["not*base64"], &too_much] {
        send_commands(&mut abot, "bob", pieces).await;
        abot.expect("FAIL BATCH BOT_CMDS_INVALID").await;
    }
    for line in [
        "@batch=l PRIVMSG bob :x",
        "@batch=l;+draft/bot-cmds=aaaa TAGMSG abot",
        "@batch=l;+typing=active TAGMSG bob",
    ] {
        abot.send("BATCH +l draft/bot-cmds bob").await;
        abot.send(line).await;
        abot.expect("FAIL BATCH BOT_CMDS_INVALID").await;
        abot.send("BATCH -l").await;
    }
    abot.send("PRIVMSG bob :done").await;
    let got = bob.expect(":done").await;
    assert!(!got.contains("bot-cmds"), "{got}");
    // Without the capability, the type is unknown.
    let mut old = client(&ctx, 9975, "old", "message-tags batch", &[]).await;
    old.send("BATCH +l draft/bot-cmds bob").await;
    old.expect("FAIL BATCH UNKNOWN_TYPE l draft/bot-cmds").await;
}

/// A bot can be behind with its queue. By then the caller has another nick,
/// and an operator has the one the call came from.
#[tokio::test]
async fn a_call_is_of_who_sent_it_not_of_who_has_the_nick() {
    let ctx = weather_bot().await;
    let mut caller = client(&ctx, 9977, "caller", BOT_CMDS, &["#help"]).await;
    let mut op = client(&ctx, 9978, "op", BOT_CMDS, &["#help"]).await;
    let op_id = ctx.server.find_client("op").unwrap().id;
    let channel = ctx.server.find_channel("#help").unwrap();
    let prefix = |id, op| channel.data.lock().members.get_mut(&id).unwrap().prefix.op = op;
    prefix(op_id, true);
    let uid = |nick: &str| {
        ctx.server
            .local_uid(ctx.server.find_client(nick).unwrap().id)
    };
    let call = b64(r##"{"name":"purge","channel":"#help"}"##);
    let late = |uid: &str, nick: &str| {
        let line = format!(
            "@ferrix.chat/sender={uid};msgid=late;+draft/bot-cmd={call} :{nick}!c@h TAGMSG helper\r\n"
        );
        ctx.server.find_client("helper").unwrap().send(line.into());
    };
    let caller_uid = uid("caller");
    let op_uid = uid("op");
    caller.send("NICK before").await;
    caller.expect("NICK").await;
    op.send("NICK caller").await;
    op.expect("NICK :caller").await;
    late(&caller_uid, "caller");
    let got = caller.expect(" NOTICE before ").await;
    assert!(got.contains("+draft/bot-cmd-error=NOT_PERMITTED"), "{got}");
    assert!(!op.sync().await.contains("bot-cmd-error"));

    // The operator may, whoever has the old nick now. The plugin learns the
    // nick to answer to.
    let mut alice = client(&ctx, 9979, "alice", BOT_CMDS, &["#help"]).await;
    late(&op_uid, "op");
    let told = alice.expect(r#""command":"purge""#).await;
    assert!(told.contains(r#""source":"caller""#), "{told}");
    // Nobody is there any more to have called it.
    late("1ZZ99", "caller");
    let quiet = alice.sync().await + &op.sync().await;
    assert!(
        !quiet.contains("purge") && !quiet.contains("bot-cmd-error"),
        "{quiet}"
    );
}

/// Clients never see the tag that tells a bot who sent a message.
#[tokio::test]
async fn the_id_of_a_sender_is_for_bots_only() {
    let ctx = weather_bot().await;
    let mut alice = client(&ctx, 9987, "alice", BOT_CMDS, &["#help"]).await;
    let mut bob = client(&ctx, 9988, "bob", BOT_CMDS, &["#help"]).await;
    alice.send("PRIVMSG #help :one").await;
    alice.send("@+x=1 TAGMSG #help").await;
    alice.send("@+x=2 TAGMSG bob").await;
    alice.send("PRIVMSG bob :last").await;
    let got = bob.expect(":last").await + &alice.sync().await;
    assert!(
        got.contains("+x=2") && !got.contains("ferrix.chat/sender"),
        "{got}"
    );
    // Nor can they claim to be somebody.
    alice.send("CAP REQ :ferrix.chat/sender").await;
    alice.expect(" NAK ").await;
    let call = b64(r#"{"name":"weather","options":{"city":"x"}}"#);
    alice
        .send(&format!(
            "@ferrix.chat/sender=1ZZ99;+draft/bot-cmd={call} TAGMSG #help"
        ))
        .await;
    alice.expect(r#""source":"alice""#).await;
}

/// Questions for commands and their answers are of the moment, even with a
/// tag that keeps others in the history, here or on a linked server.
#[tokio::test]
async fn questions_for_commands_and_calls_are_not_kept() {
    let (_hub, _leaf, ctx, leaf_ctx) = linked_call_servers("botkeep").await;
    let caps = "message-tags batch server-time draft/chathistory draft/event-playback";
    let mut alice = client(&ctx, 13450, "alice", caps, &["#t"]).await;
    let mut there = client(&leaf_ctx, 13451, "there", caps, &["#t"]).await;
    alice.expect("there!").await;
    for tag in [
        "+draft/bot-cmds-query",
        "+draft/bot-cmds=aaaa",
        "+draft/bot-cmds-changed",
        "+draft/bot-cmd=aaaa",
        "+draft/react=y;+reply=m;+draft/bot-cmd=aaaa",
    ] {
        for target in ["#t", "there"] {
            alice
                .send(&format!("@+draft/persist;{tag} TAGMSG {target}"))
                .await;
        }
    }
    for target in ["there", "#t"] {
        alice
            .send(&format!("@+draft/persist;+x=kept TAGMSG {target}"))
            .await;
    }
    alice.send("PRIVMSG #t :last").await;
    alice.sync().await;
    there.expect(":last").await;
    for (conn, other) in [(&mut alice, "there"), (&mut there, "alice")] {
        for target in ["#t", other] {
            let replay = reply(conn, &format!("CHATHISTORY LATEST {target} * 10")).await;
            assert!(replay.contains("+x=kept"), "{target}: {replay}");
            assert!(!replay.contains("draft/bot-cmd"), "{target}: {replay}");
        }
    }
}

/// The capabilities a client needs for the steps of bots.
const BOT_TOOLS: &str = "message-tags batch echo-message labeled-response draft/event-playback draft/chathistory draft/bot-tools";

const BOT_LISTS: &str =
    "message-tags batch standard-replies echo-message draft/bot-cmds obby.world/channel-bots";

/// What the bot lists in `got` say: `event nick channels commands`, or
/// `nick` for a bot whose commands the server does not know.
fn listed(got: &str) -> Vec<String> {
    use base64::Engine;
    got.lines()
        .filter(|line| line.contains(" TAGMSG *"))
        .map(|line| {
            let Some(value) = line.split("obby.world/bot-info=").nth(1) else {
                let mask = line.split(" :").nth(1).unwrap();
                return mask.split('!').next().unwrap().to_owned();
            };
            let json = base64::engine::general_purpose::STANDARD
                .decode(value.split([' ', ';']).next().unwrap())
                .unwrap();
            let info: serde_json::Value = serde_json::from_slice(&json).unwrap();
            let words = |list: &serde_json::Value, name: Option<&str>| {
                let list = list.as_array().cloned().unwrap_or_default();
                let word = |w: &serde_json::Value| name.map_or(w.clone(), |n| w[n].clone());
                let words: Vec<String> = list
                    .iter()
                    .map(|w| word(w).as_str().unwrap().to_owned())
                    .collect();
                words.join(",")
            };
            format!(
                "{} {} {} {}",
                info["event"].as_str().unwrap(),
                info["nick"].as_str().unwrap(),
                words(&info["channels"], None),
                words(&info["commands"], Some("name")),
            )
            .trim_end()
            .to_owned()
        })
        .collect()
}

#[tokio::test]
async fn a_client_is_told_which_bots_a_channel_has() {
    let (_hub, _leaf, ctx, leaf_ctx) = linked_call_servers("botlists").await;
    let list = WEATHER.replacen("\"private\"]", "\"private\",\"pm\"]", 1);
    weather_bot_on(&ctx, &list, &[]).await;
    let mut there = client(&leaf_ctx, 13500, "there", "", &["#c"]).await;
    there.send("MODE there +B").await;
    there.sync().await;
    let mut here = client(&ctx, 13501, "here", "message-tags", &["#c", "#secret"]).await;
    here.send("MODE #secret +s").await;
    here.send("MODE here +B").await;
    here.sync().await;

    // After connecting: the bot anybody can write to, without its channels.
    let mut alice = Conn::spawn(ctx.clone(), 13502);
    let welcome = alice.register_caps("alice", BOT_LISTS).await + &alice.sync().await;
    assert_eq!(listed(&welcome), ["add helper  weather,purge"], "{welcome}");
    let batch = welcome.split("BATCH +").nth(1).unwrap();
    let id = batch.split(' ').next().unwrap();
    assert!(batch.starts_with(&format!("{id} obby.world/bot-list\r\n")));
    assert!(
        batch.contains(&format!("@batch={id};draft/bot-cmds=weather,purge;obby")),
        "{batch}"
    );
    assert!(batch.contains(&format!("BATCH -{id}")), "{batch}");

    // After joining: the bots there, also of the other server.
    let got = reply(&mut alice, "JOIN #c").await;
    let mut bots = listed(&got);
    bots.sort();
    assert_eq!(bots, ["here", "there"], "{got}");
    assert!(got.find(" JOIN ").unwrap() < got.find("bot-list").unwrap());
    let got = reply(&mut alice, "JOIN #help").await;
    assert_eq!(listed(&got), ["add helper #help weather,purge"], "{got}");
    assert!(!got.contains("secret"));

    // Later changes come by themselves.
    let mut news = async |what: &str| {
        let got = alice.expect("BATCH -").await;
        assert_eq!(listed(&got), [what], "{got}");
    };
    here.send("MODE here -B").await;
    news("remove here").await;
    here.send("MODE here +B").await;
    news("here").await;
    here.send("PART #c").await;
    news("remove here").await;
    there.send("PART #c").await;
    news("remove there").await;
    there.send("JOIN #c").await;
    news("there").await;
    there.send("QUIT").await;
    news("remove there").await;
    let list = WEATHER.replace("purge", "clean");
    ctx.server.bots.describe(
        "weather",
        LATEST,
        ferrixd::botcmds::List::parse(&list).unwrap(),
    );
    news("update helper #help weather,clean").await;

    // Who leaves a channel is told which bots are out of sight.
    let got = reply(&mut alice, "PART #help").await;
    assert_eq!(listed(&got), ["remove helper"], "{got}");

    // Others get none of it, and a channel that hides its members says nothing.
    here.send("PART #help").await;
    let mut old = client(&ctx, 13503, "old", BOT_CMDS, &["#help"]).await;
    let got = reply(&mut old, "PRIVMSG #help :x").await;
    assert!(!got.contains("bot-list") && !got.contains("bot-info"));
    // Who asks for the lists later gets them then.
    let got = reply(&mut old, "CAP REQ :obby.world/channel-bots").await;
    assert_eq!(listed(&got), ["add helper #help weather,clean"], "{got}");
    reply(&mut here, "JOIN #quiet").await;
    let oper = ctx.server.find_channel("#quiet").unwrap();
    oper.data.lock().modes.anonymous = true;
    let got = reply(&mut alice, "JOIN #quiet").await;
    assert!(!got.contains("bot-list"), "{got}");
}

/// More bots than the client's queue has room for: it gets them all, as it
/// reads.
#[tokio::test]
async fn a_long_list_of_bots_comes_in_parts() {
    let ctx = test_context();
    let mut bots = Vec::new();
    for n in 0..60 {
        let mut bot = client(&ctx, 13520 + n, &format!("bot{n}"), "", &["#c"]).await;
        bot.send(&format!("MODE bot{n} +B")).await;
        bot.sync().await;
        bots.push(bot);
    }
    let caps = format!("CAP REQ :{BOT_LISTS}");
    let (entry, mut queue) = ferrixd::state::ClientEntry::new(99_001, "127.0.0.1".to_owned(), 40);
    let peer = "127.0.0.1:9".parse().unwrap();
    let mut session = ferrixd::session::Session::new(ctx.server.clone(), entry.clone(), peer, None);
    let mut got = String::new();
    let mut read = |got: &mut String| {
        while let Ok(ferrixd::state::Outbound::Line(line)) = queue.try_recv() {
            got.push_str(&String::from_utf8_lossy(&line));
        }
    };
    for line in [
        "CAP LS 302",
        &caps,
        "NICK alice",
        "USER a 0 * :a",
        "CAP END",
        "JOIN #c",
    ] {
        let message = ferrix_protocol::Message::parse(line.as_bytes()).unwrap();
        ferrixd::command::dispatch(&mut session, &message);
        read(&mut got);
    }
    assert!((1..60).contains(&listed(&got).len()), "{got}");
    for _ in 0..50 {
        tokio::time::sleep(Duration::from_millis(100)).await;
        read(&mut got);
    }
    let mut names = listed(&got);
    names.sort();
    names.dedup();
    assert_eq!(names.len(), 60, "{got}");
    assert!(entry.take_kill_reason().is_none());
}

#[tokio::test]
async fn a_channel_that_is_gone_leaves_no_requests_behind() {
    let ctx = test_context();
    weather_bot_on(&ctx, WEATHER, &["#pub"]).await;
    let mut op = client(&ctx, 13590, "op", BOT_LISTS, &["#pub"]).await;
    let mut eve = client(&ctx, 13591, "eve", BOT_LISTS, &[]).await;
    let got = reply(&mut op, "CHANNEL #pub BOT ASK helper :between us").await;
    assert!(got.contains("BOT_ASKED"), "{got}");
    reply(&mut op, "PART #pub").await;
    reply(&mut eve, "JOIN #pub").await;
    let got = reply(&mut eve, "CHANNEL #pub BOT").await;
    assert!(got.contains("BOT #pub helper OFFERED"), "{got}");
    assert!(!got.contains("between us"), "{got}");
}

#[tokio::test]
async fn operators_of_a_channel_bring_in_the_bots_released_for_it() {
    let ctx = test_context();
    weather_bot_on(&ctx, WEATHER, &["#pub*"]).await;
    let mut op = client(&ctx, 13510, "op", BOT_LISTS, &["#Public", "#other"]).await;
    let mut bob = client(&ctx, 13511, "bob", BOT_LISTS, &["#public", "#other"]).await;
    let mut eve = client(&ctx, 13512, "eve", BOT_LISTS, &[]).await;
    op.sync().await;

    let got = reply(&mut op, "CHANNEL #other BOT").await;
    assert!(!got.contains("helper") && got.contains("BOT_END"), "{got}");
    for (who, line, code) in [
        (0, "#other BOT ADD helper", "BOT_NOT_OFFERED #other"),
        (0, "#public BOT ADD nobody", "BOT_NOT_OFFERED"),
        (0, "#public BOT DEL helper", "BOT_NOT_THERE"),
        (0, "#public BOT DENY helper", "BOT_NOT_REQUESTED"),
        (0, "#public BOT EAT helper", "UNKNOWN_SUBCOMMAND"),
        (1, "#public BOT ADD helper", "OPERATOR_REQUIRED"),
        (1, "#public BOT DEL helper", "OPERATOR_REQUIRED"),
        (1, "#public BOT DENY helper", "OPERATOR_REQUIRED"),
        (2, "#public BOT LIST", "NOT_ON_CHANNEL"),
        (2, "#public BOT ASK helper", "NOT_ON_CHANNEL"),
        (2, "#nowhere BOT LIST", "NOT_ON_CHANNEL"),
    ] {
        let who = [&mut op, &mut bob, &mut eve].into_iter().nth(who).unwrap();
        let got = reply(who, &format!("CHANNEL {line}")).await;
        assert!(
            got.contains(&format!("FAIL CHANNEL {code}")),
            "{line}: {got}"
        );
    }

    // A member asks, an operator refuses, and that holds for a day.
    let got = reply(&mut bob, "CHANNEL #public BOT ASK HELPER :for the picnic").await;
    assert!(
        got.contains("NOTE CHANNEL BOT_ASKED #Public helper"),
        "{got}"
    );
    let told = op.sync().await;
    assert!(
        told.contains("NOTE CHANNEL BOT_REQUESTED #Public helper bob :for the picnic"),
        "{told}"
    );
    let got = reply(&mut bob, "CHANNEL #public BOT ASK helper").await;
    assert!(got.contains("BOT_ALREADY_REQUESTED"), "{got}");
    let got = reply(&mut op, "CHANNEL #public BOT").await;
    assert!(got.contains("BOT #Public helper REQUESTED bob :for the picnic"));
    let got = reply(&mut bob, "CHANNEL #public BOT").await;
    assert!(
        got.contains("BOT #Public helper REQUESTED :Help bot"),
        "{got}"
    );
    reply(&mut op, "CHANNEL #public BOT DENY helper :not here").await;
    let told = bob.sync().await;
    assert!(
        told.contains("NOTE CHANNEL BOT_DENIED #Public helper :not here"),
        "{told}"
    );
    let got = reply(&mut bob, "CHANNEL #public BOT ASK helper").await;
    assert!(
        got.contains("BOT_REQUEST_DENIED") && got.contains("24 hour"),
        "{got}"
    );

    // What keeps others out does not keep it out once an operator wants it.
    reply(&mut op, "MODE #public +ik key").await;
    op.send("CHANNEL #public BOT ADD helper").await;
    op.expect("NOTE CHANNEL BOT_ADDED #Public helper").await;
    let joined = bob.expect("BATCH -").await;
    assert!(joined.contains(":helper!~bot@bot.irc.test JOIN #Public"));
    assert_eq!(listed(&joined), ["add helper #Public weather,purge"]);
    let got = reply(&mut op, "CHANNEL #public BOT ADD helper").await;
    assert!(got.contains("BOT_ALREADY_THERE"), "{got}");
    assert!(
        reply(&mut bob, "CHANNEL #public BOT LIST")
            .await
            .contains("BOT #Public helper PRESENT")
    );
    op.send("CHANNEL #public BOT DEL helper").await;
    op.expect("NOTE CHANNEL BOT_REMOVED #Public helper").await;
    bob.expect("PART #Public :Removed by a channel operator")
        .await;

    // It does not stay behind in a channel nobody is in.
    op.send("CHANNEL #public BOT ADD helper").await;
    op.expect("BOT_ADDED").await;
    assert_eq!(ctx.server.bot_lists.brought_into("weather"), ["#public"]);
    assert!(ferrixd::botlist::abandoned(&ctx.server, "weather").is_empty());
    bob.send("PART #public").await;
    reply(&mut op, "PART #public").await;
    bob.sync().await;
    assert_eq!(
        ferrixd::botlist::abandoned(&ctx.server, "weather"),
        ["#Public"]
    );
}

/// Wait until the bot `helper` is there, or there again.
async fn helper_is_back(ctx: &ConnContext, before: Option<u64>) {
    for _ in 0..100 {
        tokio::time::sleep(Duration::from_millis(50)).await;
        let bot = ctx.server.find_client("helper");
        if bot.is_some_and(|b| Some(b.id) != before && b.data.lock().channels.contains("#help")) {
            return;
        }
    }
    unreachable!("the bot is away");
}

#[tokio::test]
async fn a_bot_kicked_right_before_it_is_killed_stays_out() {
    let ctx = test_context();
    weather_bot_on(&ctx, WEATHER, &["#pub*"]).await;
    let mut op = client(&ctx, 13540, "op", BOT_LISTS, &["#pub"]).await;
    op.send("CHANNEL #pub BOT ADD helper").await;
    op.expect("BOT_ADDED").await;
    let bot = ctx.server.find_client("helper").unwrap();
    // On one thread, the bot sees neither before both have happened.
    let channel = ctx.server.find_channel("#pub").unwrap();
    channel.data.lock().members.remove(&bot.id);
    bot.data.lock().channels.remove("#pub");
    bot.request_kill("test");
    helper_is_back(&ctx, Some(bot.id)).await;
    assert!(ctx.server.bot_lists.brought_into("weather").is_empty());
    let bot = ctx.server.find_client("helper").unwrap();
    assert!(!bot.data.lock().channels.contains("#pub"));
}

/// Killed from outside (a linked server, say), it is torn down before it hears
/// of that itself: that is no kick.
#[tokio::test]
async fn a_bot_killed_from_outside_comes_back_to_all_of_its_channels() {
    let ctx = test_context();
    weather_bot_on(&ctx, WEATHER, &["#pub*"]).await;
    let mut op = client(&ctx, 13545, "op", BOT_LISTS, &["#Pub"]).await;
    op.send("CHANNEL #pub BOT ADD helper").await;
    op.expect("BOT_ADDED").await;
    // Also where it is not offered, by the channel's new name.
    for name in ["#pub", "#lounge"] {
        if name == "#lounge" {
            reply(&mut op, "RENAME #pub #lounge").await;
        }
        let bot = ctx.server.find_client("helper").unwrap();
        let uid = ctx.server.local_uid(bot.id);
        ctx.server.kill_by_uid(&uid, "from far away");
        assert!(bot.data.lock().channels.is_empty());
        helper_is_back(&ctx, Some(bot.id)).await;
        assert_eq!(ctx.server.bot_lists.brought_into("weather"), [name]);
        let bot = ctx.server.find_client("helper").unwrap();
        assert!(bot.data.lock().channels.contains(name));
        op.expect("helper!~bot@bot.irc").await;
    }
}

/// It was brought into a channel that ended while it was away. It does not
/// make a new one of that name, nor go to the one somebody else made.
#[tokio::test]
async fn a_killed_bot_does_not_come_back_to_a_channel_that_ended() {
    let ctx = test_context();
    weather_bot_on(&ctx, WEATHER, &["#pub*"]).await;
    let mut op = client(&ctx, 13546, "op", BOT_LISTS, &["#pub", "#public"]).await;
    for name in ["#pub", "#public"] {
        op.send(&format!("CHANNEL {name} BOT ADD helper")).await;
        op.expect("BOT_ADDED").await;
    }
    let bot = ctx.server.find_client("helper").unwrap();
    let uid = ctx.server.local_uid(bot.id);
    ctx.server.kill_by_uid(&uid, "from far away");
    reply(&mut op, "PART #pub,#public").await;
    assert!(ctx.server.find_channel("#pub").is_none());
    reply(&mut op, "JOIN #public").await;
    helper_is_back(&ctx, Some(bot.id)).await;
    // (It joins `#help` last.)
    let bot = ctx.server.find_client("helper").unwrap();
    assert_eq!(bot.data.lock().channels.len(), 1);
    assert!(ctx.server.find_channel("#pub").is_none());
}

#[tokio::test]
async fn a_bot_is_fetched_only_for_who_still_may() {
    let ctx = test_context_with_oper("admin", pw("secret"));
    weather_bot_on(&ctx, WEATHER, &["#pub*"]).await;
    let mut op = client(&ctx, 13541, "op", BOT_LISTS, &["#pub"]).await;
    let mut bob = client(&ctx, 13542, "bob", BOT_LISTS, &["#pub"]).await;
    let is_in = |name: &str| {
        let bot = ctx.server.find_client("helper").unwrap();
        bot.data.lock().channels.contains(name)
    };
    let asker = ctx.server.find_client("op").unwrap();
    let fetch = |channel: &Arc<ferrixd::state::ChannelEntry>, bring: bool| {
        let command = ferrixd::bot::BotCommand::Fetch {
            channel: channel.clone(),
            asker: asker.clone(),
            bring,
        };
        assert!(ctx.server.bots.send("weather", command));
    };
    let first = ctx.server.find_channel("#pub").unwrap();

    // The channel goes by another name now, for which the bot is not released.
    reply(&mut op, "RENAME #pub #new").await;
    fetch(&first, true);
    op.expect("FAIL CHANNEL BOT_NOT_OFFERED #new helper").await;
    reply(&mut op, "RENAME #new #public").await;
    fetch(&first, true);
    op.expect("NOTE CHANNEL BOT_ADDED #public helper").await;

    // No longer an operator.
    reply(&mut op, "MODE #public +o bob").await;
    reply(&mut bob, "MODE #public -o op").await;
    fetch(&first, false);
    op.expect("FAIL CHANNEL OPERATOR_REQUIRED #public helper")
        .await;
    assert!(is_in("#public"));

    // Another channel with the same name. (An operator of the server may
    // bring a bot into any channel, but wanted it in the first one.)
    reply(&mut op, &format!("OPER admin {}", pw("secret"))).await;
    reply(&mut bob, "KICK #public helper").await;
    reply(&mut bob, "PART #public").await;
    reply(&mut op, "PART #public").await;
    reply(&mut op, "JOIN #public").await;
    fetch(&first, true);
    op.expect("FAIL CHANNEL OPERATOR_REQUIRED").await;
    assert!(!is_in("#public"));
}

#[tokio::test]
async fn a_withdrawn_bot_can_only_be_taken_out() {
    let ctx = test_context();
    weather_bot_on(&ctx, WEATHER, &["#x"]).await;
    let mut op = client(&ctx, 13543, "op", BOT_LISTS, &["#pub"]).await;
    // It was brought in when it was released for the channel.
    let brought = r##"{"added":["weather"],"requests":[]}"##;
    ctx.server.bot_lists.change(&ctx.server, "#pub", |record| {
        *record = serde_json::from_str(brought).unwrap();
    });
    for verb in ["ADD", "ASK"] {
        let got = reply(&mut op, &format!("CHANNEL #pub BOT {verb} helper")).await;
        assert!(got.contains("FAIL CHANNEL BOT_NOT_OFFERED"), "{got}");
    }
    let got = reply(&mut op, "CHANNEL #pub BOT").await;
    assert!(!got.contains("helper"), "{got}");
    // While it is there, it can be sent away.
    ctx.server
        .bots
        .send("weather", ferrixd::bot::BotCommand::Join("#pub".to_owned()));
    op.expect(" JOIN #pub").await;
    let got = reply(&mut op, "CHANNEL #pub BOT").await;
    assert!(got.contains("BOT #pub helper PRESENT"), "{got}");
    op.send("CHANNEL #pub BOT DEL helper").await;
    op.expect("NOTE CHANNEL BOT_REMOVED").await;
    let got = reply(&mut op, "CHANNEL #pub BOT ADD helper").await;
    assert!(got.contains("FAIL CHANNEL BOT_NOT_OFFERED"), "{got}");
}

#[tokio::test]
async fn a_bot_goes_from_the_lists_by_the_id_it_came_with() {
    use base64::Engine;
    let ctx = test_context();
    let mut bot = client(&ctx, 13543, "HelpeR", "", &["#c"]).await;
    bot.send("MODE HelpeR +B").await;
    bot.sync().await;
    let mut alice = client(&ctx, 13544, "alice", BOT_LISTS, &["#c"]).await;
    alice.sync().await;
    for (line, was) in [
        ("NICK HELPER", "helper"),
        ("NICK Other", "helper"),
        ("QUIT", "other"),
    ] {
        bot.send(line).await;
        let got = alice.expect("BATCH -").await;
        let value = got.split("obby.world/bot-info=").nth(1).unwrap();
        let json = base64::engine::general_purpose::STANDARD
            .decode(value.split(' ').next().unwrap())
            .unwrap();
        let info: serde_json::Value = serde_json::from_slice(&json).unwrap();
        assert_eq!(
            (&info["event"], &info["bot_id"]),
            (&"remove".into(), &was.into()),
            "{got}"
        );
    }
}

#[tokio::test]
async fn a_channel_that_hides_its_members_hides_its_bots() {
    let ctx = test_context_with_oper("root", pw("pw"));
    let mut op = client(&ctx, 13546, "op", "", &["#c"]).await;
    op.send(&format!("OPER root {}", pw("pw"))).await;
    op.expect(" 381 ").await;
    let mut bot = client(&ctx, 13547, "robot", "", &["#c"]).await;
    bot.send("MODE robot +B").await;
    bot.sync().await;
    let mut alice = client(&ctx, 13548, "alice", BOT_LISTS, &["#c"]).await;
    alice.sync().await;
    op.send("MODE #c +q").await;
    let got = alice.expect("BATCH -").await;
    assert!(
        got.contains(r"bot-info=") && got.contains("MODE #c +q"),
        "{got}"
    );
    assert!(alice.sync().await.find("robot").is_none());
    op.send("MODE #c -q").await;
    let got = alice.expect("BATCH -").await;
    assert!(got.contains("robot"), "{got}");
    // From another server, and when an older channel of the name takes over.
    // (Nothing that was on its way before counts.)
    let settled = Duration::from_secs(3);
    tokio::time::sleep(settled).await;
    alice.sync().await;
    ctx.server.remote_mode("#c", "*", 0, "+q", &[]);
    alice.expect("BATCH -").await;
    tokio::time::sleep(settled).await;
    alice.sync().await;
    ctx.server.remote_mode("#c", "*", 1, "+n", &[]);
    let got = alice.expect("BATCH -").await;
    assert!(got.contains("robot"), "{got}");
}

/// Who builds the lists has a client locked and looks at the bots; who lists
/// the bots looks at their clients. Neither waits for the other.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_bots_can_be_listed_while_a_client_is_locked() {
    let ctx = test_context();
    weather_bot_on(&ctx, WEATHER, &[]).await;
    let bot = ctx.server.find_client("helper").unwrap();
    let locked = bot.data.lock();
    let server = ctx.server.clone();
    let lists = std::thread::spawn(move || server.bots.offers(&server).len());
    std::thread::sleep(Duration::from_millis(100));
    assert!(!lists.is_finished(), "it waits for the client");
    // Something else changes the bots meanwhile.
    let (done, changed) = std::sync::mpsc::channel();
    let (server, runtime) = (ctx.server.clone(), tokio::runtime::Handle::current());
    std::thread::spawn(move || {
        let _in = runtime.enter();
        let config = serde_json::from_str(r#"{"nick":"helper"}"#).unwrap();
        ferrixd::bot::spawn(&server, "weather", &config);
        let _ = done.send(());
    });
    let changed = changed.recv_timeout(Duration::from_secs(2));
    drop(locked);
    assert!(changed.is_ok(), "the bots stay locked");
    assert_eq!(lists.join().unwrap(), 1);
}

/// What does not fit is left out, and the client asks the bot.
#[tokio::test]
async fn a_long_description_of_commands_is_not_in_the_lists() {
    let ctx = test_context();
    weather_bot_on(&ctx, WEATHER, &[]).await;
    let mut alice = client(&ctx, 13545, "alice", BOT_LISTS, &[]).await;
    let got = reply(&mut alice, "JOIN #help").await;
    assert_eq!(listed(&got), ["add helper #help weather,purge"], "{got}");
    let many: Vec<String> = (0..30)
        .map(|n| {
            format!(
                r#"{{"name":"c{n}","description":"{}","contexts":["public"]}}"#,
                "x".repeat(150)
            )
        })
        .collect();
    let long = format!(r#"{{"commands":[{}]}}"#, many.join(","));
    let long = ferrixd::botcmds::List::parse(&long).unwrap();
    ctx.server.bots.describe("weather", LATEST, long);
    let got = alice.expect("BATCH -").await;
    assert!(
        got.contains("draft/bot-cmds=c0,c1,") && !got.contains("bot-info"),
        "{got}"
    );
}

#[tokio::test]
async fn bots_of_a_registered_channel_come_back_after_a_restart() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("ferrixd.db").display().to_string();
    let start = async |offered: &'static [&'static str]| {
        let ctx = test_context();
        let (store, records) = ferrixd::chanreg::ChanRegStore::open(&path).unwrap();
        ctx.server.attach_chanreg(store, records).unwrap();
        weather_bot_on(&ctx, WEATHER, offered).await;
        ctx
    };
    let is_in = |ctx: &ConnContext, channel: &str| {
        let bot = ctx.server.find_client("helper").unwrap();
        bot.data.lock().channels.contains(channel)
    };
    let ctx = start(&["#*"]).await;
    let mut op = account_user(&ctx, 13520, "olga").await;
    for channel in ["#kept", "#kicked", "#old", "#loose"] {
        reply(&mut op, &format!("JOIN {channel}")).await;
        if channel != "#loose" {
            let got = reply(&mut op, &format!("REGISTER {channel}")).await;
            assert!(got.contains("SUCCESS"), "{got}");
        }
        op.send(&format!("CHANNEL {channel} BOT ADD helper")).await;
        op.expect("BOT_ADDED").await;
    }
    reply(&mut op, "MODE #kept +i").await;
    reply(&mut op, "KICK #kicked helper").await;
    let got = reply(&mut op, "RENAME #old #new").await;
    assert!(!got.contains("FAIL"), "{got}");
    tokio::time::sleep(Duration::from_millis(50)).await;
    drop(op);

    // Withdrawn: it stays away, but is not forgotten.
    let ctx = start(&["#x"]).await;
    assert!(!is_in(&ctx, "#kept") && is_in(&ctx, "#help"));
    let ctx = start(&["#*"]).await;
    assert!(is_in(&ctx, "#kept") && is_in(&ctx, "#new"));
    for gone in ["#kicked", "#old", "#loose"] {
        assert!(!is_in(&ctx, gone), "{gone}");
    }

    // Disconnected and back: not where it was taken out meanwhile.
    let mut op = client(&ctx, 13521, "opal", "", &[]).await;
    let bot = || ctx.server.find_client("helper");
    ctx.server.bots.send(
        "weather",
        ferrixd::bot::BotCommand::Part("#new".into(), "".into()),
    );
    op.sync().await;
    bot().unwrap().request_kill("test");
    for _ in 0..100 {
        tokio::time::sleep(Duration::from_millis(50)).await;
        if bot().is_some_and(|b| b.data.lock().channels.len() >= 2) {
            break;
        }
    }
    assert!(is_in(&ctx, "#kept") && !is_in(&ctx, "#new"));
}

#[tokio::test]
async fn who_called_a_bot_is_relayed_as_it_is() {
    let (_hub, _leaf, ctx, leaf_ctx) = linked_call_servers("invokedby").await;
    let mut bot = client(&ctx, 13530, "abot", "message-tags", &["#c"]).await;
    let mut there = client(&leaf_ctx, 13531, "there", "message-tags", &["#c"]).await;
    bot.expect("there!").await;
    bot.send("@+obby.world/invoked-by=Ac8h2Kd9 PRIVMSG #c :22C")
        .await;
    let got = there.expect(":22C").await;
    assert!(got.contains("+obby.world/invoked-by=Ac8h2Kd9"), "{got}");
}

/// `+draft/bot-tools` is for those who asked for it, here and on a linked
/// server; the others get what else a message says, or nothing.
#[tokio::test]
async fn steps_of_bots_reach_only_clients_that_want_them() {
    let (_hub, _leaf, hub_ctx, leaf_ctx) = linked_call_servers("bottools").await;
    let plain_caps = "message-tags batch draft/event-playback draft/chathistory";
    let mut abot = client(&hub_ctx, 13430, "abot", BOT_TOOLS, &["#t"]).await;
    let mut here = client(&hub_ctx, 13431, "here", BOT_TOOLS, &["#t"]).await;
    let mut old_here = client(&hub_ctx, 13432, "oldhere", plain_caps, &["#t"]).await;
    let mut there = client(&leaf_ctx, 13433, "there", BOT_TOOLS, &["#t"]).await;
    let mut old_there = client(&leaf_ctx, 13434, "oldthere", plain_caps, &["#t"]).await;
    abot.expect("oldthere!").await;
    abot.send("@+draft/bot-tools=c3RlcA== TAGMSG #t").await;
    abot.send("@+draft/persist;+draft/bot-tools=a2VlcA== TAGMSG #t")
        .await;
    abot.send("@+draft/bot-tools=dHdv;+typing=active TAGMSG #t")
        .await;
    abot.send("@+x=1;+draft/bot-tools=ZG9uZQ==;+reply=m PRIVMSG #t :answer")
        .await;
    abot.send("@+draft/react=y;+reply=m;+draft/bot-tools=cmVhY3Q= TAGMSG #t")
        .await;
    abot.send("PRIVMSG #t :last").await;
    for conn in [&mut here, &mut there] {
        let got = conn.expect(":last").await;
        for value in ["c3RlcA==", "a2VlcA==", "dHdv", "ZG9uZQ==", "cmVhY3Q="] {
            assert!(got.contains(&format!("+draft/bot-tools={value}")), "{got}");
        }
    }
    for conn in [&mut old_here, &mut old_there] {
        let got = conn.expect(":last").await;
        assert!(!got.contains("bot-tools"), "{got}");
        assert_eq!(got.matches(" TAGMSG #t").count(), 2, "{got}");
        assert!(got.contains("@+typing=active;"), "{got}");
        assert!(got.contains("@+x=1;+reply=m;"), "{got}");
        assert!(got.contains(" PRIVMSG #t :answer"), "{got}");
    }
    // The reaction is kept with all its tags, the step is not kept at all.
    for (new, old) in [(&mut here, &mut old_here), (&mut there, &mut old_there)] {
        let replay = reply(new, "CHATHISTORY LATEST #t * 10").await;
        assert!(replay.contains("+draft/bot-tools=cmVhY3Q="), "{replay}");
        assert!(!replay.contains("a2VlcA=="), "{replay}");
        let replay = reply(old, "CHATHISTORY LATEST #t * 10").await;
        assert!(replay.contains("+draft/react=y;+reply=m"), "{replay}");
        assert!(!replay.contains("bot-tools"), "{replay}");
        assert_eq!(replay.matches(" TAGMSG #t").count(), 1, "{replay}");
    }
    // To a user, too.
    for (nick, conn) in [("here", &mut here), ("there", &mut there)] {
        abot.send(&format!("@+draft/bot-tools=cG0= TAGMSG {nick}"))
            .await;
        conn.expect("+draft/bot-tools=cG0=").await;
    }
    for (nick, conn) in [("oldhere", &mut old_here), ("oldthere", &mut old_there)] {
        abot.send(&format!("@+draft/bot-tools=cG0= TAGMSG {nick}"))
            .await;
        abot.send(&format!("PRIVMSG {nick} :done")).await;
        let got = conn.expect(":done").await;
        assert!(!got.contains("TAGMSG"), "{got}");
    }
}

/// Send `kind` to a channel with two messages, "aaaa" and "bbbb".
async fn send_steps(bot: &mut Conn, kind: &str) {
    bot.send(&format!("BATCH +s {kind}")).await;
    for value in ["aaaa", "bbbb"] {
        bot.send(&format!("@batch=s;+draft/bot-tools={value} TAGMSG #t"))
            .await;
    }
    bot.send("BATCH -s").await;
}

#[tokio::test]
async fn batches_of_steps_stay_together() {
    let (_hub, _leaf, hub_ctx, leaf_ctx) = linked_call_servers("botsteps").await;
    let mut abot = client(&hub_ctx, 13440, "abot", BOT_TOOLS, &["#t"]).await;
    let mut here = client(&hub_ctx, 13441, "here", BOT_TOOLS, &["#t"]).await;
    let mut there = client(&leaf_ctx, 13442, "there", BOT_TOOLS, &["#t"]).await;
    let single = "message-tags draft/bot-tools";
    let mut single = client(&leaf_ctx, 13443, "single", single, &["#t"]).await;
    let old = "message-tags batch";
    let mut old = client(&leaf_ctx, 13444, "old", old, &["#t"]).await;
    abot.expect("old!").await;
    for kind in [
        "draft/bot-tools-workflow w1",
        "draft/bot-tools-content-stream w1 s.1",
    ] {
        for conn in [&mut here, &mut there] {
            conn.sync().await;
        }
        send_steps(&mut abot, kind).await;
        for conn in [&mut here, &mut there, &mut abot] {
            let got = conn.expect("BATCH -").await;
            let lines: Vec<&str> = got.lines().filter(|l| l.contains("abot!")).collect();
            let [start, first, second, end] = lines[..] else {
                panic!("{got}");
            };
            let reference = start.split("BATCH +").nth(1).unwrap();
            let reference = reference.strip_suffix(&format!(" {kind}")).unwrap();
            for (line, value) in [(first, "aaaa"), (second, "bbbb")] {
                assert!(line.contains(&format!("batch={reference};")), "{got}");
                assert!(
                    line.contains(&format!("+draft/bot-tools={value} ")),
                    "{got}"
                );
                assert!(!line.contains("ferrix.chat/batch"), "{got}");
            }
            assert!(end.ends_with(&format!("BATCH -{reference}")), "{got}");
        }
        // Without batches the steps come one by one.
        let got = single.expect("+draft/bot-tools=bbbb").await;
        assert!(got.contains("+draft/bot-tools=aaaa"), "{got}");
        assert!(!got.to_lowercase().contains("batch"), "{got}");
    }
    abot.send("PRIVMSG #t :done").await;
    let got = old.expect(":done").await;
    assert!(!got.contains("TAGMSG") && !got.contains("BATCH"), "{got}");
}

#[tokio::test]
async fn a_batch_of_steps_is_checked() {
    let ctx = test_context();
    let mut abot = client(&ctx, 9980, "abot", BOT_TOOLS, &["#t", "#u"]).await;
    let mut bob = client(&ctx, 9981, "bob", BOT_TOOLS, &["#t"]).await;
    for start in [
        "draft/bot-tools-workflow",
        "draft/bot-tools-workflow a,b",
        "draft/bot-tools-workflow w1 w2",
        "draft/bot-tools-content-stream w1",
        "draft/bot-tools-content-stream w1 s1 s2",
    ] {
        abot.send(&format!("BATCH +s {start}")).await;
        abot.expect("FAIL BATCH BOT_TOOLS_INVALID").await;
        abot.send("BATCH -s").await;
    }
    for lines in [
        &[][..],
        &["@batch=s PRIVMSG #t :x"],
        &["@batch=s;+typing=active TAGMSG #t"],
        &["@batch=s;+draft/bot-tools=a*b TAGMSG #t"],
        &[
            "@batch=s;+draft/bot-tools=aaaa TAGMSG #t",
            "@batch=s;+draft/bot-tools=aaaa TAGMSG #u",
        ],
        &["@batch=s;+draft/bot-tools=aaaa TAGMSG #t"; 65],
    ] {
        abot.send("BATCH +s draft/bot-tools-workflow w1").await;
        for line in lines {
            abot.send(line).await;
        }
        abot.send("BATCH -s").await;
        abot.expect("FAIL BATCH BOT_TOOLS_INVALID").await;
    }
    // Not for the channel that took the name of the one it was for.
    let mut eve = client(&ctx, 9986, "eve", BOT_TOOLS, &[]).await;
    abot.send("JOIN #old").await;
    abot.send("BATCH +s draft/bot-tools-workflow w1").await;
    abot.send("@batch=s;+draft/bot-tools=aaaa TAGMSG #old")
        .await;
    abot.send("PART #old").await;
    abot.expect("PART #old").await;
    eve.send("JOIN #old").await;
    eve.expect(" 366 ").await;
    abot.send("BATCH -s").await;
    abot.expect(" 401 abot #old ").await;
    // A call cannot hide in it from the rules for calls.
    abot.send("BATCH +s draft/bot-tools-workflow w1").await;
    abot.send("@batch=s;+draft/bot-tools=cccc;+ferrix.chat/call=x TAGMSG bob")
        .await;
    abot.send("BATCH -s").await;
    abot.send("PRIVMSG bob :done").await;
    let got = bob.expect(":done").await;
    assert!(got.contains("cccc") && !got.contains("aaaa"), "{got}");
    assert!(!got.contains("ferrix.chat/call"), "{got}");
}

/// Give a server a bot `helper` in #help that works in steps. Told anything, it
/// starts the workflow `w` in `place` for that message, with a step that needs approval.
/// Its plugin sends alice every signal it gets; it obeys `cancel`, and answers
/// "sunny" to `input`. If it is `strict`, the server blocks that answer.
async fn working_bot(ctx: &ConnContext, place: &str, strict: bool) {
    use std::collections::HashMap;
    let esc = |s: &str| s.replace('"', "\\\"");
    let start = &r##"{"workflow":"w","state":"start","target":"#help","features":["interactive","approval"],"trigger":"##.replace("#help", place);
    let step = r#"{"workflow":"w","step":"s1","type":"tool-call","tool":"shell","state":"pending-approval","content":{"cmd":"ls"}}"#;
    let stop = r#"{"workflow":"w","state":"cancelled"}"#;
    let say = &r##"{"target":"#help","text":"sunny\nwarm","reply_to":"m1","workflow":"w"}"##
        .replace("#help", place);
    let wat = format!(
        r##"(module
          (import "ferrix" "bot_workflow" (func $work (param i32 i32) (result i32)))
          (import "ferrix" "bot_say" (func $say (param i32 i32) (result i32)))
          (import "ferrix" "send_notice" (func $tell (param i32 i32 i32 i32) (result i32)))
          (memory (export "memory") 1)
          (data (i32.const 0) "{}")
          (data (i32.const 1024) "{}")
          (data (i32.const 2048) "{}")
          (data (i32.const 3072) "{}")
          (data (i32.const 4096) "alice")
          (func (export "alloc") (param i32) (result i32) (i32.const 8192))
          (func (export "ferrix_on_bot_message") (param $p i32) (param $n i32) (result i32)
            (local $to i32)
            ;; Find `"msgid":` and copy its value behind the start.
            (block $found (loop $next
              (br_if $found (i64.eq (i64.load (local.get $p)) (i64.const 0x3a22646967736d22)))
              (local.set $p (i32.add (local.get $p) (i32.const 1)))
              (br $next)))
            (local.set $p (i32.add (local.get $p) (i32.const 8)))
            (local.set $to (i32.const {}))
            (loop $copy
              (i32.store8 (local.get $to) (i32.load8_u (local.get $p)))
              (local.set $to (i32.add (local.get $to) (i32.const 1)))
              (local.set $p (i32.add (local.get $p) (i32.const 1)))
              (br_if $copy (i32.ne (i32.load8_u (local.get $p)) (i32.const 34))))
            (i32.store8 (local.get $to) (i32.const 34))
            (i32.store8 offset=1 (local.get $to) (i32.const 125))
            (drop (call $work (i32.const 0) (i32.add (local.get $to) (i32.const 2))))
            (drop (call $work (i32.const 1024) (i32.const {})))
            (i32.const 0))
          (func (export "ferrix_on_bot_action") (param $p i32) (param $n i32) (result i32)
            (local $verb i32)
            (drop (call $tell (i32.const 4096) (i32.const 5) (local.get $p) (local.get $n)))
            ;; {{"account":null,"action":"…
            (local.set $verb (i32.load8_u offset=26 (local.get $p)))
            (if (i32.eq (local.get $verb) (i32.const 99))
              (then (drop (call $work (i32.const 2048) (i32.const {})))))
            (if (i32.eq (local.get $verb) (i32.const 105))
              (then (drop (call $say (i32.const 3072) (i32.const {})))))
            (i32.const 0))
        )"##,
        esc(start),
        esc(step),
        esc(stop),
        esc(&say.replace('\\', "\\\\")),
        start.len(),
        step.len(),
        stop.len(),
        say.len(),
    );
    let mut host = ferrixd::plugin::PluginHost::new(5_000_000);
    host.set_grants(&HashMap::from([(
        "steps".to_owned(),
        vec!["bot".to_owned(), "send_notice".to_owned()],
    )]));
    host.load_bytes("steps", &wat::parse_str(&wat).unwrap())
        .unwrap();
    if strict {
        // Blocks what begins with "s" or "w".
        let wat = r#"(module
          (memory (export "memory") 1)
          (func (export "alloc") (param i32) (result i32) (i32.const 1024))
          (func (export "ferrix_on_message") (param $p i32) (param $n i32) (result i32)
            (i32.or
              (i32.eq (i32.load8_u (local.get $p)) (i32.const 115))
              (i32.eq (i32.load8_u (local.get $p)) (i32.const 119)))))"#;
        host.load_bytes("strict", &wat::parse_str(wat).unwrap())
            .unwrap();
    }
    ctx.server.attach_plugins(host);
    ferrixd::bot::spawn(
        &ctx.server,
        "steps",
        &ferrixd::config::BotConfig {
            nick: "helper".to_owned(),
            realname: "Help bot".to_owned(),
            channels: vec!["#help".to_owned()],
            reconnect: true,
            offered_in: vec![],
        },
    );
    tokio::time::sleep(Duration::from_millis(100)).await;
}

/// Which instance the plugin of [`working_bot`] is: it is in what it reports.
fn working_instance(ctx: &ConnContext) -> u64 {
    let plugins = ctx.server.plugins().unwrap();
    let asked = plugins.on_bot_message("steps", r#"{"msgid":"none"}"#);
    let mut reports = asked.actions.iter().filter_map(|action| match action {
        ferrixd::plugin::Action::BotWorkflow { report, .. } => Some(report.instance),
        _ => None,
    });
    reports.next().unwrap()
}

/// The last value of `+draft/bot-tools` in `got`.
fn last_step(got: &str) -> serde_json::Value {
    use base64::Engine;
    let value = got.rsplit("+draft/bot-tools=").next().unwrap();
    let value = value.split([';', ' ']).next().unwrap();
    let json = base64::engine::general_purpose::STANDARD
        .decode(value)
        .unwrap();
    serde_json::from_slice(&json).unwrap()
}

/// A new instance of the plugin can start a workflow before its bot hears that
/// there is one. The old one of the same name ends then.
#[tokio::test]
async fn the_workflow_of_a_new_instance_replaces_the_old_one() {
    let ctx = test_context();
    working_bot(&ctx, "#help", false).await;
    let mut alice = client(&ctx, 9981, "alice", BOT_TOOLS, &["#help"]).await;
    alice.send("PRIVMSG #help :helper: do it").await;
    alice.expect(" TAGMSG #help").await;
    let step = alice.expect(" TAGMSG #help").await;
    assert_eq!(last_step(&step)["state"], "pending-approval", "{step}");
    let report = r##"{"workflow":"w","state":"start","target":"#help"}"##;
    let mut report = ferrixd::bottools::Report::parse(report).unwrap();
    report.instance = u64::MAX;
    let report = ferrixd::bot::BotCommand::Workflow(Box::new(report));
    ctx.server.bots.send("steps", report);
    let got = alice.expect(" TAGMSG #help").await;
    assert_eq!(last_step(&got)["state"], "failed", "{got}");
    let got = alice.expect(" TAGMSG #help").await;
    assert_eq!(last_step(&got)["state"], "start", "{got}");
}

/// What a user wants of a workflow goes to the instance that does the work, not
/// to one that knows nothing of it.
#[tokio::test]
async fn a_signal_is_for_the_instance_that_does_the_work() {
    let ctx = test_context();
    working_bot(&ctx, "#help", false).await;
    let instance = working_instance(&ctx);
    let plugins = ctx.server.plugins().unwrap();
    let cancel = r#"{"account":null,"action":"cancel"}"#;
    let heard = |of| plugins.on_bot_action("steps", of, cancel).actions.len();
    assert!(heard(instance) > 0);
    assert_eq!(heard(instance - 1), 0);
    assert_eq!(heard(instance + 1), 0);
}

#[tokio::test]
async fn a_plugin_s_bot_shows_its_steps_and_obeys_those_who_may() {
    let ctx = test_context();
    working_bot(&ctx, "#help", false).await;
    let mut op = client(&ctx, 9982, "op", BOT_TOOLS, &[]).await;
    // (The bot was in the channel first and is its operator.)
    let channel = ctx.server.find_channel("#help").unwrap();
    op.send("JOIN #help").await;
    op.expect(" 366 ").await;
    let id = ctx.server.find_client("op").unwrap().id;
    channel.data.lock().members.get_mut(&id).unwrap().prefix.op = true;
    let mut alice = client(&ctx, 9983, "alice", BOT_TOOLS, &["#help"]).await;
    let mut bob = client(&ctx, 9984, "bob", BOT_TOOLS, &["#help"]).await;
    let signal = signal_to_helper;

    alice.send("PRIVMSG #help :helper: do it").await;
    let got = alice.expect(" TAGMSG #help").await;
    let start = last_step(&got);
    assert_eq!(start["state"], "start");
    let asked = got.lines().find(|l| l.contains("do it")).unwrap();
    let msgid = asked.split("msgid=").nth(1).unwrap();
    assert_eq!(
        Some(start["trigger"].as_str().unwrap()),
        msgid.split([';', ' ']).next()
    );
    let step = last_step(&alice.expect(" TAGMSG #help").await);
    assert_eq!(step["wid"], start["id"]);
    assert_eq!(step["state"], "pending-approval");
    assert_eq!(step["content"]["cmd"], "ls");

    // Bob only watches; an operator may stop it, but not talk to it.
    bob.send(&signal("cancel", &start["id"])).await;
    bob.send(&signal("approve", &step["sid"])).await;
    let quiet = bob.sync().await;
    assert!(!quiet.contains("FAIL"), "{quiet}");
    op.send(&signal("input", &start["id"])).await;
    op.sync().await;
    op.send(&signal("approve", &step["sid"])).await;
    let told = alice.expect(r#""action""#).await;
    assert!(told.contains(r#""action":"approve""#), "{told}");
    for part in [
        r#""source":"op""#,
        r#""operator":true"#,
        r#""workflow":"w""#,
        r#""step":"s1""#,
    ] {
        assert!(told.contains(part), "{part}: {told}");
    }
    // Once is enough.
    alice.send(&signal("approve", &step["sid"])).await;
    alice.send(&signal("input", &start["id"])).await;
    let got = alice.expect(" :sunny").await;
    assert!(!got.contains(r#""action":"approve""#), "{got}");
    assert!(got.contains(r#""content":"go""#), "{got}");
    // The answer ends the workflow, with its first line.
    let end = last_step(&got);
    assert_eq!(
        (&end["id"], &end["state"]),
        (&start["id"], &"complete".into())
    );
    let rest = alice.expect(" :warm").await;
    assert!(!rest.contains("bot-tools"), "{rest}");

    // The next one is another one, although the plugin calls it `w` again.
    alice.send("PRIVMSG #help :helper: again").await;
    let next = last_step(&alice.expect(" TAGMSG #help").await);
    assert_ne!(next["id"], start["id"]);
    op.send(&signal("cancel", &next["id"])).await;
    let got = bob.expect(&b64_end(&next["id"])).await;
    assert_eq!(last_step(&got)["cancelled-by"], "op");
}

/// What a bot does for a user in private goes with that user, not with the nick.
#[tokio::test]
async fn private_steps_go_to_the_same_user_under_another_nick() {
    let ctx = test_context();
    working_bot(&ctx, "alice", false).await;
    let mut alice = client(&ctx, 9989, "alice", BOT_TOOLS, &[]).await;
    let mut eve = client(&ctx, 9990, "eve", BOT_TOOLS, &[]).await;
    alice.send("PRIVMSG helper :do it").await;
    let start = last_step(&alice.expect(" TAGMSG alice").await);
    alice.expect(" TAGMSG alice").await;
    alice.send("NICK al").await;
    alice.expect("NICK").await;
    eve.send("NICK alice").await;
    eve.expect("NICK :alice").await;
    alice.send(&signal_to_helper("input", &start["id"])).await;
    let got = alice.expect(" PRIVMSG al :sunny").await;
    assert_eq!(last_step(&got)["state"], "complete", "{got}");
    // (The plugin of this test tells whoever is called alice of the signal.)
    let told = eve.sync().await;
    assert!(told.contains(r#""source":"al""#), "{told}");
    assert!(
        !told.contains("sunny") && !told.contains("bot-tools"),
        "{told}"
    );

    // Gone for good: neither the steps nor the answer go to somebody else.
    let mut eve2 = client(&ctx, 9991, "bob", BOT_TOOLS, &[]).await;
    let instance = working_instance(&ctx);
    let say = || ferrixd::bot::BotCommand::Say {
        target: "alice".to_owned(),
        text: "secret".to_owned(),
        reply_to: None,
        notice: false,
        context: None,
        workflow: Some(("w".to_owned(), false, instance)),
    };
    eve.send("PRIVMSG helper :do it").await;
    eve.expect(" TAGMSG alice").await;
    eve.expect(" TAGMSG alice").await;
    ctx.server.bots.send("steps", say());
    let got = eve.expect(" PRIVMSG alice :secret").await;
    assert_eq!(last_step(&got)["state"], "complete", "{got}");
    eve.send("PRIVMSG helper :do it").await;
    eve.expect(" TAGMSG alice").await;
    eve.expect(" TAGMSG alice").await;
    eve.send("QUIT").await;
    eve.expect("ERROR").await;
    eve2.send("NICK alice").await;
    eve2.expect("NICK :alice").await;
    ctx.server.bots.send("steps", say());
    tokio::time::sleep(Duration::from_millis(100)).await;
    let got = eve2.sync().await;
    assert!(
        !got.contains("secret") && !got.contains("bot-tools"),
        "{got}"
    );
}

/// The steps go with the channel, not to another one that has its name now.
#[tokio::test]
async fn steps_follow_a_channel_that_is_renamed() {
    let ctx = test_context();
    let caps = format!("{BOT_TOOLS} draft/channel-rename");
    let mut alice = client(&ctx, 9992, "alice", &caps, &["#help"]).await;
    working_bot(&ctx, "#help", false).await;
    alice.expect("helper!").await;
    alice.send("PRIVMSG #help :helper: do it").await;
    let start = last_step(&alice.expect(" TAGMSG #help").await);
    alice.expect(" TAGMSG #help").await;
    alice.send("RENAME #help #new").await;
    alice.expect("RENAME #help #new").await;
    let mut eve = client(&ctx, 9993, "eve", BOT_TOOLS, &["#help"]).await;
    alice.send(&signal_to_helper("input", &start["id"])).await;
    let got = alice.expect(" PRIVMSG #new :sunny").await;
    assert_eq!(last_step(&got)["state"], "complete", "{got}");
    let told = eve.sync().await;
    assert!(!told.contains("sunny") && !told.contains("bot-tools"));
}

/// A signal to the bot `helper`.
fn signal_to_helper(action: &str, target: &serde_json::Value) -> String {
    let json = serde_json::json!({"msg":"action","action":action,"target":target,"content":"go"});
    format!("@+draft/bot-tools={} TAGMSG helper", b64(&json.to_string()))
}

#[tokio::test]
async fn an_answer_that_is_blocked_ends_the_workflow_too() {
    let ctx = test_context();
    working_bot(&ctx, "#help", true).await;
    let mut alice = client(&ctx, 9985, "alice", BOT_TOOLS, &["#help"]).await;
    alice.send("PRIVMSG #help :helper: do it").await;
    let start = last_step(&alice.expect(" TAGMSG #help").await);
    alice.expect(" TAGMSG #help").await;
    alice.send(&signal_to_helper("input", &start["id"])).await;
    let got = alice.expect(" TAGMSG #help").await;
    let end = last_step(&got);
    assert_eq!(
        (&end["id"], &end["state"]),
        (&start["id"], &"failed".into())
    );
    assert!(!got.contains("sunny"), "{got}");
}

#[tokio::test]
async fn who_asks_a_bot_from_a_linked_server_steers_it() {
    let (_hub, _leaf, hub_ctx, leaf_ctx) = linked_call_servers("botsteps").await;
    working_bot(&hub_ctx, "#help", false).await;
    let mut alice = client(&leaf_ctx, 13430, "alice", BOT_TOOLS, &["#help"]).await;
    let mut bob = client(&leaf_ctx, 13431, "bob", BOT_TOOLS, &["#help"]).await;
    let mut here = client(&hub_ctx, 13432, "here", BOT_TOOLS, &["#help"]).await;
    alice.expect("here!").await;
    alice.send("PRIVMSG #help :helper: do it").await;
    let start = last_step(&alice.expect(" TAGMSG #help").await);
    bob.send(&signal_to_helper("cancel", &start["id"])).await;
    bob.sync().await;
    alice.send(&signal_to_helper("input", &start["id"])).await;
    let got = here.expect(" :sunny").await;
    assert_eq!(last_step(&got)["state"], "complete", "{got}");
    // What tells the bot who it was is for nobody else.
    assert!(!got.contains("ferrix.chat/sender"), "{got}");
}

/// The value of the tag that ends the workflow `id`, cancelled by op.
fn b64_end(id: &serde_json::Value) -> String {
    b64(
        &serde_json::json!({"msg":"workflow","id":id,"state":"cancelled","cancelled-by":"op"})
            .to_string(),
    )
}

#[tokio::test]
async fn plugin_network_actions_are_audited_to_operators() {
    let ctx = test_context_with_oper("root", pw("pw"));
    let mut op = Conn::spawn(ctx.clone(), 9971);
    op.register("op").await;
    op.send(&format!("OPER root {}", pw("pw"))).await;
    op.expect("381").await;
    ctx.server
        .apply_plugin_actions(vec![ferrixd::plugin::Action::Gline {
            mask: "*!*@botnet.example".to_owned(),
            reason: "drones".to_owned(),
            set_by: "plugin:netguard".to_owned(),
        }]);
    let audit = op.expect("Plugin netguard").await;
    assert!(audit.contains("gline *!*@botnet.example"), "{audit}");
    let bans = ferrixd::control::execute(
        &ctx.server,
        "bans",
        &["list".to_owned()],
        Default::default(),
    )
    .await
    .unwrap();
    assert_eq!(bans["glines"][0]["set_by"], "plugin:netguard");
    // An administrator's ban on the same mask is not the plugin's to lift.
    ctx.server.add_kline(
        "*!*@botnet.example".to_owned(),
        "manual".to_owned(),
        "server administrator".to_owned(),
    );
    // Everything one plugin set can be removed in one go.
    let purged = ferrixd::control::execute(
        &ctx.server,
        "bans",
        &["purge".to_owned(), "plugin:netguard".to_owned()],
        Default::default(),
    )
    .await
    .unwrap();
    assert_eq!(purged["removed"], 1);
    let left = ctx.server.bans_snapshot(None);
    assert_eq!(left.len(), 1, "the other setter's ban stays");
    assert_eq!(left[0].set_by, "server administrator");
}

// ---------------------------------------------------------------------------
// Multiclient, always-on and rejoin (#40)
// ---------------------------------------------------------------------------

fn multiclient_context(always_on: bool, rejoin: bool) -> ConnContext {
    let ctx = test_context_with_account("alice", pw("pw"));
    ctx.server
        .set_multiclient_policy(ferrixd::config::MulticlientConfig {
            enabled: true,
            always_on,
            rejoin,
            ..Default::default()
        });
    ctx
}

#[tokio::test]
async fn devices_of_one_account_share_one_user() {
    let ctx = multiclient_context(false, false);
    let mut a = Conn::spawn(ctx.clone(), 9980);
    sasl_register(&mut a, "alice", pw("pw"), "alice").await;
    a.send("JOIN #room").await;
    a.expect("366").await;
    let mut bob = Conn::spawn(ctx.clone(), 9981);
    bob.register("bob").await;
    bob.send("JOIN #room").await;
    bob.expect("366").await;

    // A second device logs in to the same account — even asking for the
    // same nick — and becomes the same user, already in #room.
    let mut b = Conn::spawn(ctx.clone(), 9982);
    let welcome = sasl_register(&mut b, "alice", pw("pw"), "alice").await;
    assert!(welcome.contains(" 001 alice "), "{welcome}");
    let replay = b.expect("366").await;
    assert!(
        replay.contains(":alice!") && replay.contains("JOIN #room"),
        "{replay}"
    );
    assert!(
        replay.contains("@bob") || replay.contains(" bob") || replay.contains(":bob "),
        "{replay}"
    );
    assert_eq!(ctx.server.client_count(), 2, "one user, not two");

    // Both devices receive the channel; bob sees one alice.
    bob.send("PRIVMSG #room :hi alice").await;
    a.expect("hi alice").await;
    b.expect("hi alice").await;
    // What one device sends, the other shows (no echo-message needed).
    a.send("PRIVMSG #room :from the phone").await;
    b.expect(":alice!").await;
    bob.expect("from the phone").await;
    a.send("PRIVMSG bob :psst").await;
    let mirrored = b.expect("psst").await;
    assert!(mirrored.contains("PRIVMSG bob :psst"), "{mirrored}");

    // One device leaving changes nothing for the others.
    b.send("QUIT :laptop closed").await;
    b.expect("ERROR").await;
    bob.send("PRIVMSG #room :still there?").await;
    let seen = bob.sync().await;
    assert!(!seen.contains("QUIT"), "{seen}");
    a.expect("still there?").await;
    // The last one leaving quits the user.
    a.send("QUIT :bye").await;
    bob.expect("QUIT :Quit: bye").await;
}

#[tokio::test]
async fn always_on_users_stay_away_and_resume() {
    let ctx = multiclient_context(true, false);
    let mut a = Conn::spawn(ctx.clone(), 9983);
    sasl_register(&mut a, "alice", pw("pw"), "alice").await;
    a.send("JOIN #room").await;
    a.expect("366").await;
    let mut bob = Conn::spawn(ctx.clone(), 9984);
    bob.register_caps("bob", "away-notify").await;
    bob.send("JOIN #room").await;
    bob.expect("366").await;

    a.send("QUIT :gone").await;
    a.expect("ERROR").await;
    let away = bob.expect("AWAY").await;
    assert!(
        away.contains(":alice!") && away.contains("AWAY :Disconnected"),
        "{away}"
    );
    bob.send("NAMES #room").await;
    let names = bob.expect("366").await;
    assert!(
        names.contains("alice"),
        "always-on user left the channel: {names}"
    );

    // Logging in again resumes the session, and the auto-away clears.
    let mut a2 = Conn::spawn(ctx.clone(), 9985);
    sasl_register(&mut a2, "alice", pw("pw"), "whatever").await;
    let replay = a2.expect("366").await;
    assert!(replay.contains("JOIN #room"), "{replay}");
    let back = bob.expect("AWAY").await;
    assert!(
        back.trim_end().ends_with(" AWAY"),
        "away not cleared: {back}"
    );

    // Expiry ends a session nobody returns to.
    a2.send("QUIT").await;
    a2.expect("ERROR").await;
    bob.expect("AWAY").await;
    let mut policy = ctx.server.multiclient_policy();
    policy.always_on_expiry_secs = 0;
    ctx.server.set_multiclient_policy(policy);
    assert_eq!(ctx.server.expire_always_on(), 1);
    bob.expect("QUIT").await;
}

#[tokio::test]
async fn rejoin_restores_an_accounts_channels() {
    let ctx = multiclient_context(false, true);
    let mut a = Conn::spawn(ctx.clone(), 9986);
    sasl_register(&mut a, "alice", pw("pw"), "alice").await;
    a.send("JOIN #one,#two").await;
    a.expect("JOIN #two").await;
    a.send("QUIT").await;
    a.expect("ERROR").await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    let mut again = Conn::spawn(ctx.clone(), 9987);
    sasl_register(&mut again, "alice", pw("pw"), "alice").await;
    // The remembered set is unordered: wait until both joins arrived.
    let mut joins = again.expect("JOIN #").await;
    while !(joins.contains("JOIN #one") && joins.contains("JOIN #two")) {
        joins.push_str(&again.expect("JOIN #").await);
    }
}

/// The user `nick` has left: a moment after its connection ended, when its
/// channels are noted for the next login.
async fn gone(ctx: &ConnContext, nick: &str) {
    let server = ctx.server.clone();
    wait_for("the user to be gone", || server.find_client(nick).is_none()).await;
}

/// The channels the server puts `account` into when it logs in.
async fn rejoined(ctx: &ConnContext, account: &str) -> Vec<String> {
    let mut c = Conn::spawn(ctx.clone(), 9988);
    sasl_register(&mut c, account, pw("pw"), account).await;
    c.send("PING :in").await;
    let got = c.expect("PONG").await;
    // Out of them again, so that nothing is remembered.
    c.send("JOIN 0").await;
    c.send("QUIT").await;
    c.expect("ERROR").await;
    gone(ctx, account).await;
    let mut channels: Vec<String> = got
        .lines()
        .filter_map(|l| l.trim_end().split_once(" JOIN "))
        .map(|(_, rest)| rest.split(' ').next().unwrap().to_owned())
        .collect();
    channels.sort();
    channels
}

/// `account` was in `channel` (a secret one) when it left.
async fn leave_from(ctx: &ConnContext, account: &str, channel: &str) {
    let mut c = Conn::spawn(ctx.clone(), 9989);
    sasl_register(&mut c, account, pw("pw"), account).await;
    c.send(&format!("JOIN {channel}")).await;
    c.expect("366").await;
    c.send(&format!("MODE {channel} +s")).await;
    c.expect("MODE").await;
    c.send("QUIT").await;
    c.expect("ERROR").await;
    gone(ctx, account).await;
}

fn rejoin_context(db: &std::path::Path) -> ConnContext {
    let ctx = persistent_context(db);
    ctx.server
        .set_multiclient_policy(ferrixd::config::MulticlientConfig {
            enabled: true,
            rejoin: true,
            ..Default::default()
        });
    ctx
}

fn new_account(ctx: &ConnContext, name: &str) {
    ctx.server
        .accounts
        .register(name, pw("pw"), None, None)
        .unwrap();
    assert!(ctx.server.persist_account(name));
}

/// The channels are those of an account, not of whoever has its name next.
#[tokio::test]
async fn rejoin_does_not_hand_the_channels_of_a_deleted_account_to_its_successor() {
    let dir = empty_dir("rejoin-deleted");
    let db = dir.path().join("ferrixd.db");
    let mut ctx = rejoin_context(&db);
    let none: [&str; 0] = [];
    for restart in [false, true] {
        new_account(&ctx, "bob");
        leave_from(&ctx, "bob", "#secret").await;
        if restart {
            ctx = rejoin_context(&db);
        }
        assert_eq!(rejoined(&ctx, "bob").await, ["#secret"], "{restart}");
        assert_eq!(rejoined(&ctx, "bob").await, none, "{restart}: only once");

        leave_from(&ctx, "bob", "#secret").await;
        assert!(ctx.server.drop_account("bob", None, true));
        new_account(&ctx, "bob");
        if restart {
            ctx = rejoin_context(&db);
        }
        assert_eq!(rejoined(&ctx, "bob").await, none, "{restart}: another one");

        // Not dropped, but replaced: another server had one of that name,
        // registered at the very same time.
        leave_from(&ctx, "bob", "#secret").await;
        let mut other = ctx.server.accounts.record("bob").unwrap();
        other.id = Some(u64::MAX >> 1);
        let fields = other.encode_fields();
        let server = &ctx.server;
        assert!(server.apply_remote_account("bob", other.updated_ms, &fields));
        if restart {
            ctx = rejoin_context(&db);
        }
        assert_eq!(rejoined(&ctx, "bob").await, none, "{restart}: replaced");
        assert!(ctx.server.drop_account("bob", None, true));
    }
}

/// Who is still connected when the account is deleted leaves with its
/// channels, but not for the account that has the name by then.
#[tokio::test]
async fn a_user_of_a_deleted_account_leaves_no_channels_to_its_successor() {
    let dir = empty_dir("rejoin-late");
    let db = dir.path().join("ferrixd.db");
    let mut ctx = rejoin_context(&db);
    let none: [&str; 0] = [];
    new_account(&ctx, "bob");
    let channels = |name: &str| vec![name.to_owned()];
    let made = |ctx: &ConnContext| ctx.server.accounts.info("bob").unwrap().key;
    let old = made(&ctx);
    // What it left before goes with the account.
    ctx.server
        .remember_account_channels("bob", old, channels("#before"));
    assert!(ctx.server.drop_account("bob", None, true));
    assert_eq!(ctx.server.take_account_channels("bob", old), none);
    // It leaves while nobody has the name, ...
    ctx.server
        .remember_account_channels("bob", old, channels("#secret"));
    new_account(&ctx, "bob");
    assert_eq!(rejoined(&ctx, "bob").await, none);
    // ... or once somebody else has: that one's channels stay, too.
    let new = made(&ctx);
    assert_ne!(old, new);
    let server = &ctx.server;
    server.remember_account_channels("bob", new, channels("#mine"));
    server.remember_account_channels("bob", old, channels("#secret"));
    server.remember_account_channels("bob", old, Vec::new());
    assert_eq!(server.take_account_channels("bob", old), none);
    ctx = rejoin_context(&db);
    assert_eq!(rejoined(&ctx, "bob").await, ["#mine"]);
}

/// What an earlier version stored does not say which account it is of. It
/// still counts, unless there is no account of that name.
#[tokio::test]
async fn rejoin_goes_on_with_what_an_earlier_version_stored() {
    let dir = empty_dir("rejoin-earlier");
    let db = dir.path().join("ferrixd.db");
    let ctx = rejoin_context(&db);
    new_account(&ctx, "bob");
    drop(ctx);
    let raw = rusqlite::Connection::open(&db).unwrap();
    // As version 1.16 made the table, and wrote to it.
    raw.execute_batch(
        "DROP TABLE account_channels;
         CREATE TABLE account_channels (folded TEXT PRIMARY KEY, channels TEXT NOT NULL);",
    )
    .unwrap();
    let write = |account: &str| {
        raw.execute(
            "INSERT OR REPLACE INTO account_channels (folded, channels) VALUES (?1, ?2)",
            [account, "#one,#two"],
        )
        .unwrap();
    };
    let stored = || -> Vec<String> {
        let mut rows = raw
            .prepare("SELECT folded FROM account_channels ORDER BY folded")
            .unwrap();
        let names = rows.query_map([], |r| r.get(0)).unwrap();
        names.map(Result::unwrap).collect()
    };
    // Also after that version ran once more, on the table with the new column.
    for _ in 0..2 {
        write("bob");
        write("gone");
        let ctx = rejoin_context(&db);
        assert_eq!(stored(), ["bob"], "nobody is called gone");
        assert_eq!(rejoined(&ctx, "bob").await, ["#one", "#two"]);
        assert!(stored().is_empty());
        new_account(&ctx, "gone");
        assert!(rejoined(&ctx, "gone").await.is_empty());
        assert!(ctx.server.drop_account("gone", None, true));
    }
    // It is of the account there was at the start, not of one that a linked
    // server puts in its place.
    write("bob");
    let ctx = rejoin_context(&db);
    let mut other = ctx.server.accounts.record("bob").unwrap();
    other.id = other.id.map(|id| id ^ 1);
    other.created_ms += 1_000;
    other.updated_ms += 1_000;
    let fields = other.encode_fields();
    assert!(
        ctx.server
            .apply_remote_account("bob", other.updated_ms, &fields)
    );
    assert!(rejoined(&ctx, "bob").await.is_empty());
}

/// An account that was taken out of the configuration takes its channels
/// along, also if one of its name is added later.
#[tokio::test]
async fn rejoin_forgets_accounts_taken_out_of_the_configuration() {
    for persistent in [false, true] {
        let dir = empty_dir("rejoin-config");
        let ctx = if persistent {
            persistent_context(&dir.path().join("ferrixd.db"))
        } else {
            test_context()
        };
        let set = |names: &[&str]| ctx.server.apply_config(&rejoin_config(names)).unwrap();
        set(&["bob"]);
        leave_from(&ctx, "bob", "#secret").await;
        // Reading the configuration again changes nothing.
        set(&["bob", "eve"]);
        assert_eq!(rejoined(&ctx, "bob").await, ["#secret"], "{persistent}");
        leave_from(&ctx, "bob", "#secret").await;
        set(&["eve"]);
        set(&["bob", "eve"]);
        assert!(rejoined(&ctx, "bob").await.is_empty(), "{persistent}");
        // Nor if its user leaves only after that. (Nothing tells two
        // accounts of one name in the configuration apart.)
        let mut late = Conn::spawn(ctx.clone(), 9990);
        sasl_register(&mut late, "bob", pw("pw"), "bob").await;
        late.send("JOIN #secret").await;
        late.expect("366").await;
        set(&["eve"]);
        late.send("QUIT").await;
        late.expect("ERROR").await;
        gone(&ctx, "bob").await;
        set(&["bob", "eve"]);
        assert!(rejoined(&ctx, "bob").await.is_empty(), "{persistent}: late");
    }
}

/// The multiclient policy of [`rejoin_context`] and the accounts `names`.
fn rejoin_config(names: &[&str]) -> ferrixd::config::Config {
    let mut text = "[multiclient]\nenabled = true\nrejoin = true\n".to_owned();
    for name in names {
        let secret = pw("pw");
        text += &format!("[[accounts]]\nname = \"{name}\"\npassword = \"{secret}\"\n");
    }
    parse_config(&text).unwrap()
}

/// An account that could not be read from the database is not a deleted one:
/// the channels noted for it stay until the accounts are known again.
#[tokio::test]
async fn rejoin_survives_accounts_that_cannot_be_read() {
    let dir = empty_dir("rejoin-unread");
    let db = dir.path().join("ferrixd.db");
    let ctx = rejoin_context(&db);
    let names = ["bob", "zoe", "eve"];
    for name in names {
        new_account(&ctx, name);
        let key = ctx.server.accounts.info(name).unwrap().key;
        let channels = vec![format!("#of-{name}")];
        ctx.server.remember_account_channels(name, key, channels);
    }
    drop(ctx);
    let raw = rusqlite::Connection::open(&db).unwrap();
    let noted = || -> Vec<String> {
        let sql = "SELECT folded FROM account_channels ORDER BY folded";
        let mut query = raw.prepare(sql).unwrap();
        let rows = query.query_map([], |row| row.get(0)).unwrap();
        rows.map(Result::unwrap).collect()
    };
    // One row is damaged at the start, and one is really gone.
    raw.execute_batch(
        "DELETE FROM accounts WHERE folded = 'eve';
         UPDATE accounts SET created_ms = 'x' || created_ms WHERE folded = 'zoe';",
    )
    .unwrap();
    let ctx = rejoin_context(&db);
    let accounts = &ctx.server.accounts;
    assert!(accounts.exists("bob") && !accounts.exists("zoe"));
    assert_eq!(noted(), ["bob", "eve", "zoe"]);
    // None can be read while it runs.
    raw.execute_batch("ALTER TABLE accounts RENAME TO away;")
        .unwrap();
    ctx.server.apply_config(&rejoin_config(&[])).unwrap();
    assert_eq!(noted(), ["bob", "eve", "zoe"]);
    assert!(accounts.exists("bob"), "it goes on");
    // All can.
    raw.execute_batch(
        "ALTER TABLE away RENAME TO accounts;
         UPDATE accounts SET created_ms = CAST(substr(created_ms, 2) AS INTEGER)
             WHERE folded = 'zoe';",
    )
    .unwrap();
    ctx.server.apply_config(&rejoin_config(&[])).unwrap();
    assert_eq!(noted(), ["bob", "zoe"]);
    for name in ["bob", "zoe"] {
        assert_eq!(rejoined(&ctx, name).await, [format!("#of-{name}")]);
    }
}

/// Accounts are there all the time while the configuration is read again: who
/// leaves in that moment finds its channels later.
#[test]
fn accounts_do_not_go_away_while_the_configuration_is_read() {
    let dir = empty_dir("rejoin-reload");
    let ctx = rejoin_context(&dir.path().join("ferrixd.db"));
    let server = &ctx.server;
    new_account(&ctx, "bob");
    // (Hashing the passwords takes a while.)
    let config = rejoin_config(&["eve", "one", "two", "three"]);
    server.apply_config(&config).unwrap();
    let key = |name: &str| server.accounts.info(name).map(|i| i.key);
    let keys = ["bob", "eve"].map(|name| (name, key(name).unwrap()));
    let mut looks = 0;
    std::thread::scope(|threads| {
        let reading = threads.spawn(|| server.apply_config(&config).unwrap());
        while !reading.is_finished() {
            for (name, made) in keys {
                server.remember_account_channels(name, made, vec!["#here".to_owned()]);
                let left = server.take_account_channels(name, made);
                assert_eq!(left, ["#here"], "{name} after {looks}");
            }
            looks += 1;
        }
    });
    assert!(looks > 1, "{looks}");
    // A configuration that is not accepted takes none away, either.
    let mut broken = rejoin_config(&["eve", "one"]);
    broken.accounts[1].scram = Some("broken".to_owned());
    assert!(server.apply_config(&broken).is_err());
    assert_eq!(keys.map(|(name, _)| key(name)), keys.map(|k| Some(k.1)));
    // One of the configuration goes before a registered one, which is back
    // once that is gone.
    server.apply_config(&rejoin_config(&["bob"])).unwrap();
    assert!(!server.accounts.is_managed("bob") && !server.accounts.exists("eve"));
    server.apply_config(&rejoin_config(&[])).unwrap();
    assert!(server.accounts.is_managed("bob"));
    assert_eq!(key("bob"), Some(keys[0].1));
}

#[tokio::test]
async fn a_batch_reaches_the_sender_s_other_devices_as_each_negotiated() {
    // One device of alice sends multiline batches; another reads batches,
    // a third negotiated only draft/multiline (no batch) and gets plain
    // lines: no BATCH frames, no blank lines.
    let ctx = multiclient_context(false, false);
    let mut phone = Conn::spawn(ctx.clone(), 12340);
    sasl_register_caps(&mut phone, "alice", pw("pw"), "batch draft/multiline").await;
    phone.send("JOIN #room").await;
    phone.expect("366").await;
    let mut bob = Conn::spawn(ctx.clone(), 12341);
    bob.register("bob").await;
    bob.send("JOIN #room").await;
    bob.expect("366").await;
    let mut laptop = Conn::spawn(ctx.clone(), 12342);
    sasl_register_caps(&mut laptop, "alice", pw("pw"), "batch draft/multiline").await;
    laptop.expect("366").await;
    let mut old = Conn::spawn(ctx.clone(), 12343);
    sasl_register_caps(&mut old, "alice", pw("pw"), "draft/multiline").await;
    old.expect("366").await;

    for (reference, target) in [("ch", "#room"), ("dm", "bob")] {
        phone
            .send(&format!("BATCH +{reference} draft/multiline {target}"))
            .await;
        for text in ["first", "", "last"] {
            phone
                .send(&format!("@batch={reference} PRIVMSG {target} :{text}"))
                .await;
        }
        phone.send(&format!("BATCH -{reference}")).await;

        let framed = laptop.expect("BATCH -").await;
        assert!(
            framed.contains("draft/multiline")
                && framed.contains(&format!("PRIVMSG {target} :last")),
            "{framed}"
        );
        let plain = old.expect(&format!("PRIVMSG {target} :last")).await;
        let plain = plain + &old.sync().await;
        assert!(
            plain.contains(&format!("PRIVMSG {target} :first")),
            "{plain}"
        );
        assert!(
            !plain.contains("BATCH"),
            "batch frames without batch: {plain}"
        );
        assert!(
            !plain.contains(&format!("PRIVMSG {target} :\r"))
                && !plain.contains(&format!("PRIVMSG {target} :\n")),
            "a blank batch line without batch: {plain:?}"
        );
    }
}

#[tokio::test]
async fn a_batch_to_oneself_reaches_each_device_once() {
    // Every device of alice is the recipient of a batch she sends herself:
    // each gets one opener, one copy of each line and one closer, with or
    // without echo-message.
    let ctx = multiclient_context(false, false);
    let mut phone = Conn::spawn(ctx.clone(), 12360);
    sasl_register_caps(
        &mut phone,
        "alice",
        pw("pw"),
        "batch draft/multiline echo-message labeled-response",
    )
    .await;
    let mut laptop = Conn::spawn(ctx.clone(), 12361);
    sasl_register_caps(&mut laptop, "alice", pw("pw"), "batch draft/multiline").await;

    phone.send("BATCH +me draft/multiline alice").await;
    for text in ["note", "", "end"] {
        phone
            .send(&format!("@batch=me PRIVMSG alice :{text}"))
            .await;
    }
    phone.send("BATCH -me").await;
    for device in [&mut phone, &mut laptop] {
        let got = device.expect("BATCH -").await;
        let got = got + &device.sync().await;
        assert_eq!(got.matches("BATCH +").count(), 1, "{got}");
        assert_eq!(got.matches("BATCH -").count(), 1, "{got}");
        assert_eq!(got.matches("PRIVMSG alice :note").count(), 1, "{got}");
        assert_eq!(got.matches("PRIVMSG alice :end").count(), 1, "{got}");
        assert_eq!(got.matches("PRIVMSG alice :\r\n").count(), 1, "{got:?}");
    }

    // Labeled: the sending device gets its copy as the labeled response,
    // not a bare ACK next to an unlabeled batch.
    phone
        .send("@label=L1 BATCH +lb draft/multiline alice")
        .await;
    phone.send("@batch=lb PRIVMSG alice :labeled").await;
    phone.send("BATCH -lb").await;
    let got = phone.expect("PRIVMSG alice :labeled").await;
    let got = got + &phone.sync().await;
    assert!(got.contains("label=L1"), "{got}");
    assert!(!got.contains(" ACK"), "{got}");
    assert_eq!(got.matches("PRIVMSG alice :labeled").count(), 1, "{got}");
    laptop.expect("PRIVMSG alice :labeled").await;
    laptop.expect("BATCH -").await;

    // Silenced: no copy as the recipient, the echo all the same.
    phone.send("SILENCE +*!*@*").await;
    phone.sync().await;
    phone.send("BATCH +sb draft/multiline alice").await;
    phone.send("@batch=sb PRIVMSG alice :silenced").await;
    phone.send("BATCH -sb").await;
    let got = phone.expect("BATCH -").await;
    let got = got + &phone.sync().await;
    assert_eq!(got.matches("PRIVMSG alice :silenced").count(), 1, "{got}");
    let got = laptop.expect("BATCH -").await;
    assert_eq!(got.matches("PRIVMSG alice :silenced").count(), 1, "{got}");
}

#[tokio::test]
async fn kill_ends_every_device_and_always_on() {
    let ctx = multiclient_context(true, false);
    let hash = ferrixd::account::AccountStore::hash_password(pw("pw"), "root").unwrap();
    ctx.server.opers.upsert_password("root", hash);
    let mut a = Conn::spawn(ctx.clone(), 9988);
    sasl_register(&mut a, "alice", pw("pw"), "alice").await;
    let mut b = Conn::spawn(ctx.clone(), 9989);
    sasl_register(&mut b, "alice", pw("pw"), "alice").await;
    // A nick change on one device shows on the other.
    a.send("NICK alicia").await;
    b.expect("NICK :alicia").await;
    let mut op = Conn::spawn(ctx.clone(), 9990);
    op.register("op").await;
    op.send(&format!("OPER root {}", pw("pw"))).await;
    op.expect("381").await;
    op.send("KILL alicia :enough").await;
    a.expect("ERROR").await;
    b.expect("ERROR").await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(
        ctx.server.find_client("alicia").is_none(),
        "killed user lingers"
    );
}

fn calls_context(max_duration_secs: u64) -> ConnContext {
    let ctx = test_context_with_account("alice", pw("pw"));
    ctx.server.accounts.set_password("bob", pw("pw")).unwrap();
    ctx.server.calls.set_config(ferrixd::config::CallsConfig {
        enabled: true,
        group_calls: true,
        stun_urls: vec!["stun:stun.test:3478".to_owned()],
        offers_per_minute: 2,
        max_duration_secs,
        ..Default::default()
    });
    ctx.server.keys.set_config(ferrixd::config::E2eeConfig {
        enabled: true,
        policy: ferrixd::config::MessageE2ee::Optional,
        max_devices: 2,
        max_prekeys: 3,
        fetches_per_minute: 30,
    });
    ctx
}

async fn tagged_login(c: &mut Conn, account: &str) {
    c.send("CAP REQ :message-tags standard-replies ferrix.chat/calls")
        .await;
    c.expect("ACK").await;
    sasl_register(c, account, pw("pw"), account).await;
}

#[tokio::test]
async fn call_signalling_is_policed() {
    let ctx = calls_context(1);
    let mut a = Conn::spawn(ctx.clone(), 9993);
    tagged_login(&mut a, "alice").await;
    let mut b = Conn::spawn(ctx.clone(), 9994);
    tagged_login(&mut b, "bob").await;
    let mut anon = Conn::spawn(ctx.clone(), 9995);
    anon.register_caps("anon", "message-tags standard-replies ferrix.chat/calls")
        .await;

    // The cap is advertised.
    a.send("CAP LS 302").await;
    let ls = a.expect(" LS :").await;
    assert!(
        ls.contains("ferrix.chat/calls") && ls.contains("ferrix.chat/e2ee"),
        "{ls}"
    );

    // ICE configuration.
    a.send("CALL ICE").await;
    let ice = a.expect("CALL ICE").await;
    assert!(ice.contains("stun:stun.test:3478"), "{ice}");
    anon.send("CALL ICE").await;
    anon.expect("FAIL CALL ACCOUNT_REQUIRED").await;

    // Channels, missing ids and anonymous callers are refused.
    a.send("@+ferrix.chat/call=offer;+ferrix.chat/call-id=c1 TAGMSG #room")
        .await;
    a.expect("FAIL TAGMSG CALL_NOT_ALLOWED").await;
    a.send("@+ferrix.chat/call=offer TAGMSG bob").await;
    a.expect("FAIL TAGMSG INVALID_CALL").await;
    anon.send("@+ferrix.chat/call=offer;+ferrix.chat/call-id=c0 TAGMSG bob")
        .await;
    anon.expect("FAIL TAGMSG ACCOUNT_REQUIRED").await;

    // A valid offer reaches bob; the call is ended by the watchdog.
    a.send("@+ferrix.chat/call=offer;+ferrix.chat/call-id=c1;+ferrix.chat/sdp=x TAGMSG bob")
        .await;
    let offer = b.expect("TAGMSG bob").await;
    assert!(offer.contains("+ferrix.chat/call-id=c1"), "{offer}");
    b.send("@+ferrix.chat/call=answer;+ferrix.chat/call-id=c1 TAGMSG alice")
        .await;
    a.expect("+ferrix.chat/call=answer").await;
    let timeout = a.expect("call-reason=timeout").await;
    assert!(timeout.contains(":irc.test TAGMSG alice"), "{timeout}");
    b.expect("call-reason=timeout").await;
    assert_eq!(ctx.server.calls.active_count(), 0);

    // The offer rate limit (2/minute, one already used).
    a.send("@+ferrix.chat/call=offer;+ferrix.chat/call-id=c2 TAGMSG bob")
        .await;
    b.expect("call-id=c2").await;
    a.send("@+ferrix.chat/call=offer;+ferrix.chat/call-id=c3 TAGMSG bob")
        .await;
    a.expect("FAIL TAGMSG RATE_LIMITED").await;

    // Ordinary TAGMSGs are untouched.
    anon.send("@+typing=active TAGMSG bob").await;
    b.expect("+typing=active").await;
}

fn group_calls_context() -> ConnContext {
    let ctx = calls_context(3600);
    for account in ["carol", "dave"] {
        ctx.server.accounts.set_password(account, pw("pw")).unwrap();
    }
    let mut config = ctx.server.calls.config();
    config.group_media = ferrixd::config::GroupMedia::Mesh;
    config.start_level = ferrixd::config::ChannelLevel::Voice;
    config.offers_per_minute = 50;
    ctx.server.calls.set_config(config);
    ctx
}

/// The word after `marker` in `text`.
fn word_after(text: &str, marker: &str) -> String {
    let at = text
        .find(marker)
        .unwrap_or_else(|| panic!("{marker:?} not in {text}"))
        + marker.len();
    text[at..].split_whitespace().next().unwrap().to_owned()
}

#[tokio::test]
async fn direct_calls_ring_every_device_and_bind_to_one() {
    let ctx = calls_context(3600);
    ctx.server
        .set_multiclient_policy(ferrixd::config::MulticlientConfig {
            enabled: true,
            ..Default::default()
        });
    let mut config = ctx.server.calls.config();
    config.offers_per_minute = 50;
    ctx.server.calls.set_config(config);

    let mut alice = Conn::spawn(ctx.clone(), 9890);
    tagged_login(&mut alice, "alice").await;
    let mut phone = Conn::spawn(ctx.clone(), 9891);
    tagged_login(&mut phone, "bob").await;
    let mut laptop = Conn::spawn(ctx.clone(), 9892);
    tagged_login(&mut laptop, "bob").await;
    // A third device of bob's without call support.
    let mut old = Conn::spawn(ctx.clone(), 9893);
    old.send("CAP REQ :message-tags").await;
    old.expect("ACK").await;
    sasl_register(&mut old, "bob", pw("pw"), "bob").await;

    // Every capable device rings; the one without the capability never
    // sees the raw signalling.
    alice
        .send(
            "@+ferrix.chat/call=offer;+ferrix.chat/call-id=d1;+ferrix.chat/call-data=eA TAGMSG bob",
        )
        .await;
    phone.expect("call-id=d1").await;
    laptop.expect("call-id=d1").await;
    let seen = old.sync().await;
    assert!(!seen.contains("ferrix.chat/call"), "{seen}");

    // Answering on the phone stops the laptop ringing and binds the call.
    phone
        .send("@+ferrix.chat/call=answer;+ferrix.chat/call-id=d1 TAGMSG alice")
        .await;
    alice.expect("+ferrix.chat/call=answer").await;
    let elsewhere = laptop.expect("call-reason=answered-elsewhere").await;
    assert!(elsewhere.contains(":irc.test TAGMSG bob"), "{elsewhere}");
    laptop
        .send("@+ferrix.chat/call=answer;+ferrix.chat/call-id=d1 TAGMSG alice")
        .await;
    laptop.expect("FAIL TAGMSG CALL_NOT_ALLOWED").await;
    laptop
        .send("@+ferrix.chat/call=candidate;+ferrix.chat/call-id=d1 TAGMSG alice")
        .await;
    laptop.expect("another device").await;

    // Media changes and renegotiation (audio → video) reach the bound device.
    alice
        .send("@+ferrix.chat/call=offer;+ferrix.chat/call-id=d1;+ferrix.chat/call-media=video TAGMSG bob")
        .await;
    phone.expect("call-media=video").await;
    let quiet = laptop.sync().await;
    assert!(!quiet.contains("call-media=video"), "{quiet}");

    // Hanging up ends it; late frames are told so.
    alice
        .send("@+ferrix.chat/call=hangup;+ferrix.chat/call-id=d1 TAGMSG bob")
        .await;
    phone.expect("+ferrix.chat/call=hangup").await;
    phone
        .send("@+ferrix.chat/call=candidate;+ferrix.chat/call-id=d1 TAGMSG alice")
        .await;
    phone.expect("FAIL TAGMSG CALL_ENDED").await;
    assert_eq!(ctx.server.calls.active_count(), 0);

    // Nobody answers: the call stops ringing everywhere. (Only this part
    // runs with a short ring timeout, so slow machines cannot trip the rest.)
    let mut config = ctx.server.calls.config();
    config.ring_timeout_secs = 1;
    ctx.server.calls.set_config(config);
    alice
        .send("@+ferrix.chat/call=offer;+ferrix.chat/call-id=d2 TAGMSG bob")
        .await;
    phone.expect("call-id=d2").await;
    alice.expect("call-reason=unanswered").await;
    phone.expect("call-reason=unanswered").await;
    laptop.expect("call-reason=unanswered").await;
    let mut config = ctx.server.calls.config();
    config.ring_timeout_secs = 3600;
    ctx.server.calls.set_config(config);

    // Rejecting on one device stops the others.
    alice
        .send("@+ferrix.chat/call=offer;+ferrix.chat/call-id=d3 TAGMSG bob")
        .await;
    laptop.expect("call-id=d3").await;
    laptop
        .send("@+ferrix.chat/call=reject;+ferrix.chat/call-id=d3 TAGMSG alice")
        .await;
    alice.expect("+ferrix.chat/call=reject").await;
    phone.expect("call-reason=rejected-elsewhere").await;

    // Nobody else may signal on a call.
    alice
        .send("@+ferrix.chat/call=offer;+ferrix.chat/call-id=d4 TAGMSG bob")
        .await;
    phone.expect("call-id=d4").await;
    let mut carol = Conn::spawn(ctx.clone(), 9894);
    ctx.server.accounts.set_password("carol", pw("pw")).unwrap();
    tagged_login(&mut carol, "carol").await;
    carol
        .send("@+ferrix.chat/call=answer;+ferrix.chat/call-id=d4 TAGMSG alice")
        .await;
    carol.expect("FAIL TAGMSG CALL_NOT_ALLOWED").await;
    alice
        .send("@+ferrix.chat/call=hangup;+ferrix.chat/call-id=d4 TAGMSG bob")
        .await;
    phone.expect("call=hangup;+ferrix.chat/call-id=d4").await;

    // Incoming-call privacy: bob takes calls from nobody, then only from
    // people he shares a channel with. Refusals look like "unreachable".
    phone.send("CALL PRIVACY none").await;
    phone.expect("CALL PRIVACY none").await;
    alice
        .send("@+ferrix.chat/call=offer;+ferrix.chat/call-id=d5 TAGMSG bob")
        .await;
    alice.expect("FAIL TAGMSG CALL_UNAVAILABLE").await;
    phone.send("CALL PRIVACY channels").await;
    phone.expect("CALL PRIVACY channels").await;
    alice
        .send("@+ferrix.chat/call=offer;+ferrix.chat/call-id=d6 TAGMSG bob")
        .await;
    alice.expect("FAIL TAGMSG CALL_UNAVAILABLE").await;
    phone.send("JOIN #shared").await;
    phone.expect("366").await;
    alice.send("JOIN #shared").await;
    alice.expect("366").await;
    alice
        .send("@+ferrix.chat/call=offer;+ferrix.chat/call-id=d7 TAGMSG bob")
        .await;
    phone.expect("call-id=d7").await;

    // A SILENCEd (blocked) caller cannot ring either.
    phone.send("SILENCE +carol!*@*").await;
    phone.sync().await;
    phone.send("CALL PRIVACY all").await;
    phone.expect("CALL PRIVACY all").await;
    carol
        .send("@+ferrix.chat/call=offer;+ferrix.chat/call-id=d8 TAGMSG bob")
        .await;
    carol.expect("FAIL TAGMSG CALL_UNAVAILABLE").await;

    // Users without call support are unreachable, too.
    alice
        .send("@+ferrix.chat/call=offer;+ferrix.chat/call-id=d9 TAGMSG nosuchnick")
        .await;
    alice.expect("FAIL TAGMSG CALL_UNAVAILABLE").await;
}

#[tokio::test]
async fn channel_calls_are_for_members_and_moderated() {
    let ctx = group_calls_context();
    let mut alice = Conn::spawn(ctx.clone(), 9895);
    tagged_login(&mut alice, "alice").await;
    let mut bob = Conn::spawn(ctx.clone(), 9896);
    tagged_login(&mut bob, "bob").await;
    let mut carol = Conn::spawn(ctx.clone(), 9897);
    tagged_login(&mut carol, "carol").await;
    let mut dave = Conn::spawn(ctx.clone(), 9898);
    tagged_login(&mut dave, "dave").await;
    alice.send("JOIN #room").await;
    alice.expect("366").await;
    for c in [&mut bob, &mut carol] {
        c.send("JOIN #room").await;
        c.expect("366").await;
    }

    alice.send("CALL INFO").await;
    let info = alice.expect("CALL INFO").await;
    assert!(
        info.contains(r#""group":true"#) && info.contains(r#""groupMode":"mesh""#),
        "{info}"
    );

    // Starting needs voice here; outsiders learn nothing.
    bob.send("CALL START #room").await;
    bob.expect("FAIL CALL NOT_PERMITTED").await;
    dave.send("CALL LIST #room").await;
    dave.expect("FAIL CALL NOT_ON_CHANNEL").await;
    dave.send("CALL START #secret").await;
    dave.expect("FAIL CALL NOT_ON_CHANNEL").await;

    alice.send("CALL START #room video").await;
    let started = bob.expect("CALL STARTED #room").await;
    let id = word_after(&started, "STARTED #room ");
    assert!(started.contains(&format!("{id} video alice")), "{started}");
    let joined = alice.expect("CALL JOINED").await;
    assert!(
        joined.contains(r#""mode":"mesh""#) && joined.contains("iceServers"),
        "{joined}"
    );
    let quiet = dave.sync().await;
    assert!(!quiet.contains("CALL"), "{quiet}");

    // A second call in the same channel is refused.
    alice.send("CALL START #room").await;
    alice.expect("FAIL CALL ALREADY_ACTIVE").await;

    bob.send("CALL LIST #room").await;
    let listed = bob.expect("CALL ENDLIST #room").await;
    assert!(
        listed.contains(&format!("CALL ACTIVE #room {id} video 1 alice")),
        "{listed}"
    );

    // Members join (bob audio-only, carol with video); three in the call.
    bob.send(&format!("CALL JOIN {id} audio")).await;
    bob.expect("CALL JOINED").await;
    let event = alice.expect("PARTICIPANT").await;
    assert!(
        event.contains(&format!(
            "CALL PARTICIPANT {id} bob JOIN audio=on,video=off,muted=no"
        )),
        "{event}"
    );
    carol.send("CALL JOIN #room").await;
    let joined = carol.expect("CALL JOINED").await;
    assert!(
        joined.contains(r#""nick":"alice""#) && joined.contains(r#""nick":"bob""#),
        "{joined}"
    );
    alice.send(&format!("CALL WHO {id}")).await;
    let who = alice.expect("CALL ENDWHO").await;
    assert_eq!(who.matches(" STATE ").count(), 3, "{who}");

    // Outsiders can neither join nor see participants nor signal into it.
    dave.send(&format!("CALL JOIN {id}")).await;
    dave.expect("FAIL CALL NOT_ON_CHANNEL").await;
    dave.send(&format!("CALL WHO {id}")).await;
    dave.expect("FAIL CALL NOT_ON_CHANNEL").await;
    dave.send(&format!(
        "@+ferrix.chat/call=offer;+ferrix.chat/call-id={id} TAGMSG alice"
    ))
    .await;
    dave.expect("FAIL TAGMSG CALL_NOT_ALLOWED").await;

    // Mesh signalling between participants.
    bob.send(&format!(
        "@+ferrix.chat/call=offer;+ferrix.chat/call-id={id};+ferrix.chat/call-data=eA TAGMSG carol"
    ))
    .await;
    carol.expect(&format!("call-id={id}")).await;

    // State changes are announced.
    bob.send(&format!("CALL STATE {id} video=on,conn=poor"))
        .await;
    carol
        .expect("bob UPDATE audio=on,video=on,muted=no,conn=poor")
        .await;

    // Moderation: only operators; muting never switches a microphone on.
    bob.send(&format!("CALL MUTE {id} carol")).await;
    bob.expect("FAIL CALL NOT_PERMITTED").await;
    alice.send(&format!("CALL MUTE {id} carol")).await;
    carol.expect(&format!("CALL MUTED {id} alice")).await;
    bob.expect("carol UPDATE audio=off,video=on,muted=yes")
        .await;
    carol.send(&format!("CALL STATE {id} audio=on")).await;
    carol.expect("FAIL CALL MUTED").await;
    alice.send(&format!("CALL UNMUTE {id} carol")).await;
    let unmuted = bob.expect("carol UPDATE").await;
    assert!(unmuted.contains("audio=off,video=on,muted=no"), "{unmuted}");

    // Invitations ring a member who is not in the call yet.
    alice.send("CALL INVITE #room dave").await;
    alice.expect("FAIL CALL USER_NOT_ON_CHANNEL").await;

    // A ban removes and keeps out.
    alice.send(&format!("CALL BAN {id} carol :enough")).await;
    carol
        .expect(&format!("CALL KICKED {id} alice :enough"))
        .await;
    carol.expect(&format!("CALL LEFT {id} banned")).await;
    bob.expect("carol LEAVE reason=banned").await;
    carol.send(&format!("CALL JOIN {id}")).await;
    carol.expect("FAIL CALL BANNED_FROM_CALL").await;
    alice.send(&format!("CALL INVITE {id} carol")).await;
    alice.expect(&format!("CALL INVITED {id} carol")).await;
    let invite = carol.expect("CALL INVITE").await;
    assert!(
        invite.contains(":alice!") && invite.contains(&format!("CALL INVITE {id} #room video")),
        "{invite}"
    );
    alice.send(&format!("CALL UNBAN {id} carol")).await;
    alice.expect("CALL UNBANNED").await;
    carol.send(&format!("CALL JOIN {id}")).await;
    carol.expect("CALL JOINED").await;

    // A guest renamed mid-call still holds its seat: it can change its
    // state and leave (its identity is the one it joined with).
    let mut config = ctx.server.calls.config();
    config.require_account = false;
    ctx.server.calls.set_config(config);
    let mut erin = Conn::spawn(ctx.clone(), 9894);
    erin.register_caps("erin", "message-tags standard-replies ferrix.chat/calls")
        .await;
    erin.send("JOIN #room").await;
    erin.expect("366").await;
    erin.send(&format!("CALL JOIN {id} audio")).await;
    erin.expect("CALL JOINED").await;
    alice.expect("erin JOIN").await;
    erin.send("NICK erin2").await;
    erin.expect("NICK :erin2").await;
    erin.send(&format!("CALL STATE {id} audio=off")).await;
    let update = alice.expect(" UPDATE audio=off").await;
    assert!(update.contains("erin"), "{update}");
    erin.send(&format!("CALL LEAVE {id}")).await;
    erin.expect(&format!("CALL LEFT {id} left")).await;
    alice.expect("LEAVE reason=left").await;
    let mut config = ctx.server.calls.config();
    config.require_account = true;
    ctx.server.calls.set_config(config);

    // Leaving the channel leaves the call.
    bob.send("PART #room").await;
    alice.expect("bob LEAVE reason=parted").await;
    carol.send(&format!("CALL LEAVE {id}")).await;
    carol.expect(&format!("CALL LEFT {id} left")).await;

    // The last one out ends it.
    alice.send("CALL LEAVE #room").await;
    let ended = carol.expect("CALL ENDED").await;
    assert!(
        ended.contains(&format!("CALL ENDED #room {id} empty")),
        "{ended}"
    );
    assert_eq!(ctx.server.calls.active_count(), 0);

    // An operator can end a call for everyone.
    alice.send("CALL START #room audio").await;
    let started = carol.expect("CALL STARTED #room").await;
    let id = word_after(&started, "STARTED #room ");
    carol.send(&format!("CALL JOIN {id}")).await;
    carol.expect("CALL JOINED").await;
    carol.send(&format!("CALL END {id}")).await;
    carol.expect("FAIL CALL NOT_PERMITTED").await;
    alice.send(&format!("CALL END {id}")).await;
    carol.expect(&format!("CALL ENDED #room {id} ended")).await;
}

#[tokio::test]
async fn channel_call_survives_a_short_disconnect() {
    let ctx = group_calls_context();
    let mut alice = Conn::spawn(ctx.clone(), 9899);
    tagged_login(&mut alice, "alice").await;
    alice.send("JOIN #room").await;
    alice.expect("366").await;
    alice.send("CALL START #room").await;
    alice.expect("CALL JOINED").await;
    let id = ctx.server.calls.group_ids().pop().unwrap();

    let mut bob = Conn::spawn(ctx.clone(), 9900);
    tagged_login(&mut bob, "bob").await;
    bob.send("JOIN #room").await;
    bob.expect("366").await;
    bob.send(&format!("CALL JOIN {id}")).await;
    bob.expect("CALL JOINED").await;
    alice.expect("bob JOIN").await;

    // Bob's connection drops: his place is kept (marked lost) …
    drop(bob);
    alice
        .expect("bob UPDATE audio=on,video=off,muted=no,conn=lost")
        .await;
    // … and taken back when he returns.
    let mut bob = Conn::spawn(ctx.clone(), 9901);
    tagged_login(&mut bob, "bob").await;
    bob.send("JOIN #room").await;
    bob.expect("366").await;
    bob.send(&format!("CALL JOIN {id}")).await;
    bob.expect("CALL JOINED").await;
    // The seat of the lost connection goes (its `sid` with it).
    alice.expect("bob LEAVE reason=moved,sid=bob~").await;
    alice
        .expect("bob JOIN audio=on,video=off,muted=no,conn=ok")
        .await;
    assert_eq!(ctx.server.calls.group(&id).unwrap().participants.len(), 2);

    // Gone for longer than the grace period: removed.
    let mut config = ctx.server.calls.config();
    config.reconnect_grace_secs = 1;
    ctx.server.calls.set_config(config);
    drop(bob);
    alice.expect("conn=lost").await;
    alice.expect("bob LEAVE reason=lost").await;
}

#[tokio::test]
async fn a_renamed_guest_keeps_its_call_identity() {
    let ctx = group_calls_context();
    let mut config = ctx.server.calls.config();
    config.require_account = false;
    ctx.server.calls.set_config(config);
    let mut alice = Conn::spawn(ctx.clone(), 9902);
    tagged_login(&mut alice, "alice").await;
    alice.send("JOIN #room").await;
    alice.expect("366").await;
    alice.send("CALL START #room").await;
    alice.expect("CALL JOINED").await;
    let mut bob = Conn::spawn(ctx.clone(), 9903);
    tagged_login(&mut bob, "bob").await;
    bob.send("JOIN #other").await;
    bob.expect("366").await;
    bob.send("CALL START #other").await;
    let joined = bob.expect("CALL JOINED").await;
    let other = word_after(&joined, "JOINED ");
    let room = ctx.server.calls.channel_call("#room").unwrap().id;

    let guest_caps = "message-tags standard-replies ferrix.chat/calls";
    let mut erin = Conn::spawn(ctx.clone(), 9904);
    erin.register_caps("erin", guest_caps).await;
    for chan in ["#room", "#other"] {
        erin.send(&format!("JOIN {chan}")).await;
        erin.expect("366").await;
    }
    erin.send(&format!("CALL JOIN {room}")).await;
    erin.expect("CALL JOINED").await;
    alice.expect("erin JOIN").await;

    // Renamed mid-call: the seat follows the new nick at once.
    erin.send("NICK erin2").await;
    erin.expect("NICK :erin2").await;
    alice.expect("erin2 UPDATE").await;

    // Reconnecting under the new nick takes back the seat that was made
    // before the rename.
    drop(erin);
    alice
        .expect("erin2 UPDATE audio=on,video=off,muted=no,conn=lost")
        .await;
    let mut erin = Conn::spawn(ctx.clone(), 9905);
    erin.register_caps("erin2", guest_caps).await;
    for chan in ["#room", "#other"] {
        erin.send(&format!("JOIN {chan}")).await;
        erin.expect("366").await;
    }
    erin.send(&format!("CALL JOIN {room}")).await;
    erin.expect("CALL JOINED").await;
    alice.expect("erin2 LEAVE reason=moved").await;
    assert_eq!(ctx.server.calls.group(&room).unwrap().participants.len(), 2);

    // Renamed again, then switching to another call leaves the first one:
    // no seat is stranded.
    erin.send("NICK erin3").await;
    erin.expect("NICK :erin3").await;
    alice.expect("erin3 UPDATE").await;
    erin.send(&format!("CALL JOIN {other}")).await;
    erin.expect("CALL JOINED").await;
    alice.expect("erin3 LEAVE reason=left").await;
    assert_eq!(ctx.server.calls.group(&room).unwrap().participants.len(), 1);
    bob.expect("erin3 JOIN").await;
    assert_eq!(
        ctx.server.calls.group(&other).unwrap().participants.len(),
        2
    );
}

#[tokio::test]
async fn sfu_calls_get_tokens_and_moderation_reaches_the_sfu() {
    use tokio::io::AsyncReadExt;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let api = format!("http://{}", listener.local_addr().unwrap());
    let ctx = group_calls_context();
    let mut config = ctx.server.calls.config();
    config.group_media = ferrixd::config::GroupMedia::Sfu;
    config.sfu = Some(ferrixd::config::SfuConfig {
        url: "wss://sfu.test".into(),
        api_url: Some(api),
        api_key: "devkey".into(),
        // PATH is always set; its value doubles as a test secret.
        api_secret_env: "PATH".into(),
        token_ttl_secs: 60,
    });
    ctx.server.calls.set_config(config);

    let mut alice = Conn::spawn(ctx.clone(), 9902);
    tagged_login(&mut alice, "alice").await;
    alice.send("JOIN #room").await;
    alice.expect("366").await;
    let mut bob = Conn::spawn(ctx.clone(), 9903);
    tagged_login(&mut bob, "bob").await;
    bob.send("JOIN #room").await;
    bob.expect("366").await;

    alice.send("CALL START #room video").await;
    let joined = alice.expect("CALL JOINED").await;
    assert!(
        joined.contains(r#""mode":"sfu""#)
            && joined.contains(r#""url":"wss://sfu.test""#)
            && joined.contains(r#""token":"ey"#),
        "{joined}"
    );
    let id = ctx.server.calls.group_ids().pop().unwrap();
    bob.send(&format!("CALL JOIN {id}")).await;
    bob.expect("CALL JOINED").await;

    // Muting revokes the microphone at the SFU.
    alice.send(&format!("CALL MUTE {id} bob")).await;
    let (mut sock, _) = tokio::time::timeout(Duration::from_secs(3), listener.accept())
        .await
        .unwrap()
        .unwrap();
    // Read the whole request: the headers, then `Content-Length` bytes.
    let mut request = Vec::new();
    let mut buf = [0u8; 4096];
    loop {
        let text = String::from_utf8_lossy(&request).to_string();
        if let Some(end) = text.find("\r\n\r\n") {
            let length = text[..end]
                .lines()
                .find_map(|l| {
                    let (name, value) = l.split_once(':')?;
                    name.eq_ignore_ascii_case("content-length")
                        .then(|| value.trim().parse::<usize>().ok())
                        .flatten()
                })
                .unwrap();
            if request.len() >= end + 4 + length {
                break;
            }
        }
        let n = tokio::time::timeout(Duration::from_secs(3), sock.read(&mut buf))
            .await
            .unwrap()
            .unwrap();
        assert!(n > 0);
        request.extend_from_slice(&buf[..n]);
    }
    let request = String::from_utf8_lossy(&request).to_string();
    assert!(
        request.starts_with("POST /twirp/livekit.RoomService/UpdateParticipant "),
        "{request}"
    );
    assert!(request.contains("Authorization: Bearer ey"), "{request}");
    assert!(
        request.contains(r#""canPublishSources":["CAMERA","SCREEN_SHARE"]"#),
        "{request}"
    );
    sock.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n{}")
        .await
        .unwrap();
}

#[tokio::test]
async fn key_directory_brokers_prekey_bundles() {
    let ctx = calls_context(60);
    let mut a = Conn::spawn(ctx.clone(), 9996);
    tagged_login(&mut a, "alice").await;
    let mut b = Conn::spawn(ctx.clone(), 9997);
    tagged_login(&mut b, "bob").await;

    b.send("KEYS PUBLISH phone :{\"identity_key\":\"x\"}").await;
    b.expect("FAIL KEYS INVALID_BUNDLE").await;
    a.send(r#"KEYS PUBLISH phone :{"identity_key":"SWQ=","signed_prekey":"U1BL","signature":"U2ln","prekeys":["pk1"]}"#).await;
    a.expect("KEYS PUBLISHED phone 1").await;
    a.send("KEYS PREKEYS phone pk2 pk3").await;
    a.expect("KEYS PUBLISHED phone 3").await;
    a.send("KEYS PREKEYS phone pk4").await;
    a.expect("FAIL KEYS TOO_MANY_PREKEYS").await;

    b.send("KEYS DEVICES ALICE").await;
    let listed = b.expect("ENDDEVICES").await;
    assert!(
        listed.contains("KEYS DEVICE ALICE phone SWQ= 3"),
        "{listed}"
    );

    b.send("KEYS FETCH alice phone").await;
    let bundle = b.expect("KEYS BUNDLE").await;
    assert!(bundle.contains(r#""prekeys":["pk1"]"#), "{bundle}");
    b.send("KEYS FETCH alice phone").await;
    let bundle = b.expect("KEYS BUNDLE").await;
    assert!(bundle.contains(r#""prekeys":["pk2"]"#), "{bundle}");
    b.send("KEYS FETCH alice tablet").await;
    b.expect("FAIL KEYS NO_SUCH_DEVICE").await;

    // Encrypted messages pass through like any message.
    b.send("PRIVMSG alice :ferrix-e2ee:Y2lwaGVy").await;
    a.expect("ferrix-e2ee:Y2lwaGVy").await;

    a.send("KEYS REMOVE phone").await;
    a.expect("KEYS REMOVED phone").await;
    b.send("KEYS DEVICES alice").await;
    let listed = b.expect("ENDDEVICES").await;
    assert!(!listed.contains("KEYS DEVICE "), "{listed}");
}

/// Log in with what an encrypting client negotiates, and publish `device`.
async fn sealed_login(ctx: &ConnContext, port: u16, account: &str, device: &str) -> Conn {
    let mut c = Conn::spawn(ctx.clone(), port);
    c.send(
        "CAP REQ :message-tags standard-replies server-time batch echo-message \
         draft/chathistory draft/event-playback ferrix.chat/e2ee",
    )
    .await;
    c.expect("ACK").await;
    sasl_register(&mut c, account, pw("pw"), account).await;
    c.send(&format!(
        r#"KEYS PUBLISH {device} :{{"identity_key":"SWQ","signed_prekey":"U1BL","signature":"U2ln-{device}"}}"#
    ))
    .await;
    c.expect(&format!("KEYS PUBLISHED {device} 0")).await;
    c
}

/// A ciphertext as the server sees one: opaque, with the header of an MLS
/// `PrivateMessage`.
fn ciphertext(mark: &str) -> String {
    format!("1:AAEAAh{mark}{}", "A".repeat(60))
}

const SEALED_TEXT: &str = ferrixd::e2ee::FALLBACK_TEXT;

#[tokio::test]
async fn encrypted_messages_show_no_text_to_anyone_who_cannot_read_them() {
    let ctx = calls_context(60);
    let mut a = sealed_login(&ctx, 9996, "alice", "phone").await;
    let mut b = sealed_login(&ctx, 9997, "bob", "phone").await;
    let mut old = Conn::spawn(ctx.clone(), 9998);
    old.register("old").await;
    for c in [&mut a, &mut b, &mut old] {
        c.send("JOIN #room").await;
        c.expect("366").await;
    }
    let one = ciphertext("one");
    // Whatever the client writes next to the ciphertext does not get out.
    a.send(&format!(
        "@+ferrix.chat/e2ee={one};+draft/reply=secretid PRIVMSG #room :the secret text"
    ))
    .await;
    let got = b.expect("PRIVMSG #room").await;
    assert!(got.contains(&format!("+ferrix.chat/e2ee={one}")), "{got}");
    assert!(got.contains(&format!(":{SEALED_TEXT}")), "{got}");
    assert!(!got.contains("secret"), "{got}");
    let got = old.expect("PRIVMSG #room").await;
    assert!(
        got.trim_end().ends_with(&format!(":{SEALED_TEXT}")),
        "{got}"
    );
    assert!(!got.contains("AAEAA") && !got.contains("secret"), "{got}");

    // The history has the ciphertext, and replays it to whoever can use it.
    b.send("CHATHISTORY LATEST #room * 10").await;
    let got = b.expect("BATCH -").await;
    assert!(got.contains(&format!("+ferrix.chat/e2ee={one}")), "{got}");
    assert!(
        got.contains(SEALED_TEXT) && !got.contains("secret"),
        "{got}"
    );

    // A direct message, and what a tag that is no ciphertext does: nothing.
    let two = ciphertext("two");
    a.send(&format!("@+ferrix.chat/e2ee={two} PRIVMSG bob :hidden"))
        .await;
    let got = b.expect("PRIVMSG bob").await;
    assert!(got.contains(&two) && !got.contains("hidden"), "{got}");
    a.send("@+ferrix.chat/e2ee=1:cGxhaW50ZXh0 PRIVMSG bob :shown")
        .await;
    b.expect("PRIVMSG bob :shown").await;

    // A reaction is encrypted too, and kept.
    let three = ciphertext("three");
    a.send(&format!(
        "@+ferrix.chat/e2ee={three};+draft/persist TAGMSG #room"
    ))
    .await;
    b.expect(&three).await;
    b.send("CHATHISTORY LATEST #room * 10").await;
    b.expect("BATCH +").await;
    b.expect(&three).await;
}

/// Text is text, also when it reads like what the history keeps for a
/// ciphertext.
#[tokio::test]
async fn a_text_that_looks_like_a_stored_ciphertext_stays_as_it_is() {
    for enabled in [true, false] {
        let ctx = calls_context(60);
        if !enabled {
            ctx.server
                .keys
                .set_config(ferrixd::config::E2eeConfig::default());
        }
        let mut a = Conn::spawn(ctx.clone(), 9996);
        a.register_caps(
            "alice",
            "message-tags server-time batch draft/chathistory draft/multiline",
        )
        .await;
        a.send("JOIN #room").await;
        a.expect("366").await;
        let one = format!("ferrix-e2ee:{}", ciphertext("one"));
        a.send(&format!("PRIVMSG #room :{one}")).await;
        a.send("BATCH +m draft/multiline #room").await;
        a.send(&format!("@batch=m PRIVMSG #room :{one}")).await;
        a.send("@batch=m PRIVMSG #room :and more").await;
        a.send("BATCH -m").await;
        a.sync().await;
        a.send("CHATHISTORY LATEST #room * 10").await;
        let mut got = a.expect("BATCH +").await;
        got.push_str(&a.sync().await);
        assert!(got.matches(&format!(":{one}")).count() >= 2, "{got}");
        assert!(got.contains(":and more"), "{got}");
        assert!(
            !got.contains(SEALED_TEXT) && !got.contains("+ferrix.chat/e2ee"),
            "{got}"
        );
    }
}

#[tokio::test]
async fn a_channel_that_requires_encryption_refuses_plaintext() {
    let ctx = calls_context(60);
    let mut a = sealed_login(&ctx, 9996, "alice", "phone").await;
    let mut b = sealed_login(&ctx, 9997, "bob", "phone").await;
    a.send("JOIN #room").await;
    a.expect("366").await;
    b.send("JOIN #room").await;
    b.expect("366").await;
    a.send("MODE #room +E").await;
    b.expect("MODE #room +E").await;
    for line in [
        "PRIVMSG #room :plain",
        "@+draft/react=x;+draft/reply=id TAGMSG #room",
        "@+ferrix.chat/e2ee=1:cGxhaW4 PRIVMSG #room :plain",
        "@+draft/persist;+ferrix.chat/e2ee=plain TAGMSG #room",
    ] {
        b.send(line).await;
        b.expect("404 bob #room").await;
    }
    b.send("CAP REQ :draft/multiline").await;
    b.expect("ACK").await;
    b.send("BATCH +1 draft/multiline #room").await;
    b.send("@batch=1 PRIVMSG #room :plain").await;
    b.send("BATCH -1").await;
    b.expect("404 bob #room").await;
    // Bots cannot read or write encrypted messages: what is meant for them,
    // and what they say, is no exception.
    b.send("CAP REQ :batch draft/bot-cmds draft/bot-tools")
        .await;
    b.expect("ACK").await;
    for tag in ["bot-cmd", "bot-cmds", "bot-tools"] {
        b.send(&format!("@+draft/{tag}=cGxhaW4= TAGMSG #room"))
            .await;
        b.expect("404 bob #room").await;
    }
    b.send("BATCH +2 draft/bot-tools-workflow w1").await;
    for _ in 0..2 {
        b.send("@batch=2;+draft/bot-tools=cGxhaW4= TAGMSG #room")
            .await;
    }
    b.send("BATCH -2").await;
    b.expect("404 bob #room").await;
    // That somebody types is no content.
    b.send("@+typing=active TAGMSG #room").await;
    let sealed = ciphertext("room");
    b.send(&format!("@+ferrix.chat/e2ee={sealed} PRIVMSG #room :x"))
        .await;
    let got = a.expect("PRIVMSG #room").await;
    assert!(got.contains(&sealed) && !got.contains("plain"), "{got}");
    assert!(!got.contains("cGxhaW4") && !got.contains("BATCH"), "{got}");
    // What an encrypted reaction belongs to is for its readers only.
    for target in ["#room", "alice"] {
        b.send(&format!(
            "@+draft/persist;+draft/reply=m1;+ferrix.chat/e2ee={sealed} TAGMSG {target}"
        ))
        .await;
        let got = a.expect(&format!("TAGMSG {target}")).await;
        assert!(got.contains(&sealed) && !got.contains("m1"), "{got}");
    }
    a.send("CHATHISTORY LATEST #room * 10").await;
    a.expect(" BATCH +").await;
    let got = a.expect(" BATCH -").await;
    assert_eq!(got.matches("TAGMSG #room").count(), 1, "{got}");
    assert!(got.contains(&sealed) && !got.contains("m1"), "{got}");

    // Encryption required everywhere: private messages too.
    let mut config = ctx.server.keys.config();
    config.policy = ferrixd::config::MessageE2ee::Required;
    ctx.server.keys.set_config(config);
    b.send("PRIVMSG alice :plain").await;
    b.expect("FAIL PRIVMSG ENCRYPTION_REQUIRED alice").await;
    b.send("@+draft/react=x TAGMSG alice").await;
    b.expect("FAIL TAGMSG ENCRYPTION_REQUIRED alice").await;
    a.send("MODE #room -E").await;
    b.expect("MODE #room -E").await;
    b.send("PRIVMSG #room :plain").await;
    b.expect("404 bob #room").await;
    b.send(&format!("@+ferrix.chat/e2ee={sealed} PRIVMSG alice :x"))
        .await;
    let got = a.expect("PRIVMSG alice").await;
    assert!(!got.contains("plain"), "{got}");
    // An encrypted message would name its author in an anonymous channel.
    b.send("JOIN &anon").await;
    b.expect("366").await;
    b.send("MODE &anon +a").await;
    b.expect("MODE &anon +a").await;
    b.send(&format!("@+ferrix.chat/e2ee={sealed} PRIVMSG &anon :x"))
        .await;
    b.expect("404 bob &anon").await;
}

#[tokio::test]
async fn an_encrypted_message_waits_for_an_account_that_is_away() {
    let ctx = calls_context(60);
    let mut a = sealed_login(&ctx, 9996, "alice", "phone").await;
    let mut b = sealed_login(&ctx, 9997, "bob", "phone").await;
    let mut guest = Conn::spawn(ctx.clone(), 9998);
    guest.send("CAP REQ :message-tags").await;
    guest.expect("ACK").await;
    guest.send("CAP END").await;
    guest.register("guest").await;

    ctx.server
        .webpush
        .set_config(ferrixd::config::WebPushConfig {
            enabled: true,
            ..Default::default()
        });
    ctx.server.ensure_vapid();
    b.send("CAP REQ :soju.im/webpush").await;
    b.expect("ACK").await;
    let point = {
        use base64::Engine as _;
        let rng = ring::rand::SystemRandom::new();
        let key = ring::agreement::EphemeralPrivateKey::generate(&ring::agreement::ECDH_P256, &rng)
            .unwrap()
            .compute_public_key()
            .unwrap();
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(key.as_ref())
    };
    b.send(&format!(
        "WEBPUSH REGISTER https://127.0.0.1:9/b p256dh={point};auth=BQUFBQUFBQUFBQUFBQUFBQ"
    ))
    .await;
    b.expect("WEBPUSH REGISTER https://127.0.0.1:9/b").await;

    // Under another nick: still the same account.
    b.send("NICK robert").await;
    b.expect("NICK").await;
    let one = ciphertext("one");
    a.send(&format!("@+ferrix.chat/e2ee={one} PRIVMSG bob :x"))
        .await;
    b.expect(&one).await;
    b.send("QUIT").await;
    b.expect("ERROR").await;
    a.send("PING :gone").await;
    a.expect("PONG").await;
    // (A loopback address is refused, which counts as failed.)
    let pushes = || ctx.server.metrics.labelled.get("webpush_total", "failed");
    wait_for("the push", || pushes() == 1).await;

    // This one is by a bot, which is kept with the message.
    a.send("MODE alice +B").await;
    a.expect("MODE alice").await;
    let two = ciphertext("two");
    a.send(&format!("@+ferrix.chat/e2ee={two} PRIVMSG Bob :x"))
        .await;
    let echo = a.expect(&two).await;
    assert!(!echo.contains(" 401 "), "{echo}");
    wait_for("the push", || pushes() == 2).await;
    a.send("MODE alice -B").await;
    a.expect("MODE alice").await;
    // Only that: no plaintext, nothing from a guest, nothing for a name
    // that is no account.
    a.send("PRIVMSG bob :plain").await;
    a.expect(" 401 ").await;
    let three = ciphertext("three");
    guest
        .send(&format!("@+ferrix.chat/e2ee={three} PRIVMSG bob :x"))
        .await;
    guest.expect(" 401 ").await;
    a.send(&format!("@+ferrix.chat/e2ee={three} PRIVMSG nobody :x"))
        .await;
    a.expect(" 401 ").await;

    let mut b = sealed_login(&ctx, 9997, "bob", "phone").await;
    b.send("CHATHISTORY TARGETS timestamp=2020-01-01T00:00:00.000Z timestamp=2100-01-01T00:00:00.000Z 10")
        .await;
    b.expect("CHATHISTORY TARGETS alice").await;
    b.send("CHATHISTORY LATEST alice * 10").await;
    b.expect("BATCH +").await;
    let got = b.expect("BATCH -").await;
    let by_bot = |mark: &str| {
        let line = got.lines().find(|l| l.contains(mark)).expect(mark);
        let tags = line.trim_start_matches('@').split(' ').next().unwrap();
        tags.split(';').any(|t| t == "bot")
    };
    assert!(!by_bot(&one) && by_bot(&two), "{got}");
    assert!(!got.contains("plain") && !got.contains(&three), "{got}");
}

/// An encrypted message is for an account, whatever nicks its users have, and
/// so is its deletion.
#[tokio::test]
async fn the_deletion_of_an_encrypted_message_reaches_every_user_of_the_account() {
    let ctx = calls_context(60);
    let mut a = sealed_login(&ctx, 9996, "alice", "phone").await;
    a.send("CAP REQ :draft/message-redaction").await;
    a.expect("ACK").await;
    let mut b = sealed_login(&ctx, 9997, "bob", "phone").await;
    b.send("QUIT").await;
    b.expect("ERROR").await;
    let mut users = Vec::new();
    for (port, nick, caps) in [
        (9997, "robert", "message-tags draft/message-redaction"),
        (9998, "rob", "message-tags draft/message-redaction"),
        (9999, "bert", "message-tags"),
    ] {
        let mut c = Conn::spawn(ctx.clone(), port);
        c.send(&format!("CAP REQ :{caps}")).await;
        c.expect("ACK").await;
        sasl_register(&mut c, "bob", pw("pw"), nick).await;
        users.push((nick, c));
    }
    let id_of = |line: &str| {
        let id = line.split("msgid=").last().unwrap();
        id.split([';', ' ']).next().unwrap().to_owned()
    };
    let redacted = async |c: &mut Conn| {
        c.send("PING :there").await;
        let got = c.expect("PONG").await;
        let lines = got.lines().filter(|l| l.contains(" REDACT "));
        lines
            .map(|l| l.split(" REDACT ").nth(1).unwrap().to_owned())
            .collect::<Vec<_>>()
    };
    // Nobody has the nick "bob"; then somebody of the account has it.
    for (mark, present) in [("one", false), ("two", true)] {
        if present {
            users[1].1.send("NICK bob").await;
            users[1].1.expect("NICK").await;
            users[1].0 = "bob";
        }
        let sealed = ciphertext(mark);
        a.send(&format!("@+ferrix.chat/e2ee={sealed} PRIVMSG bob :x"))
            .await;
        let id = id_of(&a.expect(&sealed).await);
        a.send(&format!("REDACT bob {id} :oops")).await;
        a.expect(&format!("REDACT bob {id}")).await;
        for (nick, c) in &mut users {
            let want = match *nick {
                "bert" => Vec::new(),
                nick => vec![format!("{nick} {id} :oops")],
            };
            assert_eq!(redacted(c).await, want, "{mark} {nick}");
        }
    }
    // What is not encrypted went to the nick only.
    a.send("PRIVMSG bob :plain").await;
    let id = id_of(&a.expect("PRIVMSG bob :plain").await);
    a.send(&format!("REDACT bob {id}")).await;
    a.expect(&format!("REDACT bob {id}")).await;
    for (nick, c) in &mut users {
        let want = match *nick {
            "bob" => vec![format!("bob {id}")],
            _ => Vec::new(),
        };
        assert_eq!(redacted(c).await, want, "{nick}");
    }
    // The same for a reaction.
    let sealed = ciphertext("four");
    for (tags, encrypted) in [
        (format!("+ferrix.chat/e2ee={sealed};+draft/persist"), true),
        ("+draft/react=x;+draft/reply=some-message".to_owned(), false),
    ] {
        a.send(&format!("@{tags} TAGMSG bob")).await;
        let id = id_of(&a.expect("TAGMSG bob").await);
        a.send(&format!("REDACT bob {id}")).await;
        a.expect(&format!("REDACT bob {id}")).await;
        for (nick, c) in &mut users {
            let want = match *nick {
                "bert" => Vec::new(),
                nick if encrypted || nick == "bob" => vec![format!("{nick} {id}")],
                _ => Vec::new(),
            };
            assert_eq!(redacted(c).await, want, "{encrypted} {nick}");
        }
    }
}

/// A user's devices are told of a deletion one by one: a device that did not
/// ask for it is not, whichever other device did.
#[tokio::test]
async fn a_deletion_reaches_only_the_devices_that_know_it() {
    let ctx = calls_context(60);
    ctx.server
        .set_multiclient_policy(ferrixd::config::MulticlientConfig {
            enabled: true,
            ..Default::default()
        });
    let mut a = sealed_login(&ctx, 9996, "alice", "phone").await;
    a.send("CAP REQ :draft/message-redaction").await;
    a.expect("ACK").await;
    sealed_login(&ctx, 9997, "bob", "phone").await;
    let mut devices = Vec::new();
    for (port, account, nick, knows) in [
        (9998, "bob", "bob", true),
        (9999, "bob", "bob", false),
        (10000, "bob", "robert", true),
        (10001, "bob", "robert", false),
        // The sender's other ones.
        (10002, "alice", "alice", true),
        (10003, "alice", "alice", false),
    ] {
        let mut c = Conn::spawn(ctx.clone(), port);
        let redaction = if knows { "draft/message-redaction" } else { "" };
        c.send(&format!("CAP REQ :message-tags {redaction}")).await;
        c.expect("ACK").await;
        sasl_register(&mut c, account, pw("pw"), nick).await;
        devices.push((nick, knows, c));
    }
    for from_a_link in [false, true] {
        let sealed = ciphertext("one");
        a.send(&format!("@+ferrix.chat/e2ee={sealed} PRIVMSG bob :x"))
            .await;
        let sent = a.expect(&sealed).await;
        let id = sent.split("msgid=").last().unwrap();
        let id = id.split([';', ' ']).next().unwrap().to_owned();
        if from_a_link {
            ctx.server.remote_redact("alice!a@h", "bob", &id, "", None);
        } else {
            a.send(&format!("REDACT bob {id}")).await;
            a.expect(&format!("REDACT bob {id}")).await;
        }
        for (nick, knows, c) in &mut devices {
            c.send("PING :there").await;
            let got = c.expect("PONG").await;
            assert_eq!(
                got.contains(" REDACT "),
                // (The sender's are told by the server that she is on.)
                *knows && (*nick != "alice" || !from_a_link),
                "{from_a_link} {nick}: {got}"
            );
        }
    }
    // The device that deletes it need not know deletions itself.
    a.send("JOIN #room").await;
    a.expect(" 366 ").await;
    for (_, _, c) in &mut devices {
        c.send("JOIN #room").await;
        c.send("PING :there").await;
        c.expect("PONG").await;
    }
    a.send("CAP REQ :-draft/message-redaction").await;
    a.expect("ACK").await;
    for target in ["bob", "#room"] {
        a.send(&format!("PRIVMSG {target} :plain")).await;
        let sent = a.expect(&format!("PRIVMSG {target} :plain")).await;
        let id = sent.split("msgid=").last().unwrap();
        let id = id.split([';', ' ']).next().unwrap().to_owned();
        a.send(&format!("REDACT {target} {id}")).await;
        a.send("PING :there").await;
        let got = a.expect("PONG").await;
        assert!(!got.contains("REDACT"), "{target}: {got}");
        for (nick, knows, c) in &mut devices {
            c.send("PING :there").await;
            let got = c.expect("PONG").await;
            assert_eq!(
                got.contains(&format!(" REDACT {target} {id}")),
                *knows,
                "{target} {nick}: {got}"
            );
        }
    }
}

/// The deletion of an encrypted message comes from another server when its
/// recipient has another nick already, and somebody else has the old one.
#[tokio::test]
async fn the_deletion_of_an_encrypted_message_does_not_follow_the_nick() {
    let ctx = calls_context(60);
    let accounts = &ctx.server.accounts;
    accounts.set_password("carol", pw("pw")).unwrap();
    let mut a = sealed_login(&ctx, 10010, "alice", "phone").await;
    let mut users = Vec::new();
    for (port, account, nick) in [
        (10011, "bob", "chat"),
        (10012, "bob", "rob"),
        (10013, "carol", "carol"),
        (10014, "carol", "caro"),
    ] {
        let mut c = Conn::spawn(ctx.clone(), port);
        c.send("CAP REQ :message-tags draft/message-redaction")
            .await;
        c.expect("ACK").await;
        sasl_register(&mut c, account, pw("pw"), nick).await;
        users.push((account, nick, c));
    }
    let bob = sealed_login(&ctx, 10015, "bob", "phone").await;
    drop(bob);
    let mut ids = Vec::new();
    for mark in ["one", "two"] {
        let sealed = ciphertext(mark);
        a.send(&format!("@+ferrix.chat/e2ee={sealed} PRIVMSG chat :x"))
            .await;
        let sent = a.expect(&sealed).await;
        let id = sent.split("msgid=").last().unwrap();
        ids.push(id.split([';', ' ']).next().unwrap().to_owned());
    }
    for (at, nick) in [(0, "robert"), (2, "chat")] {
        users[at].2.send(&format!("NICK {nick}")).await;
        users[at].2.expect(" NICK ").await;
        users[at].1 = nick;
    }
    let key = ferrixd::history::pair_key("a:alice", "a:bob");
    for known in [true, false] {
        let id = &ids[0];
        if !known {
            // (As after the first: it is not in the history any more.)
            assert!(ctx.server.history.find(&key, id).is_none());
        }
        ctx.server
            .remote_redact("alice!a@h", "chat", id, "why", Some("Bob"));
        assert!(ctx.server.history.find(&key, id).is_none(), "{known}");
        for (account, nick, c) in &mut users {
            c.send("PING :there").await;
            let got = c.expect("PONG").await;
            assert_eq!(
                got.contains(&format!(" REDACT {nick} {id} :why")),
                *account == "bob",
                "{known} {nick}: {got}"
            );
            assert_eq!(got.contains("REDACT"), *account == "bob", "{nick}: {got}");
        }
    }
    // The other one is still there.
    assert!(ctx.server.history.find(&key, &ids[1]).is_some());
}

/// The value of the `ferrix.chat/data` tags of the `KEYS <verb>` lines in
/// `text`, put together.
fn key_pieces(text: &str, verb: &str) -> String {
    text.lines()
        .filter(|l| l.contains(&format!(" KEYS {verb} ")))
        .filter_map(|l| l.split("ferrix.chat/data=").nth(1))
        .map(|rest| rest.split([' ', ';']).next().unwrap())
        .collect()
}

async fn upload(c: &mut Conn, data: &str) {
    for piece in data.as_bytes().chunks(ferrixd::e2ee::MAX_PIECE) {
        let piece = std::str::from_utf8(piece).unwrap();
        c.send(&format!("@+ferrix.chat/data={piece} KEYS DATA"))
            .await;
    }
}

#[tokio::test]
async fn long_keys_travel_in_pieces_and_device_changes_are_announced() {
    use base64::Engine as _;
    use base64::engine::general_purpose::URL_SAFE_NO_PAD as B64;
    let ctx = calls_context(60);
    let mut a = sealed_login(&ctx, 9996, "alice", "phone").await;
    let mut b = sealed_login(&ctx, 9997, "bob", "phone").await;
    b.send("KEYS DEVICES alice nobody").await;
    let listed = b.expect("KEYS ENDDEVICES nobody").await;
    assert!(listed.contains("KEYS DEVICE alice phone SWQ 0"), "{listed}");

    let (last, once) = ("L".repeat(4000), "O".repeat(4000));
    let json = format!(
        r#"{{"identity_key":"SWQ","signed_prekey":"{last}","signature":"other","prekeys":["{once}"]}}"#
    );
    upload(&mut a, &B64.encode(json)).await;
    a.send("KEYS PUBLISH laptop @").await;
    a.expect("KEYS PUBLISHED laptop 1").await;
    b.expect("KEYS CHANGED alice").await;

    b.send("KEYS FETCH alice laptop").await;
    let got = b.expect("KEYS BUNDLE alice laptop 3/3").await;
    let bundle = String::from_utf8(B64.decode(key_pieces(&got, "BUNDLE")).unwrap()).unwrap();
    assert!(bundle.contains(&last) && bundle.contains(&once), "{bundle}");
    b.send("KEYS FETCH alice laptop").await;
    let got = b.expect("KEYS BUNDLE alice laptop 2/2").await;
    let bundle = String::from_utf8(B64.decode(key_pieces(&got, "BUNDLE")).unwrap()).unwrap();
    assert!(!bundle.contains(&once), "a one-time key twice: {bundle}");

    upload(&mut a, &B64.encode(&once)).await;
    a.send("KEYS PREKEYS laptop @").await;
    a.expect("KEYS PUBLISHED laptop 1").await;
    // New one-time keys are no change of the devices; a removal is one.
    a.send("KEYS REMOVE laptop").await;
    a.expect("KEYS REMOVED laptop").await;
    let got = b.expect("KEYS CHANGED alice").await;
    assert_eq!(got.matches("KEYS CHANGED").count(), 1, "{got}");
    b.send("@+ferrix.chat/data=no*base64 KEYS DATA").await;
    b.expect("FAIL KEYS INVALID_DATA").await;
}

/// A client tells by the label which upload an answer is for: each has
/// exactly one line with it, also where the same login hears of the change.
#[tokio::test]
async fn an_upload_is_answered_under_its_label() {
    use base64::Engine as _;
    use base64::engine::general_purpose::URL_SAFE_NO_PAD as B64;
    let ctx = calls_context(60);
    let mut a = sealed_login(&ctx, 9996, "alice", "phone").await;
    let _b = sealed_login(&ctx, 9997, "bob", "phone").await;
    a.send("CAP REQ :labeled-response").await;
    a.expect("ACK").await;
    a.send("KEYS DEVICES alice").await;
    a.expect("KEYS ENDDEVICES alice").await;

    let json = r#"{"identity_key":"SWQ","signed_prekey":"U1BL","signature":"U2ln"}"#;
    upload(&mut a, &B64.encode(json)).await;
    a.send("@label=p1 KEYS PUBLISH laptop @").await;
    let got = a.sync().await;
    let labelled: Vec<_> = got.lines().filter(|l| l.contains("label=")).collect();
    assert_eq!(labelled.len(), 1, "{got}");
    assert!(
        labelled[0].contains("label=p1") && labelled[0].contains("KEYS PUBLISHED laptop"),
        "{got}"
    );

    upload(&mut a, "V2VsY29tZQ").await;
    a.send("KEYS TO bob/phone").await;
    a.send("@label=s1 KEYS SEND").await;
    a.send("@label=s2 KEYS SEND").await;
    let got = a.sync().await;
    let labelled: Vec<_> = got.lines().filter(|l| l.contains("label=")).collect();
    assert_eq!(labelled.len(), 2, "{got}");
    assert!(
        labelled[0].contains("label=s1") && labelled[0].contains("KEYS SENT"),
        "{got}"
    );
    assert!(
        labelled[1].contains("label=s2") && labelled[1].contains("NOTHING_TO_SEND"),
        "{got}"
    );

    // What is wrong with a piece has no label: it is not the answer.
    a.send("@+ferrix.chat/data=no*base64 KEYS DATA").await;
    a.send("@label=s3 KEYS SEND").await;
    let got = a.sync().await;
    let bad = got.lines().find(|l| l.contains("INVALID_DATA")).unwrap();
    assert!(!bad.contains("label="), "{got}");
    assert_eq!(got.matches("label=s3").count(), 1, "{got}");
}

#[tokio::test]
async fn the_mailbox_keeps_handshakes_for_devices_that_are_away() {
    let ctx = calls_context(60);
    let mut a = sealed_login(&ctx, 9996, "alice", "phone").await;
    let mut b = sealed_login(&ctx, 9997, "bob", "phone").await;
    b.send("KEYS MAIL phone").await;
    b.expect("KEYS ENDMAIL phone . 0").await;

    let welcome = "W".repeat(9000);
    a.send("KEYS TO bob/phone bob/gone").await;
    upload(&mut a, &welcome).await;
    a.send("KEYS SEND").await;
    a.expect("KEYS SENT").await;
    b.expect("KEYS WAITING phone").await;
    b.send("KEYS MAIL phone").await;
    let got = b.expect("KEYS ENDMAIL phone . 0").await;
    assert_eq!(key_pieces(&got, "LETTER"), welcome);
    let letter = got.lines().find(|l| l.contains("KEYS LETTER")).unwrap();
    let fields: Vec<&str> = letter
        .split("KEYS LETTER ")
        .nth(1)
        .unwrap()
        .split(' ')
        .collect();
    assert_eq!((fields[0], fields[2], fields[3]), ("phone", "alice", "1/3"));
    // Kept until it is acknowledged, also over a reconnect.
    b.send("QUIT").await;
    b.expect("ERROR").await;
    let mut b = sealed_login(&ctx, 9997, "bob", "phone").await;
    b.send("KEYS MAIL phone").await;
    b.expect("KEYS LETTER phone").await;
    b.expect("KEYS ENDMAIL phone").await;
    b.send(&format!("KEYS ACK phone {}", fields[1])).await;
    b.send("KEYS MAIL phone").await;
    let got = b.expect("KEYS ENDMAIL phone").await;
    assert!(!got.contains("LETTER"), "{got}");

    // What was uploaded in one login is not sent in the next one's name.
    a.send("KEYS TO bob/phone").await;
    upload(&mut a, &welcome).await;
    let login = |name: &str| {
        base64::engine::general_purpose::STANDARD.encode(format!("\0{name}\0{}", pw("pw")))
    };
    a.send("CAP REQ :sasl").await;
    a.expect("ACK").await;
    a.send("AUTHENTICATE PLAIN").await;
    a.expect("AUTHENTICATE +").await;
    a.send(&format!("AUTHENTICATE {}", login("bob"))).await;
    a.expect(" 903 ").await;
    a.send("KEYS SEND").await;
    a.expect("FAIL KEYS NOTHING_TO_SEND").await;
    a.send("AUTHENTICATE PLAIN").await;
    a.expect("AUTHENTICATE +").await;
    a.send(&format!("AUTHENTICATE {}", login("alice"))).await;
    a.expect(" 903 ").await;

    // Nobody reads the mail of another account's device.
    a.send("KEYS REMOVE phone").await;
    a.expect("KEYS REMOVED phone").await;
    a.send("KEYS MAIL phone").await;
    a.expect("FAIL KEYS NO_SUCH_DEVICE MAIL phone").await;
    a.send("KEYS SEND").await;
    a.expect("FAIL KEYS NOTHING_TO_SEND").await;
}

#[tokio::test]
async fn filehost_uploads_over_http() {
    use base64::Engine as _;
    use ferrixd::netclient::{Limits, request};
    let ctx = test_context_with_account("alice", pw("pw"));
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("uploads");
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let host = ferrixd::filehost::FileHost::open(
        &ferrixd::config::FilehostConfig {
            enabled: true,
            max_bytes: 1024,
            // The plain-upload path (third-party clients).
            encryption: ferrixd::config::UploadEncryption::Optional,
            storage: ferrixd::config::StorageConfig::Local {
                path: dir.display().to_string(),
            },
            ..Default::default()
        },
        &base,
    )
    .unwrap();
    ctx.server.filehost.set(host).unwrap();
    tokio::spawn(ferrixd::httpd::serve(
        listener,
        None,
        ferrixd::web::WebService::new(
            ctx.clone(),
            ferrixd::config::WebConfig {
                bind: "127.0.0.1:0".parse().unwrap(),
                tls: false,
                public_url: None,
                irc: true,
                client: false,
                root: String::new(),
            },
        ),
    ));

    // The upload URL is advertised in ISUPPORT.
    let mut c = Conn::spawn(ctx.clone(), 9998);
    let welcome = c.register("carol").await;
    let isupport = c.expect(" 422 ").await;
    assert!(
        format!("{welcome}{isupport}").contains(&format!("soju.im/FILEHOST={base}/upload")),
        "{isupport}"
    );

    // Obby looks for its own token, and must not find `draft/FILEHOST`:
    // there it would upload without a login.
    let isupport = format!("{welcome}{isupport}");
    assert!(isupport.contains(&format!("obby.world/FILEHOST={base}/upload")));
    assert!(!isupport.contains("draft/FILEHOST"));

    let auth = format!(
        "Basic {}",
        base64::engine::general_purpose::STANDARD.encode(format!("alice:{}", pw("pw")))
    );
    let upload = format!("{base}/upload");
    let no_auth = request(
        "POST",
        &upload,
        &[("Content-Type", "text/plain")],
        Some(b"x"),
        Limits::default(),
    )
    .await
    .unwrap();
    assert_eq!(no_auth.status, 401);
    assert!(no_auth.header("www-authenticate").is_some());

    let bad = format!(
        "Basic {}",
        base64::engine::general_purpose::STANDARD.encode("alice:nope")
    );
    let wrong = request(
        "POST",
        &upload,
        &[("Authorization", &bad), ("Content-Type", "text/plain")],
        Some(b"x"),
        Limits::default(),
    )
    .await
    .unwrap();
    assert_eq!(wrong.status, 401);

    let html = request(
        "POST",
        &upload,
        &[("Authorization", &auth), ("Content-Type", "text/html")],
        Some(b"<script>"),
        Limits::default(),
    )
    .await
    .unwrap();
    assert_eq!(html.status, 415);
    let big = request(
        "POST",
        &upload,
        &[("Authorization", &auth), ("Content-Type", "text/plain")],
        Some(&[b'x'; 2000]),
        Limits::default(),
    )
    .await
    .unwrap();
    assert_eq!(big.status, 413);

    // An account that goes to the central login while the body of an upload
    // arrives: the password it began with no longer counts.
    let accounts = &ctx.server.accounts;
    accounts.register("dora", pw("dora"), None, None).unwrap();
    for (external, status) in [(false, "201"), (true, "401")] {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        let addr = upload
            .trim_start_matches("http://")
            .trim_end_matches("/upload");
        let auth = base64::engine::general_purpose::STANDARD.encode(format!("dora:{}", pw("dora")));
        let mut http = tokio::net::TcpStream::connect(addr).await.unwrap();
        let head = format!(
            "POST /upload HTTP/1.1\r\nHost: x\r\nAuthorization: Basic {auth}\r\n\
             Content-Type: text/plain\r\nContent-Length: 4\r\nConnection: close\r\n\r\nab"
        );
        http.write_all(head.as_bytes()).await.unwrap();
        // (Time to check the password.)
        tokio::time::sleep(Duration::from_millis(1000)).await;
        assert!(accounts.update_managed("dora", |r| r.external = Some(external)));
        http.write_all(b"cd").await.unwrap();
        let mut answer = String::new();
        http.read_to_string(&mut answer).await.unwrap();
        assert!(
            answer.starts_with(&format!("HTTP/1.1 {status}")),
            "{answer}"
        );
    }

    // A bearer token is good only for the account it was issued to: one
    // for a missing account, or for an earlier account of the same name
    // (another key), is refused.
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64;
    for (account, key, status) in [("alice", 0, 201), ("alice", 5, 401), ("ghost", 0, 401)] {
        let (token, _) = ctx
            .server
            .web_tokens
            .issue(account, key.into(), now)
            .unwrap();
        let bearer = format!("Bearer {token}");
        let got = request(
            "POST",
            &upload,
            &[("Authorization", &bearer), ("Content-Type", "text/plain")],
            Some(b"t"),
            Limits::default(),
        )
        .await
        .unwrap();
        assert_eq!(got.status, status);
    }

    let created = request(
        "POST",
        &upload,
        &[
            ("Authorization", &auth),
            ("Content-Type", "image/png"),
            (
                "Content-Disposition",
                "attachment; filename=\"cat pic.png\"",
            ),
        ],
        Some(b"\x89PNG fake"),
        Limits::default(),
    )
    .await
    .unwrap();
    assert_eq!(
        created.status,
        201,
        "{:?}",
        String::from_utf8_lossy(&created.body)
    );
    let location = created.header("location").unwrap().to_owned();
    assert!(
        location.starts_with(&format!("{base}/files/")) && location.ends_with("/cat%20pic.png"),
        "{location}"
    );

    let got = request("GET", &location, &[], None, Limits::default())
        .await
        .unwrap();
    assert_eq!(got.status, 200);
    assert_eq!(got.body, b"\x89PNG fake");
    assert_eq!(got.header("content-type"), Some("image/png"));
    assert_eq!(got.header("x-content-type-options"), Some("nosniff"));
    assert!(
        got.header("content-disposition")
            .unwrap()
            .starts_with("inline")
    );

    // Only a part, and nothing at all if the client has it.
    assert_eq!(got.header("accept-ranges"), Some("bytes"));
    let etag = got.header("etag").unwrap().to_owned();
    let with = async |name: &str, value: &str| {
        request("GET", &location, &[(name, value)], None, Limits::default())
            .await
            .unwrap()
    };
    let part = with("Range", "bytes=1-3").await;
    assert_eq!((part.status, &part.body[..]), (206, &b"PNG"[..]));
    assert_eq!(part.header("content-range"), Some("bytes 1-3/9"));
    assert_eq!(part.header("content-length"), Some("3"));
    let past = with("Range", "bytes=9-").await;
    assert_eq!(past.status, 416);
    assert_eq!(past.header("content-range"), Some("bytes */9"));
    let known = with("If-None-Match", &etag).await;
    assert_eq!((known.status, known.body.len()), (304, 0));

    let options = request("OPTIONS", &upload, &[], None, Limits::default())
        .await
        .unwrap();
    assert!(options.header("accept-post").unwrap().contains("image/png"));

    let id = location.split('/').nth(4).unwrap().to_owned();
    let deleted = request(
        "DELETE",
        &format!("{base}/files/{id}"),
        &[("Authorization", &auth)],
        None,
        Limits::default(),
    )
    .await
    .unwrap();
    assert_eq!(deleted.status, 204);
    let gone = request("GET", &location, &[], None, Limits::default())
        .await
        .unwrap();
    assert_eq!(gone.status, 404);
}

/// A server with uploads over plain HTTP, and its base address.
async fn upload_server(
    ctx: &ConnContext,
    dir: &std::path::Path,
    encryption: ferrixd::config::UploadEncryption,
) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let host = ferrixd::filehost::FileHost::open(
        &ferrixd::config::FilehostConfig {
            enabled: true,
            max_bytes: 1024,
            encryption,
            storage: ferrixd::config::StorageConfig::Local {
                path: dir.display().to_string(),
            },
            ..Default::default()
        },
        &base,
    )
    .unwrap();
    ctx.server.filehost.set(host).unwrap();
    tokio::spawn(ferrixd::httpd::serve(
        listener,
        None,
        ferrixd::web::WebService::new(
            ctx.clone(),
            ferrixd::config::WebConfig {
                bind: "127.0.0.1:0".parse().unwrap(),
                tls: false,
                public_url: None,
                irc: false,
                client: false,
                root: String::new(),
            },
        ),
    ));
    base
}

#[tokio::test]
async fn obby_uploads_with_a_token_for_uploads_only() {
    use ferrixd::netclient::{Limits, request};
    let ctx = test_context_with_account("alice", pw("pw"));
    let mut guest = Conn::spawn(ctx.clone(), 9990);
    guest.register("guest").await;
    guest.expect(" 422 ").await;
    guest.send("TOKEN GENERATE FILEHOST").await;
    guest.expect("FAIL TOKEN UNKNOWN_SERVICE FILEHOST :").await;

    let tmp = tempfile::tempdir().unwrap();
    let optional = ferrixd::config::UploadEncryption::Optional;
    let base = upload_server(&ctx, tmp.path(), optional).await;

    // Now clients are told of the command.
    guest
        .send("CAP REQ :batch message-tags obsidianirc/cmdslist")
        .await;
    guest.expect(" ACK ").await;
    let all = command_changes(&mut guest).await;
    assert!(all.iter().any(|c| c == "+token"), "{all:?}");

    // Only for those with a login, and only this one service.
    guest.send("TOKEN GENERATE FILEHOST").await;
    guest.expect("FAIL TOKEN ACCOUNT_REQUIRED :").await;
    guest.send("TOKEN VALIDATE FILEHOST x").await;
    guest.expect("FAIL TOKEN UNKNOWN_COMMAND VALIDATE :").await;
    guest.send("TOKEN GENERATE").await;
    guest.expect(" 461 guest TOKEN ").await;

    let mut alice = Conn::spawn(ctx.clone(), 9991);
    alice.send("CAP REQ :sasl").await;
    alice.expect("ACK").await;
    alice.send("AUTHENTICATE PLAIN").await;
    alice.expect("AUTHENTICATE +").await;
    alice
        .send(&format!(
            "AUTHENTICATE {}",
            plain_payload("alice", pw("pw"))
        ))
        .await;
    alice.expect("903").await;
    alice.send("CAP END").await;
    alice.register("alice").await;
    alice.expect(" 422 ").await;
    alice.send("TOKEN GENERATE nothing").await;
    alice.expect("FAIL TOKEN UNKNOWN_SERVICE nothing :").await;
    // As Obby asks: in lower case, with the channel the file is for.
    alice.send("TOKEN GENERATE filehost channel:#c").await;
    let line = alice.expect("TOKEN GENERATE").await;
    let (_, token) = line
        .trim_end()
        .split_once(&format!("TOKEN GENERATE filehost {base}/upload :"))
        .unwrap_or_else(|| panic!("{line}"));
    let bearer = format!("Bearer {token}");

    // The example of the document.
    let upload = format!("{base}/upload");
    let sent = request(
        "POST",
        &upload,
        &[
            ("Authorization", &bearer),
            ("Content-Type", "image/jpeg"),
            (
                "Content-Disposition",
                "attachment; filename=\"picture.jpeg\"",
            ),
        ],
        Some(b"jpeg"),
        Limits::default(),
    )
    .await
    .unwrap();
    assert_eq!(sent.status, 201);
    let location = sent.header("location").unwrap().to_owned();
    assert!(location.ends_with("/picture.jpeg"), "{location}");

    // The token opens nothing else.
    let id = location.split('/').nth(4).unwrap();
    let file = format!("{base}/files/{id}");
    let refused = request(
        "DELETE",
        &file,
        &[("Authorization", &bearer)],
        None,
        Limits::default(),
    )
    .await
    .unwrap();
    assert_eq!(refused.status, 401);

    // What Obby 0.4.3 really does: it adds its own paths to the address,
    // sends a form with the file in it twice, and reads the answer as JSON.
    let info = request(
        "GET",
        &format!("{upload}/upload/info"),
        &[],
        None,
        Limits::default(),
    )
    .await
    .unwrap();
    let info: serde_json::Value = serde_json::from_slice(&info.body).unwrap();
    assert_eq!(info["max_size"], 1024);
    assert_eq!(info["allowed_extensions"], serde_json::json!([]));
    let content = "x".repeat(1000);
    let part = |field: &str| {
        format!(
            "--b\r\nContent-Disposition: form-data; name=\"{field}\"; filename=\"cat.png\"\r\n\
             Content-Type: image/png\r\n\r\n{content}\r\n"
        )
    };
    let form = format!("{}{}--b--\r\n", part("file"), part("image"));
    let form_type = ("Content-Type", "multipart/form-data; boundary=b");
    let post = async |auth: &str, body: &str| {
        request(
            "POST",
            &format!("{upload}/upload"),
            &[("Authorization", auth), form_type],
            Some(body.as_bytes()),
            Limits::default(),
        )
        .await
        .unwrap()
    };
    let sent = post(&bearer, &form).await;
    assert_eq!(sent.status, 201);
    let answer: serde_json::Value = serde_json::from_slice(&sent.body).unwrap();
    let link = format!("{upload}{}", answer["saved_url"].as_str().unwrap());
    let got = request("GET", &link, &[], None, Limits::default())
        .await
        .unwrap();
    assert_eq!((got.status, &got.body[..]), (200, content.as_bytes()));
    assert_eq!(got.header("content-type"), Some("image/png"));
    assert_eq!(post("Bearer nonsense", &form).await.status, 401);
    assert_eq!(post(&bearer, "--b--").await.status, 400);
    // The limit is for the file, not for the form around it.
    let big = form.replace(&content, &"x".repeat(1025));
    assert_eq!(post(&bearer, &big).await.status, 413);

    // Revoked with the other tokens.
    alice.send("ACCOUNT TOKEN REVOKE").await;
    alice.expect("TOKEN_REVOKED").await;
    assert_eq!(post(&bearer, &form).await.status, 401);
}

/// A token is for the account that asked for it, not for another one of the
/// name, even if both were registered at the same time.
#[tokio::test]
async fn a_web_token_does_not_pass_to_the_next_account_of_the_name() {
    use ferrixd::netclient::{Limits, request};
    let ctx = test_context();
    let tmp = tempfile::tempdir().unwrap();
    let optional = ferrixd::config::UploadEncryption::Optional;
    let base = upload_server(&ctx, tmp.path(), optional).await;
    let mut zoe = Conn::spawn(ctx.clone(), 9992);
    zoe.register_caps("zoe", "standard-replies").await;
    zoe.send(&format!("REGISTER * * {}", pw("s3cret"))).await;
    zoe.expect("REGISTER").await;
    zoe.send("TOKEN GENERATE FILEHOST").await;
    let line = zoe.expect("TOKEN GENERATE FILEHOST").await;
    let bearer = format!("Bearer {}", line.trim_end().rsplit_once(':').unwrap().1);
    zoe.send("ACCOUNT TOKEN").await;
    let line = zoe.expect(" TOKEN ").await;
    let (_, rest) = line.split_once(" TOKEN ").unwrap();
    let whole = format!("Bearer {}", rest.split(' ').nth(1).unwrap());
    let ask = async |method: &str, url: &str, auth: &str| {
        let headers = [("Authorization", auth), ("Content-Type", "image/png")];
        let body = (method == "POST").then_some(&b"png"[..]);
        request(method, url, &headers, body, Limits::default())
            .await
            .unwrap()
    };
    let upload = format!("{base}/upload");
    let mut files = Vec::new();
    for _ in 0..2 {
        let sent = ask("POST", &upload, &bearer).await;
        assert_eq!(sent.status, 201);
        let location = sent.header("location").unwrap();
        let id = location.split('/').nth(4).unwrap();
        files.push(format!("{base}/files/{id}"));
    }
    assert_eq!(ask("DELETE", &files[0], &whole).await.status, 204);

    // Only the record: her logout is still on its way to the connection.
    let mut other = ctx.server.accounts.record("zoe").unwrap();
    other.id = other.id.map(|id| id ^ 1);
    other.updated_ms += 1;
    assert!(ctx.server.accounts.apply_record(other, true));
    assert_eq!(ask("POST", &upload, &bearer).await.status, 401);
    assert_eq!(ask("POST", &upload, &whole).await.status, 401);
    assert_eq!(ask("DELETE", &files[1], &whole).await.status, 401);
    zoe.send("TOKEN GENERATE FILEHOST").await;
    zoe.expect("FAIL TOKEN ACCOUNT_REQUIRED :").await;
}

#[tokio::test]
async fn obby_is_told_that_only_encrypted_uploads_are_taken() {
    use ferrixd::netclient::{Limits, request};
    let ctx = test_context_with_account("alice", pw("pw"));
    let tmp = tempfile::tempdir().unwrap();
    let required = ferrixd::config::UploadEncryption::Required;
    let base = upload_server(&ctx, tmp.path(), required).await;
    let info = request(
        "GET",
        &format!("{base}/upload/upload/info"),
        &[],
        None,
        Limits::default(),
    )
    .await
    .unwrap();
    let info: serde_json::Value = serde_json::from_slice(&info.body).unwrap();
    assert_eq!(info["allowed_extensions"], serde_json::json!([".fxe"]));
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64;
    let key = ctx.server.accounts.info("alice").unwrap().key;
    let (token, _) = ctx.server.web_tokens.issue("alice", key, now).unwrap();
    let refused = request(
        "POST",
        &format!("{base}/upload"),
        &[
            ("Authorization", &format!("Bearer {token}")),
            ("Content-Type", "image/jpeg"),
        ],
        Some(b"jpeg"),
        Limits::default(),
    )
    .await
    .unwrap();
    assert_eq!(refused.status, 415);
    let text = String::from_utf8(refused.body).unwrap();
    assert!(text.contains("encrypted"), "{text}");
}

#[tokio::test]
async fn filehost_is_zero_knowledge_by_default() {
    use base64::Engine as _;
    use ferrixd::netclient::{Limits, request};
    let ctx = test_context_with_account("alice", pw("pw"));
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("uploads");
    let root = tmp.path().join("root");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(root.join("index.html"), "<!doctype html><title>app</title>").unwrap();
    std::fs::write(
        root.join("view.html"),
        "<!doctype html><title>viewer</title>",
    )
    .unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let host = ferrixd::filehost::FileHost::open(
        &ferrixd::config::FilehostConfig {
            enabled: true,
            max_bytes: 4096,
            storage: ferrixd::config::StorageConfig::Local {
                path: dir.display().to_string(),
            },
            ..Default::default()
        },
        &base,
    )
    .unwrap();
    ctx.server.filehost.set(host).unwrap();
    tokio::spawn(ferrixd::httpd::serve(
        listener,
        None,
        ferrixd::web::WebService::new(
            ctx.clone(),
            ferrixd::config::WebConfig {
                bind: "127.0.0.1:0".parse().unwrap(),
                tls: false,
                public_url: None,
                irc: false,
                client: true,
                root: root.display().to_string(),
            },
        ),
    ));

    let mut c = Conn::spawn(ctx.clone(), 9997);
    let welcome = c.register("carol").await;
    let isupport = c.expect(" 422 ").await;
    assert!(
        format!("{welcome}{isupport}").contains("ferrix.chat/FILEHOST-E2EE=required"),
        "{isupport}"
    );

    let auth = format!(
        "Basic {}",
        base64::engine::general_purpose::STANDARD.encode(format!("alice:{}", pw("pw")))
    );
    let upload = format!("{base}/upload");
    let options = request("OPTIONS", &upload, &[], None, Limits::default())
        .await
        .unwrap();
    assert_eq!(
        options.header("accept-post"),
        Some(ferrixd::filehost::ENCRYPTED_MIME)
    );

    // A plain file is refused.
    let plain = request(
        "POST",
        &upload,
        &[("Authorization", &auth), ("Content-Type", "image/png")],
        Some(b"\x89PNG fake"),
        Limits::default(),
    )
    .await
    .unwrap();
    assert_eq!(plain.status, 415);

    // Ciphertext is accepted; the client's name never reaches the URL.
    let mut sealed = ferrixd::filehost::ENCRYPTED_MAGIC.to_vec();
    sealed.extend_from_slice(&[0x42; 300]);
    let created = request(
        "POST",
        &upload,
        &[
            ("Authorization", &auth),
            ("Content-Type", ferrixd::filehost::ENCRYPTED_MIME),
            (
                "Content-Disposition",
                "attachment; filename=\"holiday.jpg\"",
            ),
        ],
        Some(&sealed),
        Limits::default(),
    )
    .await
    .unwrap();
    assert_eq!(
        created.status,
        201,
        "{}",
        String::from_utf8_lossy(&created.body)
    );
    let location = created.header("location").unwrap().to_owned();
    assert!(location.ends_with("/encrypted"), "{location}");
    assert!(!location.contains("holiday"), "{location}");

    // fetch() gets the opaque bytes, never inline.
    let got = request(
        "GET",
        &location,
        &[("Sec-Fetch-Dest", "empty")],
        None,
        Limits::default(),
    )
    .await
    .unwrap();
    assert_eq!(got.status, 200);
    assert_eq!(got.body, sealed);
    assert_eq!(
        got.header("content-type"),
        Some(ferrixd::filehost::ENCRYPTED_MIME)
    );
    assert!(
        got.header("content-disposition")
            .unwrap()
            .starts_with("attachment")
    );
    assert_eq!(got.header("x-content-type-options"), Some("nosniff"));

    // A browser tab opening the link gets the decrypting viewer.
    let page = request(
        "GET",
        &location,
        &[("Sec-Fetch-Dest", "document")],
        None,
        Limits::default(),
    )
    .await
    .unwrap();
    assert_eq!(page.status, 200);
    assert!(String::from_utf8_lossy(&page.body).contains("viewer"));
    assert!(
        page.header("content-security-policy")
            .unwrap()
            .contains("default-src 'self'")
    );
    assert_eq!(page.header("vary"), Some("Accept-Encoding, Sec-Fetch-Dest"));
}

#[tokio::test]
async fn web_port_serves_irc_over_websocket_and_the_client() {
    use ferrixd::netclient::{Limits, request};
    let ctx = test_context();
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().to_path_buf();
    std::fs::write(
        root.join("index.html"),
        "<!doctype html><title>ferrix</title>",
    )
    .unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(ferrixd::httpd::serve(
        listener,
        None,
        ferrixd::web::WebService::new(
            ctx.clone(),
            ferrixd::config::WebConfig {
                bind: addr,
                tls: false,
                public_url: None,
                irc: true,
                client: true,
                root: root.display().to_string(),
            },
        ),
    ));
    let base = format!("http://{addr}");

    let page = request(
        "GET",
        &format!("{base}/channels/rust"),
        &[],
        None,
        Limits::default(),
    )
    .await
    .unwrap();
    assert_eq!(page.status, 200);
    assert!(String::from_utf8_lossy(&page.body).contains("<title>ferrix"));
    assert!(
        page.header("content-security-policy")
            .unwrap()
            .contains("frame-ancestors 'none'")
    );
    let config = request(
        "GET",
        &format!("{base}/config.json"),
        &[],
        None,
        Limits::default(),
    )
    .await
    .unwrap();
    let config: serde_json::Value = serde_json::from_slice(&config.body).unwrap();
    assert_eq!(config["network"], "TestNet");
    assert_eq!(config["websocket_path"], "/irc");

    let tcp = tokio::net::TcpStream::connect(addr).await.unwrap();
    let mut ws = WsTestClient::connect_path(tcp, "/irc", "text.ircv3.net").await;
    ws.send_line("NICK webby").await;
    ws.send_line("USER webby 0 * :Web").await;
    let mut welcomed = false;
    for _ in 0..50 {
        let (_, payload) = tokio::time::timeout(Duration::from_secs(3), ws.recv_frame())
            .await
            .unwrap();
        if String::from_utf8_lossy(&payload).contains(" 001 webby ") {
            welcomed = true;
            break;
        }
    }
    assert!(welcomed, "IRC over the web port");
}

#[tokio::test]
async fn admin_api_requires_an_operator_session() {
    use ferrixd::netclient::{Limits, request};
    let ctx = test_context_with_oper("root", pw("s3cret"));
    let dir = tempfile::tempdir().unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(ferrixd::httpd::serve(
        listener,
        None,
        ferrixd::admin::AdminService::new(
            ctx.server.clone(),
            dir.path().to_path_buf(),
            false,
            3600,
            None,
        ),
    ));
    let csrf = ("X-Ferrixd-Admin", "1");
    let json = ("Content-Type", "application/json");

    let anon = request(
        "GET",
        &format!("{base}/api/overview"),
        &[],
        None,
        Limits::default(),
    )
    .await
    .unwrap();
    assert_eq!(anon.status, 401);
    let no_header = request(
        "POST",
        &format!("{base}/api/login"),
        &[json],
        Some(format!(r#"{{"name":"root","password":"{}"}}"#, pw("s3cret")).as_bytes()),
        Limits::default(),
    )
    .await
    .unwrap();
    assert_eq!(no_header.status, 403, "CSRF header required");
    let wrong = request(
        "POST",
        &format!("{base}/api/login"),
        &[json, csrf],
        Some(br#"{"name":"root","password":"nope"}"#),
        Limits::default(),
    )
    .await
    .unwrap();
    assert_eq!(wrong.status, 401);

    let ok = request(
        "POST",
        &format!("{base}/api/login"),
        &[json, csrf],
        Some(format!(r#"{{"name":"root","password":"{}"}}"#, pw("s3cret")).as_bytes()),
        Limits::default(),
    )
    .await
    .unwrap();
    assert_eq!(ok.status, 200);
    let set_cookie = ok.header("set-cookie").unwrap().to_owned();
    assert!(
        set_cookie.contains("HttpOnly") && set_cookie.contains("SameSite=Strict"),
        "{set_cookie}"
    );
    let cookie = set_cookie.split(';').next().unwrap().to_owned();
    let cookie = ("Cookie", cookie.as_str());

    let overview = request(
        "GET",
        &format!("{base}/api/overview"),
        &[cookie],
        None,
        Limits::default(),
    )
    .await
    .unwrap();
    assert_eq!(overview.status, 200);
    let overview: serde_json::Value = serde_json::from_slice(&overview.body).unwrap();
    assert_eq!(overview["status"]["network"], "TestNet");
    assert!(
        overview["settings"]
            .as_array()
            .unwrap()
            .iter()
            .any(|s| s["key"] == "registration")
    );

    // Close registration through the control API; REGISTER is refused.
    let set = request(
        "POST",
        &format!("{base}/api/control"),
        &[cookie, csrf, json],
        Some(br#"{"cmd":"set","args":["registration","off"]}"#),
        Limits::default(),
    )
    .await
    .unwrap();
    let set: serde_json::Value = serde_json::from_slice(&set.body).unwrap();
    assert_eq!(set["ok"], true, "{set}");
    assert!(!ctx.server.registration_open());
    let mut c = Conn::spawn(ctx.clone(), 9999);
    c.register_caps("newbie", "standard-replies").await;
    c.send("REGISTER newbie * hunter2hunter2").await;
    c.expect("FAIL REGISTER TEMPORARILY_UNAVAILABLE").await;

    // A change that names another session than the cookie's is refused
    // (another tab logged in meanwhile); naming this one is fine.
    let body: serde_json::Value = serde_json::from_slice(&ok.body).unwrap();
    let mine = body["session"].as_str().unwrap().to_owned();
    let stale = request(
        "POST",
        &format!("{base}/api/control"),
        &[
            cookie,
            csrf,
            json,
            ("X-Ferrixd-Session", "0000000000000000"),
        ],
        Some(br#"{"cmd":"set","args":["registration","on"]}"#),
        Limits::default(),
    )
    .await
    .unwrap();
    assert_eq!(stale.status, 409);
    assert!(!ctx.server.registration_open());
    let named = request(
        "POST",
        &format!("{base}/api/control"),
        &[cookie, csrf, json, ("X-Ferrixd-Session", mine.as_str())],
        Some(br#"{"cmd":"set","args":["registration","on"]}"#),
        Limits::default(),
    )
    .await
    .unwrap();
    assert_eq!(named.status, 200);
    let named: serde_json::Value = serde_json::from_slice(&named.body).unwrap();
    assert_eq!(named["ok"], true, "{named}");
    assert!(ctx.server.registration_open());

    let drain = request(
        "POST",
        &format!("{base}/api/control"),
        &[cookie, csrf, json],
        Some(br#"{"cmd":"drain"}"#),
        Limits::default(),
    )
    .await
    .unwrap();
    assert_eq!(drain.status, 403, "process-level ops stay on the socket");

    let out = request(
        "POST",
        &format!("{base}/api/logout"),
        &[cookie, csrf],
        None,
        Limits::default(),
    )
    .await
    .unwrap();
    assert_eq!(out.status, 200);
    let after = request(
        "GET",
        &format!("{base}/api/session"),
        &[cookie],
        None,
        Limits::default(),
    )
    .await
    .unwrap();
    assert_eq!(after.status, 401);
}

#[tokio::test]
async fn runtime_switches_announce_cap_new_and_del() {
    let ctx = test_context();
    let mut c = Conn::spawn(ctx.clone(), 10_001);
    c.send("CAP LS 302").await;
    c.expect(" LS :").await;
    c.send("NICK notified").await;
    c.send("USER n 0 * :n").await;
    c.send("CAP END").await;
    c.expect(" 001 ").await;

    ctx.server.set_setting("calls", "on").unwrap();
    c.expect("CAP notified NEW :ferrix.chat/calls").await;
    c.send("CAP REQ :ferrix.chat/calls").await;
    c.expect("ACK :ferrix.chat/calls").await;
    ctx.server.set_setting("calls", "default").unwrap();
    c.expect("CAP notified DEL :ferrix.chat/calls").await;
    c.send("CAP LIST").await;
    let list = c.expect("LIST").await;
    assert!(
        !list.contains("ferrix.chat/calls"),
        "removed with DEL: {list}"
    );
}

#[tokio::test]
async fn register_outcomes_are_standard_replies() {
    // REGISTER exists only in draft/account-registration, which defines its
    // outcomes as FAIL replies: they are FAIL even without standard-replies.
    let ctx = test_context();
    let mut a = Conn::spawn(ctx.clone(), 9990);
    a.register_caps("alice", "draft/account-registration").await;
    a.send("REGISTER b@d * pw").await;
    a.expect("FAIL REGISTER BAD_ACCOUNT_NAME").await;
    let mut b = Conn::spawn(ctx.clone(), 9991);
    b.register("bob").await;
    b.send("REGISTER b@d * pw").await;
    b.expect("FAIL REGISTER BAD_ACCOUNT_NAME").await;
    // Other commands keep the NOTICE fallback without standard-replies.
    b.send("ACCOUNT").await;
    b.expect("NOTICE bob :ACCOUNT NEED_MORE_PARAMS").await;
}

/// A server identity for S2S link tests: a [`Server`] plus a self-signed
/// certificate written to disk (so a config file can point at it and its
/// fingerprint can be pinned by the peer).
struct LinkNode {
    server: Arc<Server>,
    /// Removed with the node.
    dir: tempfile::TempDir,
    cert: std::path::PathBuf,
    key: std::path::PathBuf,
    fingerprint: String,
}

impl LinkNode {
    fn new(name: &str, sid: &str, tag: &str) -> Self {
        let dir = tempfile::Builder::new()
            .prefix(&format!("ferrixd-link-{tag}-{name}-"))
            .tempdir()
            .unwrap();
        let generated = ferrixd::tls::generate_self_signed_pem(&["localhost".to_owned()]).unwrap();
        let cert = dir.path().join("cert.pem");
        let key = dir.path().join("key.pem");
        std::fs::write(&cert, &generated.cert_pem).unwrap();
        std::fs::write(&key, &generated.key_pem).unwrap();
        let server = Server::new(ServerInfo {
            name: name.to_owned(),
            sid: sid.to_owned(),
            network: "TestNet".to_owned(),
            description: "link test server".into(),
            icon: None,
            version: "ferrixd-test".to_owned(),
            created: "2026-07-08 00:00:00 UTC".to_owned(),
            casemapping: CaseMapping::Ascii,
            chantypes: "#&+".to_owned(),
            motd: Vec::new(),
            history_len: 50,
            history_max_targets: 1000,
            max_channels: 50,
            cloak_key: None,
            sts: None,
        });
        Self {
            server,
            dir,
            cert,
            key,
            fingerprint: generated.fingerprint,
        }
    }

    fn tls_config(&self) -> ferrixd::config::TlsConfig {
        ferrixd::config::TlsConfig {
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

    /// Write this node's config file with `links_toml` appended and `REHASH`.
    fn write_config_and_rehash(&self, links_toml: &str) {
        let path = self.dir.path().join("ferrixd.toml");
        let text = format!(
            "[server]\nname = \"{name}\"\nnetwork = \"TestNet\"\ntls_bind = \"127.0.0.1:0\"\n\
             [tls]\ncert = {cert:?}\nkey = {key:?}\n{links_toml}",
            name = self.server.info.name,
            cert = self.cert.display().to_string(),
            key = self.key.display().to_string(),
        );
        std::fs::write(&path, text).unwrap();
        self.server.set_config_path(path);
        self.server.rehash().expect("REHASH");
    }
}

/// Poll `cond` until it holds (or fail after a few seconds).
async fn wait_for(what: &str, mut cond: impl FnMut() -> bool) {
    for _ in 0..300 {
        if cond() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("timed out waiting for {what}");
}

#[tokio::test]
async fn inbound_links_follow_rehashed_link_config() {
    use tokio::net::TcpListener;

    // `hub` accepts inbound links; `leaf` dials it.
    let hub = LinkNode::new("hub.test", "1HB", "rehash");
    let leaf = LinkNode::new("leaf.test", "2LF", "rehash");
    hub.write_config_and_rehash("");

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let hub_addr = listener.local_addr().unwrap();
    let hub_tls = ferrixd::tls::SharedServerTls::new(
        ferrixd::tls::build_server_config(&hub.tls_config()).unwrap(),
    );
    tokio::spawn(ferrixd::link::run_link_listener(
        listener,
        hub_tls,
        hub.server.clone(),
    ));

    let leaf_client = ferrixd::tls::build_link_client_config(&leaf.tls_config()).unwrap();
    let to_hub = ferrixd::config::LinkConfig {
        name: "hub.test".to_owned(),
        connect: Some((hub_addr).into()),
        fingerprint: hub.fingerprint.clone(),
        password: "s3cret".to_owned(),
        protocol: ferrixd::config::LinkProtocol::Ferrix,
        ..Default::default()
    };
    let dial =
        || ferrixd::link::connect_now(to_hub.clone(), leaf.server.clone(), leaf_client.clone());
    let leaf_block = format!(
        "[[links]]\nname = \"leaf.test\"\nfingerprint = \"{}\"\npassword = \"s3cret\"\n",
        leaf.fingerprint
    );

    // Not configured on the hub yet: refused.
    let refused = tokio::time::timeout(Duration::from_secs(5), dial())
        .await
        .expect("refused dial should end promptly");
    assert!(refused.is_err(), "an unconfigured peer must be refused");
    assert!(hub.server.direct_link("leaf.test").is_none());

    // Add the peer and REHASH: the running listener now accepts it.
    hub.write_config_and_rehash(&leaf_block);
    let link = tokio::spawn(dial());
    wait_for("both sides to register the link after REHASH", || {
        hub.server.direct_link("leaf.test").is_some()
            && leaf.server.direct_link("hub.test").is_some()
    })
    .await;

    // Take the link down the way an operator `SQUIT` does, so both sides run
    // their normal netsplit cleanup, then remove the peer and REHASH: the next
    // attempt is refused.
    assert!(leaf.server.squit_link("hub.test", "test").is_some());
    tokio::time::timeout(Duration::from_secs(5), link)
        .await
        .expect("SQUIT should end the leaf's link")
        .unwrap()
        .expect("a SQUIT is a clean link close");
    wait_for("hub to drop the SQUIT link", || {
        hub.server.direct_link("leaf.test").is_none()
    })
    .await;
    hub.write_config_and_rehash("");
    let refused = tokio::time::timeout(Duration::from_secs(5), dial())
        .await
        .expect("refused dial should end promptly");
    assert!(refused.is_err(), "a peer removed by REHASH must be refused");
    assert!(hub.server.direct_link("leaf.test").is_none());
}

#[tokio::test]
async fn silent_connections_cannot_pile_up_on_the_link_port() {
    use tokio::io::AsyncReadExt;
    use tokio::net::{TcpListener, TcpStream};

    let hub = LinkNode::new("hub.test", "1HB", "pending");
    hub.write_config_and_rehash("");
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let hub_tls = ferrixd::tls::SharedServerTls::new(
        ferrixd::tls::build_server_config(&hub.tls_config()).unwrap(),
    );
    tokio::spawn(ferrixd::link::run_link_listener(
        listener,
        hub_tls,
        hub.server.clone(),
    ));

    // Connections that never speak TLS hold every pending slot…
    let mut silent = Vec::new();
    for _ in 0..ferrixd::link::MAX_PENDING_LINK_HANDSHAKES {
        silent.push(TcpStream::connect(addr).await.unwrap());
    }
    tokio::time::sleep(Duration::from_millis(100)).await;
    // …so the next one is closed at once instead of waiting forever.
    let mut extra = TcpStream::connect(addr).await.unwrap();
    let mut buf = [0u8; 1];
    let read = tokio::time::timeout(Duration::from_secs(2), extra.read(&mut buf))
        .await
        .expect("an excess link connection must be closed promptly");
    assert!(matches!(read, Ok(0) | Err(_)), "{read:?}");
    drop(silent);
}

/// Two linked servers with calls on: `hub` (1HB, accepting) and `leaf`
/// (2LF, dialling), plus a client context for each.
async fn linked_call_servers(tag: &str) -> (LinkNode, LinkNode, ConnContext, ConnContext) {
    use tokio::net::TcpListener;
    let hub = LinkNode::new("hub.test", "1HB", tag);
    let leaf = LinkNode::new("leaf.test", "2LF", tag);
    hub.write_config_and_rehash(&format!(
        "[[links]]\nname = \"leaf.test\"\nfingerprint = \"{}\"\npassword = \"s3cret\"\n",
        leaf.fingerprint
    ));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let hub_addr = listener.local_addr().unwrap();
    let hub_tls = ferrixd::tls::SharedServerTls::new(
        ferrixd::tls::build_server_config(&hub.tls_config()).unwrap(),
    );
    tokio::spawn(ferrixd::link::run_link_listener(
        listener,
        hub_tls,
        hub.server.clone(),
    ));
    let leaf_client = ferrixd::tls::build_link_client_config(&leaf.tls_config()).unwrap();
    let to_hub = ferrixd::config::LinkConfig {
        name: "hub.test".to_owned(),
        connect: Some((hub_addr).into()),
        fingerprint: hub.fingerprint.clone(),
        password: "s3cret".to_owned(),
        protocol: ferrixd::config::LinkProtocol::Ferrix,
        ..Default::default()
    };
    tokio::spawn(ferrixd::link::connect_now(
        to_hub,
        leaf.server.clone(),
        leaf_client,
    ));
    wait_for("the servers to link", || {
        hub.server.direct_link("leaf.test").is_some()
            && leaf.server.direct_link("hub.test").is_some()
    })
    .await;
    let mut ctxs = Vec::new();
    for node in [&hub, &leaf] {
        node.server.calls.set_config(ferrixd::config::CallsConfig {
            enabled: true,
            group_calls: true,
            group_media: ferrixd::config::GroupMedia::Mesh,
            offers_per_minute: 50,
            ..Default::default()
        });
        for account in ["alice", "bob", "carol"] {
            node.server
                .accounts
                .set_password(account, pw("pw"))
                .unwrap();
        }
        ctxs.push(ConnContext {
            server: node.server.clone(),
            ..test_context()
        });
    }
    let leaf_ctx = ctxs.pop().unwrap();
    let hub_ctx = ctxs.pop().unwrap();
    (hub, leaf, hub_ctx, leaf_ctx)
}

#[tokio::test]
async fn channel_calls_span_linked_servers() {
    let (hub, leaf, hub_ctx, leaf_ctx) = linked_call_servers("calls").await;
    let mut alice = Conn::spawn(hub_ctx.clone(), 9950);
    tagged_login(&mut alice, "alice").await;
    let mut bob = Conn::spawn(leaf_ctx.clone(), 9951);
    tagged_login(&mut bob, "bob").await;
    let mut carol = Conn::spawn(leaf_ctx.clone(), 9952);
    tagged_login(&mut carol, "carol").await;
    alice.send("JOIN #room").await;
    alice.expect("366").await;
    for c in [&mut bob, &mut carol] {
        c.send("JOIN #room").await;
        c.expect("366").await;
    }
    alice.expect("carol!").await;

    // Started on the hub, visible to members on the leaf.
    alice
        .send("CALL START #room audio e2ee key=AliceKey1")
        .await;
    let joined = alice.expect("CALL JOINED").await;
    assert!(joined.contains(r#""e2ee":true"#), "{joined}");
    let id = hub.server.calls.group_ids().pop().unwrap();
    bob.expect(&format!("CALL STARTED #room {id} audio alice"))
        .await;
    wait_for("the leaf to mirror alice", || {
        leaf.server
            .calls
            .group(&id)
            .is_some_and(|c| c.participants.len() == 1)
    })
    .await;

    // An encrypted call needs a key to take part.
    carol.send(&format!("CALL JOIN {id} audio")).await;
    carol.expect("FAIL CALL E2EE_REQUIRED").await;

    // Joining on the leaf: bob sees alice (with her key), alice sees bob.
    bob.send(&format!("CALL JOIN {id} audio key=BobKey2")).await;
    let joined = bob.expect("CALL JOINED").await;
    assert!(
        joined.contains(r#""nick":"alice""#) && joined.contains(r#""key":"AliceKey1""#),
        "{joined}"
    );
    let line = alice.expect(&format!("PARTICIPANT {id} bob JOIN")).await;
    assert!(line.contains("key=BobKey2"), "{line}");

    // Mesh signalling and media keys cross the link to the bound device …
    bob.send(&format!(
        "@+ferrix.chat/call=offer;+ferrix.chat/call-id={id};+ferrix.chat/call-data=eA TAGMSG alice"
    ))
    .await;
    alice.expect("+ferrix.chat/call=offer").await;
    alice
        .send(&format!(
            "@+ferrix.chat/call=key;+ferrix.chat/call-id={id};+ferrix.chat/call-data=a2V5 TAGMSG bob"
        ))
        .await;
    bob.expect("+ferrix.chat/call=key").await;
    // … but not from someone outside the call.
    carol
        .send(&format!(
            "@+ferrix.chat/call=offer;+ferrix.chat/call-id={id} TAGMSG alice"
        ))
        .await;
    carol.expect("FAIL TAGMSG CALL_NOT_ALLOWED").await;

    // Screen sharing state travels too.
    bob.send(&format!("CALL STATE {id} screen=on")).await;
    let line = alice.expect(&format!("PARTICIPANT {id} bob UPDATE")).await;
    assert!(line.contains("screen=on"), "{line}");

    // Inviting a member of the other server rings it there.
    alice.send(&format!("CALL INVITE {id} carol")).await;
    alice.expect(&format!("CALL INVITED {id} carol")).await;
    carol.expect(&format!("CALL INVITE {id} #room audio")).await;

    // Moderation reaches participants on the other server.
    alice.send(&format!("CALL MUTE {id} bob")).await;
    bob.expect(&format!("CALL MUTED {id} alice")).await;
    let line = alice.expect(&format!("PARTICIPANT {id} bob UPDATE")).await;
    assert!(line.contains("muted=yes"), "{line}");
    alice.send(&format!("CALL BAN {id} bob :bye")).await;
    bob.expect(&format!("CALL KICKED {id} alice :bye")).await;
    alice
        .expect(&format!("PARTICIPANT {id} bob LEAVE reason=banned"))
        .await;
    bob.send(&format!("CALL JOIN {id} audio key=BobKey2")).await;
    bob.expect("FAIL CALL BANNED_FROM_CALL").await;

    // A netsplit takes the other server's participants out of the call.
    carol
        .send(&format!("CALL JOIN {id} audio key=CarolKey3"))
        .await;
    carol.expect("CALL JOINED").await;
    alice.expect(&format!("PARTICIPANT {id} carol JOIN")).await;
    assert!(leaf.server.squit_link("hub.test", "test").is_some());
    alice
        .expect(&format!("PARTICIPANT {id} carol LEAVE reason=split"))
        .await;
    assert_eq!(hub.server.calls.group(&id).unwrap().participants.len(), 1);
}

#[tokio::test]
async fn whois_shows_the_profile_of_a_user_on_another_server() {
    let (hub, _leaf, hub_ctx, leaf_ctx) = linked_call_servers("whois-profile").await;
    // A self-registered account: its record, profile included, syncs.
    let mut dora = Conn::spawn(leaf_ctx.clone(), 9965);
    dora.register_caps("dora", "draft/metadata-2 standard-replies")
        .await;
    dora.send("REGISTER * * s3cret-password").await;
    dora.expect("REGISTER").await;
    dora.send("METADATA * SET pronouns :they/them").await;
    dora.expect("761").await;
    wait_for("dora's profile to reach the hub", || {
        hub.server.find_remote_user("dora").is_some()
            && hub
                .server
                .accounts
                .profile("dora")
                .get("pronouns")
                .map(String::as_str)
                == Some("they/them")
    })
    .await;

    let mut alice = Conn::spawn(hub_ctx.clone(), 9966);
    tagged_login(&mut alice, "alice").await;
    alice.send("WHOIS dora").await;
    let whois = alice.expect("318").await;
    assert!(
        whois.contains("320 alice dora :pronouns: they/them"),
        "{whois}"
    );
    // In a batch, without the connections: this server does not know them.
    reply(&mut alice, "CAP REQ :batch obby.world/whois").await;
    let whois = reply(&mut alice, "WHOIS dora").await;
    let batched = whois.matches("@batch=").count();
    assert!(whois.contains(" obby.world/whois dora"), "{whois}");
    assert_eq!(batched + 3, whois.lines().count(), "{whois}");
    assert!(!whois.contains("whois-session"), "{whois}");
}

#[tokio::test]
async fn direct_calls_to_another_server_bind_to_one_device() {
    let (hub, leaf, hub_ctx, leaf_ctx) = linked_call_servers("direct").await;
    leaf.server
        .set_multiclient_policy(ferrixd::config::MulticlientConfig {
            enabled: true,
            ..Default::default()
        });
    let mut alice = Conn::spawn(hub_ctx.clone(), 9960);
    tagged_login(&mut alice, "alice").await;
    let mut phone = Conn::spawn(leaf_ctx.clone(), 9961);
    tagged_login(&mut phone, "bob").await;
    let mut laptop = Conn::spawn(leaf_ctx.clone(), 9962);
    tagged_login(&mut laptop, "bob").await;
    wait_for("bob to be known on the hub", || {
        hub.server.find_remote_user("bob").is_some()
    })
    .await;

    // Both of bob's devices ring; the phone answers, the laptop stops. An
    // offer chunk is far longer than a classic IRC line: the link must
    // carry it whole.
    let sdp = "x".repeat(3000);
    alice
        .send(&format!(
            "@+ferrix.chat/call=offer;+ferrix.chat/call-id=x1;+ferrix.chat/call-data={sdp} TAGMSG bob"
        ))
        .await;
    let rung = phone.expect("call-id=x1").await;
    assert!(rung.contains(&sdp), "offer cut short: {} bytes", rung.len());
    laptop.expect("call-id=x1").await;
    assert!(leaf.server.calls.call("x1").is_some());
    phone
        .send("@+ferrix.chat/call=answer;+ferrix.chat/call-id=x1 TAGMSG alice")
        .await;
    alice.expect("+ferrix.chat/call=answer").await;
    laptop.expect("call-reason=answered-elsewhere").await;
    laptop
        .send("@+ferrix.chat/call=candidate;+ferrix.chat/call-id=x1 TAGMSG alice")
        .await;
    laptop.expect("FAIL TAGMSG CALL_NOT_ALLOWED").await;

    // Alice's renegotiation reaches only the phone.
    alice
        .send("@+ferrix.chat/call=offer;+ferrix.chat/call-id=x1;+ferrix.chat/call-media=video TAGMSG bob")
        .await;
    phone.expect("call-media=video").await;
    let quiet = laptop.sync().await;
    assert!(!quiet.contains("call-media=video"), "{quiet}");

    // Hanging up ends it on both servers.
    phone
        .send("@+ferrix.chat/call=hangup;+ferrix.chat/call-id=x1 TAGMSG alice")
        .await;
    alice.expect("+ferrix.chat/call=hangup").await;
    wait_for("both servers to forget the call", || {
        hub.server.calls.call("x1").is_none() && leaf.server.calls.call("x1").is_none()
    })
    .await;

    // A callee who takes no calls is reported unavailable across the link.
    phone.send("CALL PRIVACY none").await;
    phone.expect("CALL PRIVACY none").await;
    alice
        .send("@+ferrix.chat/call=offer;+ferrix.chat/call-id=x2 TAGMSG bob")
        .await;
    alice.expect("call-reason=unavailable").await;
}

// ---------------------------------------------------------------------------
// Durability: backups with a recovery point (#60), drain progress (#64)
// ---------------------------------------------------------------------------

/// A fresh, empty directory for one test's databases, removed on drop: keep
/// it for as long as a server uses them.
fn empty_dir(tag: &str) -> tempfile::TempDir {
    tempfile::Builder::new()
        .prefix(&format!("ferrixd-it-{tag}-"))
        .tempdir()
        .unwrap()
}

/// A test server with SQLite persistence at `db`, opened exactly as
/// `ferrixd run` opens it.
fn persistent_context(db: &std::path::Path) -> ConnContext {
    let ctx = test_context();
    ferrixd::backup::attach_persistence(
        &ctx.server,
        &ferrixd::config::PersistenceConfig {
            path: db.to_path_buf(),
            load_limit: 10_000,
            search: true,
            search_max_results: 100,
            retain_messages: ferrixd::persist::DEFAULT_RETAIN_ROWS,
        },
    )
    .unwrap();
    ctx
}

/// The `msgid` tag of the first line in `text` containing `needle`.
fn msgid_of(text: &str, needle: &str) -> String {
    let line = text
        .lines()
        .find(|l| l.contains(needle))
        .unwrap_or_else(|| panic!("no line with {needle:?} in:\n{text}"));
    line.split([';', ' ', '@'])
        .find_map(|part| part.strip_prefix("msgid="))
        .unwrap_or_else(|| panic!("no msgid on {line}"))
        .to_owned()
}

/// Log in with SASL PLAIN and register.
async fn sasl_register_caps(conn: &mut Conn, nick: &str, password: &str, caps: &str) {
    conn.send(&format!("CAP REQ :sasl {caps}")).await;
    conn.expect("ACK").await;
    conn.send("AUTHENTICATE PLAIN").await;
    conn.expect("AUTHENTICATE +").await;
    conn.send(&format!("AUTHENTICATE {}", plain_payload(nick, password)))
        .await;
    let ok = conn.expect("903").await;
    assert!(ok.contains("900"), "login failed: {ok}");
    conn.send(&format!("NICK {nick}")).await;
    conn.send(&format!("USER {nick} 0 * :{nick}")).await;
    conn.send("CAP END").await;
    conn.expect("001").await;
}

#[tokio::test]
async fn online_backup_restores_accounts_founders_and_guaranteed_messages() {
    let live_dir = empty_dir("backup-live");
    let ctx = persistent_context(&live_dir.path().join("ferrixd.db"));

    // An account, a registered channel and messages.
    let mut alice = Conn::spawn(ctx.clone(), 11001);
    alice.register_caps("alice", "message-tags").await;
    alice.send(&format!("REGISTER * * {}", pw("s3cret"))).await;
    alice.expect("REGISTER SUCCESS").await;
    alice.send("JOIN #proj").await;
    alice.expect("366").await;
    alice.send("REGISTER #proj").await;
    alice.expect("Channel registered to alice").await;
    let mut bob = Conn::spawn(ctx.clone(), 11002);
    bob.register("bob").await;
    bob.send("JOIN #proj").await;
    bob.expect("366").await;
    let mut sent = Vec::new();
    for i in 0..10 {
        bob.send(&format!("PRIVMSG #proj :before-{i}")).await;
        let got = alice.expect(&format!("before-{i}")).await;
        sent.push((
            format!("before-{i}"),
            msgid_of(&got, &format!("before-{i}")),
        ));
    }

    // Writes keep coming while the backup runs: one accepted before it
    // starts, one after its flush barrier is queued. Each is sent and
    // acknowledged here, between polls of the backup, so the order is
    // fixed whatever the timing.
    let mut carol = Conn::spawn(ctx.clone(), 11003);
    carol.register("carol").await;
    carol.send("JOIN #proj").await;
    carol.expect("366").await;
    // Hold the database's write lock: a write accepted from now on waits
    // in the persistence queue, and so does the backup's flush barrier
    // behind it. The backup is thus still pending, whatever the timing,
    // while the next write is accepted.
    let lock = rusqlite::Connection::open(live_dir.path().join("ferrixd.db")).unwrap();
    lock.busy_timeout(Duration::from_secs(5)).unwrap();
    lock.execute_batch("BEGIN IMMEDIATE").unwrap();
    carol.send("PRIVMSG #proj :during-0").await;
    // Accepted by the server (and so queued for persistence).
    carol.sync().await;
    // A write lost before the backup started (simulated): the copy cannot
    // contain it, and its manifest must say so rather than imply a gapless
    // history.
    ctx.server
        .history
        .persist_progress()
        .unwrap()
        .failed
        .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    let backup = live_dir.path().join("backup.db");
    // Polled by hand, not spawned: its first poll runs `backup::take` up to
    // its flush barrier, which waits behind the locked writer. Once that
    // poll is pending, the barrier is queued; the write accepted after it
    // overlaps the backup for certain.
    let args = [backup.display().to_string()];
    let mut pending = Box::pin(ferrixd::control::execute(
        &ctx.server,
        "backup",
        &args,
        Default::default(),
    ));
    let mut poll_once = async || {
        std::future::poll_fn(|cx| std::task::Poll::Ready(pending.as_mut().poll(cx)))
            .await
            .is_pending()
    };
    assert!(poll_once().await, "the backup did not wait for its barrier");
    carol.send("PRIVMSG #proj :during-1").await;
    carol.sync().await;
    assert!(
        poll_once().await,
        "the backup finished before a concurrent write"
    );
    lock.execute_batch("ROLLBACK").unwrap();
    drop(lock);
    let report = pending.await.unwrap();

    // The recovery point is stated and covers everything sent before.
    let guaranteed_row = report["guaranteed_through"]["row"].as_i64().unwrap();
    let guaranteed_msgid = report["guaranteed_through"]["msgid"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(
        report["high_water"]["row"].as_i64().unwrap() >= guaranteed_row,
        "{report}"
    );
    assert_eq!(report["failed_before_backup"], 1, "{report}");
    assert_eq!(report["persist_failed_total"], 1, "{report}");
    assert_eq!(report["accounts"], 1, "{report}");
    assert_eq!(report["registered_channels"], 1, "{report}");
    assert_eq!(report["uploads"]["status"], "not_applicable", "{report}");
    let manifest = ferrixd::backup::read_manifest(&backup).unwrap().unwrap();
    assert_eq!(manifest["guaranteed_through"]["msgid"], guaranteed_msgid);
    // The guarantee reaches the last message sent before the backup (it
    // may reach further: writes kept coming while it ran).
    let last_before = &sent.last().unwrap().1;
    let last_row: i64 = rusqlite::Connection::open(&backup)
        .unwrap()
        .query_row(
            "SELECT id FROM history WHERE msgid = ?1",
            [last_before],
            |r| r.get(0),
        )
        .unwrap();
    assert!(
        last_row <= guaranteed_row,
        "recovery point {guaranteed_row} stops before {last_before} (row {last_row})"
    );

    // The offline restore test agrees, without touching the backup.
    let before = std::fs::read(&backup).unwrap();
    let verdict =
        ferrixd::backup::verify(&backup, Some(live_dir.path()), false, Some(&[])).unwrap();
    assert_eq!(verdict["ok"], true, "{verdict}");
    assert_eq!(verdict["guaranteed"]["retrievable"], true, "{verdict}");
    assert!(
        verdict["warnings"].as_array().is_some_and(|w| w
            .iter()
            .any(|w| w.as_str().is_some_and(|w| w.contains("had failed before")))),
        "{verdict}"
    );
    assert_eq!(
        std::fs::read(&backup).unwrap(),
        before,
        "verify modified the backup"
    );

    // Restore into an empty data directory and start a server on it.
    let restore_dir = empty_dir("backup-restore");
    let restored_db = restore_dir.path().join("ferrixd.db");
    std::fs::copy(&backup, &restored_db).unwrap();
    let restored = persistent_context(&restored_db);
    assert_eq!(
        restored.server.link_count(),
        0,
        "a restore test must not federate"
    );

    // Someone else creates the channel first: the founder still gets ops.
    let mut dave = Conn::spawn(restored.clone(), 11004);
    dave.register("dave").await;
    dave.send("JOIN #proj").await;
    dave.expect("366").await;
    let mut alice2 = Conn::spawn(restored.clone(), 11005);
    sasl_register_caps(
        &mut alice2,
        "alice",
        pw("s3cret"),
        "batch draft/chathistory message-tags server-time",
    )
    .await;
    alice2.send("JOIN #proj").await;
    let names = alice2.expect("366").await;
    assert!(names.contains("@alice"), "founder lost ops: {names}");
    // The registration itself survived: a second REGISTER is refused.
    alice2.send("REGISTER #proj").await;
    alice2.expect("ALREADY_REGISTERED").await;

    // Every message up to the recovery point, with its original msgid.
    alice2.send("CHATHISTORY LATEST #proj * 100").await;
    let history = alice2.expect("BATCH -").await;
    for (text, msgid) in &sent {
        assert!(history.contains(text.as_str()), "{text} missing: {history}");
        assert_eq!(&msgid_of(&history, text), msgid, "msgid changed for {text}");
    }
    assert!(
        history.contains(&format!("msgid={guaranteed_msgid}")),
        "guaranteed message {guaranteed_msgid} missing: {history}"
    );
    drop(carol);
}

#[tokio::test]
async fn drain_waits_for_persistence_and_the_last_message_survives_a_restart() {
    let dir = empty_dir("drain-restart");
    let db = dir.path().join("ferrixd.db");
    let ctx = persistent_context(&db);
    let mut alice = Conn::spawn(ctx.clone(), 11011);
    alice
        .register_caps("alice", "echo-message message-tags")
        .await;
    alice.send("JOIN #d").await;
    alice.expect("366").await;
    alice.send("PRIVMSG #d :last words").await;
    let echo = alice.expect("last words").await;
    let msgid = msgid_of(&echo, "last words");

    // Drain right after the message was accepted.
    let started = ferrixd::control::execute(
        &ctx.server,
        "drain",
        &[],
        ferrixd::control::Options {
            shutdown_grace: Duration::from_millis(200),
        },
    )
    .await
    .unwrap();
    assert_eq!(started["accepting_connections"], false);
    let done = ferrixd::control::execute(
        &ctx.server,
        "drain-wait",
        &["10".to_owned()],
        Default::default(),
    )
    .await
    .unwrap();
    assert_eq!(done["complete"], true, "{done}");
    assert_eq!(done["timed_out"], false, "{done}");
    assert_eq!(done["clients"], 0, "{done}");
    assert_eq!(done["persistence"]["pending"], 0, "{done}");
    assert_eq!(done["persistence"]["failed_during_drain"], 0, "{done}");

    // "Restart": a new server on the same database. The message is back in
    // memory, with its msgid. (Nobody joins: #d is not registered, so a new
    // #d would start with an empty history.)
    let restarted = persistent_context(&db);
    let history =
        restarted
            .server
            .history
            .latest("#d", &ferrixd::history::Selector::Latest, 10, false);
    let last = history
        .iter()
        .find(|m| m.text == "last words")
        .unwrap_or_else(|| panic!("last words lost: {history:?}"));
    assert_eq!(last.msgid, msgid);
}

#[tokio::test]
async fn a_multiline_message_survives_a_restart_whole_and_can_be_deleted_after_it() {
    let dir = empty_dir("multiline-restart");
    let db = dir.path().join("ferrixd.db");
    let caps = "batch draft/multiline echo-message message-tags server-time draft/chathistory draft/message-redaction";
    let start = || {
        let ctx = persistent_context(&db);
        for account in ["alice", "bob"] {
            ctx.server.accounts.set_password(account, pw("pw")).unwrap();
        }
        ctx
    };
    let ctx = start();
    let mut alice = Conn::spawn(ctx.clone(), 12370);
    sasl_register_caps(&mut alice, "alice", pw("pw"), caps).await;
    let mut bob = Conn::spawn(ctx.clone(), 12371);
    sasl_register_caps(&mut bob, "bob", pw("pw"), caps).await;
    alice.send("BATCH +m draft/multiline bob").await;
    for text in ["first", "", "last"] {
        alice.send(&format!("@batch=m PRIVMSG bob :{text}")).await;
    }
    alice.send("BATCH -m").await;
    let msgid = multiline_batch_msgid(&alice.expect("BATCH -").await);
    bob.expect("BATCH -").await;
    ctx.server.history.flush_barrier().unwrap().await.unwrap();

    // After a restart the message is still one message, replayed as one.
    let restarted = start();
    let mut alice = Conn::spawn(restarted.clone(), 12372);
    sasl_register_caps(&mut alice, "alice", pw("pw"), caps).await;
    alice.send("CHATHISTORY LATEST bob * 10").await;
    let replay = alice.expect("BATCH -").await;
    let replay = replay + &alice.sync().await;
    assert!(
        replay.contains(&format!("msgid={msgid}")) && replay.contains("draft/multiline bob"),
        "{replay}"
    );
    assert!(
        replay.contains("PRIVMSG bob :first") && replay.contains("PRIVMSG bob :last"),
        "{replay}"
    );

    // It is deleted by the msgid clients know, and stays deleted.
    alice.send(&format!("REDACT bob {msgid}")).await;
    let redacted = alice.expect("REDACT").await;
    assert!(!redacted.contains("FAIL"), "{redacted}");
    restarted
        .server
        .history
        .flush_barrier()
        .unwrap()
        .await
        .unwrap();
    let again = start();
    let mut alice = Conn::spawn(again.clone(), 12373);
    sasl_register_caps(&mut alice, "alice", pw("pw"), caps).await;
    alice.send("CHATHISTORY LATEST bob * 10").await;
    let replay = alice.expect("BATCH -").await;
    let replay = replay + &alice.sync().await;
    assert!(
        !replay.contains("first") && !replay.contains("last"),
        "{replay}"
    );
}

/// A reply is one in the history too, as are its other lines and a voice
/// message: from memory, from the database after a restart, and in a search.
#[tokio::test]
async fn a_reply_is_still_a_reply_in_the_history_and_after_a_restart() {
    let dir = empty_dir("reply-restart");
    let db = dir.path().join("ferrixd.db");
    let caps = "batch draft/multiline message-tags draft/chathistory";
    let start = || {
        let ctx = persistent_context(&db);
        for account in ["alice", "bob"] {
            ctx.server.accounts.set_password(account, pw("pw")).unwrap();
        }
        ctx
    };
    let ctx = start();
    let mut alice = Conn::spawn(ctx.clone(), 12380);
    sasl_register_caps(&mut alice, "alice", pw("pw"), caps).await;
    let mut bob = Conn::spawn(ctx.clone(), 12381);
    sasl_register_caps(&mut bob, "bob", pw("pw"), caps).await;
    alice
        .send("@+reply=m1;+draft/reply=m1;+x=1 PRIVMSG bob :answer")
        .await;
    alice
        .send("@+ferrix.chat/voice=900.abc PRIVMSG bob :https://a.example/v")
        .await;
    alice.send("@+reply=m2 BATCH +m draft/multiline bob").await;
    alice.send("@batch=m PRIVMSG bob :one").await;
    alice.send("@batch=m PRIVMSG bob :two").await;
    alice.send("BATCH -m").await;
    bob.expect("BATCH -").await;

    async fn check(conn: &mut Conn, with: &str) {
        conn.sync().await;
        conn.send(&format!("CHATHISTORY LATEST {with} * 10")).await;
        let replay = conn.expect(" :two").await + &conn.sync().await;
        let line = |end: &str| {
            replay
                .lines()
                .find(|l| l.trim_end().ends_with(end))
                .unwrap_or_else(|| panic!("no {end}: {replay}"))
        };
        let answer = line(":answer");
        assert!(answer.contains(";+reply=m1;+draft/reply=m1 "), "{answer}");
        let voice = line(":https://a.example/v");
        assert!(voice.contains("+ferrix.chat/voice=900.abc "), "{voice}");
        // On the start of the batch, as live, and not on its lines.
        assert!(
            line("draft/multiline bob").contains("+reply=m2 "),
            "{replay}"
        );
        assert!(!line(":one").contains("+reply"), "{replay}");
    }
    check(&mut bob, "alice").await;
    ctx.server.history.flush_barrier().unwrap().await.unwrap();

    let restarted = start();
    let mut alice = Conn::spawn(restarted.clone(), 12382);
    sasl_register_caps(&mut alice, "alice", pw("pw"), caps).await;
    check(&mut alice, "bob").await;
    alice.send("CAP REQ :soju.im/search").await;
    alice.send("SEARCH text=answer").await;
    let found = alice.expect(" :answer").await;
    assert!(found.contains(";+reply=m1;+draft/reply=m1 "), "{found}");

    // Without multiline each line says it, as live; without tags none does.
    let mut plain = Conn::spawn(restarted.clone(), 12383);
    sasl_register_caps(&mut plain, "bob", pw("pw"), "batch message-tags").await;
    plain.send("CHATHISTORY LATEST alice * 10").await;
    let replay = plain.expect(" :two").await;
    assert_eq!(replay.matches("+reply=m2 ").count(), 2, "{replay}");
    plain.send("QUIT").await;
    plain.expect("ERROR").await;
    let mut bare = Conn::spawn(restarted, 12384);
    sasl_register_caps(&mut bare, "bob", pw("pw"), "batch").await;
    bare.send("CHATHISTORY LATEST alice * 10").await;
    let replay = bare.expect(" :two").await;
    assert!(!replay.contains("+reply"), "{replay}");
}

/// The server of whoever is answered keeps it as the author's does.
#[tokio::test]
async fn a_reply_from_a_linked_server_is_one_in_the_history() {
    let (_hub, _leaf, hub_ctx, leaf_ctx) = linked_call_servers("replies").await;
    let caps = "draft/multiline batch message-tags draft/chathistory";
    let mut alice = Conn::spawn(hub_ctx, 12390);
    alice.register_caps("alice", caps).await;
    let mut bob = Conn::spawn(leaf_ctx, 12391);
    bob.register_caps("bob", caps).await;
    alice.send("JOIN #re").await;
    alice.expect("End of /NAMES").await;
    bob.send("JOIN #re").await;
    bob.expect("End of /NAMES").await;
    alice.expect("bob!").await;

    for (to, with) in [("#re", "#re"), ("bob", "alice")] {
        alice
            .send(&format!("@+reply=m1;+x=1 PRIVMSG {to} :answer"))
            .await;
        alice
            .send(&format!("@+reply=m2 BATCH +m draft/multiline {to}"))
            .await;
        alice.send(&format!("@batch=m PRIVMSG {to} :one")).await;
        alice.send(&format!("@batch=m PRIVMSG {to} :two")).await;
        alice.send("BATCH -m").await;
        bob.expect("BATCH -").await;
        bob.sync().await;
        bob.send(&format!("CHATHISTORY LATEST {with} * 10")).await;
        let replay = bob.expect(" :two").await + &bob.sync().await;
        for (end, tag) in [
            (" :answer".to_owned(), "+reply=m1 "),
            (format!("draft/multiline {to}"), "+reply=m2 "),
        ] {
            let line = replay.lines().find(|l| l.trim_end().ends_with(&end));
            assert!(line.is_some_and(|l| l.contains(tag)), "{end}: {replay}");
        }
        assert!(!replay.contains("+x=1"), "{replay}");
    }
}

#[tokio::test]
async fn drain_status_names_a_delayed_sqlite_write_instead_of_completing() {
    let dir = empty_dir("drain-stall");
    let db = dir.path().join("ferrixd.db");
    let ctx = persistent_context(&db);
    let opts = ferrixd::control::Options {
        shutdown_grace: Duration::from_millis(100),
    };
    let idle = ferrixd::control::execute(&ctx.server, "drain-status", &[], opts)
        .await
        .unwrap();
    assert_eq!(idle["accepting_connections"], true, "{idle}");
    assert_eq!(idle["phase"], "serving", "{idle}");

    // Another connection holds the write lock: the writer cannot commit.
    let blocker = rusqlite::Connection::open(&db).unwrap();
    blocker.execute_batch("BEGIN EXCLUSIVE").unwrap();

    let mut alice = Conn::spawn(ctx.clone(), 11021);
    alice.register_caps("alice", "echo-message").await;
    alice.send("JOIN #stall").await;
    alice.expect("366").await;
    alice.send("PRIVMSG #stall :stuck in the queue").await;
    alice.expect("stuck in the queue").await;

    ferrixd::control::execute(&ctx.server, "drain", &[], opts)
        .await
        .unwrap();
    wait_for("the drain to reach the persistence step", || {
        ctx.server.drain_status()["phase"] == "flushing_persistence"
    })
    .await;
    let waiting = ferrixd::control::execute(&ctx.server, "drain-wait", &["1".to_owned()], opts)
        .await
        .unwrap();
    assert_eq!(waiting["complete"], false, "{waiting}");
    assert_eq!(waiting["timed_out"], true, "{waiting}");
    assert_eq!(waiting["waiting_for"], "persistence", "{waiting}");
    assert_eq!(waiting["clients"], 0, "{waiting}");
    assert_eq!(waiting["accepting_connections"], false, "{waiting}");
    assert!(
        waiting["persistence"]["pending"].as_u64().unwrap() > 0,
        "{waiting}"
    );

    // Metrics expose the backlog without nick or channel labels.
    let metrics = ferrixd::metrics::render(&ctx.server);
    assert!(metrics.contains("ferrixd_persist_pending "), "{metrics}");
    assert!(metrics.contains("ferrixd_draining 1"), "{metrics}");
    assert!(!metrics.contains("alice") && !metrics.contains("#stall"));

    // Release the lock: the drain finishes without losing anything.
    blocker.execute_batch("COMMIT").unwrap();
    drop(blocker);
    assert!(ctx.server.wait_for_drain(Duration::from_secs(15)).await);
    let done = ctx.server.drain_status();
    assert_eq!(done["complete"], true, "{done}");
    assert_eq!(done["persistence"]["pending"], 0, "{done}");
    assert_eq!(done["persistence"]["failed_during_drain"], 0, "{done}");
}

// ---------------------------------------------------------------------------
// One visibility rule for SEARCH and CHATHISTORY (#61) —
// docs/reference/chathistory.md#visibility
// ---------------------------------------------------------------------------

/// Every marker the visibility test plants (each message is `vis <marker>`).
const VIS_MARKERS: &[&str] = &[
    "pub-before",
    "pub-member",
    "pub-after",
    "sec-msg",
    "dm-ab",
    "dm-cd",
];

/// Read until a line satisfying any needle, returning everything read.
async fn expect_any(conn: &mut Conn, needles: &[&str]) -> String {
    let mut acc = String::new();
    loop {
        let mut line = String::new();
        let n = tokio::time::timeout(Duration::from_secs(3), conn.reader.read_line(&mut line))
            .await
            .unwrap_or_else(|_| panic!("timed out waiting for {needles:?}; got:\n{acc}"))
            .unwrap();
        assert!(n != 0, "EOF waiting for {needles:?}; got:\n{acc}");
        acc.push_str(&line);
        if needles.iter().any(|needle| line.contains(needle)) {
            return acc;
        }
    }
}

/// The markers in `text`, and how many result lines carried any.
fn markers_in(text: &str) -> (std::collections::BTreeSet<String>, usize) {
    let mut found = std::collections::BTreeSet::new();
    let mut lines = 0;
    // Every message record counts, marked or not: a foreign result must not
    // be filtered out before it is counted.
    for line in text
        .lines()
        .filter(|l| l.contains(" PRIVMSG ") || l.contains(" NOTICE "))
    {
        lines += 1;
        for marker in VIS_MARKERS {
            if line.ends_with(&format!(" :vis {marker}")) {
                found.insert((*marker).to_owned());
            }
        }
    }
    (found, lines)
}

/// What `viewer` (registered as `me`) can see through each interface:
/// CHATHISTORY over every channel and conversation it could name, and one
/// SEARCH matching every planted message.
async fn visible_to(
    viewer: &mut Conn,
    me: &str,
    account: &str,
) -> (
    std::collections::BTreeSet<String>,
    std::collections::BTreeSet<String>,
) {
    let mut replayed = String::new();
    for target in ["#pub", "#sec", "alice", "bob", "carol", "dave"] {
        if target == me {
            continue;
        }
        viewer
            .send(&format!("CHATHISTORY LATEST {target} * 100"))
            .await;
        let reply = expect_any(viewer, &["BATCH -", "FAIL CHATHISTORY"]).await;
        // Each target's replay holds only marked messages, each once: an
        // unmarked record (another conversation leaking in) fails here,
        // before the markers of all targets are pooled.
        // (Only the batch itself: live lines read on the way are not part
        // of the replay.)
        let batch = reply
            .find(" BATCH +")
            .and_then(|at| reply[..at].rfind('\n').map(|nl| nl + 1).or(Some(0)))
            .map_or("", |start| &reply[start..]);
        let (found, records) = markers_in(batch);
        assert_eq!(
            records,
            found.len(),
            "unexpected records replaying {target}: {reply}"
        );
        // …and every marker belongs to this target: one leaking from
        // another target must not hide behind that target's own copy.
        // (Conversations belong to accounts, not nicks.)
        let pair =
            |a: &str, b: &str| (account == a && target == b) || (account == b && target == a);
        let belongs = |marker: &str| match target {
            "#pub" => marker.starts_with("pub-"),
            "#sec" => marker == "sec-msg",
            _ => {
                (marker == "dm-ab" && pair("alice", "bob"))
                    || (marker == "dm-cd" && pair("carol", "dave"))
            }
        };
        assert!(
            found.iter().all(|m| belongs(m)),
            "foreign markers replaying {target}: {found:?}"
        );
        // Pool the replays only: live lines read on the way are not part.
        replayed.push_str(batch);
    }
    let (history, _) = markers_in(&replayed);
    viewer.send("SEARCH text=vis").await;
    let searched = viewer.expect("BATCH -").await;
    let (search, hits) = markers_in(&searched);
    // A hidden message must not surface as an extra (unlabelled) hit either.
    assert_eq!(hits, search.len(), "duplicate or foreign hits: {searched}");
    assert!(
        !searched.contains("count") && !searched.contains("total"),
        "{searched}"
    );
    (history, search)
}

fn marker_set(list: &[&str]) -> std::collections::BTreeSet<String> {
    list.iter().map(|m| (*m).to_owned()).collect()
}

/// Assert that SEARCH and CHATHISTORY both show `viewer` exactly `expected`.
async fn assert_visibility(case: &str, viewer: &mut Conn, me: &str, expected: &[&str]) {
    assert_visibility_as(case, viewer, me, me, expected).await;
}

/// [`assert_visibility`] for a viewer whose nick `me` is not its account.
async fn assert_visibility_as(
    case: &str,
    viewer: &mut Conn,
    me: &str,
    account: &str,
    expected: &[&str],
) {
    let (history, search) = visible_to(viewer, me, account).await;
    let expected = marker_set(expected);
    assert_eq!(history, expected, "{case}: CHATHISTORY");
    assert_eq!(search, expected, "{case}: SEARCH");
}

const VIEWER_CAPS: &str = "batch draft/chathistory message-tags soju.im/search";

#[tokio::test]
async fn search_and_chathistory_share_one_visibility_rule() {
    let dir = empty_dir("visibility");
    let db = dir.path().join("ferrixd.db");
    let ctx = persistent_context(&db);
    for name in ["alice", "bob", "carol", "dave"] {
        ferrixd::control::execute(
            &ctx.server,
            "account",
            &[
                "create".to_owned(),
                name.to_owned(),
                pw(&format!("pw-{name}")).to_owned(),
            ],
            Default::default(),
        )
        .await
        .unwrap();
    }
    let login = |port: u16, ctx: &ConnContext| Conn::spawn(ctx.clone(), port);

    // alice and bob share a public and a protected (+s +k) channel and a DM.
    let mut alice = login(11101, &ctx);
    sasl_register_caps(&mut alice, "alice", pw("pw-alice"), VIEWER_CAPS).await;
    let mut bob = login(11102, &ctx);
    sasl_register_caps(&mut bob, "bob", pw("pw-bob"), VIEWER_CAPS).await;
    alice.send("JOIN #pub").await;
    alice.expect("366").await;
    alice.send("JOIN #sec").await;
    alice.expect("366").await;
    alice.send("MODE #sec +sk door").await;
    alice.expect("MODE #sec").await;
    bob.send("JOIN #pub").await;
    bob.expect("366").await;
    bob.send("JOIN #sec door").await;
    bob.expect("366").await;
    bob.send("PRIVMSG #pub :vis pub-before").await;
    bob.send("PRIVMSG #sec :vis sec-msg").await;
    bob.send("PRIVMSG alice :vis dm-ab").await;
    alice.expect("dm-ab").await;

    // carol joins #pub only after the first message; dave joins nothing.
    let mut carol = login(11103, &ctx);
    sasl_register_caps(&mut carol, "carol", pw("pw-carol"), VIEWER_CAPS).await;
    carol.send("JOIN #pub").await;
    carol.expect("366").await;
    bob.send("PRIVMSG #pub :vis pub-member").await;
    carol.expect("pub-member").await;
    let mut dave = login(11104, &ctx);
    sasl_register_caps(
        &mut dave,
        "dave",
        pw("pw-dave"),
        &format!("sasl {VIEWER_CAPS}"),
    )
    .await;
    carol.send("PRIVMSG dave :vis dm-cd").await;
    dave.expect("dm-cd").await;
    ctx.server.history.flush_barrier().unwrap().await.unwrap();

    // Members see the channel's whole history, including before they joined.
    let all_ab = ["pub-before", "pub-member", "sec-msg", "dm-ab"];
    assert_visibility("alice (member, DM party)", &mut alice, "alice", &all_ab).await;
    assert_visibility(
        "carol (joined later, not in #sec)",
        &mut carol,
        "carol",
        &["pub-before", "pub-member", "dm-cd"],
    )
    .await;
    assert_visibility("dave (uninvolved)", &mut dave, "dave", &["dm-cd"]).await;

    // After leaving, a channel's history is gone for carol — old and new.
    carol.send("PART #pub").await;
    carol.expect("PART #pub").await;
    bob.send("PRIVMSG #pub :vis pub-after").await;
    alice.expect("pub-after").await;
    ctx.server.history.flush_barrier().unwrap().await.unwrap();
    assert_visibility("carol (after PART)", &mut carol, "carol", &["dm-cd"]).await;

    // A second device of bob's account is the same user with the same rights.
    ctx.server
        .set_multiclient_policy(ferrixd::config::MulticlientConfig {
            enabled: true,
            ..Default::default()
        });
    let mut bob_laptop = login(11105, &ctx);
    sasl_register_caps(&mut bob_laptop, "bob", pw("pw-bob"), VIEWER_CAPS).await;
    bob_laptop.sync().await;
    let all_bob = ["pub-before", "pub-member", "pub-after", "sec-msg", "dm-ab"];
    assert_visibility("bob's second device", &mut bob_laptop, "bob", &all_bob).await;
    // (Off again: a connection switching *into* bob's account below must not
    // turn into one more of bob's devices.)
    ctx.server
        .set_multiclient_policy(ferrixd::config::MulticlientConfig::default());

    // Switching accounts switches rights: dave re-authenticates as bob and
    // sees bob's conversations, none of dave's — and gains no channel.
    dave.send("AUTHENTICATE PLAIN").await;
    dave.expect("AUTHENTICATE +").await;
    dave.send(&format!(
        "AUTHENTICATE {}",
        plain_payload("bob", pw("pw-bob"))
    ))
    .await;
    dave.expect("903").await;
    assert_visibility_as(
        "dave after switching to bob",
        &mut dave,
        "dave",
        "bob",
        &["dm-ab"],
    )
    .await;

    // The same rule after a restart, from the persisted history and index.
    // (Registered channels keep their history across a restart; an
    // unregistered one would start empty when it is created again.)
    for chan in ["#pub", "#sec"] {
        alice.send(&format!("REGISTER {chan}")).await;
        alice.expect("Channel registered to alice").await;
    }
    let restarted = persistent_context(&db);
    assert!(restarted.server.search_index().is_some());
    let mut alice = login(11111, &restarted);
    sasl_register_caps(&mut alice, "alice", pw("pw-alice"), VIEWER_CAPS).await;
    let mut carol = login(11112, &restarted);
    sasl_register_caps(&mut carol, "carol", pw("pw-carol"), VIEWER_CAPS).await;
    let mut dave = login(11113, &restarted);
    sasl_register_caps(&mut dave, "dave", pw("pw-dave"), VIEWER_CAPS).await;
    for chan in ["#pub", "#sec"] {
        alice.send(&format!("JOIN {chan}")).await;
        alice.expect("366").await;
    }
    carol.send("JOIN #pub").await;
    carol.expect("366").await;
    assert_visibility("alice after restart", &mut alice, "alice", &all_bob).await;
    assert_visibility(
        "carol after restart and rejoin",
        &mut carol,
        "carol",
        &["pub-before", "pub-member", "pub-after", "dm-cd"],
    )
    .await;
    assert_visibility("dave after restart", &mut dave, "dave", &["dm-cd"]).await;
}

// ---------------------------------------------------------------------------
// S2S certificate rotation with overlapping pins (#63)
// ---------------------------------------------------------------------------

/// A certificate (and its key) for the dialling side of a rotation test.
fn leaf_identity(dir: &std::path::Path, tag: &str) -> (ferrixd::config::TlsConfig, String) {
    let generated = ferrixd::tls::generate_self_signed_pem(&["localhost".to_owned()]).unwrap();
    let cert = dir.join(format!("{tag}-cert.pem"));
    let key = dir.join(format!("{tag}-key.pem"));
    std::fs::write(&cert, &generated.cert_pem).unwrap();
    std::fs::write(&key, &generated.key_pem).unwrap();
    let tls = ferrixd::config::TlsConfig {
        cert: Some(cert),
        key: Some(key),
        self_signed_dev: false,
        dev_hostnames: Vec::new(),
        reload_interval_secs: 0,
        acme: None,
        hsts_max_age_secs: None,
        post_quantum: Default::default(),
    };
    (tls, generated.fingerprint)
}

/// Dial `hub` from `leaf` presenting `identity`; on success take the link
/// down again (SQUIT) and return `true`, on refusal return `false`.
async fn link_handshake(
    hub: &LinkNode,
    leaf: &LinkNode,
    to_hub: &ferrixd::config::LinkConfig,
    identity: &ferrixd::config::TlsConfig,
) -> bool {
    let client = ferrixd::tls::build_link_client_config(identity).unwrap();
    let task = tokio::spawn(ferrixd::link::connect_now(
        to_hub.clone(),
        leaf.server.clone(),
        client,
    ));
    let mut linked = false;
    for _ in 0..500 {
        if hub.server.direct_link("leaf.test").is_some()
            && leaf.server.direct_link("hub.test").is_some()
        {
            linked = true;
            break;
        }
        if task.is_finished() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    if !linked {
        let outcome = tokio::time::timeout(Duration::from_secs(5), task)
            .await
            .expect("a refused handshake should end promptly")
            .unwrap();
        assert!(
            outcome.is_err(),
            "the dial ended without linking or failing"
        );
        return false;
    }
    assert!(leaf.server.squit_link("hub.test", "test").is_some());
    tokio::time::timeout(Duration::from_secs(5), task)
        .await
        .expect("SQUIT should end the link")
        .unwrap()
        .expect("a SQUIT is a clean link close");
    wait_for("the hub to drop the link", || {
        hub.server.direct_link("leaf.test").is_none()
    })
    .await;
    true
}

#[tokio::test]
async fn link_pins_rotate_through_an_explicit_overlap() {
    use tokio::net::TcpListener;

    let hub = LinkNode::new("hub.test", "1HB", "rotate");
    let leaf = LinkNode::new("leaf.test", "2LF", "rotate");
    let old = (leaf.tls_config(), leaf.fingerprint.clone());
    let new = leaf_identity(leaf.dir.path(), "new");
    let unknown = leaf_identity(leaf.dir.path(), "unknown");
    let block = |extra: &str| {
        format!(
            "[[links]]\nname = \"leaf.test\"\nfingerprint = \"{}\"\npassword = \"s3cret\"\n{extra}",
            old.1
        )
    };

    hub.write_config_and_rehash(&block(""));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let to_hub = ferrixd::config::LinkConfig {
        name: "hub.test".to_owned(),
        connect: Some((listener.local_addr().unwrap()).into()),
        fingerprint: hub.fingerprint.clone(),
        password: "s3cret".to_owned(),
        ..Default::default()
    };
    let hub_tls = ferrixd::tls::SharedServerTls::new(
        ferrixd::tls::build_server_config(&hub.tls_config()).unwrap(),
    );
    tokio::spawn(ferrixd::link::run_link_listener(
        listener,
        hub_tls,
        hub.server.clone(),
    ));
    let phase = |old_ok: bool, new_ok: bool| [(&old, old_ok), (&new, new_ok), (&unknown, false)];

    // Before the rotation: only the old pin.
    for ((identity, _), expected) in phase(true, false) {
        assert_eq!(
            link_handshake(&hub, &leaf, &to_hub, identity).await,
            expected,
            "before rotation"
        );
    }

    // During the transition: both pins, with an explicit end.
    let overlap = block(&format!(
        "next_fingerprint = \"{}\"\nrotation_ends = \"2999-01-01T00:00:00Z\"\n",
        new.1
    ));
    hub.write_config_and_rehash(&overlap);
    for ((identity, _), expected) in phase(true, true) {
        assert_eq!(
            link_handshake(&hub, &leaf, &to_hub, identity).await,
            expected,
            "during rotation"
        );
    }

    // An invalid REHASH (successor pin without an end; a malformed pin)
    // activates nothing: the overlap above stays in force.
    let path = hub.dir.path().join("ferrixd.toml");
    let valid = std::fs::read_to_string(&path).unwrap();
    for broken in [
        block(&format!("next_fingerprint = \"{}\"\n", new.1)),
        block("next_fingerprint = \"not-a-pin\"\nrotation_ends = \"2999-01-01T00:00:00Z\"\n"),
    ] {
        let text = valid.replace(&overlap, &broken);
        assert_ne!(text, valid);
        std::fs::write(&path, text).unwrap();
        assert!(hub.server.rehash().is_err());
    }
    for ((identity, _), expected) in phase(true, true) {
        assert_eq!(
            link_handshake(&hub, &leaf, &to_hub, identity).await,
            expected,
            "after a rejected REHASH"
        );
    }

    // After the transition ended: new handshakes need the new pin.
    hub.write_config_and_rehash(&block(&format!(
        "next_fingerprint = \"{}\"\nrotation_ends = 2000-01-01T00:00:00Z\n",
        new.1
    )));
    for ((identity, _), expected) in phase(false, true) {
        assert_eq!(
            link_handshake(&hub, &leaf, &to_hub, identity).await,
            expected,
            "after rotation"
        );
    }

    // The dialling side enforces the same rule on the hub's certificate.
    let hub_rotated_away = ferrixd::config::LinkConfig {
        fingerprint: hub.fingerprint.clone(),
        next_fingerprint: Some(unknown.1.clone()),
        rotation_ends_ms: Some(0),
        ..to_hub.clone()
    };
    assert!(!link_handshake(&hub, &leaf, &hub_rotated_away, &new.0).await);
}

// ---------------------------------------------------------------------------
// Passkeys (WebAuthn): ACCOUNT PASSKEY enrollment and SASL WEBAUTHN login.
// ---------------------------------------------------------------------------

mod passkey_support {
    use base64::Engine;
    use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
    use ring::rand::SystemRandom;
    use ring::signature::{ECDSA_P256_SHA256_ASN1_SIGNING, EcdsaKeyPair, KeyPair};
    use sha2::{Digest, Sha256};

    pub(super) const RP_ID: &str = "chat.test";
    pub(super) const ORIGIN: &str = "https://chat.test";

    fn head(major: u8, n: usize, out: &mut Vec<u8>) {
        let m = major << 5;
        if n < 24 {
            out.push(m | n as u8);
        } else if n < 256 {
            out.extend([m | 24, n as u8]);
        } else {
            out.push(m | 25);
            out.extend((n as u16).to_be_bytes());
        }
    }
    fn int(v: i64, out: &mut Vec<u8>) {
        if v >= 0 {
            head(0, v as usize, out);
        } else {
            head(1, (-1 - v) as usize, out);
        }
    }
    fn bytes(b: &[u8], out: &mut Vec<u8>) {
        head(2, b.len(), out);
        out.extend_from_slice(b);
    }
    fn text(t: &str, out: &mut Vec<u8>) {
        head(3, t.len(), out);
        out.extend_from_slice(t.as_bytes());
    }

    /// A software authenticator holding one ES256 credential.
    pub(super) struct Authenticator {
        pair: EcdsaKeyPair,
        pub(super) id: Vec<u8>,
        count: u32,
    }

    impl Authenticator {
        pub(super) fn new() -> Self {
            let rng = SystemRandom::new();
            let pkcs8 =
                EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, &rng).unwrap();
            let pair =
                EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, pkcs8.as_ref(), &rng)
                    .unwrap();
            Self {
                pair,
                id: b"soft-credential-1".to_vec(),
                count: 0,
            }
        }

        fn auth_data(&self, attested: bool) -> Vec<u8> {
            let mut out = Sha256::digest(RP_ID.as_bytes()).to_vec();
            out.push(if attested { 0x45 } else { 0x05 }); // UP | UV (| AT)
            out.extend(self.count.to_be_bytes());
            if attested {
                let point = self.pair.public_key().as_ref();
                out.extend([0u8; 16]);
                out.extend((self.id.len() as u16).to_be_bytes());
                out.extend_from_slice(&self.id);
                head(5, 5, &mut out);
                int(1, &mut out);
                int(2, &mut out);
                int(3, &mut out);
                int(-7, &mut out);
                int(-1, &mut out);
                int(1, &mut out);
                int(-2, &mut out);
                bytes(&point[1..33], &mut out);
                int(-3, &mut out);
                bytes(&point[33..65], &mut out);
            }
            out
        }

        fn client_data(kind: &str, challenge: &str) -> Vec<u8> {
            format!(r#"{{"type":"{kind}","challenge":"{challenge}","origin":"{ORIGIN}","crossOrigin":false}}"#)
                .into_bytes()
        }

        /// `clientDataJSON.attestationObject` (base64url), the `DATA` payload.
        pub(super) fn register(&self, challenge: &str) -> String {
            let mut att = Vec::new();
            head(5, 3, &mut att);
            text("fmt", &mut att);
            text("none", &mut att);
            text("attStmt", &mut att);
            head(5, 0, &mut att);
            text("authData", &mut att);
            bytes(&self.auth_data(true), &mut att);
            format!(
                "{}.{}",
                URL_SAFE_NO_PAD.encode(Self::client_data("webauthn.create", challenge)),
                URL_SAFE_NO_PAD.encode(att)
            )
        }

        /// The base64 SASL payload answering a `WEBAUTHN` challenge.
        pub(super) fn assert(&mut self, challenge: &str) -> String {
            self.count += 1;
            let cd = Self::client_data("webauthn.get", challenge);
            let auth = self.auth_data(false);
            let mut msg = auth.clone();
            msg.extend_from_slice(&Sha256::digest(&cd));
            let sig = self.pair.sign(&SystemRandom::new(), &msg).unwrap();
            let json = serde_json::json!({
                "id": URL_SAFE_NO_PAD.encode(&self.id),
                "clientDataJSON": URL_SAFE_NO_PAD.encode(&cd),
                "authenticatorData": URL_SAFE_NO_PAD.encode(&auth),
                "signature": URL_SAFE_NO_PAD.encode(sig.as_ref()),
            });
            STANDARD.encode(json.to_string())
        }
    }
}

fn passkey_context() -> ConnContext {
    let ctx = test_context();
    ctx.server
        .passkeys
        .set(Some(ferrixd::passkey::RelyingParty {
            id: passkey_support::RP_ID.to_owned(),
            name: "TestNet".to_owned(),
            origins: vec![passkey_support::ORIGIN.to_owned()],
            require_uv: true,
        }));
    ctx
}

/// Send a SASL payload in 400-byte lines (with a final `+` if needed).
async fn send_sasl_chunks(conn: &mut Conn, payload: &str) {
    for chunk in payload.as_bytes().chunks(400) {
        conn.send(&format!(
            "AUTHENTICATE {}",
            std::str::from_utf8(chunk).unwrap()
        ))
        .await;
    }
    if payload.len().is_multiple_of(400) {
        conn.send("AUTHENTICATE +").await;
    }
}

/// Read a (possibly chunked) server `AUTHENTICATE` payload.
async fn read_sasl_payload(conn: &mut Conn) -> Vec<u8> {
    let mut b64 = String::new();
    loop {
        let got = conn.expect("AUTHENTICATE").await;
        let line = got.lines().last().unwrap();
        let chunk = line.rsplit(' ').next().unwrap();
        if chunk != "+" {
            b64.push_str(chunk);
        }
        if chunk.len() < 400 {
            break;
        }
    }
    base64::engine::general_purpose::STANDARD
        .decode(b64)
        .unwrap()
}

async fn passkey_login(
    ctx: ConnContext,
    port: u16,
    auth: &mut passkey_support::Authenticator,
    user: Option<&str>,
) -> String {
    let mut b = Conn::spawn(ctx, port);
    b.send("CAP LS 302").await;
    let ls = b.expect(" LS :").await;
    assert!(ls.contains("WEBAUTHN"), "mechanism not advertised: {ls}");
    b.send("CAP REQ :sasl").await;
    b.expect("ACK").await;
    b.send("NICK bob").await;
    b.send("USER bob 0 * :B").await;
    b.send("AUTHENTICATE WEBAUTHN").await;
    b.expect("AUTHENTICATE +").await;
    match user {
        Some(u) => {
            b.send(&format!(
                "AUTHENTICATE {}",
                base64::engine::general_purpose::STANDARD.encode(u)
            ))
            .await
        }
        None => b.send("AUTHENTICATE +").await,
    }
    let request: serde_json::Value =
        serde_json::from_slice(&read_sasl_payload(&mut b).await).unwrap();
    assert_eq!(request["rpId"], passkey_support::RP_ID);
    assert_eq!(request["userVerification"], "required");
    let challenge = request["challenge"].as_str().unwrap().to_owned();
    if user == Some("alice") {
        assert_eq!(request["allowCredentials"].as_array().unwrap().len(), 1);
    }
    send_sasl_chunks(&mut b, &auth.assert(&challenge)).await;
    let mut out = String::new();
    loop {
        let got = b.expect(" 90").await;
        out.push_str(&got);
        if got.contains(" 903 ") || got.contains(" 904 ") {
            return out;
        }
    }
}

#[tokio::test]
async fn passkey_enrollment_and_webauthn_login() {
    let ctx = passkey_context();
    let mut a = Conn::spawn(ctx.clone(), 9701);
    a.register_caps("alice", "standard-replies").await;
    a.send("REGISTER * * s3cret").await;
    a.expect("REGISTER").await;

    a.send("ACCOUNT PASSKEY CHALLENGE").await;
    let note = a.expect("PASSKEY_CHALLENGE").await;
    let line = note.lines().last().unwrap();
    let words: Vec<&str> = line.split(' ').collect();
    let at = words
        .iter()
        .position(|w| *w == "PASSKEY_CHALLENGE")
        .unwrap();
    assert_eq!(words[at + 1], "alice");
    let challenge = words[at + 2].to_owned();
    assert_eq!(words[at + 3], passkey_support::RP_ID);

    let mut auth = passkey_support::Authenticator::new();
    let payload = auth.register(&challenge);
    for chunk in payload.as_bytes().chunks(400) {
        a.send(&format!(
            "ACCOUNT PASSKEY DATA {}",
            std::str::from_utf8(chunk).unwrap()
        ))
        .await;
    }
    a.send("ACCOUNT PASSKEY ADD :My laptop").await;
    let added = a.expect("PASSKEY_").await;
    assert!(
        added.contains("PASSKEY_ADDED"),
        "enrollment failed: {added}"
    );

    a.send("ACCOUNT PASSKEY LIST").await;
    let list = a.expect("PASSKEY_END").await;
    assert!(
        list.contains("ES256") && list.contains("My laptop"),
        "LIST: {list}"
    );

    // Named-account login.
    let ok = passkey_login(ctx.clone(), 9702, &mut auth, Some("alice")).await;
    assert!(
        ok.contains(" 900 ") && ok.contains("alice") && ok.contains(" 903 "),
        "login: {ok}"
    );
    // Usernameless (discoverable) login.
    let ok = passkey_login(ctx.clone(), 9703, &mut auth, None).await;
    assert!(ok.contains(" 903 "), "discoverable login: {ok}");
    // Another account's name with alice's passkey is refused.
    ctx.server
        .accounts
        .register("carol", pw("pw"), None, None)
        .unwrap();
    let bad = passkey_login(ctx.clone(), 9704, &mut auth, Some("carol")).await;
    assert!(
        bad.contains(" 904 "),
        "cross-account login must fail: {bad}"
    );
}

#[tokio::test]
async fn passkey_rename_must_fit_the_sync_line() {
    let ctx = passkey_context();
    let mut a = Conn::spawn(ctx.clone(), 9706);
    a.register_caps("alice", "standard-replies").await;
    a.send("REGISTER * * s3cret").await;
    a.expect("REGISTER").await;
    a.send("ACCOUNT PASSKEY CHALLENGE").await;
    let note = a.expect("PASSKEY_CHALLENGE").await;
    let line = note.lines().last().unwrap();
    let words: Vec<&str> = line.split(' ').collect();
    let at = words
        .iter()
        .position(|w| *w == "PASSKEY_CHALLENGE")
        .unwrap();
    let challenge = words[at + 2].to_owned();
    let auth = passkey_support::Authenticator::new();
    let payload = auth.register(&challenge);
    for chunk in payload.as_bytes().chunks(400) {
        a.send(&format!(
            "ACCOUNT PASSKEY DATA {}",
            std::str::from_utf8(chunk).unwrap()
        ))
        .await;
    }
    a.send("ACCOUNT PASSKEY ADD :My laptop").await;
    let added = a.expect("PASSKEY_").await;
    assert!(
        added.contains("PASSKEY_ADDED"),
        "enrollment failed: {added}"
    );

    // Fill the record until a few bytes short of the SACCT line limit.
    ctx.server.accounts.update_managed("alice", |r| {
        let mut filler = r.passkeys[0].clone();
        filler.name = String::new();
        for n in 0u8.. {
            filler.id = vec![0xA0, n];
            filler.public_key = vec![7; 1000];
            r.passkeys.push(filler.clone());
            if !ferrixd::account::fits_sync_line(r) {
                while !ferrixd::account::fits_sync_line(r) {
                    r.passkeys.last_mut().unwrap().public_key.pop();
                }
                break;
            }
        }
    });

    a.send("ACCOUNT PASSKEY LIST").await;
    let list = a.expect("PASSKEY_END").await;
    let row = list
        .lines()
        .find(|l| l.contains("My laptop"))
        .expect("LIST shows the passkey");
    let words: Vec<&str> = row.split(' ').collect();
    let at = words.iter().position(|w| *w == "PASSKEY").unwrap();
    let id = words[at + 2].to_owned();
    let long = "\u{1F600}".repeat(64);
    a.send(&format!("ACCOUNT PASSKEY RENAME {id} :{long}"))
        .await;
    let refused = a.expect("PASSKEY_").await;
    assert!(
        refused.contains("FAIL ACCOUNT PASSKEY_TOO_LONG"),
        "an oversized rename must fail: {refused}"
    );
    let (keys, _) = ctx.server.accounts.passkeys("alice");
    assert_eq!(keys[0].name, "My laptop", "the old name stays");

    // A rename that fits still works.
    a.send(&format!("ACCOUNT PASSKEY RENAME {id} :Work")).await;
    let renamed = a.expect("PASSKEY_").await;
    assert!(renamed.contains("PASSKEY_RENAMED"), "rename: {renamed}");
}

#[tokio::test]
async fn passkey_registration_rejects_a_wrong_challenge() {
    let ctx = passkey_context();
    let mut a = Conn::spawn(ctx, 9711);
    a.register_caps("alice", "standard-replies").await;
    a.send("REGISTER * * s3cret").await;
    a.expect("REGISTER").await;
    a.send("ACCOUNT PASSKEY CHALLENGE").await;
    a.expect("PASSKEY_CHALLENGE").await;
    let auth = passkey_support::Authenticator::new();
    let payload = auth.register("bm90LXRoZS1jaGFsbGVuZ2U");
    for chunk in payload.as_bytes().chunks(400) {
        a.send(&format!(
            "ACCOUNT PASSKEY DATA {}",
            std::str::from_utf8(chunk).unwrap()
        ))
        .await;
    }
    a.send("ACCOUNT PASSKEY ADD :x").await;
    let reply = a.expect("PASSKEY_").await;
    assert!(reply.contains("PASSKEY_INVALID"), "{reply}");
}

#[tokio::test]
async fn webauthn_is_not_offered_without_passkeys() {
    let mut b = Conn::spawn(test_context(), 9721);
    b.send("CAP LS 302").await;
    let ls = b.expect(" LS :").await;
    assert!(!ls.contains("WEBAUTHN"), "{ls}");
}

#[tokio::test]
async fn profile_follows_the_account_across_sessions() {
    let ctx = test_context();
    let mut a = Conn::spawn(ctx.clone(), 9731);
    a.register_caps("alice", "draft/metadata-2 standard-replies")
        .await;
    a.send("METADATA * SET pronouns :she/her").await; // before login: kept
    a.expect("761").await;
    a.send(&format!("REGISTER * * {}", pw("s3cret"))).await;
    a.expect("REGISTER").await;
    a.send("METADATA * SET display-name :Alice Liddell").await;
    a.expect("761").await;
    a.send("METADATA * SET color :red").await;
    assert!(a.expect("FAIL").await.contains("VALUE_INVALID"));

    // A watcher sharing a channel sees the profile on JOIN.
    let mut w = Conn::spawn(ctx.clone(), 9732);
    w.register_caps("watch", "draft/metadata-2").await;
    w.send("METADATA * SUB display-name pronouns").await;
    w.expect("770").await;
    a.send("JOIN #tea").await;
    a.expect("366").await;
    w.send("JOIN #tea").await;
    let joined = w.expect("366").await + &w.sync().await;
    assert!(
        joined.contains("METADATA alice display-name * :Alice Liddell"),
        "{joined}"
    );

    // A new session logging in gets the stored profile back.
    let mut b = Conn::spawn(ctx.clone(), 9733);
    b.send("CAP REQ :sasl draft/metadata-2").await;
    b.expect("ACK").await;
    b.send("NICK alice2").await;
    b.send("USER a 0 * :A").await;
    b.send("AUTHENTICATE PLAIN").await;
    b.expect("AUTHENTICATE +").await;
    b.send(&format!(
        "AUTHENTICATE {}",
        plain_payload("alice", pw("s3cret"))
    ))
    .await;
    b.expect("903").await;
    b.send("CAP END").await;
    b.expect("001").await;
    b.send("METADATA * GET pronouns display-name").await;
    let got = b.expect("761").await + &b.sync().await;
    assert!(
        got.contains("she/her") && got.contains("Alice Liddell"),
        "{got}"
    );
    w.send("WHOIS alice2").await;
    let whois = w.expect("318").await;
    assert!(
        whois.contains("pronouns: she/her") && whois.contains("display name: Alice Liddell"),
        "{whois}"
    );
}

#[tokio::test]
async fn metadata_clear_removes_the_profile_from_the_account() {
    async fn login(ctx: &ConnContext, port: u16, nick: &str) -> Conn {
        let mut c = Conn::spawn(ctx.clone(), port);
        c.send("CAP REQ :sasl draft/metadata-2 standard-replies")
            .await;
        c.expect("ACK").await;
        c.send(&format!("NICK {nick}")).await;
        c.send("USER a 0 * :A").await;
        c.send("AUTHENTICATE PLAIN").await;
        c.expect("AUTHENTICATE +").await;
        c.send(&format!(
            "AUTHENTICATE {}",
            plain_payload("alice", pw("s3cret"))
        ))
        .await;
        c.expect("903").await;
        c.send("CAP END").await;
        c.expect("001").await;
        c
    }

    let ctx = test_context();
    let mut a = Conn::spawn(ctx.clone(), 9734);
    a.register_caps("alice", "draft/metadata-2 standard-replies")
        .await;
    a.send(&format!("REGISTER * * {}", pw("s3cret"))).await;
    a.expect("REGISTER").await;
    a.send("METADATA * SET display-name :Alice Liddell").await;
    a.expect("761").await;
    a.send("METADATA * SET pronouns :she/her").await;
    a.expect("761").await;

    // A second session of the account has the profile.
    let mut b = login(&ctx, 9735, "alice2").await;
    b.send("METADATA * GET display-name").await;
    assert!(b.expect("761").await.contains("Alice Liddell"));

    a.send("METADATA * CLEAR").await;
    a.expect(" 766 ").await; // RPL_KEYNOTSET per cleared key

    // Cleared on the account's other session …
    b.send("METADATA * GET display-name").await;
    let got = b.expect(" 766 ").await; // RPL_KEYNOTSET
    assert!(!got.contains("FAIL"), "{got}");
    // … and on the account: a new login does not bring it back.
    let mut c = login(&ctx, 9736, "alice3").await;
    c.send("METADATA * GET pronouns").await;
    let got = c.expect(" 766 ").await; // RPL_KEYNOTSET
    assert!(!got.contains("FAIL"), "{got}");
}

/// Log in to `account` with SASL PLAIN while registering `nick`.
async fn sasl_login(ctx: &ConnContext, port: u16, nick: &str, account: &str) -> Conn {
    let mut c = Conn::spawn(ctx.clone(), port);
    c.send("CAP REQ :sasl draft/metadata-2 standard-replies")
        .await;
    c.expect("ACK").await;
    c.send(&format!("NICK {nick}")).await;
    c.send("USER a 0 * :A").await;
    c.send("AUTHENTICATE PLAIN").await;
    c.expect("AUTHENTICATE +").await;
    c.send(&format!(
        "AUTHENTICATE {}",
        plain_payload(account, pw("s3cret"))
    ))
    .await;
    c.expect("903").await;
    c.send("CAP END").await;
    c.expect("001").await;
    c
}

#[tokio::test]
async fn quiet_channels_do_not_carry_user_metadata() {
    let ctx = test_context_with_oper("root", pw("pw"));
    let mut a = Conn::spawn(ctx.clone(), 9003);
    a.register_caps("alice", "draft/metadata-2").await;
    a.send(&format!("OPER root {}", pw("pw"))).await;
    a.expect("381").await;
    a.send("JOIN #q").await;
    a.expect("366").await;
    a.send("MODE #q +q").await;
    a.expect("MODE #q +q").await;
    a.send("METADATA * SET pronouns :she/her").await;
    a.expect("761").await;

    let mut b = Conn::spawn(ctx.clone(), 9004);
    b.register_caps("bob", "draft/metadata-2").await;
    b.send("METADATA * SUB pronouns").await;
    b.expect("770").await;
    b.send("JOIN #q").await;
    b.expect("366").await;
    a.send("METADATA * SET pronouns :they/them").await;
    a.expect("761").await;
    let seen = b.sync().await;
    assert!(
        !seen.contains("METADATA alice"),
        "quiet metadata leaked: {seen}"
    );
}

#[tokio::test]
async fn reauthentication_does_not_copy_a_profile_between_accounts() {
    let ctx = test_context();
    let mut a = Conn::spawn(ctx.clone(), 9005);
    a.register_caps("anna", "draft/metadata-2 standard-replies")
        .await;
    a.send(&format!("REGISTER * * {}", pw("s3cret"))).await;
    a.expect("REGISTER").await;
    a.send("METADATA * SET pronouns :she/her").await;
    a.expect("761").await;
    let mut b = Conn::spawn(ctx.clone(), 9006);
    b.register_caps("bert", "standard-replies").await;
    b.send(&format!("REGISTER * * {}", pw("s3cret"))).await;
    b.expect("REGISTER").await;

    // Logged in as anna, then switch to bert.
    let mut x = sasl_login(&ctx, 9007, "xavier", "anna").await;
    x.send("METADATA * GET pronouns").await;
    assert!(x.expect("761").await.contains("she/her"));
    x.send("AUTHENTICATE PLAIN").await;
    x.expect("AUTHENTICATE +").await;
    x.send(&format!(
        "AUTHENTICATE {}",
        plain_payload("bert", pw("s3cret"))
    ))
    .await;
    x.expect("903").await;
    x.send("METADATA * GET pronouns").await;
    let got = x.expect(" 766 ").await; // RPL_KEYNOTSET
    assert!(!got.contains("FAIL"), "{got}");

    // bert's account did not get anna's pronouns.
    let mut y = sasl_login(&ctx, 9008, "yvonne", "bert").await;
    y.send("METADATA * GET pronouns").await;
    let got = y.expect(" 766 ").await; // RPL_KEYNOTSET
    assert!(!got.contains("FAIL"), "{got}");
}

#[tokio::test]
async fn profile_keys_do_not_count_against_the_metadata_limit() {
    let ctx = test_context();
    let mut a = Conn::spawn(ctx.clone(), 9009);
    a.register_caps("pia", "draft/metadata-2 standard-replies")
        .await;
    a.send(&format!("REGISTER * * {}", pw("s3cret"))).await;
    a.expect("REGISTER").await;
    a.send("METADATA * SET display-name :Pia").await;
    a.expect("761").await;

    // A guest at the key limit still gets the profile at login.
    let mut g = Conn::spawn(ctx.clone(), 9010);
    g.register_caps("guest", "sasl draft/metadata-2 standard-replies")
        .await;
    for i in 0..20 {
        g.send(&format!("METADATA * SET k{i} v")).await;
        g.expect("761").await;
    }
    g.send("METADATA * SET k20 v").await;
    let got = g.expect("FAIL").await;
    assert!(got.contains("LIMIT_REACHED"), "{got}");
    g.send("AUTHENTICATE PLAIN").await;
    g.expect("AUTHENTICATE +").await;
    g.send(&format!(
        "AUTHENTICATE {}",
        plain_payload("pia", pw("s3cret"))
    ))
    .await;
    g.expect("903").await;
    g.send("METADATA * GET display-name").await;
    assert!(g.expect("761").await.contains("Pia"));
}

#[tokio::test]
async fn profile_limits_count_characters_not_bytes() {
    let ctx = test_context();
    let mut a = Conn::spawn(ctx.clone(), 9013);
    a.register_caps("emoji", "draft/metadata-2 standard-replies")
        .await;
    // 101 four-byte characters: within the 300-character bio limit.
    let bio = "\u{1F600}".repeat(101);
    a.send(&format!("METADATA * SET bio :{bio}")).await;
    assert!(a.expect("761").await.contains(&bio));
    let long = "a".repeat(301);
    a.send(&format!("METADATA * SET bio :{long}")).await;
    assert!(a.expect("FAIL").await.contains("VALUE_INVALID"));
    // Other keys keep their byte limit.
    let wide = "\u{1F600}".repeat(80);
    a.send(&format!("METADATA * SET note :{wide}")).await;
    assert!(a.expect("FAIL").await.contains("VALUE_INVALID"));
}

#[tokio::test]
async fn profile_saves_stay_on_the_registration_the_session_logged_in_to() {
    let ctx = test_context();
    let mut a = Conn::spawn(ctx.clone(), 9014);
    a.register_caps("alice", "draft/metadata-2 standard-replies")
        .await;
    a.send(&format!("REGISTER * * {}", pw("s3cret"))).await;
    a.expect("REGISTER").await;
    a.send("METADATA * SET status :mine").await;
    assert!(a.expect("761").await.contains("mine"));

    // A linked server dropped alice and registered her again: a newer
    // record of another registration replaces ours while we are logged in.
    let mut other = ctx.server.accounts.record("alice").unwrap();
    other.id = other.id.map(|id| id ^ 1);
    other.created_ms += 1_000;
    other.updated_ms += 1_000;
    other.profile = [("status".to_owned(), "theirs".to_owned())].into();
    other.verified = true;
    // Only the record: her logout is still on its way to the connection.
    assert!(ctx.server.accounts.apply_record(other, true));

    a.send("METADATA * SET status :changed").await;
    let refused = a.expect("FAIL").await;
    assert!(
        refused.contains("FAIL METADATA TEMPORARILY_UNAVAILABLE * status :"),
        "a save to another registration must fail: {refused}"
    );
    assert_eq!(
        ctx.server
            .accounts
            .profile("alice")
            .get("status")
            .map(String::as_str),
        Some("theirs"),
        "the new registration's profile is untouched"
    );
    // Nor can it clear that profile; its own metadata stays as it was.
    a.send("METADATA * CLEAR").await;
    let refused = a.expect("FAIL").await;
    assert!(refused.contains("TEMPORARILY_UNAVAILABLE"), "{refused}");
    assert_eq!(
        ctx.server
            .accounts
            .profile("alice")
            .get("status")
            .map(String::as_str),
        Some("theirs")
    );
    a.send("METADATA * GET status").await;
    assert!(a.expect("761").await.contains("mine"));

    // A login to the new registration saves its own profile; the old
    // session is not handed it.
    let mut b = Conn::spawn(ctx.clone(), 9015);
    b.send("CAP REQ :sasl draft/metadata-2 standard-replies")
        .await;
    b.expect("ACK").await;
    b.send("NICK alice2").await;
    b.send("USER a 0 * :A").await;
    b.send("AUTHENTICATE PLAIN").await;
    b.expect("AUTHENTICATE +").await;
    b.send(&format!(
        "AUTHENTICATE {}",
        plain_payload("alice", pw("s3cret"))
    ))
    .await;
    b.expect("903").await;
    b.send("CAP END").await;
    b.expect("001").await;
    b.send("METADATA * SET status :newer").await;
    assert!(b.expect("761").await.contains("newer"));
    a.send("METADATA * GET status").await;
    let kept = a.expect("761").await;
    assert!(
        kept.contains("mine") && !kept.contains("newer"),
        "the old session keeps its own profile: {kept}"
    );
}

#[tokio::test]
async fn channel_metadata_counts_profile_keys_against_the_limit() {
    let ctx = test_context();
    let mut a = Conn::spawn(ctx.clone(), 9011);
    a.register_caps("chanop", "draft/metadata-2 standard-replies")
        .await;
    a.send("JOIN #meta").await;
    a.expect("366").await;
    for i in 0..20 {
        a.send(&format!("METADATA #meta SET k{i} v")).await;
        a.expect("761").await;
    }
    a.send("METADATA #meta SET pronouns :x").await;
    let got = a.expect("FAIL").await;
    assert!(got.contains("LIMIT_REACHED"), "{got}");
}

#[tokio::test]
async fn account_token_reaches_clients_without_standard_replies() {
    let ctx = test_context();
    let mut a = Conn::spawn(ctx.clone(), 9012);
    a.register("plain").await;
    a.send("REGISTER * * s3cret").await;
    a.expect("REGISTER").await;
    a.send("ACCOUNT TOKEN").await;
    let notice = a.expect("Upload token for plain").await;
    assert!(notice.contains("NOTICE"), "{notice}");
    assert!(
        notice.split(' ').any(|w| w.len() >= 32
            && w.bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')),
        "no token in {notice}"
    );
}

#[tokio::test]
async fn account_token_needs_a_login_and_names_the_account() {
    let ctx = test_context();
    let mut a = Conn::spawn(ctx.clone(), 9741);
    a.register_caps("tok", "standard-replies").await;
    a.send("ACCOUNT TOKEN").await;
    assert!(a.expect("FAIL").await.contains("ACCOUNT_REQUIRED"));
    a.send("REGISTER * * s3cret").await;
    a.expect("REGISTER").await;
    a.send("ACCOUNT TOKEN").await;
    let note = a.expect("NOTE ACCOUNT TOKEN").await;
    let parts: Vec<&str> = note.split(' ').collect();
    let at = parts.iter().position(|p| *p == "TOKEN").unwrap();
    assert_eq!(parts[at + 1], "tok", "{note}");
    assert!(parts[at + 2].len() >= 32, "{note}");
    let expires: u64 = parts[at + 3].parse().unwrap();
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    assert!(
        expires > now + 11 * 3600 && expires <= now + 12 * 3600 + 5,
        "{note}"
    );
}

#[tokio::test]
async fn webpush_registers_and_pushes_dms_and_mentions_only() {
    use base64::Engine as _;
    let ctx = multiclient_context(true, false);
    ctx.server
        .webpush
        .set_config(ferrixd::config::WebPushConfig {
            enabled: true,
            ..Default::default()
        });
    ctx.server.ensure_vapid();
    let vapid = ctx.server.webpush.vapid().unwrap().public_key().to_owned();
    let b64 = |b: &[u8]| base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(b);
    // A real P-256 point, so encryption gets as far as the network.
    let rng = ring::rand::SystemRandom::new();
    let ua = ring::agreement::EphemeralPrivateKey::generate(&ring::agreement::ECDH_P256, &rng)
        .unwrap()
        .compute_public_key()
        .unwrap();
    let keys = format!("p256dh={};auth={}", b64(ua.as_ref()), b64(&[5; 16]));

    let mut a = Conn::spawn(ctx.clone(), 9930);
    a.send("CAP LS 302").await;
    let ls = a.expect(" LS :").await;
    assert!(
        ls.contains("draft/webpush") && ls.contains("soju.im/webpush"),
        "{ls}"
    );
    // Both names fit: the list continues over lines within the limit.
    assert!(ls.lines().all(|l| l.len() + 2 <= 512), "{ls}");
    a.send("CAP REQ :sasl standard-replies soju.im/webpush")
        .await;
    a.expect("ACK").await;
    a.send("AUTHENTICATE PLAIN").await;
    a.expect("AUTHENTICATE +").await;
    a.send(&format!(
        "AUTHENTICATE {}",
        plain_payload("alice", pw("pw"))
    ))
    .await;
    a.expect("903").await;
    a.send("NICK alice").await;
    a.send("USER alice 0 * :alice").await;
    a.send("CAP END").await;
    let isupport = a.expect(" 422 ").await;
    assert!(isupport.contains(&format!("VAPID={vapid}")), "{isupport}");
    a.send("JOIN #room").await;
    a.expect("366").await;

    // Only https endpoints, only well-formed keys.
    a.send(&format!("WEBPUSH REGISTER http://push.example/x {keys}"))
        .await;
    a.expect("FAIL WEBPUSH INVALID_PARAMS REGISTER http://push.example/x")
        .await;
    a.send("WEBPUSH REGISTER https://push.example/x p256dh=AAAA;auth=BBBB")
        .await;
    a.expect("FAIL WEBPUSH INVALID_PARAMS REGISTER").await;
    // A loopback endpoint registers (the address is checked when pushing).
    let endpoint = "https://127.0.0.1:9/push/alice";
    a.send(&format!("WEBPUSH REGISTER {endpoint} {keys}")).await;
    let ok = a.expect("WEBPUSH REGISTER").await;
    assert!(ok.contains(&format!("WEBPUSH REGISTER {endpoint}")), "{ok}");
    assert_eq!(ctx.server.webpush.subscriptions("alice").len(), 1);

    let mut bob = Conn::spawn(ctx.clone(), 9931);
    bob.register_caps("bob", "standard-replies").await;
    bob.send("WEBPUSH REGISTER https://push.example/b").await;
    bob.expect("FAIL WEBPUSH INVALID_PARAMS REGISTER").await;
    bob.send(&format!("WEBPUSH REGISTER https://push.example/b {keys}"))
        .await;
    bob.expect("FAIL WEBPUSH ACCOUNT_REQUIRED").await;
    bob.send("JOIN #room").await;
    bob.expect("366").await;

    // alice closes her tab; her always-on user stays.
    a.send("QUIT :closed").await;
    a.expect("ERROR").await;

    let pushes = |ctx: &ConnContext| {
        ["delivered", "gone", "failed"]
            .iter()
            .map(|o| ctx.server.metrics.labelled.get("webpush_total", o))
            .sum::<u64>()
    };
    // Deliveries run on their own tasks: wait (bounded) until the counter
    // reaches the expected value, then make sure it stays there.
    let settle = |ctx: ConnContext, expected: u64| async move {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while pushes(&ctx) < expected && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    };

    // Channel chatter without her nick: no push.
    bob.send("PRIVMSG #room :just talking").await;
    bob.send("PRIVMSG #room :\u{1}PING 1\u{1}").await;
    bob.send("NOTICE alice :a notice").await;
    settle(ctx.clone(), 0).await;
    assert_eq!(pushes(&ctx), 0);

    // A mention and a direct message each push; the loopback endpoint is
    // refused at connect time (no SSRF), which counts as a failed push.
    bob.send("PRIVMSG #room :alice: are you there?").await;
    settle(ctx.clone(), 1).await;
    assert_eq!(pushes(&ctx), 1);
    bob.send("PRIVMSG alice :ping").await;
    settle(ctx.clone(), 2).await;
    assert_eq!(pushes(&ctx), 2);
    assert_eq!(
        ctx.server.metrics.labelled.get("webpush_total", "failed"),
        2
    );

    // UNREGISTER removes it (and is silent for unknown endpoints).
    let mut a2 = Conn::spawn(ctx.clone(), 9932);
    sasl_register_caps(&mut a2, "alice", pw("pw"), "standard-replies").await;
    a2.send(&format!("WEBPUSH UNREGISTER {endpoint}")).await;
    a2.expect(&format!("WEBPUSH UNREGISTER {endpoint}")).await;
    a2.send("WEBPUSH UNREGISTER https://push.example/unknown")
        .await;
    a2.expect("WEBPUSH UNREGISTER https://push.example/unknown")
        .await;
    assert!(ctx.server.webpush.subscriptions("alice").is_empty());
    bob.send("PRIVMSG alice :again").await;
    settle(ctx.clone(), 2).await;
    assert_eq!(pushes(&ctx), 2);

    // A fresh subscription made for another account of the same name (a
    // self-managed one this configured account replaced) is never used.
    ctx.server.webpush.restore(
        "alice",
        ferrixd::webpush::Subscription {
            endpoint: "https://push.example/stale".to_owned(),
            p256dh: ua.as_ref().to_vec(),
            auth: vec![5; 16],
            updated_ms: ferrixd::state::now_millis(),
            account_created: 12_345.into(),
        },
    );
    bob.send("PRIVMSG alice :stale?").await;
    settle(ctx.clone(), 2).await;
    assert_eq!(pushes(&ctx), 2);

    // For a self-managed account, a subscription stamped with another
    // incarnation is removed; one it registers itself carries its stamp.
    ctx.server
        .accounts
        .register("dave", pw("pw"), None, None)
        .unwrap();
    let created = ctx.server.accounts.info("dave").unwrap().key;
    ctx.server.webpush.restore(
        "dave",
        ferrixd::webpush::Subscription {
            endpoint: "https://push.example/old-dave".to_owned(),
            p256dh: ua.as_ref().to_vec(),
            auth: vec![5; 16],
            updated_ms: ferrixd::state::now_millis(),
            account_created: (created.get() - 1).into(),
        },
    );
    let mut dave = Conn::spawn(ctx.clone(), 9934);
    sasl_register_caps(&mut dave, "dave", pw("pw"), "standard-replies").await;
    bob.send("PRIVMSG dave :hello").await;
    settle(ctx.clone(), 2).await;
    assert_eq!(pushes(&ctx), 2);
    assert!(ctx.server.webpush.subscriptions("dave").is_empty());
    let dave_endpoint = "https://127.0.0.1:9/push/dave";
    dave.send(&format!("WEBPUSH REGISTER {dave_endpoint} {keys}"))
        .await;
    dave.expect(&format!("WEBPUSH REGISTER {dave_endpoint}"))
        .await;
    let subs = ctx.server.webpush.subscriptions("dave");
    assert_eq!(subs.len(), 1);
    assert_eq!(subs[0].account_created, created);

    // A multiline message is one push, not one per line.
    let mut erin = Conn::spawn(ctx.clone(), 9935);
    erin.register_caps("erin", "draft/multiline batch").await;
    erin.send("BATCH +ml draft/multiline dave").await;
    for line in ["one", "two", "three"] {
        erin.send(&format!("@batch=ml PRIVMSG dave :{line}")).await;
    }
    erin.send("BATCH -ml").await;
    dave.expect("three").await;
    settle(ctx.clone(), 3).await;
    assert_eq!(pushes(&ctx), 3);

    // In a channel, a batch's mentions are matched once, on the whole text:
    // a nick split over concatenated lines counts, a concatenation that
    // makes a longer word does not.
    dave.send("JOIN #ml").await;
    dave.expect("366").await;
    erin.send("JOIN #ml").await;
    erin.expect("366").await;
    erin.send("BATCH +c1 draft/multiline #ml").await;
    erin.send("@batch=c1 PRIVMSG #ml :hey da").await;
    erin.send("@batch=c1;draft/multiline-concat PRIVMSG #ml :ve, look")
        .await;
    erin.send("@batch=c1 PRIVMSG #ml :and dave again").await;
    erin.send("BATCH -c1").await;
    dave.expect("and dave again").await;
    settle(ctx.clone(), 4).await;
    assert_eq!(pushes(&ctx), 4, "one push for the whole batch");
    erin.send("BATCH +c2 draft/multiline #ml").await;
    erin.send("@batch=c2 PRIVMSG #ml :dave").await;
    erin.send("@batch=c2;draft/multiline-concat PRIVMSG #ml :x is a word")
        .await;
    erin.send("BATCH -c2").await;
    dave.expect("x is a word").await;
    settle(ctx.clone(), 4).await;
    assert_eq!(pushes(&ctx), 4, "davex is not dave");
    // A blank line between two fragments keeps them apart.
    erin.send("BATCH +c3 draft/multiline #ml").await;
    erin.send("@batch=c3 PRIVMSG #ml :da").await;
    erin.send("@batch=c3 PRIVMSG #ml :").await;
    erin.send("@batch=c3;draft/multiline-concat PRIVMSG #ml :ve split")
        .await;
    erin.send("BATCH -c3").await;
    dave.expect("ve split").await;
    settle(ctx.clone(), 4).await;
    assert_eq!(pushes(&ctx), 4, "da / blank / ve is not dave");

    // An unknown subcommand is echoed only as one token.
    dave.send("WEBPUSH :foo bar").await;
    let fail = dave.expect("Unknown WEBPUSH subcommand").await;
    assert!(fail.contains("INVALID_PARAMS * *"), "{fail}");

    // An endpoint too long to echo within a reply line is not echoed
    // (nor accepted): every reply stays within 512 bytes.
    let long = format!("https://push.example/{}", "e".repeat(460));
    dave.send(&format!("WEBPUSH UNREGISTER {long}")).await;
    let fail = dave
        .expect("FAIL WEBPUSH INVALID_PARAMS UNREGISTER *")
        .await;
    assert!(fail.len() + 2 <= 512, "{fail}");

    // FAIL is structured even without standard-replies.
    let mut carol = Conn::spawn(ctx.clone(), 9933);
    carol.register("carol").await;
    carol.send("WEBPUSH REGISTER https://push.example/c").await;
    carol.expect("FAIL WEBPUSH INVALID_PARAMS REGISTER").await;

    // Switched off and on live: connected clients learn the key's fate.
    let before = ctx.server.offered_caps();
    ctx.server
        .webpush
        .set_config(ferrixd::config::WebPushConfig::default());
    ctx.server.announce_cap_changes(&before);
    bob.expect(" 005 bob -VAPID ").await;
    let before = ctx.server.offered_caps();
    ctx.server
        .webpush
        .set_config(ferrixd::config::WebPushConfig {
            enabled: true,
            ..Default::default()
        });
    ctx.server.announce_cap_changes(&before);
    bob.expect(&format!(" 005 bob VAPID={vapid} ")).await;
}

#[tokio::test]
async fn a_guests_dms_do_not_pass_to_the_next_holder_of_its_nick() {
    let ctx = test_context();
    let mut alice = Conn::spawn(ctx.clone(), 9911);
    let mut bob = Conn::spawn(ctx.clone(), 9912);
    alice.register("alice").await;
    bob.register_caps("bob", "batch draft/chathistory message-tags server-time")
        .await;
    bob.send("PRIVMSG alice :my secret is 1234").await;
    alice.expect("my secret").await;
    alice.send("PRIVMSG bob :got it, bob").await;
    bob.expect("got it").await;
    // The guest's own history holds both messages (so their absence for
    // the next holder of the nick below means something).
    bob.send("CHATHISTORY LATEST alice * 10").await;
    let own = bob.expect("BATCH -").await;
    assert!(own.contains("my secret") && own.contains("got it"), "{own}");
    bob.send("QUIT").await;
    bob.expect("ERROR").await;
    tokio::time::sleep(Duration::from_millis(100)).await;

    let mut mallory = Conn::spawn(ctx.clone(), 9913);
    mallory
        .register_caps("bob", "batch draft/chathistory message-tags server-time")
        .await;
    mallory.send("CHATHISTORY LATEST alice * 10").await;
    let hist = mallory.expect("BATCH -").await;
    assert!(
        !hist.contains("secret"),
        "a new bob read the old bob's DMs: {hist}"
    );
    assert!(!hist.contains("got it"), "{hist}");
}

#[tokio::test]
async fn repeated_sasl_failures_close_the_connection_and_lock_the_source_out() {
    let ctx = test_context_with_account("victim", pw("correct horse"));
    let mut c = Conn::spawn_from(ctx.clone(), "192.0.2.50:1000", false);
    c.send("CAP REQ :sasl").await;
    c.expect("ACK").await;
    for i in 0..3 {
        c.send("AUTHENTICATE PLAIN").await;
        c.expect("AUTHENTICATE +").await;
        c.send(&format!(
            "AUTHENTICATE {}",
            plain_payload("victim", &format!("guess{i}"))
        ))
        .await;
        c.expect("904").await;
    }
    c.expect("ERROR").await;

    // Reconnecting does not reset the count for the source network.
    for _ in 0..7 {
        ctx.server
            .auth_throttle
            .record_failure("192.0.2.50".parse().unwrap());
    }
    let mut again = Conn::spawn_from(ctx.clone(), "192.0.2.50:1001", false);
    again.send("CAP REQ :sasl").await;
    again.expect("ACK").await;
    again.send("AUTHENTICATE PLAIN").await;
    let refused = again.expect("904").await;
    assert!(refused.contains("Too many failed"), "{refused}");
}

#[tokio::test]
async fn login_tokens_log_in_until_revoked_and_never_change_the_password() {
    let ctx = test_context();
    let mut a = Conn::spawn(ctx.clone(), 9960);
    a.register_caps("alice", "standard-replies").await;
    a.send("REGISTER * * pw1").await;
    a.expect("REGISTER SUCCESS alice").await;

    let issue = |line: &str| -> String {
        line.lines()
            .find(|l| l.contains("NOTE ACCOUNT LOGINTOKEN alice"))
            .and_then(|l| l.split_whitespace().nth(5))
            .unwrap()
            .to_owned()
    };
    a.send("ACCOUNT LOGINTOKEN").await;
    let token = issue(&a.expect("LOGINTOKEN").await);
    assert!(token.starts_with("fxlt1."), "{token}");
    // Only the hash is kept.
    let record = ctx.server.accounts.record("alice").unwrap();
    assert_eq!(record.login_tokens.len(), 1);
    assert_ne!(record.login_tokens[0].hash, token);

    // The token logs in as the SASL PLAIN password.
    let mut b = Conn::spawn_from(ctx.clone(), "192.0.2.61:1", false);
    sasl_register(&mut b, "alice", &token, "alice2").await;
    // …but is not the current password for self-service changes.
    b.send("CAP REQ :standard-replies").await;
    b.expect("ACK").await;
    b.send(&format!("ACCOUNT PASSWORD {token} hijacked")).await;
    b.expect("INVALID_PASSWORD").await;

    // Revoked: it no longer logs in.
    a.send(&format!("ACCOUNT LOGINTOKEN REVOKE {token}")).await;
    a.expect("LOGINTOKEN_REVOKED").await;
    let mut c = Conn::spawn_from(ctx.clone(), "192.0.2.62:1", false);
    c.send("CAP REQ :sasl").await;
    c.expect("ACK").await;
    c.send("AUTHENTICATE PLAIN").await;
    c.expect("AUTHENTICATE +").await;
    c.send(&format!("AUTHENTICATE {}", plain_payload("alice", &token)))
        .await;
    c.expect("904").await;

    // A password change ends every token.
    a.send("ACCOUNT LOGINTOKEN").await;
    issue(&a.expect("LOGINTOKEN").await);
    a.send("ACCOUNT PASSWORD pw1 pw2").await;
    a.expect("PASSWORD_CHANGED").await;
    assert!(
        ctx.server
            .accounts
            .record("alice")
            .unwrap()
            .login_tokens
            .is_empty()
    );
}

// ---------------------------------------------------------------------------
// Fourth security audit (R4)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn watch_shares_the_monitor_limit() {
    let ctx = test_context();
    let mut a = Conn::spawn(ctx.clone(), 12001);
    a.register("alice").await;
    // WATCH used to accept any number of entries.
    for line in 0..8 {
        let batch: Vec<String> = (0..14).map(|i| format!("+w{}", line * 14 + i)).collect();
        a.send(&format!("WATCH {}", batch.join(" "))).await;
    }
    let full = a.expect("512").await;
    assert!(full.contains("512 alice w100 "), "{full}");
    a.send("WATCH L").await;
    let listed = a.expect("607").await;
    assert_eq!(listed.matches(" 606 ").count(), 100, "{listed}");
    // MONITOR refuses more too.
    a.send("MONITOR + extra").await;
    a.expect("734").await;
}

#[tokio::test]
async fn usernames_cannot_shape_the_hostmask() {
    let ctx = test_context();
    let mut a = Conn::spawn(ctx.clone(), 12011);
    let mut b = Conn::spawn(ctx.clone(), 12012);
    a.send("NICK alice").await;
    a.send("USER x@staff.example!\u{202E}* 0 * :Alice").await;
    a.expect("001").await;
    b.register("bob").await;
    a.send("PRIVMSG bob :hi").await;
    let got = b.expect("PRIVMSG bob").await;
    assert!(
        got.contains(":alice!~xstaff.exa@127.0.0.1 PRIVMSG"),
        "{got}"
    );

    let mut c = Conn::spawn(ctx.clone(), 12013);
    c.send("NICK carol").await;
    c.send("USER @@@ 0 * :Carol").await;
    c.expect("001").await;
    c.send("PRIVMSG bob :yo").await;
    let got = b.expect("PRIVMSG bob :yo").await;
    assert!(got.contains(":carol!~user@127.0.0.1 PRIVMSG"), "{got}");
}

#[tokio::test]
async fn redact_does_not_trust_a_reused_nick() {
    let ctx = test_context();
    let mut op = Conn::spawn(ctx.clone(), 12021);
    op.register_caps("opal", "message-tags draft/message-redaction")
        .await;
    op.send("JOIN #r").await;
    op.expect("End of /NAMES").await;

    let mut alice = Conn::spawn_from(ctx.clone(), "127.0.0.1:12022", false);
    alice.register("alice").await;
    alice.send("JOIN #r").await;
    alice.expect("End of /NAMES").await;
    alice.send("PRIVMSG #r :first words").await;
    let seen = op.expect("first words").await;
    let msgid = seen
        .split(';')
        .flat_map(|part| part.split('@'))
        .find_map(|part| part.strip_prefix("msgid="))
        .map(|rest| rest.split_whitespace().next().unwrap().to_owned())
        .expect("msgid");
    alice.send("QUIT").await;
    op.expect("QUIT").await;

    // Someone else takes the nick and tries to erase alice's message.
    let mut mallory = Conn::spawn_from(ctx.clone(), "127.0.0.9:12023", false);
    mallory
        .register_caps("alice", "message-tags draft/message-redaction")
        .await;
    mallory.send("JOIN #r").await;
    mallory.expect("End of /NAMES").await;
    mallory.send(&format!("REDACT #r {msgid}")).await;
    mallory.expect("REDACT_FORBIDDEN").await;

    // An author can still redact their own message.
    mallory.send("PRIVMSG #r :oops").await;
    let seen = op.expect("oops").await;
    let own = seen
        .split(';')
        .flat_map(|part| part.split('@'))
        .find_map(|part| part.strip_prefix("msgid="))
        .map(|rest| rest.split_whitespace().next().unwrap().to_owned())
        .unwrap();
    mallory.send(&format!("REDACT #r {own}")).await;
    op.expect(&format!("REDACT #r {own}")).await;

    // Also after a case-only nick change on the same session.
    mallory.send("PRIVMSG #r :again").await;
    let seen = op.expect("again").await;
    let again = seen
        .split(';')
        .flat_map(|part| part.split('@'))
        .find_map(|part| part.strip_prefix("msgid="))
        .map(|rest| rest.split_whitespace().next().unwrap().to_owned())
        .unwrap();
    mallory.send("NICK ALICE").await;
    op.expect("NICK").await;
    mallory.send(&format!("REDACT #r {again}")).await;
    op.expect(&format!("REDACT #r {again}")).await;
}

#[tokio::test]
async fn service_passwords_are_throttled_and_never_empty() {
    let ctx = test_context();
    ctx.server
        .services
        .set_configs(vec![ferrixd::config::ServiceConfig {
            name: "open".to_owned(),
            password: String::new(),
            hosts: Vec::new(),
        }]);
    // An empty configured password does not admit a PASS-less service.
    let mut svc = Conn::spawn(ctx.clone(), 12031);
    svc.send("SERVICE open * * 0 0 :Open").await;
    svc.expect("464").await;
    assert!(
        ferrixd::config::Config::from_toml(
            "[server]\nname = \"t.example\"\nnetwork = \"n\"\ntls_bind = \"127.0.0.1:6697\"\n\
             [tls]\nself_signed_dev = true\n[[services]]\nname = \"x\"\npassword = \"\"\n"
        )
        .is_err(),
        "an empty service password must not load"
    );

    // Wrong service passwords count towards the shared failure window.
    ctx.server
        .services
        .set_configs(vec![ferrixd::config::ServiceConfig {
            name: "stats".to_owned(),
            password: "right".to_owned(),
            hosts: Vec::new(),
        }]);
    for port in 0..12u16 {
        let mut bad = Conn::spawn(ctx.clone(), 12040 + port);
        bad.send("PASS wrong").await;
        bad.send("SERVICE stats * * 0 0 :Stats").await;
        bad.expect("464").await;
    }
    let mut good = Conn::spawn(ctx.clone(), 12060);
    good.send("PASS right").await;
    good.send("SERVICE stats * * 0 0 :Stats").await;
    let refused = good.expect("464").await;
    assert!(refused.contains("Too many failed attempts"), "{refused}");
}

#[tokio::test]
async fn a_banned_member_listens_in_channel_calls() {
    let ctx = group_calls_context();
    let mut config = ctx.server.calls.config();
    config.start_level = ferrixd::config::ChannelLevel::Member;
    ctx.server.calls.set_config(config);
    let mut alice = Conn::spawn(ctx.clone(), 12071);
    tagged_login(&mut alice, "alice").await;
    let mut bob = Conn::spawn(ctx.clone(), 12072);
    tagged_login(&mut bob, "bob").await;
    alice.send("JOIN #room").await;
    alice.expect("366").await;
    bob.send("JOIN #room").await;
    bob.expect("366").await;
    alice.send("MODE #room +b bob!*@*").await;
    bob.expect("MODE #room +b").await;

    // Banned: no starting a call that rings the whole channel.
    bob.send("CALL START #room").await;
    bob.expect("FAIL CALL NOT_PERMITTED").await;

    alice.send("CALL START #room").await;
    let started = bob.expect("CALL STARTED #room").await;
    let id = word_after(&started, "STARTED #room ");
    bob.send(&format!("CALL JOIN {id}")).await;
    bob.expect("CALL JOINED").await;
    let event = alice.expect("bob JOIN").await;
    let line = event.lines().find(|l| l.contains("bob JOIN")).unwrap();
    assert!(line.contains("muted=yes"), "{line}");
}

// ------------------------------------------------- IRCv3 conformance ---

#[tokio::test]
async fn isupport_advertises_accountextban_and_namelen() {
    let mut a = Conn::spawn(test_context(), 12001);
    let burst = a.register("alice").await;
    let burst = burst + &a.expect(" 422 ").await;
    assert!(burst.contains(" EXTBAN=~,amt "), "{burst}");
    assert!(burst.contains("ACCOUNTEXTBAN=a"), "{burst}");
    assert!(burst.contains("NAMELEN=150"), "{burst}");
}

#[tokio::test]
async fn setname_refuses_invalid_names_and_rate_limits() {
    let mut a = Conn::spawn(test_context(), 12002);
    a.register_caps("alice", "setname standard-replies").await;
    a.send(&format!("SETNAME :{}", "x".repeat(151))).await;
    assert!(
        a.expect("FAIL")
            .await
            .contains("FAIL SETNAME INVALID_REALNAME")
    );
    for i in 0..5 {
        a.send(&format!("SETNAME :Name {i}")).await;
        a.expect(&format!("SETNAME :Name {i}")).await;
    }
    a.send("SETNAME :One too many").await;
    let refused = a.expect("FAIL").await;
    assert!(
        refused.contains("FAIL SETNAME CANNOT_CHANGE_REALNAME"),
        "{refused}"
    );
}

#[tokio::test]
async fn user_realname_is_held_to_namelen() {
    let ctx = test_context();
    let mut a = Conn::spawn(ctx.clone(), 12003);
    let mut b = Conn::spawn(ctx.clone(), 12004);
    a.send("NICK alice").await;
    a.send(&format!("USER alice 0 * :{}", "r".repeat(400)))
        .await;
    a.expect("001").await;
    b.register("bob").await;
    b.send("WHOIS alice").await;
    let whois = b.expect("318").await;
    let line = whois.lines().find(|l| l.contains(" 311 ")).unwrap();
    let realname = line.rsplit(" :").next().unwrap();
    assert_eq!(realname.chars().count(), 150, "{line}");
}

#[tokio::test]
async fn unknown_sasl_mechanism_lists_the_available_ones() {
    let mut a = Conn::spawn(test_context(), 12005);
    a.send("CAP REQ :sasl").await;
    a.expect("ACK").await;
    a.send("AUTHENTICATE DIGEST-MD5").await;
    let reply = a.expect(" 904 ").await;
    assert!(
        reply.contains(" 908 * PLAIN,EXTERNAL,SCRAM-SHA-256 :are available SASL mechanisms"),
        "{reply}"
    );
}

#[tokio::test]
async fn isupport_command_works_before_registration_and_is_batched() {
    let mut a = Conn::spawn(test_context(), 12006);
    // Without the cap, ISUPPORT needs registration.
    a.send("ISUPPORT").await;
    a.expect(" 451 ").await;
    a.send("CAP LS 302").await;
    a.expect("LS").await;
    a.send("CAP REQ :batch draft/extended-isupport").await;
    a.expect("ACK").await;
    a.send("ISUPPORT").await;
    let reply = a.expect("BATCH -").await;
    let open = reply.lines().find(|l| l.contains("BATCH +")).unwrap();
    assert!(open.ends_with("draft/isupport"), "{reply}");
    let reference = open.split('+').nth(1).unwrap().split(' ').next().unwrap();
    let isupport: Vec<&str> = reply.lines().filter(|l| l.contains(" 005 ")).collect();
    assert!(!isupport.is_empty(), "{reply}");
    assert!(
        isupport
            .iter()
            .all(|l| l.starts_with(&format!("@batch={reference} "))),
        "{reply}"
    );
    // Sent already: the registration burst does not repeat it.
    a.send("NICK alice").await;
    a.send("USER alice 0 * :A").await;
    a.send("CAP END").await;
    let burst = a.expect(" 422 ").await;
    assert!(!burst.contains(" 005 "), "{burst}");
    // After registration it answers, batched as well.
    a.send("ISUPPORT").await;
    let again = a.expect("BATCH -").await;
    assert!(
        again.contains("draft/isupport") && again.contains("NETWORK=TestNet"),
        "{again}"
    );
}

#[tokio::test]
async fn client_batches_with_a_bad_reference_or_type_are_refused() {
    let ctx = test_context();
    let mut a = Conn::spawn(ctx.clone(), 12007);
    let mut b = Conn::spawn(ctx.clone(), 12008);
    a.register_caps(
        "alice",
        "batch draft/multiline message-tags standard-replies",
    )
    .await;
    b.register("bob").await;

    a.send("BATCH +bad_ref draft/multiline bob").await;
    assert!(
        a.expect("FAIL")
            .await
            .contains("FAIL BATCH INVALID_REFTAG bad_ref")
    );
    a.send("@batch=bad_ref PRIVMSG bob :dropped one").await;
    a.send("BATCH -bad_ref").await;

    a.send("BATCH +x1 example.org/unknown bob").await;
    let fail = a.expect("FAIL").await;
    assert!(
        fail.contains("FAIL BATCH UNKNOWN_TYPE x1 example.org/unknown"),
        "{fail}"
    );
    a.send("@batch=x1 PRIVMSG bob :dropped two").await;
    a.send("BATCH -x1").await;

    a.send("PRIVMSG bob :after").await;
    let seen = b.expect("after").await;
    assert!(!seen.contains("dropped"), "{seen}");
}

#[tokio::test]
async fn refused_batches_stay_suppressed_and_cannot_steal_a_close() {
    let ctx = test_context();
    let mut a = Conn::spawn(ctx.clone(), 12200);
    let mut b = Conn::spawn(ctx.clone(), 12201);
    a.register_caps(
        "alice",
        "batch draft/multiline message-tags standard-replies",
    )
    .await;
    b.register("bob").await;

    // Two refused batches: the first one's lines stay dropped although a
    // second refusal came after it.
    a.send("BATCH +badone example.org/unknown bob").await;
    a.expect("UNKNOWN_TYPE").await;
    a.send("BATCH +badtwo example.org/unknown bob").await;
    a.expect("UNKNOWN_TYPE").await;
    a.send("@batch=badone PRIVMSG bob :dropped one").await;

    // A nested open is refused and its lines do not escape.
    a.send("BATCH +m1 draft/multiline bob").await;
    a.send("BATCH +m2 draft/multiline bob").await;
    a.expect("Another batch is still open").await;
    a.send("@batch=m2 PRIVMSG bob :dropped two").await;
    // A row the batch held before the duplicate is dropped with it.
    a.send("@batch=m1 PRIVMSG bob :dropped zero").await;
    // A duplicate of the open reference, whatever its type, fails that
    // batch (ambiguous) instead of being refused on its own: its close
    // then ends it, and nothing of it is delivered.
    a.send("BATCH +m1 example.org/unknown bob").await;
    a.expect("opened twice").await;
    a.send("@batch=m1 PRIVMSG bob :dropped three").await;
    a.send("BATCH -m1").await;
    a.send("PRIVMSG bob :after").await;
    let seen = b.expect("after").await;
    assert!(!seen.contains("dropped"), "{seen}");
}

#[tokio::test]
async fn refused_batch_references_are_never_forgotten_early() {
    let ctx = test_context();
    let mut a = Conn::spawn(ctx.clone(), 12202);
    let mut b = Conn::spawn(ctx.clone(), 12203);
    a.register_caps(
        "alice",
        "batch draft/multiline message-tags standard-replies",
    )
    .await;
    b.register("bob").await;
    // Fill the list of refused references that are still open...
    for i in 0..8 {
        a.send(&format!("BATCH +r{i} example.org/unknown bob"))
            .await;
        a.expect("UNKNOWN_TYPE").await;
    }
    // ...a reference still open is refused as in use...
    a.send("BATCH +r0 draft/multiline bob").await;
    a.expect("still in use").await;
    // ...a close frees room...
    a.send("BATCH -r0").await;
    a.send("BATCH +ok draft/multiline bob").await;
    a.send("@batch=ok PRIVMSG bob :fine").await;
    a.send("BATCH -ok").await;
    b.expect("fine").await;
    // ...and a refusal there is no room to remember ends the connection
    // rather than forgetting a reference whose close may still come.
    a.send("BATCH +r0 example.org/unknown bob").await;
    a.expect("UNKNOWN_TYPE").await;
    a.send("BATCH +r8 example.org/unknown bob").await;
    a.expect("Too many unfinished batches").await;
    a.expect("ERROR").await;
}

#[tokio::test]
async fn multiline_without_the_cap_is_an_unknown_batch_type() {
    let mut a = Conn::spawn(test_context(), 12009);
    a.register_caps("alice", "batch standard-replies").await;
    a.send("BATCH +m1 draft/multiline alice").await;
    assert!(
        a.expect("FAIL")
            .await
            .contains("UNKNOWN_TYPE m1 draft/multiline")
    );
    // A missing or malformed type is not echoed as one.
    a.send("BATCH +m2").await;
    assert!(a.expect("FAIL").await.contains("UNKNOWN_TYPE m2 * :"));
    a.send("BATCH +m3 :two words").await;
    assert!(a.expect("FAIL").await.contains("UNKNOWN_TYPE m3 * :"));
}

#[tokio::test]
async fn multiline_checks_targets_commands_and_counts_line_feeds() {
    let ctx = test_context();
    let mut a = Conn::spawn(ctx.clone(), 12010);
    let mut b = Conn::spawn(ctx.clone(), 12011);
    a.register_caps(
        "alice",
        "batch draft/multiline message-tags standard-replies",
    )
    .await;
    b.register("bob").await;

    a.send("BATCH +t1 draft/multiline bob").await;
    a.send("@batch=t1 PRIVMSG carol :wrong target").await;
    a.send("BATCH -t1").await;
    let fail = a.expect("FAIL").await;
    assert!(
        fail.contains("FAIL BATCH MULTILINE_INVALID_TARGET bob carol"),
        "{fail}"
    );

    a.send("BATCH +t2 draft/multiline bob").await;
    a.send("@batch=t2 PRIVMSG bob :one").await;
    a.send("@batch=t2 NOTICE bob :two").await;
    a.send("BATCH -t2").await;
    let mixed = a.expect("FAIL").await;
    // The whole code, not a longer one that starts with it.
    assert!(mixed.contains("FAIL BATCH MULTILINE_INVALID :"), "{mixed}");

    // Nine lines of 455 bytes are 4095 bytes of text; the eight joining
    // line feeds make it 4103, over `max-bytes`.
    let chunk = "y".repeat(455);
    a.send("BATCH +t3 draft/multiline bob").await;
    for _ in 0..9 {
        a.send(&format!("@batch=t3 PRIVMSG bob :{chunk}")).await;
    }
    a.send("BATCH -t3").await;
    assert!(a.expect("FAIL").await.contains("MULTILINE_MAX_BYTES 4096"));
    // With the concat tag there are no line feeds: it fits.
    a.send("BATCH +t4 draft/multiline bob").await;
    a.send(&format!("@batch=t4 PRIVMSG bob :{chunk}")).await;
    for _ in 0..8 {
        a.send(&format!(
            "@batch=t4;draft/multiline-concat PRIVMSG bob :{chunk}"
        ))
        .await;
    }
    a.send("BATCH -t4").await;
    a.send("PRIVMSG bob :done").await;
    let seen = b.expect("done").await;
    assert!(
        !seen.contains("wrong target") && !seen.contains(":two"),
        "{seen}"
    );
    // The batch's lines, joined, are exactly its nine chunks.
    let text: String = seen
        .lines()
        .filter(|line| line.contains(" PRIVMSG bob :y"))
        .filter_map(|line| line.split_once(" PRIVMSG bob :").map(|(_, t)| t.trim_end()))
        .collect();
    assert_eq!(
        text,
        chunk.repeat(9),
        "the fitting batch was not delivered whole"
    );
}

#[tokio::test]
async fn oper_tag_marks_what_an_operator_sends() {
    let ctx = test_context_with_oper("admin", pw("secret"));
    let mut a = Conn::spawn(ctx.clone(), 12012);
    let mut b = Conn::spawn(ctx.clone(), 12013);
    let mut c = Conn::spawn(ctx.clone(), 12014);
    a.register("alice").await;
    b.register_caps("bob", "draft/oper-tag").await;
    c.register_caps("carol", "message-tags").await;
    a.send("PRIVMSG bob :before").await;
    let before = b.expect("before").await;
    assert!(!before.contains("draft/oper"), "{before}");
    a.send(&format!("OPER admin {}", pw("secret"))).await;
    a.expect("381").await;
    a.send("PRIVMSG bob :hello").await;
    let line = b.expect("hello").await;
    assert!(line.contains("@draft/oper :alice!"), "{line}");
    // Only clients that asked for the cap see it.
    a.send("PRIVMSG carol :hi carol").await;
    let other = c.expect("hi carol").await;
    assert!(!other.contains("draft/oper"), "{other}");
}

#[tokio::test]
async fn metadata_replies_follow_the_spec() {
    let mut a = Conn::spawn(test_context(), 12015);
    a.send("CAP LS 302").await;
    let ls = a.expect("LS :").await;
    assert!(
        ls.split([' ', ':', '\r', '\n'])
            .any(|cap| cap == "draft/metadata-2=max-subs=20"),
        "{ls}"
    );
    a.send("CAP REQ :draft/metadata-2 batch standard-replies")
        .await;
    a.expect("ACK").await;
    a.send("NICK alice").await;
    a.send("USER alice 0 * :A").await;
    a.send("CAP END").await;
    // The registration burst brings the (empty) own metadata in a batch.
    let burst = a.expect(" 422 ").await;
    assert!(
        burst.contains("BATCH +") && burst.contains("metadata alice"),
        "{burst}"
    );

    // GET: one reply per key, in a `metadata` batch, 766 for an unset key.
    a.send("METADATA * SET homepage :https://example.org").await;
    a.expect(" 761 ").await;
    a.send("METADATA * GET homepage status BAD!").await;
    let got = a.expect("BATCH -").await;
    assert!(got.contains("metadata *"), "{got}");
    assert!(
        got.contains(" 761 alice * homepage * :https://example.org"),
        "{got}"
    );
    assert!(got.contains(" 766 alice * status :"), "{got}");
    assert!(got.contains("FAIL METADATA KEY_INVALID BAD!"), "{got}");
    assert!(
        got.lines()
            .filter(|l| !l.contains("BATCH"))
            .all(|l| l.starts_with("@batch=")),
        "{got}"
    );

    // Removing a key that is not set fails; removing a set one answers 766.
    a.send("METADATA * SET status").await;
    assert!(
        a.expect("FAIL")
            .await
            .contains("FAIL METADATA KEY_NOT_SET * status")
    );
    a.send("METADATA * SET homepage").await;
    assert!(a.expect(" 766 ").await.contains(" 766 alice * homepage :"));

    // SUBS comes in a `metadata-subs` batch; SYNC in a `metadata` batch.
    a.send("METADATA * SUB status").await;
    a.expect(" 770 ").await;
    a.send("METADATA * SUBS").await;
    let subs = a.expect("BATCH -").await;
    assert!(
        subs.contains("metadata-subs") && subs.contains(" 772 alice status"),
        "{subs}"
    );
    a.send("METADATA * SET status :busy").await;
    a.expect(" 761 ").await;
    a.send("METADATA * SYNC").await;
    let sync = a.expect("BATCH -").await;
    assert!(sync.contains("METADATA alice status * :busy"), "{sync}");

    // CLEAR answers 766 per cleared key, in a batch.
    a.send("METADATA * CLEAR").await;
    let cleared = a.expect("BATCH -").await;
    assert!(cleared.contains(" 766 alice * status :"), "{cleared}");

    // An unknown subcommand.
    a.send("METADATA * EXPLODE").await;
    assert!(
        a.expect("FAIL")
            .await
            .contains("SUBCOMMAND_INVALID EXPLODE")
    );
}

#[tokio::test]
async fn a_metadata_sync_larger_than_the_sendq_room_is_streamed_whole() {
    // A small SendQ: every SYNC reply is larger than the room it leaves.
    let mut ctx = test_context();
    ctx.sendq_lines = 60;
    let mut a = Conn::spawn(ctx.clone(), 12016);
    a.register_caps("alice", "draft/metadata-2 batch labeled-response")
        .await;
    // Three members with 20 keys each: the snapshot (60 values plus its
    // batch) cannot fit a 60-line SendQ at all, so it must be streamed.
    let keys: Vec<String> = (1..=20).map(|i| format!("k{i}")).collect();
    for key in &keys {
        a.send(&format!("METADATA * SUB {key}")).await;
        a.expect(" 770 ").await;
    }
    a.send("JOIN #big").await;
    a.expect("366").await;
    let mut members = Vec::new();
    for (nick, port) in [("bob", 12017), ("carol", 12018), ("dave", 12019)] {
        let mut m = Conn::spawn(ctx.clone(), port);
        m.register(nick).await;
        for key in &keys {
            m.send(&format!("METADATA * SET {key} :{nick}-{key}")).await;
        }
        m.sync().await;
        m.send("JOIN #big").await;
        m.expect("366").await;
        a.expect(&format!("{nick}!")).await;
        a.sync().await;
        members.push(m);
    }
    a.send("@label=s1 METADATA #big SYNC").await;
    let sync = a.expect("BATCH -").await;
    let open = sync
        .lines()
        .find(|l| l.contains("BATCH +"))
        .expect("a batch");
    assert!(
        open.starts_with("@label=s1 ") && open.contains(" metadata #big"),
        "{sync}"
    );
    // Every row is in the labelled batch, and the closer ends that batch.
    let reference = open
        .split_whitespace()
        .find_map(|w| w.strip_prefix('+'))
        .expect("a batch reference");
    let rows: Vec<&str> = sync.lines().filter(|l| l.contains(" METADATA ")).collect();
    for nick in ["bob", "carol", "dave"] {
        for key in &keys {
            let wanted = format!("METADATA {nick} {key} * :{nick}-{key}");
            let row = rows
                .iter()
                .find(|l| l.ends_with(&wanted))
                .unwrap_or_else(|| panic!("{nick} {key}"));
            assert!(row.starts_with(&format!("@batch={reference} ")), "{row}");
        }
    }
    assert!(
        sync.lines()
            .last()
            .is_some_and(|l| l.ends_with(&format!("BATCH -{reference}"))),
        "{sync}"
    );
    assert!(
        sync.lines()
            .filter(|l| l.contains(" METADATA ") || l.contains("BATCH "))
            .count()
            > 60,
        "larger than the whole SendQ"
    );
    // No ACK for the label: the batch answered it.
    a.send("PING :after").await;
    let rest = a.expect("PONG").await;
    for read in [&sync, &rest] {
        assert!(!read.contains(" ACK"), "{read}");
    }
}

#[tokio::test]
async fn chathistory_marks_the_last_page() {
    let ctx = test_context();
    let mut a = Conn::spawn(ctx.clone(), 12016);
    a.register_caps("alice", "batch message-tags draft/chathistory")
        .await;
    a.send("JOIN #h").await;
    a.expect("End of /NAMES").await;
    for i in 0..3 {
        a.send(&format!("PRIVMSG #h :m{i}")).await;
    }
    a.send("CHATHISTORY LATEST #h * 2").await;
    let page = a.expect("BATCH -").await;
    let open = page.lines().find(|l| l.contains("BATCH +")).unwrap();
    assert!(!open.contains("chathistory-end"), "{page}");
    a.send("CHATHISTORY LATEST #h * 10").await;
    let all = a.expect("BATCH -").await;
    let open = all.lines().find(|l| l.contains("BATCH +")).unwrap();
    assert!(open.starts_with("@draft/chathistory-end :"), "{all}");
    // A cursor the history cannot find is not the end of it.
    a.send("CHATHISTORY BEFORE #h msgid=no-such-message 10")
        .await;
    let unknown = a.expect("BATCH -").await;
    let open = unknown.lines().find(|l| l.contains("BATCH +")).unwrap();
    assert!(!open.contains("chathistory-end"), "{unknown}");
}

#[tokio::test]
async fn account_registration_advertises_the_password_limit() {
    let mut a = Conn::spawn(test_context(), 12017);
    a.send("CAP LS 302").await;
    let ls = a.expect("LS :").await;
    assert!(ls.contains("max-password-length=256"), "{ls}");
}

#[tokio::test]
async fn anonymous_channels_hide_account_and_oper_tags_everywhere() {
    let ctx = test_context_with_account("alice", pw("hunter2"));
    let hash = AccountStore::hash_password(pw("secret"), "admin").unwrap();
    ctx.server.opers.upsert_password("admin", hash);
    let mut a = Conn::spawn(ctx.clone(), 12101);
    a.send("CAP REQ :sasl message-tags echo-message batch draft/multiline draft/message-redaction")
        .await;
    a.expect("ACK").await;
    a.send("AUTHENTICATE PLAIN").await;
    a.expect("AUTHENTICATE +").await;
    a.send(&format!(
        "AUTHENTICATE {}",
        plain_payload("alice", pw("hunter2"))
    ))
    .await;
    a.expect("903").await;
    a.send("NICK alice").await;
    a.send("USER alice 0 * :Alice").await;
    a.send("CAP END").await;
    a.expect("001").await;
    a.send(&format!("OPER admin {}", pw("secret"))).await;
    a.expect("381").await;
    a.send("JOIN &anon").await;
    a.expect("366").await;
    a.send("MODE &anon +a").await;
    a.expect("MODE &anon +a").await;

    let mut b = Conn::spawn(ctx.clone(), 12102);
    b.register_caps(
        "bob",
        "message-tags account-tag draft/oper-tag batch draft/multiline draft/message-redaction server-time",
    )
    .await;
    b.send("JOIN &anon").await;
    b.expect("366").await;
    a.sync().await;

    let mut seen = String::new();
    a.send("TOPIC &anon :hidden").await;
    seen += &b.expect("TOPIC &anon").await;
    a.send("MODE &anon +v bob").await;
    seen += &b.expect("MODE &anon").await;
    a.send("BATCH +ml1 draft/multiline &anon").await;
    a.send("@batch=ml1 PRIVMSG &anon :one").await;
    a.send("@batch=ml1 PRIVMSG &anon :two").await;
    a.send("BATCH -ml1").await;
    seen += &b.expect("BATCH -").await;
    a.send("PRIVMSG &anon :to be redacted").await;
    let echo = a.expect("to be redacted").await;
    let msgid = echo
        .lines()
        .find(|l| l.contains("to be redacted"))
        .and_then(|l| l.split("msgid=").nth(1))
        .and_then(|s| s.split([';', ' ']).next())
        .expect("msgid")
        .to_owned();
    a.send(&format!("REDACT &anon {msgid}")).await;
    seen += &b.expect("REDACT &anon").await;
    seen += &b.sync().await;
    assert!(seen.contains("draft/multiline"), "{seen}");
    // Everything bob received since joining, nothing may name alice.
    for leak in ["alice", "account=", "draft/oper"] {
        assert!(
            !seen.contains(leak),
            "anonymous channel leaked {leak}: {seen}"
        );
    }
}

#[tokio::test]
async fn a_withdrawn_reaction_stays_withdrawn_in_history() {
    let ctx = test_context();
    let mut a = Conn::spawn(ctx.clone(), 12103);
    a.register_caps("alice", "message-tags").await;
    a.send("JOIN #r").await;
    a.expect("366").await;
    a.send("@+draft/react=x;+reply=m1 TAGMSG #r").await;
    a.send("@+draft/unreact=x;+reply=m1 TAGMSG #r").await;
    a.sync().await;

    let mut b = Conn::spawn(ctx.clone(), 12104);
    b.register_caps(
        "bob",
        "batch draft/chathistory message-tags draft/event-playback",
    )
    .await;
    b.send("JOIN #r").await;
    b.expect("366").await;
    b.send("CHATHISTORY LATEST #r * 10").await;
    let hist = b.expect("BATCH -").await;
    let react = hist.find("+draft/react=x").expect("reaction replayed");
    let unreact = hist
        .find("+draft/unreact=x")
        .unwrap_or_else(|| panic!("the unreact is lost: {hist}"));
    assert!(react < unreact, "{hist}");
    // Both still name the message they react to.
    for tag in ["+draft/react=x", "+draft/unreact=x"] {
        let line = hist.lines().find(|l| l.contains(tag)).unwrap();
        assert!(line.contains("+reply=m1"), "{line}");
    }
}

#[tokio::test]
async fn renaming_keeps_the_channel_type_and_anonymity() {
    let ctx = test_context();
    let mut a = Conn::spawn(ctx.clone(), 12105);
    a.register_caps("alice", "draft/channel-rename").await;
    let mut b = Conn::spawn(ctx.clone(), 12106);
    b.register_caps("bob", "draft/channel-rename").await;
    let mut c = Conn::spawn(ctx.clone(), 12107);
    c.register("carol").await;
    a.send("JOIN &anon").await;
    a.expect("366").await;
    a.send("MODE &anon +a").await;
    a.expect("MODE &anon +a").await;
    b.send("JOIN &anon").await;
    b.expect("366").await;
    c.send("JOIN &anon").await;
    c.expect("366").await;
    a.sync().await;

    // A local channel cannot become a network one (or the reverse).
    a.send("RENAME &anon #anon").await;
    a.expect("CANNOT_RENAME").await;
    a.send("JOIN #net").await;
    a.expect("366").await;
    a.send("RENAME #net &net").await;
    a.expect("CANNOT_RENAME").await;

    // Within its type it may be renamed, without naming the renamer or the
    // members.
    a.send("RENAME &anon &masked").await;
    let rename = b.expect("RENAME &anon &masked").await;
    assert!(
        !rename.contains("alice"),
        "RENAME named the renamer: {rename}"
    );
    let resync = c.expect("366").await;
    for nick in ["alice", "bob"] {
        assert!(!resync.contains(nick), "resync listed {nick}: {resync}");
    }
    assert!(resync.contains("JOIN &masked"), "{resync}");
}

#[tokio::test]
async fn multiline_history_replays_one_message_and_redacts_by_batch_msgid() {
    let ctx = test_context();
    let mut alice = Conn::spawn(ctx.clone(), 12301);
    let mut bob = Conn::spawn(ctx.clone(), 12302);
    let mut carol = Conn::spawn(ctx.clone(), 12303);
    alice
        .register_caps(
            "alice",
            "draft/multiline batch message-tags echo-message draft/message-redaction",
        )
        .await;
    bob.register_caps(
        "bob",
        "draft/multiline batch message-tags server-time draft/chathistory draft/message-redaction",
    )
    .await;
    carol
        .register_caps("carol", "batch message-tags draft/chathistory")
        .await;
    for conn in [&mut alice, &mut bob, &mut carol] {
        conn.send("JOIN #mlh").await;
        conn.expect("End of /NAMES").await;
    }
    alice.sync().await;

    // A code block with a blank line and a line continued by concat.
    alice.send("BATCH +ml draft/multiline #mlh").await;
    alice.send("@batch=ml PRIVMSG #mlh :```").await;
    alice.send("@batch=ml PRIVMSG #mlh :fn main() {").await;
    alice.send("@batch=ml PRIVMSG #mlh :").await;
    alice.send("@batch=ml PRIVMSG #mlh :    let x =").await;
    alice
        .send("@batch=ml;draft/multiline-concat PRIVMSG #mlh : 1;")
        .await;
    alice.send("@batch=ml PRIVMSG #mlh :}").await;
    alice.send("@batch=ml PRIVMSG #mlh :```").await;
    alice.send("BATCH -ml").await;
    let echo = alice.expect("BATCH -").await;
    let msgid = echo
        .lines()
        .find(|l| l.contains("BATCH +"))
        .and_then(|l| l.split("msgid=").nth(1))
        .and_then(|s| s.split([';', ' ']).next())
        .expect("batch msgid")
        .to_owned();
    alice.send("PRIVMSG #mlh :after").await;
    alice.expect("after").await;

    // A multiline client gets the message back as one nested batch, under
    // the msgid it saw live, with its blank line; the concat line is joined
    // to the line it continues (it fits one line).
    bob.sync().await;
    bob.send("CHATHISTORY LATEST #mlh * 10").await;
    let replay = bob.expect("after").await;
    let replay = replay + &bob.sync().await;
    let start = replay
        .lines()
        .find(|l| l.contains("draft/multiline #mlh"))
        .unwrap_or_else(|| panic!("no nested multiline batch: {replay}"));
    assert!(start.contains(&format!("msgid={msgid}")), "{start}");
    assert!(
        start.contains("batch="),
        "not nested in the history batch: {start}"
    );
    let inner: Vec<&str> = replay
        .lines()
        .filter(|l| l.contains("PRIVMSG #mlh") && !l.contains("after"))
        .collect();
    assert_eq!(inner.len(), 6, "{replay}");
    assert!(inner.iter().all(|l| !l.contains("msgid=")), "{replay}");
    assert!(inner[2].ends_with("PRIVMSG #mlh :"), "{replay}");
    assert!(inner[3].ends_with(":    let x = 1;"), "{replay}");

    // Without multiline: one message per non-blank line, the msgid on the first.
    carol.sync().await;
    carol.send("CHATHISTORY LATEST #mlh * 10").await;
    let fallback = carol.expect("after").await;
    let lines: Vec<&str> = fallback
        .lines()
        .filter(|l| l.contains("PRIVMSG #mlh") && !l.contains("after"))
        .collect();
    assert_eq!(lines.len(), 5, "{fallback}");
    assert!(lines[0].contains(&format!("msgid={msgid}")), "{fallback}");
    assert!(
        lines[1..].iter().all(|l| !l.contains("msgid=")),
        "{fallback}"
    );
    assert!(!fallback.contains("draft/multiline"), "{fallback}");

    // The batch msgid names the message: its author can redact it.
    alice.send(&format!("REDACT #mlh {msgid}")).await;
    let redact = bob.expect("REDACT").await;
    assert!(redact.contains(&msgid), "{redact}");
    bob.send("CHATHISTORY LATEST #mlh * 10").await;
    let after = bob.expect("after").await + &bob.sync().await;
    assert!(
        !after.contains("fn main"),
        "redacted message replayed: {after}"
    );
}

/// Reads the `msgid` tag off the `BATCH +` line of a multiline batch.
fn multiline_batch_msgid(lines: &str) -> String {
    lines
        .lines()
        .find(|l| l.contains("BATCH +") && l.contains("draft/multiline"))
        .and_then(|l| l.split("msgid=").nth(1))
        .and_then(|s| s.split([';', ' ']).next())
        .unwrap_or_else(|| panic!("no multiline batch msgid: {lines}"))
        .to_owned()
}

#[tokio::test]
async fn multiline_messages_span_linked_servers() {
    let (_hub, _leaf, hub_ctx, leaf_ctx) = linked_call_servers("multiline").await;
    let ml_caps = "draft/multiline batch message-tags server-time echo-message draft/chathistory draft/message-redaction";
    let mut alice = Conn::spawn(hub_ctx.clone(), 12304);
    alice.register_caps("alice", ml_caps).await;
    let mut bob = Conn::spawn(leaf_ctx.clone(), 12305);
    bob.register_caps("bob", ml_caps).await;
    let mut carol = Conn::spawn(leaf_ctx.clone(), 12306);
    carol
        .register_caps("carol", "batch message-tags draft/chathistory")
        .await;
    alice.send("JOIN #mls").await;
    alice.expect("End of /NAMES").await;
    for c in [&mut bob, &mut carol] {
        c.send("JOIN #mls").await;
        c.expect("End of /NAMES").await;
    }
    alice.expect("carol!").await;

    // A channel batch arrives on the leaf as one batch, under the msgid
    // its author saw.
    alice.send("BATCH +ml draft/multiline #mls").await;
    alice.send("@batch=ml PRIVMSG #mls :```").await;
    alice.send("@batch=ml PRIVMSG #mls :fn main() {").await;
    alice.send("@batch=ml PRIVMSG #mls :").await;
    // A line too long for one wire line, in two client pieces: it goes on
    // in two pieces, the second continuing the first.
    alice
        .send(&format!(
            "@batch=ml PRIVMSG #mls :    let s = \"{}",
            "a".repeat(250)
        ))
        .await;
    alice
        .send(&format!(
            "@batch=ml;draft/multiline-concat PRIVMSG #mls :{}\";",
            "a".repeat(250)
        ))
        .await;
    alice.send("@batch=ml PRIVMSG #mls :}").await;
    alice.send("@batch=ml PRIVMSG #mls :```").await;
    alice.send("BATCH -ml").await;
    let msgid = multiline_batch_msgid(&alice.expect("BATCH -").await);
    let live = bob.expect("BATCH -").await;
    assert_eq!(multiline_batch_msgid(&live), msgid, "{live}");
    let inner: Vec<&str> = live
        .lines()
        .filter(|l| l.contains("PRIVMSG #mls"))
        .collect();
    assert_eq!(inner.len(), 7, "{live}");
    assert!(inner[2].ends_with("PRIVMSG #mls :"), "{live}");
    assert!(inner[4].contains("draft/multiline-concat"), "{live}");
    assert!(
        !live.contains(&format!("{msgid}/")),
        "line msgids leaked: {live}"
    );

    // Without the cap: the non-blank lines, the msgid on the first.
    let mut fallback = String::new();
    while !fallback.contains("PRIVMSG #mls :}") {
        fallback += &carol.expect("PRIVMSG #mls").await;
        fallback.push('\n');
    }
    fallback += &carol.expect("PRIVMSG #mls :```").await;
    let lines: Vec<&str> = fallback
        .lines()
        .filter(|l| l.contains("PRIVMSG #mls"))
        .collect();
    assert_eq!(lines.len(), 6, "{fallback}");
    assert!(lines[0].contains(&format!("msgid={msgid}")), "{fallback}");
    assert!(!fallback.contains("BATCH"), "{fallback}");

    // History on the leaf holds it as one message.
    alice.send("PRIVMSG #mls :after").await;
    bob.expect("after").await;
    bob.send("CHATHISTORY LATEST #mls * 10").await;
    let replay = bob.expect("after").await + &bob.sync().await;
    let start = replay
        .lines()
        .find(|l| l.contains("draft/multiline #mls"))
        .unwrap_or_else(|| panic!("no nested multiline batch: {replay}"));
    assert!(start.contains(&format!("msgid={msgid}")), "{start}");
    let inner = replay
        .lines()
        .filter(|l| l.contains("PRIVMSG #mls") && !l.contains("after"))
        .count();
    assert_eq!(inner, 7, "{replay}");

    // Redacting by the batch msgid on the hub removes it on the leaf.
    alice.send(&format!("REDACT #mls {msgid}")).await;
    let redact = bob.expect("REDACT").await;
    assert!(redact.contains(&msgid), "{redact}");
    // The line msgids sent along for older servers reach no client here.
    alice.send("PRIVMSG #mls :barrier").await;
    let rest = bob.expect("barrier").await;
    assert!(!rest.contains("REDACT"), "{rest}");
    bob.send("CHATHISTORY LATEST #mls * 10").await;
    let after = bob.expect("barrier").await + &bob.sync().await;
    assert!(
        !after.contains("fn main"),
        "redacted message replayed: {after}"
    );

    // A private batch to a user on the leaf: one batch, one history record,
    // and redactable by its msgid.
    alice.send("BATCH +dm draft/multiline bob").await;
    alice.send("@batch=dm PRIVMSG bob :| a | b |").await;
    alice.send("@batch=dm PRIVMSG bob :|---|---|").await;
    alice.send("@batch=dm PRIVMSG bob :| 1 | 2 |").await;
    alice.send("BATCH -dm").await;
    let echo = alice.expect("BATCH -").await;
    let dm_id = multiline_batch_msgid(&echo);
    // The sender's echo is the batch too: its lines carry no msgid of
    // their own, so the batch msgid is the one to redact.
    let echoed: Vec<&str> = echo.lines().filter(|l| l.contains("PRIVMSG bob")).collect();
    assert_eq!(echoed.len(), 3, "{echo}");
    assert!(
        echoed
            .iter()
            .all(|l| l.contains("batch=") && !l.contains("msgid=")),
        "{echo}"
    );
    let dm = bob.expect("BATCH -").await;
    assert_eq!(multiline_batch_msgid(&dm), dm_id, "{dm}");
    assert_eq!(
        dm.lines().filter(|l| l.contains("PRIVMSG bob")).count(),
        3,
        "{dm}"
    );
    bob.send("CHATHISTORY LATEST alice * 10").await;
    let replay = bob.expect("BATCH -").await + &bob.sync().await;
    assert!(replay.contains(&format!("msgid={dm_id}")), "{replay}");
    assert_eq!(
        replay
            .lines()
            .filter(|l| l.contains("draft/multiline bob") || l.contains("draft/multiline alice"))
            .count(),
        1,
        "{replay}"
    );
    alice.send(&format!("REDACT bob {dm_id}")).await;
    let redact = bob.expect("REDACT").await;
    assert!(redact.contains(&dm_id), "{redact}");
}

#[tokio::test]
async fn a_dm_to_another_server_reaches_the_sender_s_other_devices() {
    // The sending device has no echo-message: its other devices still see
    // what it sent to a user on another server, each as it negotiated.
    let (hub, _leaf, hub_ctx, leaf_ctx) = linked_call_servers("ml-devices").await;
    hub.server
        .set_multiclient_policy(ferrixd::config::MulticlientConfig {
            enabled: true,
            ..Default::default()
        });
    let mut bob = Conn::spawn(leaf_ctx.clone(), 12350);
    tagged_login(&mut bob, "bob").await;
    let mut phone = Conn::spawn(hub_ctx.clone(), 12351);
    sasl_register_caps(&mut phone, "alice", pw("pw"), "batch draft/multiline").await;
    let mut laptop = Conn::spawn(hub_ctx.clone(), 12352);
    sasl_register_caps(&mut laptop, "alice", pw("pw"), "batch draft/multiline").await;
    let mut old = Conn::spawn(hub_ctx.clone(), 12353);
    sasl_register_caps(&mut old, "alice", pw("pw"), "draft/multiline").await;
    wait_for("bob to be known on the hub", || {
        hub.server.find_remote_user("bob").is_some()
    })
    .await;

    phone.send("PRIVMSG bob :single").await;
    laptop.expect("PRIVMSG bob :single").await;
    old.expect("PRIVMSG bob :single").await;

    phone.send("BATCH +dm draft/multiline bob").await;
    for text in ["first", "", "last"] {
        phone.send(&format!("@batch=dm PRIVMSG bob :{text}")).await;
    }
    phone.send("BATCH -dm").await;
    let framed = laptop.expect("BATCH -").await;
    assert!(
        framed.contains("draft/multiline bob")
            && framed.contains("PRIVMSG bob :first")
            && framed.contains("PRIVMSG bob :last"),
        "{framed}"
    );
    let plain = old.expect("PRIVMSG bob :last").await;
    let plain = plain + &old.sync().await;
    assert!(plain.contains("PRIVMSG bob :first"), "{plain}");
    assert!(
        !plain.contains("BATCH"),
        "batch frames without batch: {plain}"
    );
    assert!(
        !plain.contains("PRIVMSG bob :\r\n"),
        "a blank batch line without batch: {plain:?}"
    );
    bob.expect("last").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[expect(
    clippy::await_holding_lock,
    reason = "the test holds a history order while the server works around it"
)]
async fn a_nick_change_on_another_device_waits_for_a_batch_s_relay() {
    // One device sends a batch, another changes the shared nick before the
    // batch goes to linked servers: they still get it under the nick it
    // was sent with, then the change.
    let (hub, _leaf, hub_ctx, leaf_ctx) = linked_call_servers("ml-nick").await;
    hub.server
        .set_multiclient_policy(ferrixd::config::MulticlientConfig {
            enabled: true,
            ..Default::default()
        });
    let mut bob = Conn::spawn(leaf_ctx.clone(), 12390);
    bob.send("CAP REQ :batch draft/multiline message-tags")
        .await;
    bob.expect("ACK").await;
    sasl_register(&mut bob, "bob", pw("pw"), "bob").await;
    let mut phone = Conn::spawn(hub_ctx.clone(), 12391);
    sasl_register_caps(&mut phone, "alice", pw("pw"), "batch draft/multiline").await;
    let mut laptop = Conn::spawn(hub_ctx.clone(), 12392);
    sasl_register_caps(&mut laptop, "alice", pw("pw"), "batch draft/multiline").await;
    for conn in [&mut bob, &mut phone] {
        conn.send("JOIN #d").await;
        conn.expect("End of /NAMES").await;
    }
    // Each server knows the other's member before anything is sent.
    wait_for("bob in #d on the hub", || {
        hub.server
            .channel_link_peers("#d")
            .is_some_and(|peers| !peers.is_empty())
    })
    .await;
    phone.send("PRIVMSG #d :hello").await;
    bob.expect(":hello").await;

    // The batch's commit waits for the channel's order, held here.
    let held = hub.server.history_order(&hub.server.fold("#d"));
    phone.send("BATCH +ml draft/multiline #d").await;
    phone.send("@batch=ml PRIVMSG #d :line one").await;
    phone.send("@batch=ml PRIVMSG #d :line two").await;
    phone.send("BATCH -ml").await;
    // Its lines went out here; it holds alice's identity until its relay.
    wait_for("the batch to wait for its commit", || {
        hub.server.multiline_commits_waiting() == 1
    })
    .await;
    laptop.send("NICK alicia").await;
    // Time for the nick change to go out, if it were not held back.
    tokio::time::sleep(Duration::from_millis(200)).await;
    drop(held);

    let got = bob.expect("BATCH -").await;
    assert!(
        got.contains(":alice!") && got.contains(":line one") && got.contains(":line two"),
        "{got}"
    );
    bob.expect(" NICK ").await;
}

#[tokio::test]
async fn a_history_page_of_multiline_messages_larger_than_the_sendq_is_streamed() {
    // A small SendQ: two 40-line messages expand past it on replay.
    let mut ctx = test_context();
    ctx.sendq_lines = 60;
    let mut alice = Conn::spawn(ctx.clone(), 12307);
    alice
        .register_caps("alice", "draft/multiline batch message-tags")
        .await;
    alice.send("JOIN #big").await;
    alice.expect("366").await;
    for n in 0..2 {
        alice
            .send(&format!("BATCH +m{n} draft/multiline #big"))
            .await;
        for i in 0..40 {
            alice
                .send(&format!("@batch=m{n} PRIVMSG #big :m{n} line {i}"))
                .await;
        }
        alice.send(&format!("BATCH -m{n}")).await;
        alice.sync().await;
    }
    for (nick, caps, port, inner) in [
        (
            "bob",
            "draft/multiline batch message-tags draft/chathistory labeled-response",
            12308,
            "BATCH -",
        ),
        (
            "carol",
            "batch message-tags draft/chathistory labeled-response",
            12309,
            "m1 line 39",
        ),
    ] {
        let mut c = Conn::spawn(ctx.clone(), port);
        c.register_caps(nick, caps).await;
        c.send("JOIN #big").await;
        c.expect("366").await;
        c.sync().await;
        c.send("@label=h1 CHATHISTORY LATEST #big * 10").await;
        let mut reply = c.expect(inner).await;
        reply += &c.sync().await;
        let open = reply
            .lines()
            .find(|l| l.contains(" chathistory #big"))
            .unwrap_or_else(|| panic!("no history batch: {reply}"));
        assert!(open.starts_with("@label=h1"), "{reply}");
        let lines = reply.lines().filter(|l| l.contains("PRIVMSG #big")).count();
        assert_eq!(lines, 80, "{nick}: {reply}");
        assert!(!reply.contains("SendQ"), "{reply}");
    }
    // Without `batch` there is no opener to carry the label: the streamed
    // reply is still labeled, as a shorter one would be.
    let mut dave = Conn::spawn(ctx.clone(), 12314);
    dave.register_caps("dave", "message-tags draft/chathistory labeled-response")
        .await;
    dave.send("JOIN #big").await;
    dave.expect("366").await;
    dave.sync().await;
    dave.send("@label=h2 CHATHISTORY LATEST #big * 10").await;
    let mut reply = dave.expect("m1 line 39").await;
    reply += &dave.sync().await;
    assert!(
        reply.lines().any(|l| l.starts_with("@label=h2")),
        "no labeled reply: {reply}"
    );
    let lines = reply.lines().filter(|l| l.contains("PRIVMSG #big")).count();
    assert_eq!(lines, 80, "{reply}");
}

#[tokio::test]
async fn relayed_multiline_line_msgids_follow_from_the_stored_message() {
    // A server older than 1.9.1 stores a relayed multiline message line by
    // line. The lines go out in the pieces the stored message cuts into,
    // whatever pieces the client cut, so a REDACT can name every one from
    // the record alone (after a restart too).
    let ctx = test_context();
    let (tx, mut link) = tokio::sync::mpsc::channel(256);
    ctx.server.register_link(ferrixd::state::LinkHandle::new(
        "9OL".to_owned(),
        "old.test".to_owned(),
        "d".to_owned(),
        tx,
    ));
    let mut alice = Conn::spawn(ctx.clone(), 12310);
    alice
        .register_caps(
            "alice",
            "draft/multiline batch message-tags echo-message draft/message-redaction",
        )
        .await;
    alice.send("JOIN #rc").await;
    alice.expect("366").await;
    // A member behind the old server, so the channel's lines go there.
    ctx.server.register_remote_user(ferrixd::state::RemoteUser {
        server_sid: "9OL".to_owned(),
        uid: "9OLAAAAAA".to_owned(),
        nick: "olduser".to_owned(),
        user: "o".to_owned(),
        host: "old.test".to_owned(),
        account: None,
        realname: "o".to_owned(),
        away: None,
        oper: false,
        invisible: false,
        bot: false,
        only_accounts: false,
        of_server: false,
        epoch: String::new(),
    });
    ctx.server
        .remote_join("#rc", "9OLAAAAAA", Default::default(), 0);
    alice.expect("olduser").await;
    while link.try_recv().is_ok() {}

    let concat = "@batch=ml;draft/multiline-concat PRIVMSG #rc :";
    alice.send("BATCH +ml draft/multiline #rc").await;
    alice.send("@batch=ml PRIVMSG #rc :first").await;
    // One line in two client pieces too long together for one wire line.
    alice
        .send(&format!("@batch=ml PRIVMSG #rc :{}", "x".repeat(300)))
        .await;
    alice.send(&format!("{concat}{}", "y".repeat(300))).await;
    alice.send("@batch=ml PRIVMSG #rc :").await;
    // Two short client pieces that fit one wire line.
    alice.send("@batch=ml PRIVMSG #rc :ab").await;
    alice.send(&format!("{concat}cd")).await;
    alice.send("BATCH -ml").await;
    let msgid = multiline_batch_msgid(&alice.expect("BATCH -").await);

    let mut relayed = Vec::new();
    while !relayed.iter().any(|l: &String| l.starts_with("SMULTI -")) {
        let frame = tokio::time::timeout(Duration::from_secs(5), link.recv())
            .await
            .expect("the batch reaches the link")
            .unwrap();
        relayed.push(String::from_utf8_lossy(&frame).trim_end().to_owned());
    }
    let relayed_ids: Vec<String> = relayed
        .iter()
        .filter(|l| l.starts_with("SCMSG "))
        .map(|l| l.split(' ').nth(4).unwrap().to_owned())
        .collect();

    let record = ctx
        .server
        .history
        .latest("#rc", &ferrixd::history::Selector::Latest, 10, true)
        .into_iter()
        .find(|m| m.msgid == msgid)
        .expect("the batch is one history record");
    let x = "x".repeat(300);
    let y = "y".repeat(300);
    assert_eq!(record.text, format!("first\n{x}{y}\n\nabcd"));
    let derived: Vec<String> = ferrixd::history::message_pieces(&record)
        .into_iter()
        .enumerate()
        .map(|(i, (_, c))| ferrixd::s2s::batch_line_msgid(&msgid, i, c))
        .collect();
    assert_eq!(relayed_ids, derived, "{relayed:#?}");
    // The long line went out continued, the short pieces as one line, and
    // the first line under the batch msgid itself.
    assert_eq!(
        derived,
        [
            msgid.clone(),
            format!("{msgid}/1"),
            format!("{msgid}/2c"),
            format!("{msgid}/3"),
            format!("{msgid}/4"),
        ]
    );

    // Not remembered (as after a restart): the REDACT names the same lines.
    ctx.server
        .propagate_redact(0, "#rc", &msgid, "", std::slice::from_ref(&record), None);
    ctx.server
        .propagate_redact(0, "#rc", &msgid, "", std::slice::from_ref(&record), None);
    let mut sredacts = Vec::new();
    while let Ok(frame) = link.try_recv() {
        let line = String::from_utf8_lossy(&frame).trim_end().to_owned();
        if line.contains("SREDACT") {
            sredacts.push(line.split(' ').nth(3).unwrap().to_owned());
        }
    }
    assert_eq!(sredacts.len(), 2 * derived.len(), "{sredacts:?}");
    assert_eq!(sredacts[derived.len()..], derived[..], "{sredacts:?}");
}

#[tokio::test]
async fn a_statusmsg_multiline_batch_reaches_only_the_status_members() {
    let ctx = test_context();
    let caps = "draft/multiline batch message-tags";
    let mut alice = Conn::spawn(ctx.clone(), 12311);
    alice.register_caps("alice", caps).await;
    let mut carol = Conn::spawn(ctx.clone(), 12312);
    carol.register_caps("carol", caps).await;
    let mut bob = Conn::spawn(ctx.clone(), 12313);
    bob.register_caps("bob", caps).await;
    alice.send("JOIN #st").await;
    alice.expect("366").await;
    for c in [&mut carol, &mut bob] {
        c.send("JOIN #st").await;
        c.expect("366").await;
    }
    alice.send("MODE #st +o carol").await;
    bob.expect("MODE #st +o carol").await;

    alice.send("BATCH +s draft/multiline @#st").await;
    alice.send("@batch=s PRIVMSG @#st :ops only").await;
    alice.send("@batch=s PRIVMSG @#st :").await;
    alice.send("@batch=s PRIVMSG @#st :still ops").await;
    alice.send("BATCH -s").await;
    let seen = carol.expect("BATCH -").await;
    assert!(seen.contains("draft/multiline @#st"), "{seen}");
    assert_eq!(
        seen.lines().filter(|l| l.contains("PRIVMSG @#st")).count(),
        3,
        "{seen}"
    );

    // Neither the frames nor the blank line reach a member without status.
    alice.send("PRIVMSG #st :barrier").await;
    let rest = bob.expect("barrier").await;
    assert!(!rest.contains("BATCH") && !rest.contains("@#st"), "{rest}");
}

#[tokio::test]
async fn search_replays_a_multiline_message_as_one() {
    let ctx = test_context();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("history.db");
    let (_, sink) = ferrixd::persist::open(&path.display().to_string(), 100).unwrap();
    ctx.server.history.attach_persistence(sink);
    ctx.server
        .attach_search(ferrixd::search::SearchIndex::open(&path, 50).unwrap());

    let mut alice = Conn::spawn(ctx.clone(), 12320);
    let mut bob = Conn::spawn(ctx.clone(), 12321);
    let mut carol = Conn::spawn(ctx.clone(), 12322);
    alice
        .register_caps("alice", "draft/multiline batch message-tags echo-message")
        .await;
    bob.register_caps("bob", "soju.im/search draft/multiline batch message-tags")
        .await;
    carol
        .register_caps("carol", "soju.im/search batch message-tags")
        .await;
    for conn in [&mut alice, &mut bob, &mut carol] {
        conn.send("JOIN #mls").await;
        conn.expect("End of /NAMES").await;
    }
    alice.sync().await;
    alice.send("BATCH +ml draft/multiline #mls").await;
    alice.send("@batch=ml PRIVMSG #mls :alpha first").await;
    alice.send("@batch=ml PRIVMSG #mls :").await;
    alice.send("@batch=ml PRIVMSG #mls :omega last").await;
    alice.send("BATCH -ml").await;
    alice.expect("BATCH -").await;
    ctx.server.history.flush_barrier().unwrap().await.unwrap();

    // A multiline client: the message as one nested batch, blank line kept.
    bob.sync().await;
    bob.send("SEARCH text=alpha").await;
    let found = bob.expect("soju.im/search").await;
    let found = found + &bob.sync().await;
    assert!(found.contains("draft/multiline #mls"), "{found}");
    let lines: Vec<&str> = found
        .lines()
        .filter(|l| l.contains("PRIVMSG #mls"))
        .collect();
    assert_eq!(lines.len(), 3, "{found}");
    assert!(lines[0].ends_with(":alpha first"), "{found}");
    assert!(lines[1].ends_with("PRIVMSG #mls :"), "{found}");
    assert!(lines[2].ends_with(":omega last"), "{found}");

    // Without multiline: its non-blank lines, one message each.
    carol.sync().await;
    carol.send("SEARCH text=alpha").await;
    let found = carol.expect("soju.im/search").await;
    let found = found + &carol.sync().await;
    assert!(!found.contains("draft/multiline"), "{found}");
    let lines: Vec<&str> = found
        .lines()
        .filter(|l| l.contains("PRIVMSG #mls"))
        .collect();
    assert_eq!(lines.len(), 2, "{found}");
    assert!(lines[0].ends_with(":alpha first"), "{found}");
    assert!(lines[1].ends_with(":omega last"), "{found}");
}

// ---------------------------------------------------------------------------
// Cross-feature combinations (docs/internals/test-matrix.md)
// ---------------------------------------------------------------------------

/// A plugin that blocks any channel message containing `!`.
fn bang_blocker() -> ferrixd::plugin::PluginHost {
    let wat_src = r#"(module
      (memory (export "memory") 1)
      (func (export "alloc") (param i32) (result i32) (i32.const 1024))
      (func (export "ferrix_on_message") (param $ptr i32) (param $len i32) (result i32)
        (local $i i32)
        (local.set $i (local.get $ptr))
        (block $done
          (loop $scan
            (br_if $done (i32.ge_u (local.get $i) (i32.add (local.get $ptr) (local.get $len))))
            (if (i32.eq (i32.load8_u (local.get $i)) (i32.const 33))
              (then (return (i32.const 1))))
            (local.set $i (i32.add (local.get $i) (i32.const 1)))
            (br $scan)))
        (i32.const 0)))"#;
    let mut host = ferrixd::plugin::PluginHost::new(ferrixd::plugin::DEFAULT_FUEL);
    host.load_bytes("bang", &wat::parse_str(wat_src).unwrap())
        .unwrap();
    host
}

/// What plugins get from `user_info`, `channel_info` and `server_info` keeps
/// the fields published in `docs/public/plugin-abi.json`.
#[tokio::test]
async fn plugin_queries_answer_with_the_published_fields() {
    use ferrixd::plugin::WorldView;

    let ctx = test_context();
    let mut a = Conn::spawn(ctx.clone(), 9971);
    a.register("alice").await;
    a.send("JOIN #general").await;
    a.expect("366").await;

    let path =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../docs/public/plugin-abi.json");
    let doc: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
    for (function, answer) in [
        ("user_info", ctx.server.user_info_json("alice")),
        ("channel_info", ctx.server.channel_info_json("#general")),
        ("server_info", Some(ctx.server.server_info_json())),
    ] {
        let answer: serde_json::Value = serde_json::from_str(&answer.unwrap()).unwrap();
        let mut fields: Vec<&str> = answer
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        let mut published: Vec<&str> = doc["imports"][function]["answer"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(serde_json::Value::as_str)
            .collect();
        fields.sort_unstable();
        published.sort_unstable();
        assert_eq!(fields, published, "{function}");
    }
}

/// WASM plugins × message processing × persistence: what a plugin blocks is
/// neither delivered nor stored; what it rewrites is stored as rewritten.
/// After a restart, history and search show exactly what members saw. (The
/// channel is registered: an unregistered one created afresh starts with
/// an empty history.)
#[tokio::test]
async fn persistence_stores_what_the_plugins_let_through_as_they_left_it() {
    let dir = empty_dir("plugin-persist");
    let db = dir.path().join("ferrixd.db");
    let caps = "batch draft/chathistory server-time message-tags soju.im/search";
    let start = |plugins: ferrixd::plugin::PluginHost| {
        let ctx = persistent_context(&db);
        ctx.server.accounts.set_password("alice", pw("pw")).unwrap();
        ctx.server.attach_plugins(plugins);
        ctx
    };

    // 1. The blocker: "spam!" is dropped, "hello" passes.
    let ctx = start(bang_blocker());
    let mut alice = Conn::spawn(ctx.clone(), 12900);
    sasl_register_caps(&mut alice, "alice", pw("pw"), caps).await;
    let mut bob = Conn::spawn(ctx.clone(), 12901);
    bob.register_caps("bob", caps).await;
    for c in [&mut alice, &mut bob] {
        c.send("JOIN #mix").await;
        c.expect("End of /NAMES").await;
    }
    alice.send("REGISTER #mix").await;
    alice.expect("REGISTER SUCCESS").await;
    alice.send("PRIVMSG #mix :spam!").await;
    alice.send("PRIVMSG #mix :hello there").await;
    let seen = bob.expect("hello there").await;
    assert!(
        !seen.contains("spam!"),
        "a blocked message was delivered: {seen}"
    );
    ctx.server.history.flush_barrier().unwrap().await.unwrap();

    // 2. A rewriter (every message becomes "aaaaa"), after a restart.
    let ctx = start(growing_plugin(5));
    let mut alice = Conn::spawn(ctx.clone(), 12902);
    sasl_register_caps(&mut alice, "alice", pw("pw"), caps).await;
    let mut bob = Conn::spawn(ctx.clone(), 12903);
    bob.register_caps("bob", caps).await;
    for c in [&mut alice, &mut bob] {
        c.send("JOIN #mix").await;
        c.expect("End of /NAMES").await;
    }
    alice.send("PRIVMSG #mix :original words").await;
    bob.expect("PRIVMSG #mix :aaaaa").await;
    ctx.server.history.flush_barrier().unwrap().await.unwrap();

    // 3. Restarted without plugins: history and search agree with what
    // was delivered.
    let ctx = start(ferrixd::plugin::PluginHost::new(
        ferrixd::plugin::DEFAULT_FUEL,
    ));
    let mut carol = Conn::spawn(ctx.clone(), 12904);
    carol.register_caps("carol", caps).await;
    carol.send("JOIN #mix").await;
    carol.expect("End of /NAMES").await;
    carol.send("CHATHISTORY LATEST #mix * 50").await;
    let replay = carol.expect("BATCH -").await;
    assert!(replay.contains("PRIVMSG #mix :hello there"), "{replay}");
    assert!(replay.contains("PRIVMSG #mix :aaaaa"), "{replay}");
    assert!(
        !replay.contains("spam!"),
        "a blocked message was stored: {replay}"
    );
    assert!(
        !replay.contains("original words"),
        "the pre-rewrite text was stored: {replay}"
    );
    for (query, found) in [("hello", true), ("spam", false), ("original", false)] {
        carol.send(&format!("SEARCH in=#mix;text={query}")).await;
        let result = carol.expect("BATCH -").await;
        assert_eq!(
            result.contains("PRIVMSG #mix :"),
            found,
            "SEARCH {query}: {result}"
        );
    }
}

/// The `time` tag of the first line containing `needle`.
fn server_time_of<'a>(lines: &'a str, needle: &str) -> &'a str {
    let line = lines
        .split("\r\n")
        .find(|l| l.contains(needle))
        .unwrap_or_else(|| panic!("no line with {needle}: {lines}"));
    line.split([';', ' ', '@'])
        .find_map(|t| t.strip_prefix("time="))
        .unwrap_or_else(|| panic!("no time tag: {line}"))
}

/// Message history × reconnect × read markers: the marker an account set
/// before disconnecting comes back on the next JOIN, and `CHATHISTORY
/// AFTER` it returns exactly what was posted after it — including what
/// arrived while the account was away.
#[tokio::test]
async fn a_reconnect_resumes_at_the_read_marker_with_the_missed_messages() {
    let ctx = test_context();
    ctx.server.accounts.set_password("alice", pw("pw")).unwrap();
    let caps = "batch draft/chathistory draft/read-marker server-time message-tags";
    let mut alice = Conn::spawn(ctx.clone(), 12910);
    sasl_register_caps(&mut alice, "alice", pw("pw"), caps).await;
    let mut bob = Conn::spawn(ctx.clone(), 12911);
    bob.register("bob").await;
    for c in [&mut alice, &mut bob] {
        c.send("JOIN #resume").await;
        c.expect("End of /NAMES").await;
    }
    for n in 1..=3 {
        bob.send(&format!("PRIVMSG #resume :before {n}")).await;
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    let seen = alice.expect("before 3").await;
    let marker = server_time_of(&seen, "before 2").to_owned();
    alice
        .send(&format!("MARKREAD #resume timestamp={marker}"))
        .await;
    alice
        .expect(&format!("MARKREAD #resume timestamp={marker}"))
        .await;
    alice.send("QUIT :away").await;
    drop(alice);

    for n in 1..=2 {
        bob.send(&format!("PRIVMSG #resume :missed {n}")).await;
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    bob.sync().await;

    let mut alice = Conn::spawn(ctx.clone(), 12912);
    sasl_register_caps(&mut alice, "alice", pw("pw"), caps).await;
    alice.send("JOIN #resume").await;
    let joined = alice
        .expect(&format!("MARKREAD #resume timestamp={marker}"))
        .await;
    assert!(joined.contains("JOIN"), "{joined}");
    alice
        .send(&format!("CHATHISTORY AFTER #resume timestamp={marker} 50"))
        .await;
    let replay = alice.expect("BATCH -").await;
    let texts: Vec<&str> = replay
        .split("\r\n")
        .filter(|l| l.contains("PRIVMSG #resume :"))
        .filter_map(|l| l.split("PRIVMSG #resume :").nth(1))
        .collect();
    assert_eq!(texts, ["before 3", "missed 1", "missed 2"], "{replay}");
}

/// Subscribe to `keys` and wait for the hint to synchronize.
async fn metadata_sub(conn: &mut Conn, keys: &str) -> String {
    conn.send(&format!("METADATA * SUB {keys}")).await;
    conn.expect(" 774 ").await
}

#[tokio::test]
async fn metadata_3_can_be_set_before_registration() {
    let ctx = test_context();
    let mut a = Conn::spawn(ctx.clone(), 12401);
    a.send("CAP LS 302").await;
    let ls = a.expect("LS :").await;
    assert!(
        ls.contains("draft/metadata-3=before-connect,max-subs=20 "),
        "{ls}"
    );
    a.send("CAP REQ :batch draft/metadata-3").await;
    a.expect(" ACK ").await;

    a.send("METADATA * SET display-name :a b c").await;
    a.expect(" 761 * * display-name * :a b c").await;
    a.send("METADATA alice GET display-name").await;
    a.expect("FAIL METADATA INVALID_TARGET alice").await;
    a.send("METADATA * SUB display-name").await;
    a.expect(" 770 * display-name").await;
    a.send("NICK alice").await;
    a.send("USER alice 0 * :A").await;
    a.send("CAP END").await;
    let burst = a.expect(" 422 ").await;
    assert!(!burst.contains(" 774 "), "{burst}");
    assert!(burst.contains(" metadata alice"), "{burst}");
    assert!(
        burst.contains(" 761 alice alice display-name * :a b c"),
        "{burst}"
    );
    a.send("METADATA * SUBS").await;
    a.expect(" 772 alice display-name").await;

    // The subscriptions end with `batch`.
    a.send("CAP REQ :-batch").await;
    a.expect(" ACK ").await;
    a.send("METADATA * SUBS").await;
    let subs = a.sync().await;
    assert!(!subs.contains(" 772 "), "{subs}");

    // Without the capability nothing changes: not before registration.
    let mut b = Conn::spawn(ctx, 12402);
    b.send("CAP REQ :draft/metadata-2").await;
    b.send("METADATA * SET display-name :B").await;
    b.expect(" 451 ").await;
}

/// #256: some clients request every version they are offered.
#[tokio::test]
async fn both_metadata_versions_at_once_mean_version_3() {
    let ctx = test_context();
    let requests: [&[&str]; 4] = [
        &["batch draft/metadata-3 draft/metadata-2"],
        &["batch draft/metadata-2 draft/metadata-3"],
        &["batch draft/metadata-2", "draft/metadata-3"],
        &["batch draft/metadata-3", "draft/metadata-2"],
    ];
    for (port, lines) in (12420..).zip(requests) {
        let nick = format!("u{port}");
        let mut a = Conn::spawn(ctx.clone(), port);
        for line in lines {
            a.send(&format!("CAP REQ :{line}")).await;
            a.expect(&format!("CAP * ACK :{line}")).await;
        }
        a.send("CAP REQ :draft/metadata-2 draft/metadata-3 draft/nonsense")
            .await;
        a.expect(" NAK ").await;
        a.send("CAP LIST").await;
        let list = a.expect(" LIST :").await;
        assert!(
            list.contains("draft/metadata-2") && list.contains("draft/metadata-3"),
            "{list}"
        );
        a.send("METADATA * SUB status").await;
        a.expect(" 770 * status").await;
        a.send(&format!("NICK {nick}")).await;
        a.send("USER a 0 * :A").await;
        a.send("CAP END").await;
        a.expect(" 422 ").await;

        // The own change comes once, in the format of version 3.
        a.send("METADATA * SET status :one").await;
        let set = a.sync().await;
        assert!(!set.contains(" METADATA "), "{set}");
        assert_eq!(set.matches(" status * :one").count(), 1, "{set}");

        // Without version 3, version 2 is left, with the subscriptions.
        a.send("CAP REQ :-draft/metadata-3").await;
        a.expect(" ACK ").await;
        a.send("METADATA * SET status :two").await;
        let set = a.sync().await;
        assert!(set.contains(" METADATA "), "{set}");
        assert!(set.contains(" status * :two"), "{set}");

        a.send("CAP REQ :draft/metadata-3 -draft/metadata-2").await;
        a.expect(" ACK ").await;
        a.send("METADATA * SET status :three").await;
        let set = a.sync().await;
        assert!(!set.contains(" METADATA "), "{set}");
    }
}

/// A nick alone gives no voice: password and K-Lines are checked later.
#[tokio::test]
async fn metadata_set_before_registration_stays_unheard_until_then() {
    let ctx = test_context();
    let mut a = Conn::spawn(ctx.clone(), 12412);
    a.register_caps("alice", "draft/metadata-3 batch").await;
    metadata_sub(&mut a, "status").await;
    a.send("MONITOR + bob").await;
    a.expect(" 731 ").await;

    let mut b = Conn::spawn(ctx, 12413);
    b.send("CAP REQ :draft/metadata-3 batch").await;
    b.send("NICK bob").await;
    b.send("METADATA * SET status :early").await;
    b.expect(" 761 bob bob status * :early").await;
    b.send("METADATA * SUB status").await;
    b.send("METADATA * SYNC").await;
    b.expect(" 761 bob bob status * :early").await;
    let heard = a.sync().await;
    assert!(!heard.contains("early"), "{heard}");
    for sub in ["GET status", "LIST", "SYNC"] {
        a.send(&format!("METADATA bob {sub}")).await;
        let reply = a.expect("INVALID_TARGET bob").await;
        assert!(!reply.contains("early"), "{reply}");
    }
    a.send("WHOIS bob").await;
    let whois = a.expect(" 318 ").await;
    assert!(!whois.contains("early"), "{whois}");
    a.send("METADATA *ALL SYNC").await;
    let all = a.expect("BATCH -").await;
    assert!(!all.contains("early"), "{all}");

    b.send("USER bob 0 * :B").await;
    b.send("CAP END").await;
    let online = a.expect("BATCH -").await;
    assert!(online.contains(" 730 "), "{online}");
    assert!(
        online.contains(" 761 alice bob status * :early"),
        "{online}"
    );
}

/// Subscriptions belong to the user, but each device needs the values.
#[tokio::test]
async fn a_second_device_is_told_to_synchronize_metadata() {
    let ctx = multiclient_context(false, false);
    let mut bob = Conn::spawn(ctx.clone(), 12414);
    bob.register("bob").await;
    bob.send("JOIN #room").await;
    bob.expect(" 366 ").await;
    bob.send("METADATA * SET status :busy").await;
    bob.sync().await;

    let caps = "draft/metadata-3 batch";
    let mut a = Conn::spawn(ctx.clone(), 12415);
    sasl_register_caps(&mut a, "alice", pw("pw"), caps).await;
    a.send("JOIN #room").await;
    a.expect(" 366 ").await;
    metadata_sub(&mut a, "status").await;

    // At once for what the user has subscribed to, not again when the
    // device asks for the same.
    let mut b = Conn::spawn(ctx.clone(), 12416);
    sasl_register_caps(&mut b, "alice", pw("pw"), caps).await;
    let attached = b.expect(" 774 alice *ALL 0 :").await;
    assert!(attached.contains("JOIN #room"), "{attached}");
    b.send("METADATA * SUB status").await;
    assert!(!b.sync().await.contains(" 774 "));
    b.send("METADATA *ALL SYNC").await;
    b.expect(" 761 alice bob status * :busy").await;

    // A key the other device adds is new to this one.
    metadata_sub(&mut b, "url").await;
    metadata_sub(&mut a, "url").await;
    a.send("METADATA * SUB url").await;
    assert!(!a.sync().await.contains(" 774 "));

    // A device that asks for the capability later has heard nothing either.
    let mut c = Conn::spawn(ctx, 12417);
    sasl_register(&mut c, "alice", pw("pw"), "alice").await;
    c.sync().await;
    c.send(&format!("CAP REQ :{caps}")).await;
    c.expect(" ACK ").await;
    metadata_sub(&mut c, "status").await;
}

#[tokio::test]
async fn metadata_3_errors_name_what_was_wrong() {
    let mut a = Conn::spawn(test_context(), 12403);
    a.register_caps("alice", "draft/metadata-3 batch").await;
    for (command, answer) in [
        ("METADATA", "FAIL METADATA INVALID_PARAMS * :"),
        ("METADATA * GET", "FAIL METADATA INVALID_PARAMS GET :"),
        ("METADATA * LIST x", "FAIL METADATA INVALID_PARAMS LIST :"),
        ("METADATA * SNEEZE", "FAIL METADATA INVALID_PARAMS SNEEZE :"),
        ("METADATA * :: hi!", "FAIL METADATA INVALID_PARAMS * :"),
        (
            "METADATA * SYNC yesterday",
            "FAIL METADATA INVALID_PARAMS SYNC :",
        ),
        ("METADATA bob LIST", "FAIL METADATA INVALID_TARGET bob :"),
        (
            "METADATA bob SET k :v",
            "FAIL METADATA INVALID_TARGET bob :",
        ),
        ("METADATA bob SUB k", "FAIL METADATA INVALID_TARGET bob :"),
        (
            "METADATA * SET $url$ :v",
            "FAIL METADATA INVALID_KEY $url$ :",
        ),
        ("METADATA * GET $url$", "WARN METADATA INVALID_KEY $url$ :"),
        ("METADATA * SUB $url$", "WARN METADATA INVALID_KEY $url$ :"),
        (
            "METADATA * SET color :red",
            "FAIL METADATA INVALID_VALUE color :",
        ),
        // Removing what is not there succeeds.
        ("METADATA * SET k", " 766 alice alice k :"),
        ("METADATA * UNSUB k", " 771 alice k"),
    ] {
        a.send(command).await;
        a.expect(answer).await;
    }
    let keys = |from: u32, to: u32| {
        let keys: Vec<String> = (from..to).map(|i| format!("k{i}")).collect();
        keys.join(" ")
    };
    metadata_sub(&mut a, &keys(0, 10)).await;
    metadata_sub(&mut a, &keys(10, 19)).await;
    let last = metadata_sub(&mut a, "k0 k19 k20 k21").await;
    assert!(last.contains(" 770 alice k19"), "{last}");
    assert!(last.contains("TOO_MANY_SUBS k20 20 :"), "{last}");
    assert!(!last.contains("k21"), "{last}");
    // Nothing new, nothing to synchronize.
    a.send("METADATA * SUB k0").await;
    assert!(!a.sync().await.contains(" 774 "));
    for i in 0..20 {
        a.send(&format!("METADATA * SET m{i} :v")).await;
    }
    a.send("METADATA * SET m20 :v").await;
    a.expect("FAIL METADATA LIMIT_REACHED * 20 :").await;
}

#[tokio::test]
async fn metadata_3_subscribers_hear_of_channels_people_and_monitored_nicks() {
    let ctx = test_context();
    let mut a = Conn::spawn(ctx.clone(), 12404);
    a.register_caps("alice", "draft/metadata-3 batch labeled-response")
        .await;
    let subscribed = metadata_sub(&mut a, "display-name url").await;
    assert!(subscribed.contains(" 774 alice *ALL 0 :"), "{subscribed}");
    let mut b = Conn::spawn(ctx.clone(), 12405);
    b.register("bob").await;
    b.send("JOIN #m").await;
    b.expect(" 366 ").await;
    b.send("METADATA #m SET url :https://m/").await;
    b.send("METADATA * SET display-name :Bob").await;
    b.send("METADATA * SET secret :x").await;
    b.sync().await;

    // Joining brings the channel's and the members' subscribed keys.
    a.send("@label=j JOIN #m").await;
    let join = a.sync().await;
    let open = join
        .lines()
        .find(|l| l.contains(" metadata #m"))
        .expect("a batch");
    assert!(open.starts_with("@batch="), "nested in the label: {join}");
    assert!(join.contains(" 761 alice #m url * :https://m/"), "{join}");
    assert!(
        join.contains(" 761 alice bob display-name * :Bob"),
        "{join}"
    );
    assert!(!join.contains("secret"), "{join}");

    // Changes come as the same numerics, and only once to who made them.
    b.send("METADATA * SET display-name :Bobby").await;
    a.expect(" 761 alice bob display-name * :Bobby").await;
    b.send("METADATA #m SET url").await;
    a.expect(" 766 alice #m url :").await;
    a.send("METADATA alice SET url :https://a/").await;
    let own = a.sync().await;
    assert_eq!(own.matches(" 761 ").count(), 1, "{own}");

    // Somebody monitored counts as seen, without a common channel.
    let mut c = Conn::spawn(ctx.clone(), 12406);
    c.register("carol").await;
    c.send("METADATA * SET url :https://c/").await;
    c.sync().await;
    a.send("MONITOR + carol,dave").await;
    let monitor = a.sync().await;
    assert!(monitor.contains(" metadata carol"), "{monitor}");
    assert!(
        monitor.contains(" 761 alice carol url * :https://c/"),
        "{monitor}"
    );
    c.send("METADATA * SET url").await;
    a.expect(" 766 alice carol url :").await;
    let mut d = Conn::spawn(ctx, 12407);
    d.register("dave").await;
    let online = a.expect("BATCH -").await;
    assert!(
        online.contains(" 730 ") && online.contains(" metadata dave"),
        "{online}"
    );

    // All of it at once, everybody once.
    d.send("METADATA * SET url :https://d/").await;
    a.expect("https://d/").await;
    a.send("METADATA *ALL SYNC").await;
    let all = a.expect("BATCH -").await;
    assert!(all.contains(" metadata *ALL"), "{all}");
    for row in [
        "alice url * :https://a/",
        "bob display-name * :Bobby",
        "dave url * :https://d/",
    ] {
        assert_eq!(all.matches(row).count(), 1, "{row}: {all}");
    }

    // WHOIS has the profile as numerics.
    a.send("WHOIS bob").await;
    let whois = a.expect(" 318 ").await;
    assert!(
        whois.contains(" 760 alice bob display-name * :Bobby"),
        "{whois}"
    );
    assert!(!whois.contains(" 320 "), "{whois}");
}

#[tokio::test]
async fn metadata_of_an_invite_only_channel_is_for_its_members() {
    let ctx = test_context();
    let mut a = Conn::spawn(ctx.clone(), 12408);
    a.register("alice").await;
    a.send("JOIN #inv").await;
    a.expect(" 366 ").await;
    a.send("MODE #inv +i").await;
    a.send("METADATA #inv SET url :https://hidden/").await;
    a.expect(" 761 ").await;
    for (port, cap) in [(12409, "draft/metadata-2"), (12410, "draft/metadata-3")] {
        let mut b = Conn::spawn(ctx.clone(), port);
        b.register_caps(&format!("b{port}"), &format!("{cap} batch"))
            .await;
        b.send("METADATA * SUB url").await;
        for sub in ["GET url", "LIST", "SYNC"] {
            b.send(&format!("METADATA #inv {sub}")).await;
            let reply = b.expect("INVALID_TARGET #inv").await;
            assert!(!reply.contains("hidden"), "{reply}");
        }
    }
}

#[tokio::test]
async fn a_metadata_sync_that_does_not_fit_is_postponed() {
    let mut ctx = test_context();
    ctx.sendq_lines = 60;
    let mut a = Conn::spawn(ctx, 12411);
    a.register_caps("alice", "draft/metadata-3 batch").await;
    metadata_sub(&mut a, "url").await;
    a.send("JOIN #small").await;
    a.expect(" 774 alice #small 2 :").await;
    // Asked for, it is streamed.
    a.send("METADATA #small SYNC").await;
    a.expect(" metadata #small").await;
    a.expect("BATCH -").await;
}

/// A registered client with `caps` (may be empty) that joined `channels`.
async fn client(ctx: &ConnContext, port: u16, nick: &str, caps: &str, channels: &[&str]) -> Conn {
    let mut conn = Conn::spawn(ctx.clone(), port);
    if caps.is_empty() {
        conn.register(nick).await;
    } else {
        conn.register_caps(nick, caps).await;
    }
    for channel in channels {
        conn.send(&format!("JOIN {channel}")).await;
        conn.expect(" 366 ").await;
    }
    conn.sync().await;
    conn
}

/// Send `line` and return everything received up to the next barrier.
async fn reply(conn: &mut Conn, line: &str) -> String {
    conn.sync().await;
    conn.send(line).await;
    conn.sync().await
}

fn context_with_casemapping(casemapping: CaseMapping) -> ConnContext {
    let mut ctx = test_context();
    let info = ServerInfo {
        casemapping,
        ..ctx.server.info.clone()
    };
    ctx.server = Server::new(info);
    ctx
}

#[tokio::test]
async fn tagmsg_obeys_the_moderated_mode() {
    let ctx = test_context();
    let mut op = client(&ctx, 13001, "opal", "message-tags", &["#m"]).await;
    let mut usr = client(&ctx, 13002, "usr", "message-tags", &["#m"]).await;
    reply(&mut op, "MODE #m +m").await;
    let refused = reply(&mut usr, "@+draft/react=x;+draft/reply=1 TAGMSG #m").await;
    assert!(refused.contains(" 404 usr #m "), "{refused}");
    assert!(!op.sync().await.contains("TAGMSG"));
    reply(&mut op, "MODE #m +v usr").await;
    let sent = reply(&mut usr, "@+draft/react=x;+draft/reply=1 TAGMSG #m").await;
    assert!(!sent.contains(" 404 "), "{sent}");
    assert!(op.sync().await.contains("TAGMSG #m"));
}

#[tokio::test]
async fn tagmsg_reaches_a_statusmsg_audience_only() {
    let ctx = test_context();
    let caps = "message-tags draft/chathistory batch draft/event-playback";
    let mut op = client(&ctx, 13003, "opal", caps, &["#m"]).await;
    let mut usr = client(&ctx, 13004, "usr", caps, &["#m"]).await;
    let mut other = client(&ctx, 13005, "other", caps, &["#m"]).await;
    let sent = reply(&mut usr, "@+draft/react=x TAGMSG @#m").await;
    assert!(!sent.contains(" 401 "), "{sent}");
    assert!(op.sync().await.contains("TAGMSG @#m"));
    assert!(!other.sync().await.contains("TAGMSG"));
    let history = reply(&mut other, "CHATHISTORY LATEST #m * 50").await;
    assert!(!history.contains("TAGMSG"), "{history}");
}

#[tokio::test]
async fn a_nick_ban_covers_the_rfc1459_spellings() {
    let ctx = context_with_casemapping(CaseMapping::Rfc1459);
    let mut op = client(&ctx, 13006, "opal", "", &["#m"]).await;
    reply(&mut op, "MODE #m +b us[r]!*@*").await;
    let mut same = client(&ctx, 13007, "us{r}", "", &[]).await;
    let joined = reply(&mut same, "JOIN #m").await;
    assert!(joined.contains(" 474 "), "{joined}");
    ctx.server
        .add_kline("k{x}!*@*".into(), "no".into(), "test".into());
    assert!(ctx.server.matches_kline("K[X]!u@h").is_some());

    let ascii = test_context();
    let mut op = client(&ascii, 13008, "opal", "", &["#m"]).await;
    reply(&mut op, "MODE #m +b us[r]!*@*").await;
    let mut other = client(&ascii, 13009, "us{r}", "", &[]).await;
    let joined = reply(&mut other, "JOIN #m").await;
    assert!(joined.contains(" JOIN "), "{joined}");
}

#[tokio::test]
async fn an_ipv4_client_on_a_dual_stack_listener_is_an_ipv4_client() {
    let ctx = test_context();
    let mut mapped = Conn::spawn_from(ctx.clone(), "[::ffff:192.0.2.7]:4000", false);
    let welcome = mapped.register("mapped").await;
    assert!(welcome.contains("mapped!~mapped@192.0.2.7"), "{welcome}");
    ctx.server
        .add_dline("192.0.2.*".into(), "range".into(), "test".into());
    let mut banned = Conn::spawn_from(ctx.clone(), "[::ffff:192.0.2.8]:4001", false);
    banned.expect("D-Lined: range").await;

    // An address never starts a parameter with a colon.
    let mut local = Conn::spawn_from(ctx, "[::1]:4002", false);
    let welcome = local.register("local").await;
    assert!(welcome.contains("local!~local@0::1"), "{welcome}");
}

#[tokio::test]
async fn a_kick_on_an_anonymous_channel_names_nobody() {
    let ctx = test_context();
    let caps = "message-tags draft/chathistory batch draft/event-playback";
    let mut op = client(&ctx, 13010, "opal", caps, &["&an"]).await;
    let mut wit = client(&ctx, 13011, "wit", caps, &["&an"]).await;
    let mut usr = client(&ctx, 13012, "usr", caps, &["&an"]).await;
    reply(&mut op, "MODE &an +a").await;
    wit.sync().await;
    reply(&mut op, "KICK &an usr").await;
    let seen = wit.sync().await;
    assert!(seen.contains("KICK &an anonymous :anonymous"), "{seen}");
    assert!(!seen.contains("opal"), "{seen}");
    let history = reply(&mut wit, "CHATHISTORY LATEST &an * 50").await;
    let kick = history.lines().find(|l| l.contains(" KICK ")).unwrap();
    assert!(kick.contains("KICK &an anonymous :anonymous"), "{kick}");
    // Whoever was kicked learns that it was them, not by whom.
    let told = usr.expect("KICK &an").await;
    assert!(
        told.contains(":anonymous!anonymous@anonymous. KICK &an usr :"),
        "{told}"
    );
    // The same goes for a plugin's kick.
    reply(&mut usr, "JOIN &an").await;
    wit.sync().await;
    ctx.server
        .apply_plugin_actions(vec![ferrixd::plugin::Action::Kick {
            channel: "&an".into(),
            nick: "usr".into(),
            reason: "spam".into(),
        }]);
    usr.expect("KICK &an usr :spam").await;
    let seen = wit.sync().await;
    assert!(seen.contains("KICK &an anonymous :spam"), "{seen}");
    assert!(!seen.contains("usr"), "{seen}");
}

#[tokio::test]
async fn read_markers_end_with_their_guest_and_never_lie_ahead() {
    let ctx = test_context();
    let mut usr = client(&ctx, 13013, "usr", "draft/read-marker", &[]).await;
    let set = reply(&mut usr, "MARKREAD #m timestamp=2999-01-01T00:00:00.000Z").await;
    assert!(set.contains("MARKREAD #m timestamp="), "{set}");
    assert!(!set.contains("2999"), "{set}");
    // … but for a linked server's clock that is a little ahead.
    let ahead = ferrixd::state::format_server_time(ferrixd::state::now_millis() + 5000);
    let set = reply(&mut usr, &format!("MARKREAD #n timestamp={ahead}")).await;
    assert!(set.contains(&ahead), "{set}");
    // Kept through a nick change …
    reply(&mut usr, "NICK moved").await;
    let kept = reply(&mut usr, "MARKREAD #m").await;
    assert!(kept.contains("MARKREAD #m timestamp="), "{kept}");
    // … which leaves nothing at the old nick, and gone with the user.
    let mut next = client(&ctx, 13014, "usr", "draft/read-marker", &[]).await;
    let none = reply(&mut next, "MARKREAD #m").await;
    assert!(none.contains("MARKREAD #m *"), "{none}");
    usr.send("QUIT").await;
    usr.expect("ERROR").await;
    reply(&mut next, "NICK moved").await;
    let none = reply(&mut next, "MARKREAD #m").await;
    assert!(none.contains("MARKREAD #m *"), "{none}");
    let long = "x".repeat(300);
    let refused = reply(&mut next, &format!("MARKREAD {long}")).await;
    assert!(
        refused.contains("FAIL MARKREAD INVALID_PARAMS"),
        "{refused}"
    );
}

#[tokio::test]
async fn read_markers_are_bounded_and_deleted_with_the_account() {
    let ctx = test_context();
    let mut alice = client(&ctx, 13017, "alice", "draft/account-registration", &[]).await;
    let made = reply(&mut alice, "REGISTER * * password1").await;
    assert!(made.contains("REGISTER SUCCESS"), "{made}");
    let server = &ctx.server;
    for i in 0..1100 {
        server.read_marker_advance("a\0alice", &format!("#c{i}"), 1000 + i);
    }
    assert_eq!(server.read_marker_get("a\0alice", "#c99"), None);
    assert_eq!(server.read_marker_get("a\0alice", "#c100"), Some(1100));
    let dropped = reply(&mut alice, "ACCOUNT DROP password1").await;
    assert!(dropped.contains("DROPPED"), "{dropped}");
    assert_eq!(server.read_marker_get("a\0alice", "#c1000"), None);
}

/// The msgid of the message with `text` in `lines`.
fn msgid_in(lines: &str, text: &str) -> String {
    let line = lines.lines().find(|l| l.contains(text)).unwrap();
    let tag = line.split("msgid=").nth(1).unwrap();
    tag.split([';', ' ']).next().unwrap().to_owned()
}

/// The lines inside the batch of a `CHATHISTORY` answer, shortened: `text`
/// of a message, `reaction` in brackets, `*` before a context message.
fn page_of(answer: &str) -> Vec<String> {
    answer
        .lines()
        .filter(|l| l.contains("batch="))
        .map(|l| {
            let context = if l.contains("draft/chathistory-context") {
                "*"
            } else {
                ""
            };
            let of = |tag: &str| {
                let value = l.split(&format!("{tag}=")).nth(1)?;
                value.split([';', ' ']).next()
            };
            if let Some(reaction) = of("+draft/react") {
                format!("{context}[+{reaction}]")
            } else if let Some(reaction) = of("+draft/unreact") {
                format!("{context}[-{reaction}]")
            } else if l.contains(" PRIVMSG ") {
                format!("{context}{}", l.rsplit(':').next().unwrap_or_default())
            } else {
                format!("{context}{l}")
            }
        })
        .collect()
}

/// What `SEARCH` finds is a message, as it was delivered: without what
/// `CHATHISTORY` sends along with it.
#[tokio::test]
async fn a_search_finds_messages_without_their_reactions() {
    let dir = empty_dir("search-context");
    let ctx = persistent_context(&dir.path().join("ferrixd.db"));
    let caps = "message-tags draft/chathistory batch echo-message soju.im/search";
    let mut abot = client(&ctx, 13040, "abot", caps, &["#r"]).await;
    reply(&mut abot, "MODE abot +B").await;
    let first = msgid_in(&reply(&mut abot, "PRIVMSG #r :needle one").await, "needle");
    reply(&mut abot, "MODE abot -B").await;
    reply(&mut abot, "PRIVMSG #r :needle two").await;
    let react = format!("@+draft/react=needle;+draft/reply={first} TAGMSG #r");
    reply(&mut abot, &react).await;
    ctx.server.history.flush_barrier().unwrap().await.unwrap();

    // The reaction is there, but not for a search.
    let page = reply(&mut abot, "CHATHISTORY LATEST #r * 10").await;
    assert_eq!(page_of(&page), ["needle one", "*[+needle]", "needle two"]);
    for query in ["text=needle", "in=#r", "in=#r;text=needle"] {
        let found = reply(&mut abot, &format!("SEARCH {query}")).await;
        assert!(!found.contains("TAGMSG"), "{query}: {found}");
        assert!(!found.contains("chathistory-context"), "{query}: {found}");
        for (text, bot) in [("needle one", true), ("needle two", false)] {
            let line = found.lines().find(|l| l.ends_with(text)).expect(text);
            let tags = line.trim_start_matches('@').split(' ').next().unwrap();
            assert_eq!(tags.split(';').any(|t| t == "bot"), bot, "{query}: {line}");
        }
    }
}

#[tokio::test]
async fn reactions_come_with_their_message_in_the_history() {
    let ctx = test_context();
    let plain = "message-tags draft/chathistory batch echo-message";
    let mut bob = client(&ctx, 13030, "bob", plain, &["#r"]).await;
    let mut first = String::new();
    for text in ["one", "two", "three"] {
        let echo = reply(&mut bob, &format!("PRIVMSG #r :{text}")).await;
        if text == "one" {
            first = msgid_in(&echo, "one");
        }
    }
    for tags in [
        "+draft/react=x",
        "+draft/react=y",
        "+draft/unreact=y",
        "+draft/react=z",
    ] {
        reply(&mut bob, &format!("@{tags};+draft/reply={first} TAGMSG #r")).await;
    }
    reply(&mut bob, "PRIVMSG #r :four").await;

    // After their message although newer than the page, and not counted.
    let page = reply(
        &mut bob,
        "CHATHISTORY AFTER #r timestamp=2000-01-01T00:00:00.000Z 2",
    )
    .await;
    assert_eq!(page_of(&page), ["one", "*[+x]", "*[-y]", "*[+z]", "two"]);
    assert!(!page.contains("draft/chathistory-end"), "{page}");
    // Nothing for messages without reactions, nor for reactions elsewhere.
    let page = reply(&mut bob, "CHATHISTORY LATEST #r * 2").await;
    assert_eq!(page_of(&page), ["three", "four"]);

    // With draft/event-playback, a reaction keeps its own place where its
    // message is not on the page, and is never sent twice.
    let events = "message-tags draft/chathistory batch draft/event-playback";
    let mut eve = client(&ctx, 13031, "eve", events, &[]).await;
    reply(&mut eve, "JOIN #r").await;
    let four = msgid_in(&reply(&mut bob, "CHATHISTORY LATEST #r * 1").await, "four");
    let page = reply(&mut eve, &format!("CHATHISTORY BEFORE #r msgid={four} 5")).await;
    assert_eq!(
        page_of(&page),
        ["three", "[+x]", "[+y]", "[-y]", "[+z]"],
        "{page}"
    );
    // Room for more messages where the reactions no longer count.
    let page = reply(&mut eve, &format!("CHATHISTORY BEFORE #r msgid={four} 7")).await;
    assert!(
        page_of(&page)
            .ends_with(&["one", "*[+x]", "*[-y]", "*[+z]", "two", "three"].map(str::to_owned)),
        "{page}"
    );

    // A client that cannot read tags gets no TAGMSG at all.
    let mut old = client(&ctx, 13032, "old", "draft/chathistory batch", &["#r"]).await;
    let page = reply(&mut old, "CHATHISTORY LATEST #r * 50").await;
    assert!(!page.contains("TAGMSG"), "{page}");
    assert!(page.contains("one"), "{page}");
}

#[tokio::test]
async fn a_reaction_in_a_direct_message_follows_its_account_and_ends_with_a_redaction() {
    let ctx = test_context();
    let caps = "message-tags draft/chathistory batch echo-message draft/message-redaction \
                draft/account-registration";
    let mut eve = client(&ctx, 13035, "eve", caps, &[]).await;
    let mut usr = client(&ctx, 13036, "usr", caps, &[]).await;
    for conn in [&mut eve, &mut usr] {
        let made = reply(conn, "REGISTER * * password1").await;
        assert!(made.contains("REGISTER SUCCESS"), "{made}");
    }
    let id = msgid_in(&reply(&mut usr, "PRIVMSG eve :hello").await, "hello");
    reply(&mut eve, &format!("@+draft/react=x;+reply={id} TAGMSG usr")).await;
    let y = reply(&mut eve, &format!("@+draft/react=y;+reply={id} TAGMSG usr")).await;
    let page = reply(&mut usr, "CHATHISTORY LATEST eve * 50").await;
    assert_eq!(page_of(&page), ["hello", "*[+x]", "*[+y]"], "{page}");

    // Taken back under another nick: only that is sent.
    reply(&mut eve, "NICK eva").await;
    reply(
        &mut eve,
        &format!("@+draft/unreact=x;+reply={id} TAGMSG usr"),
    )
    .await;
    let page = reply(&mut usr, "CHATHISTORY LATEST eva * 50").await;
    assert_eq!(page_of(&page), ["hello", "*[+y]", "*[-x]"], "{page}");

    // A deleted reaction is gone, and with a deleted message all of its own.
    let y = msgid_in(&y, "TAGMSG");
    reply(&mut eve, &format!("REDACT usr {y}")).await;
    let page = reply(&mut usr, "CHATHISTORY LATEST eva * 50").await;
    assert_eq!(page_of(&page), ["hello", "*[-x]"], "{page}");
    reply(&mut usr, &format!("REDACT eva {id}")).await;
    let page = reply(&mut usr, "CHATHISTORY LATEST eva * 50").await;
    assert!(page_of(&page).is_empty(), "{page}");
}

#[tokio::test]
async fn a_silenced_reaction_does_not_come_with_its_message() {
    let ctx = test_context();
    let caps = "message-tags draft/chathistory batch echo-message";
    let mut bad = client(&ctx, 13033, "bad", caps, &[]).await;
    let mut usr = client(&ctx, 13034, "usr", caps, &[]).await;
    let sent = reply(&mut usr, "PRIVMSG bad :hello").await;
    let id = msgid_in(&sent, "hello");
    reply(&mut bad, &format!("@+draft/react=x;+reply={id} TAGMSG usr")).await;
    reply(&mut usr, "SILENCE +bad!*@*").await;
    reply(&mut bad, &format!("@+draft/react=y;+reply={id} TAGMSG usr")).await;
    let page = reply(&mut usr, "CHATHISTORY LATEST bad * 50").await;
    assert_eq!(page_of(&page), ["hello", "*[+x]"], "{page}");
    // The sender's own history shows what it sent.
    let page = reply(&mut bad, "CHATHISTORY LATEST usr * 50").await;
    assert_eq!(page_of(&page), ["hello", "*[+x]", "*[+y]"], "{page}");
}

#[tokio::test]
async fn silence_covers_tagmsg_invite_and_the_history() {
    let ctx = test_context();
    let caps = "message-tags draft/chathistory batch draft/event-playback";
    let mut bad = client(&ctx, 13015, "bad", caps, &["#i"]).await;
    let mut usr = client(&ctx, 13016, "usr", caps, &[]).await;
    reply(&mut bad, "PRIVMSG usr :before").await;
    reply(&mut usr, "SILENCE +bad!*@*").await;
    for line in [
        "PRIVMSG usr :hidden",
        "@+typing=active TAGMSG usr",
        "@+draft/react=x TAGMSG usr",
        "INVITE usr #i",
    ] {
        reply(&mut bad, line).await;
    }
    let seen = usr.sync().await;
    for word in ["hidden", "TAGMSG", "INVITE"] {
        assert!(!seen.contains(word), "{word}: {seen}");
    }
    reply(&mut usr, "SILENCE -bad!*@*").await;
    let history = reply(&mut usr, "CHATHISTORY LATEST bad * 50").await;
    assert!(history.contains("before"), "{history}");
    assert!(!history.contains("hidden"), "{history}");
    assert!(!history.contains("TAGMSG"), "{history}");
    // The sender's own history shows what it sent.
    let own = reply(&mut bad, "CHATHISTORY LATEST usr * 50").await;
    assert!(own.contains("hidden"), "{own}");
}

/// `config` (TOML) with the entries every configuration needs.
fn parse_config(config: &str) -> Result<Config, ferrixd::config::ConfigError> {
    Config::from_toml(&format!(
        "[server]\nname = \"irc.test\"\nnetwork = \"TestNet\"\nsid = \"42T\"\n\
         tls_bind = \"127.0.0.1:0\"\n[tls]\ncert = \"c\"\nkey = \"k\"\n{config}"
    ))
}

/// A context whose operators and bans come from `config` (TOML).
fn context_with_config(config: &str) -> ConnContext {
    let ctx = test_context();
    let config = parse_config(config).unwrap();
    ctx.server.apply_config(&config).unwrap();
    ctx
}

async fn oper(ctx: &ConnContext, port: u16, nick: &str) -> Conn {
    let mut conn = client(ctx, port, nick, "", &[]).await;
    let up = reply(&mut conn, "OPER root pw").await;
    assert!(up.contains(" 381 "), "{up}");
    conn
}

const ROOT: &str = "[[operators]]\nname = \"root\"\npassword = \"pw\"\n";

#[tokio::test]
async fn a_ban_keeps_its_reason_and_its_setter() {
    let config = format!("{ROOT}[[bans]]\nmask = \"*@192.0.2.1\"\nreason = \"file\"\n");
    let ctx = context_with_config(&config);
    // An operator may be called like anything.
    let mut op = oper(&ctx, 13109, "config").await;
    reply(&mut op, "KLINE *@203.0.113.7 spamming several channels").await;
    let stats = reply(&mut op, "STATS k").await;
    assert!(
        stats.contains("spamming several channels (set by config)"),
        "{stats}"
    );
    ctx.server
        .apply_config(&parse_config(&config).unwrap())
        .unwrap();
    let masks: Vec<_> = ctx
        .server
        .bans_snapshot(None)
        .into_iter()
        .map(|b| b.mask)
        .collect();
    assert_eq!(masks.len(), 2, "{masks:?}");
}

#[tokio::test]
async fn the_dashboard_hides_channels_from_who_may_not_see_them() {
    use ferrixd::netclient::{Limits, request};
    let ctx = context_with_config(
        "[[operator_classes]]\nname = \"viewer\"\nprivileges = [\"dashboard\"]\n\
         [[operator_classes]]\nname = \"auditor\"\nprivileges = [\"dashboard\", \"inspect\"]\n\
         [[operators]]\nname = \"vera\"\npassword = \"pw\"\nclass = \"viewer\"\n\
         [[operators]]\nname = \"axel\"\npassword = \"pw\"\nclass = \"auditor\"\n",
    );
    let mut usr = client(&ctx, 13110, "usr", "", &["#open", "#secret"]).await;
    reply(&mut usr, "MODE #secret +s").await;
    ctx.server.register_channel("#secret", "usr");
    let dir = tempfile::tempdir().unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let service = ferrixd::admin::AdminService::new(
        ctx.server.clone(),
        dir.path().to_path_buf(),
        false,
        3600,
        None,
    );
    tokio::spawn(ferrixd::httpd::serve(listener, None, service));
    let post = async |path: &str, cookie: &str, body: String| {
        let headers = [
            ("X-Ferrixd-Admin", "1"),
            ("Content-Type", "application/json"),
            ("Cookie", cookie),
        ];
        let url = format!("{base}{path}");
        request(
            "POST",
            &url,
            &headers,
            Some(body.as_bytes()),
            Limits::default(),
        )
        .await
        .unwrap()
    };
    let mut seen = Vec::new();
    for name in ["vera", "axel"] {
        let login = format!(r#"{{"name":"{name}","password":"pw"}}"#);
        let login = post("/api/login", "", login).await;
        let cookie = login.header("set-cookie").unwrap();
        let cookie = cookie.split(';').next().unwrap();
        for ask in [r#""channels""#, r#""channel","args":["list"]"#] {
            let answer = post("/api/control", cookie, format!(r#"{{"cmd":{ask}}}"#)).await;
            seen.push(String::from_utf8(answer.body).unwrap().contains("#secret"));
        }
    }
    assert_eq!(seen, [false, false, true, true]);
    // Nor after everybody left.
    reply(&mut usr, "PART #secret").await;
    assert!(ctx.server.is_channel_hidden("#secret"));
}

#[tokio::test]
async fn a_ban_exists_once_and_can_end() {
    let ctx = context_with_config(ROOT);
    let mut op = oper(&ctx, 13101, "opal").await;
    let first = reply(&mut op, "KLINE 60 foo!*@* :reason one").await;
    assert!(first.contains("Added K-Line for foo!*@* for 1h"), "{first}");
    let again = reply(&mut op, "KLINE FOO!*@* :reason two").await;
    assert!(again.contains("Replaced K-Line for FOO!*@* ("), "{again}");
    let stats = reply(&mut op, "STATS k").await;
    assert_eq!(stats.matches(" 216 ").count(), 1, "{stats}");
    assert!(stats.contains("reason two (set by opal)"), "{stats}");
    reply(&mut op, "KLINE 1d12h bar!*@*").await;
    let stats = reply(&mut op, "STATS k").await;
    assert!(stats.contains("ends in 1d 1"), "{stats}");

    // A duration is never banned as a nick.
    for line in ["KLINE 60", "KLINE 1h 30m!*@* :x"] {
        reply(&mut op, line).await;
    }
    assert!(ctx.server.matches_kline("60!u@h").is_none());

    // One that ended bans nobody and leaves the list.
    ctx.server.store_ban(ServerBan {
        kind: BanKind::Kline,
        mask: "past!*@*".into(),
        reason: "x".into(),
        set_by: "opal".into(),
        set_at: 1,
        expires_at: Some(2),
        local: true,
    });
    assert!(ctx.server.matches_kline("past!u@h").is_none());
    assert_eq!(ctx.server.expire_bans().len(), 1);
}

#[tokio::test]
async fn stats_tells_g_lines_from_k_lines() {
    let ctx = context_with_config(ROOT);
    let mut op = oper(&ctx, 13102, "opal").await;
    reply(&mut op, "GLINE gg!*@* :net").await;
    reply(&mut op, "KLINE kk!*@* :here").await;
    let g = reply(&mut op, "STATS g").await;
    assert!(g.contains(" 247 opal G gg!*@* "), "{g}");
    assert!(!g.contains("kk!"), "{g}");
    let k = reply(&mut op, "STATS k").await;
    assert!(k.contains(" 216 opal K kk!*@* "), "{k}");
    assert!(!k.contains("gg!"), "{k}");
}

#[tokio::test]
async fn bans_take_address_ranges() {
    let ctx = context_with_config(&format!(
        "{ROOT}[[bans]]\nmask = \"*!*@203.0.113.0/24\"\nreason = \"range\"\n"
    ));
    let mut hit = Conn::spawn_from(ctx.clone(), "203.0.113.9:1", false);
    hit.send("NICK a").await;
    hit.send("USER a 0 * :a").await;
    hit.expect("K-Lined: range").await;

    let mut op = oper(&ctx, 13103, "opal").await;
    let mut six = Conn::spawn_from(ctx.clone(), "[2001:db8:5::1]:1", false);
    six.register("six").await;
    let set = reply(&mut op, "KLINE *!*@2001:db8::/32 :v6").await;
    assert!(set.contains("(1 user(s) affected)"), "{set}");
    six.expect("K-Lined: v6").await;
    let set = reply(&mut op, "DLINE 192.0.2.0/24 :v4").await;
    assert!(set.contains("Added D-Line"), "{set}");
    Conn::spawn_from(ctx.clone(), "192.0.2.200:1", false)
        .expect("D-Lined: v4")
        .await;
    for bad in [
        "KLINE *!*@192.0.2.0/33",
        "DLINE 192.0.2.0/33",
        "DLINE a!*@*",
    ] {
        let refused = reply(&mut op, bad).await;
        assert!(refused.contains("refused: "), "{bad}: {refused}");
    }
    let bad = "[[bans]]\nmask = \"*!*@10.0.0.0/40\"\n";
    assert!(parse_config(bad).is_err());
}

#[tokio::test]
async fn a_channel_ban_on_a_range_does_not_see_behind_a_cloak() {
    let mut info = test_context().server.info.clone();
    info.cloak_key = Some("0123456789abcdef0123456789abcdef".into());
    let mut ctx = test_context();
    ctx.server = Server::new(info);
    let mut op = client(&ctx, 13104, "opal", "", &["#r"]).await;
    reply(&mut op, "MODE #r +b *!*@198.51.100.0/24").await;
    let mut other = Conn::spawn_from(ctx.clone(), "198.51.100.7:1", false);
    other.register("other").await;
    let joined = reply(&mut other, "JOIN #r").await;
    assert!(joined.contains(" 366 "), "{joined}");
}

#[tokio::test]
async fn a_ban_on_everybody_needs_force() {
    let ctx = context_with_config(ROOT);
    let mut op = oper(&ctx, 13105, "opal").await;
    for line in [
        "KLINE *",
        "KLINE *!*@*.*",
        "GLINE *!*@0.0.0.0/0",
        "DLINE *",
        "DLINE 0::/0",
        "KLINE opal!*@*",
    ] {
        let refused = reply(&mut op, line).await;
        assert!(refused.contains("add -force"), "{line}: {refused}");
    }
    assert!(ctx.server.bans_snapshot(None).is_empty());
    for args in [vec!["add", "kline", "*"], vec!["add", "dline", "*"]] {
        let args: Vec<String> = args.into_iter().map(str::to_owned).collect();
        let refused =
            ferrixd::control::execute(&ctx.server, "bans", &args, Default::default()).await;
        assert!(refused.unwrap_err().contains("add -force"));
    }
    ctx.server
        .apply_plugin_actions(vec![ferrixd::plugin::Action::Kline {
            mask: "*".into(),
            reason: "oops".into(),
            set_by: "plugin:p".into(),
        }]);
    assert!(ctx.server.bans_snapshot(None).is_empty());
    let forced = reply(&mut op, "DLINE -force 5 192.0.0.0/2 :lockdown").await;
    assert!(forced.contains("D-Line for 192.0.0.0/2 for 5m"), "{forced}");
}

#[tokio::test]
async fn an_operator_class_limits_the_commands() {
    let ctx = context_with_config(
        "[[operator_classes]]\nname = \"helper\"\nprivileges = [\"kill\", \"kline\"]\n\
         [[operators]]\nname = \"root\"\npassword = \"pw\"\nclass = \"helper\"\n",
    );
    let mut op = oper(&ctx, 13106, "helper").await;
    let mut victim = client(&ctx, 13107, "victim", "", &["#hidden"]).await;
    reply(&mut victim, "MODE #hidden +s").await;
    for (line, privilege) in [
        ("GLINE a!*@*", "gline"),
        ("DLINE 192.0.2.1", "dline"),
        ("DIE", "die"),
        ("RESTART", "die"),
        ("REHASH", "rehash"),
        ("CONNECT x", "link"),
        ("SQUIT x", "link"),
        ("WALLOPS x", "wallops"),
        ("GLOBOPS x", "wallops"),
        ("CHGHOST victim x", "chghost"),
        ("STATS k", "inspect"),
        ("SAMODE #hidden +t", "override"),
        ("SAJOIN #hidden", "override"),
        ("ACCOUNT SET a DROP", "accounts"),
    ] {
        let refused = reply(&mut op, line).await;
        assert!(
            refused.contains(&format!(" 723 helper {privilege} ")),
            "{line}: {refused}"
        );
    }
    let names = reply(&mut op, "WHOIS victim").await;
    assert!(!names.contains("#hidden"), "{names}");
    assert!(!names.contains(" 338 "), "{names}");
    assert!(reply(&mut op, "KLINE a!*@*").await.contains("Added K-Line"));
    reply(&mut op, "KILL victim :bye").await;
    victim.expect("Killed (helper: bye)").await;

    let unknown = "[[operator_classes]]\nname = \"c\"\nprivileges = [\"fly\"]\n";
    assert!(parse_config(unknown).is_err());
}

#[tokio::test]
async fn an_operator_chooses_the_server_notices() {
    let ctx = context_with_config(ROOT);
    let mut op = oper(&ctx, 13108, "opal").await;
    let mut quiet = oper(&ctx, 13109, "quiet").await;
    let mut user = client(&ctx, 13110, "user", "", &[]).await;
    let set = reply(&mut op, "MODE opal +s connect,ban").await;
    assert!(set.contains(" 008 opal +connect,ban "), "{set}");
    let set = reply(&mut op, "MODE opal +s +oper,kill,flood,-ban").await;
    assert!(set.contains(" 008 opal +connect,kill,oper,flood "), "{set}");
    assert!(reply(&mut op, "MODE opal").await.contains("+os"));
    // Not for others.
    let refused = reply(&mut user, "MODE user +s").await;
    assert!(!refused.contains(" 008 "), "{refused}");

    let mut late = Conn::spawn_from(ctx.clone(), "192.0.2.77:9", false);
    late.register("late").await;
    op.expect("*** connect: late!~late@192.0.2.77 connected")
        .await;
    reply(&mut late, "OPER root wrong").await;
    op.expect("*** oper: failed OPER root by late!").await;
    reply(&mut op, "KILL late :out").await;
    op.expect("*** connect: late!~late@192.0.2.77 disconnected")
        .await;
    assert!(!quiet.sync().await.contains("***"));
    assert!(!user.sync().await.contains("***"));
    let gone = reply(&mut op, "MODE opal -s").await;
    assert!(
        gone.contains("MODE opal -s") || gone.contains("MODE opal :-s"),
        "{gone}"
    );
}

#[tokio::test]
async fn an_operator_repairs_a_channel_in_the_open() {
    let ctx = context_with_config(ROOT);
    let mut a = client(&ctx, 13111, "alice", "", &["#c"]).await;
    reply(&mut a, "MODE #c -o alice").await;
    reply(&mut a, "MODE #c +i").await;
    let mut op = oper(&ctx, 13112, "opal").await;
    reply(&mut op, "SAMODE #c +ik-t secret").await;
    let seen = a.sync().await;
    assert!(seen.contains("MODE #c +ik-t secret"), "{seen}");
    assert!(
        seen.contains("NOTICE #c :IRC operator opal used SAMODE +ik-t secret"),
        "{seen}"
    );
    let joined = reply(&mut op, "SAJOIN #c").await;
    assert!(joined.contains(" 366 "), "{joined}");
    assert!(a.sync().await.contains("IRC operator opal used SAJOIN"));
    reply(&mut op, "SAMODE #c +o alice").await;
    assert!(a.sync().await.contains("MODE #c +o alice"));
    let refused = reply(&mut a, "SAMODE #c +t").await;
    assert!(refused.contains(" 481 "), "{refused}");
}

#[tokio::test]
async fn runtime_bans_survive_a_restart() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("ferrixd.db").display().to_string();
    let start = || {
        let ctx = context_with_config(&format!("{ROOT}[[bans]]\nmask = \"cfg!*@*\"\n"));
        let (store, records) = ferrixd::chanreg::ChanRegStore::open(&path).unwrap();
        ctx.server.attach_chanreg(store, records).unwrap();
        ctx
    };
    let ctx = start();
    let mut op = oper(&ctx, 13113, "opal").await;
    for line in [
        "KLINE 1d keep!*@* :k",
        "GLINE net!*@* :g",
        "DLINE 192.0.2.0/24 :d",
        "KLINE gone!*@* :x",
        "UNKLINE GONE!*@*",
    ] {
        reply(&mut op, line).await;
    }
    let before = ctx.server.bans_snapshot(None);
    assert_eq!(before.len(), 4);
    drop(op);
    let after = start().server.bans_snapshot(None);
    let sorted = |mut bans: Vec<ServerBan>| {
        bans.sort_by(|a, b| a.mask.cmp(&b.mask));
        bans
    };
    let (mut before, mut after) = (sorted(before), sorted(after));
    for list in [&mut before, &mut after] {
        assert_eq!(
            list.iter()
                .filter(|b| b.set_by == ferrixd::bans::CONFIG_SETTER)
                .count(),
            1
        );
        list.retain(|b| b.set_by != ferrixd::bans::CONFIG_SETTER);
    }
    assert_eq!(before, after);
}

/// A user logged in to a new account `nick` (password `password1`).
async fn account_user(ctx: &ConnContext, port: u16, nick: &str) -> Conn {
    let mut conn = client(
        ctx,
        port,
        nick,
        "draft/account-registration standard-replies",
        &[],
    )
    .await;
    let made = reply(&mut conn, "REGISTER * * password1").await;
    assert!(made.contains("REGISTER SUCCESS"), "{made}");
    conn
}

#[tokio::test]
async fn a_full_or_repeated_channel_list_entry_is_answered() {
    let ctx = test_context();
    let mut op = client(&ctx, 13120, "opal", "", &["#c"]).await;
    reply(&mut op, "MODE #c +b *!*@x.example").await;
    let same = reply(&mut op, "MODE #c +b *!*@X.EXAMPLE").await;
    assert!(!same.contains("MODE #c"), "{same}");
    let removed = reply(&mut op, "MODE #c -b *!*@X.example").await;
    assert!(
        removed.contains("MODE #c -b :*!*@x.example")
            || removed.contains("MODE #c -b *!*@x.example"),
        "{removed}"
    );
    for i in 0..100 {
        op.send(&format!("MODE #c +b n{i}!*@*")).await;
    }
    op.sync().await;
    let full = reply(&mut op, "MODE #c +b last!*@*").await;
    assert!(full.contains(" 478 opal #c last!*@* "), "{full}");
}

#[tokio::test]
async fn a_founder_manages_the_registration() {
    let ctx = test_context();
    let mut alice = account_user(&ctx, 13121, "alice").await;
    let mut bob = account_user(&ctx, 13122, "bob").await;
    reply(&mut alice, "JOIN #c").await;
    let none = reply(&mut alice, "CHANNEL #c ACCESS").await;
    assert!(none.contains("NOT_REGISTERED"), "{none}");
    reply(&mut alice, "REGISTER #c").await;
    for line in [
        "CHANNEL #c DROP",
        "UNREGISTER #c",
        "CHANNEL #c TRANSFER bob",
        "CHANNEL #c ACCESS ADD bob OP",
    ] {
        let refused = reply(&mut bob, line).await;
        assert!(refused.contains("FOUNDER_REQUIRED"), "{line}: {refused}");
    }
    for (line, answer) in [
        ("CHANNEL #c ACCESS ADD nobody OP", "NO_SUCH_ACCOUNT"),
        ("CHANNEL #c ACCESS ADD bob KING", "INVALID_LEVEL"),
        (
            "CHANNEL #c ACCESS ADD BOB VOICE",
            "ACCESS_ADDED #c bob VOICE",
        ),
        ("CHANNEL #c", "ACCESS #c bob VOICE"),
    ] {
        let seen = reply(&mut alice, line).await;
        assert!(seen.contains(answer), "{line}: {seen}");
    }
    let joined = reply(&mut bob, "JOIN #c").await;
    assert!(joined.contains("+bob"), "{joined}");
    reply(&mut bob, "PART #c").await;
    reply(&mut alice, "CHANNEL #c ACCESS ADD bob OP").await;
    let joined = reply(&mut bob, "JOIN #c").await;
    assert!(joined.contains("@bob"), "{joined}");
    // An account that is dropped does not leave its access to the next one.
    reply(&mut alice, "CHANNEL #c ACCESS ADD bob VOICE").await;
    let moved = reply(&mut alice, "CHANNEL #c TRANSFER bob").await;
    assert!(moved.contains("NOTE CHANNEL TRANSFERRED #c bob"), "{moved}");
    let lost = reply(&mut alice, "CHANNEL #c DROP").await;
    assert!(lost.contains("FOUNDER_REQUIRED"), "{lost}");
    reply(&mut bob, "CHANNEL #c ACCESS ADD alice OP").await;
    reply(&mut alice, "ACCOUNT DROP password1").await;
    let list = reply(&mut bob, "CHANNEL #c ACCESS LIST").await;
    assert!(!list.contains("alice"), "{list}");
    let ended = reply(&mut bob, "UNREGISTER #c").await;
    assert!(ended.contains("NOTE CHANNEL DROPPED #c"), "{ended}");
    assert!(!ctx.server.is_channel_registered("#c"));
}

#[tokio::test]
async fn a_registered_channel_keeps_its_lists_and_age() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("ferrixd.db").display().to_string();
    let start = || {
        let ctx = test_context();
        let (store, records) = ferrixd::chanreg::ChanRegStore::open(&path).unwrap();
        for record in store.load_accounts().0 {
            ctx.server.accounts.restore_record(record);
        }
        ctx.server.attach_chanreg(store, records).unwrap();
        ctx
    };
    let ctx = start();
    let mut alice = account_user(&ctx, 13123, "alice").await;
    reply(&mut alice, "JOIN #c").await;
    ctx.server
        .find_channel("#c")
        .unwrap()
        .data
        .lock()
        .created_at = 1_000_000_000;
    reply(&mut alice, "REGISTER #c").await;
    reply(&mut alice, "MODE #c +beI bad!*@* ok!*@* in!*@*").await;
    reply(&mut alice, "CHANNEL #c ACCESS ADD alice VOICE").await;
    drop(alice);

    let ctx = start();
    let mut bob = client(&ctx, 13124, "bob", "", &["#c"]).await;
    let mode = reply(&mut bob, "MODE #c").await;
    assert!(mode.contains(" 329 bob #c 1000000000"), "{mode}");
    for (letter, mask) in [('b', "bad!*@*"), ('e', "ok!*@*"), ('I', "in!*@*")] {
        let list = reply(&mut bob, &format!("MODE #c {letter}")).await;
        assert!(list.contains(&format!("#c {mask} alice ")), "{list}");
    }
    let mut bad = client(&ctx, 13125, "bad", "", &[]).await;
    assert!(reply(&mut bad, "JOIN #c").await.contains(" 474 "));
}

#[tokio::test]
async fn an_empty_registered_channel_keeps_out_whom_it_bans() {
    let ctx = test_context();
    let mut alice = account_user(&ctx, 13126, "alice").await;
    let mut bad = client(&ctx, 13127, "bad", "", &[]).await;
    reply(&mut alice, "JOIN #c").await;
    reply(&mut alice, "REGISTER #c").await;
    reply(&mut alice, "MODE #c +b bad!*@*").await;
    reply(&mut alice, "PART #c").await;
    let refused = reply(&mut bad, "JOIN #c").await;
    assert!(refused.contains(" 474 "), "{refused}");
    // The founder is let in, whatever was set.
    reply(&mut alice, "JOIN #c").await;
    reply(&mut alice, "MODE #c +ik-b key bad!*@*").await;
    reply(&mut alice, "PART #c").await;
    let refused = reply(&mut bad, "JOIN #c key").await;
    assert!(refused.contains(" 473 "), "{refused}");
    let joined = reply(&mut alice, "JOIN #c").await;
    assert!(joined.contains(" JOIN #c"), "{joined}");
}

#[tokio::test]
async fn an_empty_registered_channel_gives_nobody_operator_status() {
    let ctx = test_context();
    let mut alice = account_user(&ctx, 13128, "alice").await;
    let mut bob = account_user(&ctx, 13129, "bob").await;
    let mut carol = account_user(&ctx, 13130, "carol").await;
    let mut eve = client(&ctx, 13131, "eve", "", &[]).await;
    // A new channel belongs to whoever creates it.
    let names = reply(&mut alice, "JOIN #c").await;
    assert!(names.contains(" = #c :@alice"), "{names}");
    reply(&mut alice, "REGISTER #c").await;
    reply(&mut alice, "CHANNEL #c ACCESS ADD bob OP").await;
    reply(&mut alice, "CHANNEL #c ACCESS ADD carol VOICE").await;
    reply(&mut alice, "PART #c").await;
    // A registered one that is empty belongs to those with access.
    for (who, shown) in [
        (&mut eve, "eve"),
        (&mut carol, "+carol"),
        (&mut bob, "@bob"),
        (&mut alice, "@alice"),
    ] {
        let names = reply(who, "JOIN #c").await;
        assert!(names.contains(&format!(" = #c :{shown}")), "{names}");
        reply(who, "PART #c").await;
    }
    // Without its registration it is an ordinary channel again.
    reply(&mut alice, "JOIN #c").await;
    reply(&mut alice, "UNREGISTER #c").await;
    reply(&mut alice, "PART #c").await;
    let names = reply(&mut eve, "JOIN #c").await;
    assert!(names.contains(" = #c :@eve"), "{names}");
}

/// The longest line of `reply` without its tags, with CRLF.
fn longest_line(reply: &str) -> usize {
    reply
        .lines()
        .map(|l| {
            let body = match l.strip_prefix('@') {
                Some(tagged) => tagged.split_once(' ').map_or("", |(_, body)| body),
                None => l,
            };
            body.trim_end().len() + 2
        })
        .max()
        .unwrap_or(0)
}

#[tokio::test]
async fn a_long_list_is_paced_instead_of_ending_the_connection() {
    let mut ctx = test_context();
    ctx.sendq_lines = 128;
    for n in 0..1000 {
        let name = format!("#room{n:04}");
        ctx.server.get_or_create_channel(&name, &name);
    }
    let mut a = client(&ctx, 13201, "alice", "", &[]).await;
    let list = reply(&mut a, "LIST").await;
    assert_eq!(list.matches(" 322 ").count(), 1000);
    assert!(list.contains(" 323 "), "no end of the list");
}

#[tokio::test]
async fn list_takes_several_names() {
    let ctx = test_context();
    let mut a = client(&ctx, 13202, "alice", "", &["#one", "#two", "#three"]).await;
    let list = reply(&mut a, "LIST #one,#three").await;
    assert!(list.contains("#one") && list.contains("#three"), "{list}");
    assert!(!list.contains("#two"), "{list}");
    // A condition still narrows the names.
    let none = reply(&mut a, "LIST #one,#three,>1").await;
    assert!(!none.contains(" 322 "), "{none}");
}

#[tokio::test]
async fn mode_parameters_stay_with_their_mode() {
    let ctx = test_context();
    let mut a = client(&ctx, 13203, "alice", "", &["#m"]).await;
    let mut b = client(&ctx, 13204, "bob", "", &["#m"]).await;
    b.sync().await;
    reply(&mut a, "MODE #m +k secret").await;
    // The key given with `-k` is not the nick of `+o`.
    let line = reply(&mut a, "MODE #m -k+o secret bob").await;
    assert!(line.contains("-k+o * bob"), "{line}");
    reply(&mut a, "MODE #m +k secret").await;
    // It may be left out, as before.
    let line = reply(&mut a, "MODE #m -k+l 5").await;
    assert!(line.contains("-k+l * 5"), "{line}");
    for mode in ["o", "v", "k", "l"] {
        let line = reply(&mut a, &format!("MODE #m +{mode}")).await;
        assert!(line.contains(&format!(" 696 alice #m {mode} ")), "{line}");
    }
}

#[tokio::test]
async fn modes_have_names_for_clients_that_ask_for_them() {
    let ctx = test_context_with_oper("root", pw("pw"));
    let mut a = Conn::spawn(ctx.clone(), 13211);
    a.register_caps("alice", "draft/named-modes").await;
    let burst = a.sync().await;
    let at = |what: &str| burst.find(what).unwrap_or_else(|| unreachable!("{burst}"));
    assert!(at(" MAXMODES=6 ") < at(" 964 alice * 5:op=o 5:voice=v 1:ban=b "));
    assert!(burst.contains(" 4:noctcp=C ") && burst.contains(" 4:ferrix.chat/quiet=q "));
    assert!(burst.contains(" 965 alice 4:invisible=i 4:oper=o 3:snomask=s "));
    a.send("JOIN #m").await;
    a.expect(" 366 ").await;
    let mut b = client(&ctx, 13212, "bob", "", &["#m"]).await;
    b.sync().await;
    a.sync().await;

    // Everybody gets the change in the form they know.
    reply(
        &mut a,
        "PROP #m +moderated -topiclock +ban=*!*@x +op=bob :+limit=5",
    )
    .await;
    let seen = b.sync().await;
    assert!(seen.contains(" MODE #m +m-t+bol *!*@x bob 5\r\n"), "{seen}");
    let line = reply(&mut b, "MODE #m -mk+v * alice").await;
    assert!(line.contains(" MODE #m -mk+v * alice\r\n"), "{line}");
    let seen = a.sync().await;
    assert!(
        seen.contains(" PROP #m -moderated -key=* +voice=alice\r\n") && !seen.contains(" MODE "),
        "{seen}"
    );

    // A mode that may go without a parameter does not take that of the next.
    for (command, change) in [
        ("-key +op=bob", "-k+o * bob"),
        ("-key=other -voice=bob", "-kv * bob"),
        ("-limit -key +limit=5 +ban=*!*@y", "-lk+lb * 5 *!*@y"),
    ] {
        reply(&mut a, "PROP #m +key=k -op=bob +voice=bob").await;
        b.sync().await;
        reply(&mut a, &format!("PROP #m {command}")).await;
        let seen = b.sync().await;
        assert!(seen.contains(&format!(" MODE #m {change}\r\n")), "{seen}");
    }

    // What is set, without the key itself.
    reply(&mut a, "PROP #m +key=secret").await;
    let seen = reply(&mut a, "PROP #m").await;
    assert!(
        seen.contains(" 961 alice #m noextmsg key limit=5\r\n"),
        "{seen}"
    );
    assert!(seen.contains(" 960 alice #m :"), "{seen}");
    let seen = reply(&mut a, "PROP #m ban").await;
    assert!(seen.contains(" 963 alice #m ban *!*@x alice "), "{seen}");
    assert!(seen.contains(" 962 alice #m ban :"), "{seen}");

    // The errors of MODE.
    for (command, answer) in [
        ("PROP", " 461 "),
        ("PROP #none", " 403 "),
        (
            "PROP #m +obsidianirc/stripcolor",
            " 472 alice obsidianirc/stripcolor ",
        ),
        ("PROP #m +key", " 696 alice #m key "),
        ("PROP #m secret", " 696 alice #m secret "),
        ("PROP #m +op=nobody", " 401 "),
        ("PROP #m +quiet", " 482 "),
        ("PROP #m +anonymous", " 472 alice a "),
        ("PROP bob +bot", " 502 "),
        ("PROP alice +nonsense", " 501 alice nonsense "),
    ] {
        let line = reply(&mut a, command).await;
        assert!(line.contains(answer), "{command}: {line}");
        assert!(!line.contains(" PROP #m "), "{command}: {line}");
    }
    reply(&mut b, "PROP #m -op=bob").await;
    let line = reply(&mut b, "PROP #m +moderated").await;
    assert!(line.contains(" 482 "), "{line}");

    // User modes.
    let line = reply(&mut a, "PROP alice +invisible +bot").await;
    assert!(line.contains(" PROP alice +invisible +bot\r\n"), "{line}");
    let line = reply(&mut a, &format!("OPER root {}", pw("pw"))).await;
    assert!(line.contains(" PROP alice +oper\r\n"), "{line}");
    reply(&mut a, "PROP alice +snomask=+oper").await;
    let line = reply(&mut a, "PROP alice").await;
    assert!(
        line.contains(" 961 alice alice invisible oper snomask=oper bot\r\n"),
        "{line}"
    );

    // Asked for later, the names come then.
    let late = reply(&mut b, "CAP REQ :draft/named-modes").await;
    assert!(
        late.contains(" 964 bob ") && late.contains(" 965 bob "),
        "{late}"
    );
}

/// Outsiders learn nothing about a secret channel, and what the history has
/// comes with names, too.
#[tokio::test]
async fn names_of_modes_give_no_more_away_than_mode() {
    let ctx = test_context();
    let mut a = client(&ctx, 13213, "alice", "", &["#m"]).await;
    reply(&mut a, "MODE #m +sb *!*@x").await;
    let caps = "draft/named-modes batch draft/chathistory draft/event-playback";
    let mut b = client(&ctx, 13214, "bob", caps, &[]).await;
    for command in ["PROP #m", "PROP #m ban", "PROP #m -secret"] {
        let line = reply(&mut b, command).await;
        assert!(
            line.contains(" 403 bob #m ") && !line.contains("*!*@x"),
            "{line}"
        );
    }
    reply(&mut b, "JOIN #m").await;
    let old = reply(&mut b, "CHATHISTORY LATEST #m * 20").await;
    assert!(old.contains(" PROP #m +secret +ban=*!*@x\r\n"), "{old}");
    assert!(!old.contains(" MODE #m "), "{old}");
}

#[tokio::test]
async fn invisible_members_are_hidden_from_outsiders() {
    let ctx = test_context_with_oper("root", pw("pw"));
    let mut a = client(&ctx, 13205, "alice", "", &["#m"]).await;
    let _b = client(&ctx, 13206, "bob", "", &["#m"]).await;
    let mut c = client(&ctx, 13207, "carol", "", &[]).await;
    reply(&mut a, "MODE alice +i").await;
    for query in ["NAMES #m", "WHO #m"] {
        let seen = reply(&mut c, query).await;
        assert!(seen.contains("bob") && !seen.contains("alice"), "{seen}");
    }
    reply(&mut c, &format!("OPER root {}", pw("pw"))).await;
    let seen = reply(&mut c, "NAMES #m").await;
    assert!(seen.contains("alice"), "{seen}");
}

#[tokio::test]
async fn cap_versions_above_302_get_values() {
    let ctx = test_context();
    let mut a = Conn::spawn(ctx.clone(), 13208);
    a.send("CAP LS 307").await;
    let line = a.expect("CAP * LS").await;
    assert!(line.contains("sasl="), "{line}");
    a.send("CAP").await;
    let line = a.expect(" 461 ").await;
    assert!(line.contains("CAP"), "{line}");
}

#[tokio::test]
async fn chathistory_refuses_a_limit_that_is_no_positive_number() {
    let ctx = test_context();
    let mut a = client(
        &ctx,
        13209,
        "alice",
        "batch draft/chathistory standard-replies",
        &["#m"],
    )
    .await;
    for limit in ["0", "-1", "x", "+5"] {
        for command in [
            format!("CHATHISTORY LATEST #m * {limit}"),
            format!(
                "CHATHISTORY TARGETS timestamp=2020-01-01T00:00:00.000Z \
                 timestamp=2030-01-01T00:00:00.000Z {limit}"
            ),
        ] {
            let line = reply(&mut a, &command).await;
            assert!(
                line.contains("FAIL CHATHISTORY INVALID_PARAMS"),
                "{command}: {line}"
            );
        }
    }
    // More than the maximum is the maximum.
    let line = reply(&mut a, "CHATHISTORY LATEST #m * 99999999999999999999999").await;
    assert!(!line.contains("FAIL") && line.contains("BATCH"), "{line}");
}

#[tokio::test]
async fn chghost_takes_a_user_and_checks_the_host() {
    let ctx = test_context_with_oper("root", pw("pw"));
    let mut a = client(&ctx, 13210, "alice", "", &[]).await;
    let mut b = client(&ctx, 13211, "bob", "chghost", &[]).await;
    reply(&mut a, &format!("OPER root {}", pw("pw"))).await;
    reply(&mut a, "CHGHOST bob staff.example").await;
    let line = b.sync().await;
    assert!(line.contains("staff.example"), "{line}");
    reply(&mut a, "CHGHOST bob helper desk/staff").await;
    let line = b.sync().await;
    assert!(line.contains("CHGHOST helper desk/staff"), "{line}");
    let long = "a".repeat(64);
    for bad in ["bad!host", "a@b", ":x y", long.as_str()] {
        let line = reply(&mut a, &format!("CHGHOST bob {bad}")).await;
        assert!(line.contains("CHGHOST refused"), "{bad}: {line}");
    }
    let whois = reply(&mut a, "WHOIS bob").await;
    assert!(whois.contains("311 alice bob helper desk/staff"), "{whois}");
}

#[tokio::test]
async fn replies_and_events_stay_within_512_bytes() {
    let ctx = test_context();
    let mut a = client(&ctx, 13212, "alice", "", &["#m"]).await;
    let mut b = client(&ctx, 13213, "bob", "", &["#m"]).await;
    let nicks: Vec<String> = (0..60)
        .map(|n| format!("somebody-far-away-{n:04}"))
        .collect();
    for some in nicks.chunks(20) {
        reply(&mut a, &format!("MONITOR + {}", some.join(","))).await;
    }
    for query in ["MONITOR S", "MONITOR L"] {
        let line = reply(&mut a, query).await;
        assert!(longest_line(&line) <= 512, "{line}");
        for nick in &nicks {
            assert!(line.contains(nick.as_str()), "{nick} is missing");
        }
    }

    let long = "ä".repeat(240);
    for command in ["TOPIC #m", "PART #m", "AWAY"] {
        reply(&mut a, &format!("{command} :{long}")).await;
        let seen = b.sync().await;
        assert!(longest_line(&seen) <= 512, "{command}: {seen}");
    }
    // The channels of a WHOIS, in as many lines as it takes.
    for n in 0..20 {
        let name = format!("#{}{n:02}", "x".repeat(40));
        a.send(&format!("JOIN {name}")).await;
        a.expect(" 366 ").await;
    }
    let whois = reply(&mut a, "WHOIS alice").await;
    assert!(longest_line(&whois) <= 512, "{whois}");
    for n in 0..20 {
        assert!(
            whois.contains(&format!("x{n:02}")),
            "channel {n} is missing"
        );
    }
}

#[tokio::test]
async fn monitor_names_every_refused_target() {
    let ctx = test_context();
    let mut a = client(&ctx, 13214, "alice", "", &[]).await;
    let mut n = 0;
    while n < 1000 {
        let nicks: Vec<String> = (n..n + 50).map(|i| format!("n{i}")).collect();
        let line = reply(&mut a, &format!("MONITOR + {}", nicks.join(","))).await;
        if line.contains(" 734 ") {
            let all = reply(&mut a, "MONITOR + zoe,yan,xia").await;
            assert!(all.contains("zoe,yan,xia"), "{all}");
            return;
        }
        n += 50;
    }
    panic!("the monitor list has no limit");
}

#[tokio::test]
async fn a_rename_looks_like_a_join_to_older_clients() {
    let ctx = test_context();
    let mut a = client(&ctx, 13215, "alice", "extended-join", &["#old"]).await;
    reply(&mut a, "MODE #old +s").await;
    let seen = reply(&mut a, "RENAME #old #new").await;
    assert!(seen.contains("JOIN #new * :"), "{seen}");
    assert!(seen.contains(" 353 alice @ #new "), "{seen}");
}

#[tokio::test]
async fn isupport_escapes_configured_text() {
    let mut ctx = test_context();
    let info = ServerInfo {
        network: "My Net=1\\2".to_owned(),
        ..ctx.server.info.clone()
    };
    ctx.server = Server::new(info);
    let mut a = Conn::spawn(ctx.clone(), 13216);
    a.send("NICK alice").await;
    a.send("USER alice 0 * :Alice").await;
    let line = a.expect("NETWORK=").await;
    assert!(line.contains("NETWORK=My\\x20Net\\x3D1\\x5C2"), "{line}");
}

#[tokio::test]
async fn a_burst_waits_and_a_flood_ends() {
    let mut ctx = test_context();
    (ctx.recv_burst, ctx.recv_rate) = (20, 10);
    let mut a = client(&ctx, 13220, "alice", "", &[]).await;
    let joins: String = (0..30).map(|n| format!("JOIN #c{n}\r\n")).collect();
    a.send(joins.trim_end()).await;
    a.expect("JOIN #c29").await;

    ctx.recv_queue = 50;
    let mut b = client(&ctx, 13221, "bob", "", &[]).await;
    let pings: String = (0..200).map(|n| format!("PING {n}\r\n")).collect();
    b.send(pings.trim_end()).await;
    b.expect("Excess Flood").await;
}

/// Lines that wait are still handled when the client has hung up.
#[tokio::test]
async fn waiting_lines_are_handled_before_a_hangup() {
    let mut ctx = test_context();
    (ctx.recv_burst, ctx.recv_rate) = (12, 20);
    let mut a = client(&ctx, 13222, "alice", "", &["#m"]).await;
    let mut b = client(&ctx, 13223, "bob", "", &["#m"]).await;
    let lines: String = (0..20).map(|n| format!("PRIVMSG #m :n{n}\r\n")).collect();
    b.send(&format!("{lines}QUIT :done")).await;
    drop(b);
    let seen = a.expect("QUIT").await;
    assert!(seen.contains("n19") && seen.contains("done"), "{seen}");
}

#[tokio::test]
async fn nick_changes_are_limited() {
    let ctx = test_context();
    let mut a = client(&ctx, 13224, "alice", "", &[]).await;
    for n in 0..5 {
        let line = reply(&mut a, &format!("NICK alice{n}")).await;
        assert!(
            line.contains(&format!("NICK :alice{n}")) || line.contains(&format!("NICK alice{n}")),
            "{line}"
        );
    }
    let line = reply(&mut a, "NICK alice9").await;
    assert!(line.contains(" 438 ") && line.contains("wait"), "{line}");
}

#[tokio::test]
async fn admin_shows_the_configured_contact() {
    let (ctx, config) = (test_context(), parse_config("").unwrap());
    let mut config = config;
    config.server.admin_location = Some("Rack 7, Vienna".to_owned());
    config.server.admin_contact = Some("admin@example.org".to_owned());
    ctx.server.apply_config(&config).unwrap();
    let mut a = client(&ctx, 13225, "alice", "", &[]).await;
    let line = reply(&mut a, "ADMIN").await;
    assert!(
        line.contains(":Rack 7, Vienna") && line.contains(":admin@example.org"),
        "{line}"
    );
    assert!(line.contains("Server: "), "{line}");
}

#[tokio::test]
async fn everybody_is_told_when_the_server_stops() {
    let ctx = test_context();
    let mut a = client(&ctx, 13226, "alice", "", &[]).await;
    let mut early = Conn::spawn(ctx.clone(), 13227);
    early.send("NICK bob").await;
    early.send("CAP LS").await;
    early.expect("CAP").await;
    let started = std::time::Instant::now();
    let grace = std::time::Duration::from_secs(5);
    let (_, a_end, early_end) = tokio::join!(
        ctx.server.close_connections("Server shutting down", grace),
        a.expect("ERROR"),
        early.expect("ERROR"),
    );
    for line in [a_end, early_end] {
        assert!(
            line.contains("Closing link: Server shutting down"),
            "{line}"
        );
    }
    assert!(
        started.elapsed() < grace,
        "it waited although nobody was left"
    );
}

/// A context that takes the word of `127.0.0.1` for a client's address.
fn context_behind_proxy(more: &str) -> ConnContext {
    context_with_config(&format!(
        "[proxy]\nprotocol_from = [\"127.0.0.1\"]\n{more}\n\
         [[bans]]\nmask = \"*!*@198.51.100.9\"\nreason = \"banned\"\n"
    ))
}

/// Send `lines` to `addr` and read until `needle`.
async fn over_tcp(addr: std::net::SocketAddr, lines: &str, needle: &str) -> String {
    let stream = tokio::net::TcpStream::connect(addr).await.unwrap();
    let (rd, mut wr) = stream.into_split();
    wr.write_all(lines.as_bytes()).await.unwrap();
    read_until(&mut BufReader::new(rd), needle).await
}

#[tokio::test]
async fn a_client_behind_a_proxy_has_its_own_address() {
    use tokio::io::AsyncReadExt;
    let mut ctx = context_behind_proxy("");
    ctx.max_clients_per_ip = 1;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(ferrixd::listener::run_plain(listener, ctx.clone()));

    let login = |ip: &str, nick: &str| {
        format!(
            "PROXY TCP4 {ip} 127.0.0.1 5000 6667\r\n\
             NICK {nick}\r\nUSER {nick} 0 * :x\r\nWHOIS {nick}\r\n"
        )
    };
    // Its address is shown, and limits count it, not the proxy.
    let stream = tokio::net::TcpStream::connect(addr).await.unwrap();
    let (rd, mut wr) = stream.into_split();
    wr.write_all(login("192.0.2.7", "alice").as_bytes())
        .await
        .unwrap();
    let mut alice = BufReader::new(rd);
    let whois = read_until(&mut alice, " 318 ").await;
    assert!(
        whois.contains(" 338 alice alice ~alice@192.0.2.7 192.0.2.7 "),
        "{whois}"
    );
    over_tcp(addr, &login("192.0.2.7", "again"), "Too many connections").await;
    over_tcp(addr, &login("192.0.2.8", "bob"), " 318 ").await;
    // Bans meet it.
    over_tcp(addr, &login("198.51.100.9", "mallory"), "banned").await;
    // Without the header there is no connection at all.
    let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();
    stream
        .write_all(b"NICK eve\r\nUSER eve 0 * :x\r\n")
        .await
        .unwrap();
    let mut got = Vec::new();
    let _ = tokio::time::timeout(Duration::from_secs(3), stream.read_to_end(&mut got))
        .await
        .expect("the connection stays open");
    assert!(got.is_empty(), "{}", String::from_utf8_lossy(&got));
}

#[tokio::test]
async fn nobody_but_a_proxy_names_an_address() {
    let ctx = context_with_config("[proxy]\nprotocol_from = [\"10.0.0.1\"]\n");
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(ferrixd::listener::run_plain(listener, ctx));
    let whois = over_tcp(
        addr,
        "PROXY TCP4 192.0.2.7 127.0.0.1 5000 6667\r\nNICK eve\r\nUSER eve 0 * :x\r\nWHOIS eve\r\n",
        " 318 ",
    )
    .await;
    assert!(whois.contains(" 338 eve eve ~eve@127.0.0.1 "), "{whois}");
}

#[tokio::test]
async fn a_reverse_proxy_names_websocket_clients() {
    let ctx = context_with_config("[proxy]\nheaders_from = [\"127.0.0.1\"]\n");
    let port_ws = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port_web = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addrs = [
        port_ws.local_addr().unwrap(),
        port_web.local_addr().unwrap(),
    ];
    tokio::spawn(ferrixd::listener::run_ws(
        port_ws,
        ctx.clone(),
        Duration::from_secs(5),
    ));
    tokio::spawn(ferrixd::httpd::serve(
        port_web,
        None,
        ferrixd::web::WebService::new(
            ctx.clone(),
            ferrixd::config::WebConfig {
                bind: addrs[1],
                tls: false,
                public_url: None,
                irc: true,
                client: false,
                root: String::new(),
            },
        ),
    ));
    for (i, addr) in addrs.into_iter().enumerate() {
        let io = tokio::net::TcpStream::connect(addr).await.unwrap();
        let mut client = WsTestClient::connect_with(
            io,
            "/irc",
            "text.ircv3.net",
            "X-Forwarded-For: 8.8.8.8, 192.0.2.7\r\n",
        )
        .await;
        let nick = format!("web{i}");
        client.send_line(&format!("NICK {nick}")).await;
        client.send_line(&format!("USER {nick} 0 * :x")).await;
        client.send_line(&format!("WHOIS {nick}")).await;
        let mut seen = String::new();
        while !seen.contains(" 318 ") {
            let (_, payload) = tokio::time::timeout(Duration::from_secs(3), client.recv_frame())
                .await
                .expect("ws read timeout");
            seen.push_str(&String::from_utf8_lossy(&payload));
            seen.push('\n');
        }
        assert!(
            seen.contains(&format!(" 338 {nick} {nick} ~{nick}@192.0.2.7 ")),
            "{seen}"
        );
    }
}

/// A context where `192.0.2.<n>` is `host<n>.office.example.org`, and
/// `198.51.100.<n>` is `host<n>.bad.example`.
fn context_with_host_names(config: &str) -> ConnContext {
    let ctx = context_with_config(&format!("[dns]\nresolve_clients = true\n{config}"));
    name_hosts(&ctx);
    ctx
}

fn name_hosts(ctx: &ConnContext) {
    ctx.server.host_names.set_resolvers(
        std::sync::Arc::new(|ip| {
            Box::pin(async move {
                let text = ip.to_string();
                let (net, n) = text.rsplit_once('.')?;
                match net {
                    "192.0.2" => Some(format!("host{n}.office.example.org")),
                    "198.51.100" => Some(format!("host{n}.bad.example")),
                    _ => None,
                }
            })
        }),
        std::sync::Arc::new(|name| {
            Box::pin(async move {
                let n = name.trim_start_matches("host").split('.').next().unwrap();
                let net = if name.ends_with(".bad.example") {
                    "198.51.100"
                } else {
                    "192.0.2"
                };
                Ok(vec![format!("{net}.{n}").parse().unwrap()])
            })
        }),
    );
}

#[tokio::test]
async fn bans_and_operator_hosts_may_name_a_host() {
    // As in the operator guide.
    let ctx = context_with_host_names(
        "[[operators]]\nname = \"root\"\npassword = \"pw\"\n\
         hosts = [\"*!*@*.office.example.org\"]\n",
    );
    let mut admin = Conn::spawn_from(ctx.clone(), "192.0.2.7:9", true);
    let welcome = admin.register("admin").await;
    assert!(
        welcome.contains("~admin@host7.office.example.org"),
        "{welcome}"
    );
    let mut stranger = Conn::spawn_from(ctx.clone(), "203.0.113.5:9", true);
    stranger.register("stranger").await;
    assert!(reply(&mut stranger, "OPER root pw").await.contains(" 491 "));
    assert!(reply(&mut admin, "OPER root pw").await.contains(" 381 "));

    let mut spammer = Conn::spawn_from(ctx.clone(), "198.51.100.3:9", true);
    spammer.register("spammer").await;
    admin.send("KLINE *!*@*.bad.example :Spam network").await;
    spammer.expect("Spam network").await;
    let mut next = Conn::spawn_from(ctx.clone(), "198.51.100.4:9", true);
    next.send("NICK next").await;
    next.send("USER next 0 * :x").await;
    next.expect("Spam network").await;
}

#[tokio::test]
async fn a_cloak_hides_the_host_name() {
    let mut ctx = test_context();
    ctx.server = Server::new(ServerInfo {
        cloak_key: Some("secret".to_owned()),
        ..ctx.server.info.clone()
    });
    let config = parse_config("[dns]\nresolve_clients = true\n").unwrap();
    ctx.server.apply_config(&config).unwrap();
    name_hosts(&ctx);
    let mut alice = Conn::spawn_from(ctx.clone(), "192.0.2.7:9", true);
    alice.register("alice").await;
    let mut bob = client(&ctx, 13250, "bob", "", &[]).await;
    let seen = reply(&mut bob, "WHOIS alice").await + &reply(&mut bob, "WHO alice").await;
    assert!(
        !seen.contains("office") && !seen.contains("192.0.2.7"),
        "{seen}"
    );
    let own = reply(&mut alice, "WHOIS alice").await;
    assert!(
        own.contains("~alice@host7.office.example.org 192.0.2.7 "),
        "{own}"
    );
}

#[tokio::test]
async fn hsts_is_sent_over_https_only() {
    use tokio::io::AsyncReadExt;
    let config = "[tls]\nself_signed_dev = true\nhsts_max_age_secs = 86400\n";
    let config = ferrixd::config::Config::from_toml(&format!(
        "[server]\nname = \"irc.test\"\ntls_bind = \"127.0.0.1:0\"\n{config}"
    ))
    .unwrap();
    let ctx = test_context();
    ctx.server.apply_config(&config).unwrap();
    let web = ferrixd::web::WebService::new(
        ctx.clone(),
        ferrixd::config::WebConfig {
            bind: "127.0.0.1:0".parse().unwrap(),
            tls: true,
            public_url: None,
            irc: true,
            client: false,
            root: String::new(),
        },
    );
    let get = async |secure: bool| {
        let (mut client, server) = tokio::io::duplex(16 * 1024);
        tokio::spawn(ferrixd::httpd::connection(
            server,
            "127.0.0.1:9".parse().unwrap(),
            secure,
            web.clone(),
        ));
        client
            .write_all(b"GET /config.json HTTP/1.1\r\nHost: x\r\n\r\n")
            .await
            .unwrap();
        let mut answer = String::new();
        client.read_to_string(&mut answer).await.unwrap();
        answer
    };
    assert!(
        get(true)
            .await
            .contains("Strict-Transport-Security: max-age=86400\r\n")
    );
    assert!(!get(false).await.contains("Strict-Transport-Security"));
}

/// A host with the plugin `wat`, which may drive a bot.
fn plugin_host(name: &str, wat: &str) -> ferrixd::plugin::PluginHost {
    let mut host = ferrixd::plugin::PluginHost::new(ferrixd::plugin::DEFAULT_FUEL);
    host.set_grants(&std::collections::HashMap::from([(
        name.to_owned(),
        vec!["bot".to_owned()],
    )]));
    host.load_bytes(name, &wat::parse_str(wat).unwrap())
        .unwrap();
    host
}

#[tokio::test]
async fn a_plugin_bot_comes_back_after_a_kill_but_not_past_a_ban() {
    // Joins #more whenever its bot comes up; a topic says whether `bot_join`
    // works: it is refused (blocked) if not.
    let wat = r##"(module
      (import "ferrix" "bot_join" (func $join (param i32 i32) (result i32)))
      (memory (export "memory") 1)
      (data (i32.const 0) "#more")
      (func (export "alloc") (param i32) (result i32) (i32.const 1024))
      (func (export "ferrix_on_bot_status") (param i32 i32) (result i32)
        (call $join (i32.const 0) (i32.const 5)))
      (func (export "ferrix_on_topic") (param i32 i32) (result i32)
        (call $join (i32.const 0) (i32.const 5))))"##;
    let ctx = test_context_with_oper("root", pw("pw"));
    ctx.server.attach_plugins(plugin_host("guard", wat));
    let world: std::sync::Arc<dyn ferrixd::plugin::WorldView> = ctx.server.clone();
    ctx.server
        .plugins()
        .unwrap()
        .set_world(std::sync::Arc::downgrade(&world));
    ferrixd::bot::spawn(
        &ctx.server,
        "guard",
        &ferrixd::config::BotConfig {
            nick: "warden".to_owned(),
            realname: "Guard".to_owned(),
            channels: vec!["#help".to_owned()],
            reconnect: true,
            offered_in: vec![],
        },
    );
    let mut op = client(&ctx, 13300, "op", "", &["#mine"]).await;
    assert!(
        reply(&mut op, &format!("OPER root {}", pw("pw")))
            .await
            .contains(" 381 ")
    );
    let mut channels = String::new();
    for _ in 0..50 {
        channels = reply(&mut op, "WHOIS warden").await;
        if channels.contains("#more") {
            break;
        }
    }
    assert!(
        channels.contains("#help") && channels.contains("#more"),
        "{channels}"
    );

    op.send("KILL warden :away with you").await;
    op.sync().await;
    assert!(reply(&mut op, "WHOIS warden").await.contains(" 401 "));
    assert!(
        reply(&mut op, "TOPIC #mine :x")
            .await
            .contains("TOPIC_BLOCKED")
    );
    op.send("MONITOR + warden").await;
    op.expect(" 730 ").await;
    op.sync().await;
    let back = reply(&mut op, "WHOIS warden").await;
    assert!(back.contains("#help") && back.contains("#more"), "{back}");
    assert!(!reply(&mut op, "TOPIC #mine :y").await.contains("BLOCKED"));

    // An operator keeps it away with a ban. It comes back when that ends.
    op.send("KLINE warden!*@* :not now").await;
    op.sync().await;
    tokio::time::sleep(Duration::from_millis(4500)).await;
    assert!(reply(&mut op, "WHOIS warden").await.contains(" 401 "));
}

#[tokio::test]
async fn a_plugin_can_stop_reactions() {
    let wat = r#"(module
      (memory (export "memory") 1)
      (func (export "alloc") (param i32) (result i32) (i32.const 1024))
      (func (export "ferrix_on_tagmsg") (param i32 i32) (result i32) (i32.const 1)))"#;
    let ctx = test_context();
    ctx.server.attach_plugins(plugin_host("quiet", wat));
    let caps = "message-tags standard-replies";
    let mut alice = client(&ctx, 13310, "alice", caps, &["#c"]).await;
    let mut bob = client(&ctx, 13311, "bob", caps, &["#c"]).await;
    let refused = reply(&mut alice, "@+draft/react=x TAGMSG #c").await;
    assert!(
        refused.contains("FAIL TAGMSG MSG_BLOCKED #c :"),
        "{refused}"
    );
    // Typing is not shown to it, nor what is private.
    reply(&mut alice, "@+typing=active TAGMSG #c").await;
    reply(&mut alice, "@+draft/react=y TAGMSG bob").await;
    let got = bob.sync().await;
    assert!(
        got.contains("+typing=active") && got.contains("+draft/react=y"),
        "{got}"
    );
    assert!(!got.contains("+draft/react=x"), "{got}");
}

#[tokio::test]
async fn an_invite_outlasts_a_join_a_plugin_refused() {
    // Refuses the second join.
    let wat = r#"(module
      (memory (export "memory") 1)
      (global $n (mut i32) (i32.const 0))
      (func (export "alloc") (param i32) (result i32) (i32.const 1024))
      (func (export "ferrix_on_join") (param i32 i32) (result i32)
        (global.set $n (i32.add (global.get $n) (i32.const 1)))
        (i32.eq (global.get $n) (i32.const 2))))"#;
    let ctx = test_context();
    ctx.server.attach_plugins(plugin_host("picky", wat));
    let mut alice = client(&ctx, 13320, "alice", "", &["#c"]).await;
    let mut bob = client(&ctx, 13321, "bob", "standard-replies", &[]).await;
    reply(&mut alice, "MODE #c +i").await;
    reply(&mut alice, "INVITE bob #c").await;
    assert!(reply(&mut bob, "JOIN #c").await.contains("JOIN_BLOCKED"));
    assert!(reply(&mut bob, "JOIN #c").await.contains(" 366 "));
    // Once only.
    reply(&mut bob, "PART #c").await;
    assert!(reply(&mut bob, "JOIN #c").await.contains(" 473 "));
}

/// Everything up to the end of a connection that the server closes.
async fn until_closed(conn: &mut Conn) -> String {
    conn.expect("ERROR ").await
}

/// `alice`, and whether an account is `required`.
fn alice_and_required(required: bool) -> String {
    format!(
        "[[accounts]]\nname = \"alice\"\npassword = \"{}\"\n\
         [account_registration]\nmin_password_length = 1\nrequired = {required}\n",
        pw("alice-secret")
    )
}

#[tokio::test]
async fn a_required_account_keeps_guests_out() {
    let ctx = context_with_config(&alice_and_required(true));

    // Without capability negotiation, and with it, whatever was negotiated.
    let mut old = Conn::spawn(ctx.clone(), 13500);
    old.send("NICK old").await;
    old.send("USER old 0 * :Old").await;
    let mut guest = Conn::spawn(ctx.clone(), 13501);
    guest
        .send("CAP REQ :batch message-tags draft/extended-isupport")
        .await;
    guest.expect("ACK").await;
    guest.send("ISUPPORT").await;
    let told = guest.expect("BATCH -").await;
    assert!(told.contains(" draft/ACCOUNTREQUIRED "), "{told}");
    guest.send("NICK guest").await;
    guest.send("USER guest 0 * :Guest").await;
    guest.send("CAP END").await;
    for conn in [&mut old, &mut guest] {
        let got = until_closed(conn).await;
        assert!(got.contains(":irc.test FAIL * ACCOUNT_REQUIRED :"), "{got}");
        assert!(!got.contains(" 001 "), "{got}");
        assert!(got.contains("Account required"), "{got}");
    }

    // With an account one gets in, also a new one.
    let mut alice = Conn::spawn(ctx.clone(), 13502);
    sasl_register_caps(&mut alice, "alice", pw("alice-secret"), "").await;
    assert!(alice.sync().await.contains(" draft/ACCOUNTREQUIRED "));
    let mut carol = Conn::spawn(ctx.clone(), 13503);
    carol.send("CAP LS 302").await;
    let offer = carol.expect("draft/account-registration").await;
    assert!(offer.contains("before-connect"), "{offer}");
    carol.send("NICK carol").await;
    carol.send("USER carol 0 * :Carol").await;
    carol.send("REGISTER carol * carol-secret").await;
    carol.expect("REGISTER SUCCESS carol").await;
    carol.send("CAP END").await;
    carol.expect(" 001 carol ").await;

    // Whose account ends has to leave; the others stay.
    ctx.server.drop_account("carol", None, true);
    let got = until_closed(&mut carol).await;
    assert!(
        got.contains(" 901 ") && got.contains("FAIL * ACCOUNT_REQUIRED"),
        "{got}"
    );
    assert!(
        reply(&mut alice, "ISON carol alice")
            .await
            .contains(":alice")
    );
}

#[tokio::test]
async fn an_account_verified_before_connecting_is_enough() {
    let ctx = test_context();
    let dir = tempfile::tempdir().unwrap();
    let out = dir.path().join("mail.txt");
    ctx.server
        .registration
        .set_config(ferrixd::config::RegistrationConfig {
            required: true,
            ..deliver_to(&out)
        });
    let mut dora = Conn::spawn(ctx.clone(), 13510);
    dora.send("CAP LS 302").await;
    dora.expect("CAP * LS").await;
    dora.send("NICK dora").await;
    dora.send("USER dora 0 * :Dora").await;
    dora.send("REGISTER dora dora@example.org dora-secret")
        .await;
    dora.expect("REGISTER VERIFICATION_REQUIRED dora").await;
    let mail = delivered(&out).await;
    let code = mail.rsplit(' ').next().unwrap();
    // Not verified is not logged in.
    dora.send("CAP END").await;
    assert!(
        until_closed(&mut dora)
            .await
            .contains("FAIL * ACCOUNT_REQUIRED")
    );
    // The code can be entered on another connection.
    let mut dora = Conn::spawn(ctx.clone(), 13511);
    dora.send("CAP LS 302").await;
    dora.send(&format!("VERIFY dora {code}")).await;
    dora.expect("VERIFY SUCCESS dora").await;
    dora.send("NICK dora").await;
    dora.send("USER dora 0 * :Dora").await;
    dora.send("CAP END").await;
    dora.expect(" 001 dora ").await;
}

/// A delivery that has begun and ends when the file `go` is there: well when
/// that says `ok`, else as a failure.
fn deliver_on_command(dir: &std::path::Path) -> ferrixd::config::RegistrationConfig {
    let dir = dir.display();
    ferrixd::config::RegistrationConfig {
        verification: ferrixd::config::VerificationMode::Command,
        required: true,
        command: vec![
            "/bin/sh".to_owned(),
            "-c".to_owned(),
            format!(
                "echo > {dir}/begun; while [ ! -s {dir}/go ]; do sleep 0.05; done; \
                 grep -q ok {dir}/go && echo \"$FERRIXD_CODE\" > {dir}/mail"
            ),
        ],
        ..Default::default()
    }
}

async fn appears(path: &std::path::Path) {
    for _ in 0..100 {
        if path.exists() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("{} never came", path.display());
}

/// The web client waits 20 seconds for the answer to `REGISTER`, less than a
/// delivery may take: the answer must not wait for the delivery.
#[tokio::test]
async fn a_registration_is_answered_while_its_mail_is_still_on_the_way() {
    let ctx = test_context();
    let dir = tempfile::tempdir().unwrap();
    ctx.server
        .registration
        .set_config(deliver_on_command(dir.path()));
    let mut erin = Conn::spawn(ctx.clone(), 13530);
    erin.send("CAP LS 302").await;
    erin.send("REGISTER erin erin@example.org erin-secret")
        .await;
    erin.expect("REGISTER VERIFICATION_REQUIRED erin").await;
    appears(&dir.path().join("begun")).await;
    // It goes on (nothing has ended it), and the connection is not held up.
    assert!(!erin.sync().await.contains("Could not send"));
    assert!(!dir.path().join("mail").exists());

    // Who got the answer hangs up, as the web client does: the mail comes.
    drop(erin);
    std::fs::write(dir.path().join("go"), "ok").unwrap();
    let code = delivered(&dir.path().join("mail")).await;
    let mut erin = Conn::spawn(ctx.clone(), 13531);
    erin.send("CAP LS 302").await;
    erin.send(&format!("VERIFY erin {code}")).await;
    erin.expect("VERIFY SUCCESS erin").await;
}

/// A delivery that fails after its client has gone does not keep the name.
#[tokio::test]
async fn a_mail_that_fails_later_frees_the_name_also_without_its_client() {
    let ctx = test_context();
    let dir = tempfile::tempdir().unwrap();
    ctx.server
        .registration
        .set_config(deliver_on_command(dir.path()));
    let mut finn = Conn::spawn(ctx.clone(), 13532);
    finn.send("CAP LS 302").await;
    finn.send("REGISTER finn finn@example.org finn-secret")
        .await;
    finn.expect("REGISTER VERIFICATION_REQUIRED finn").await;
    appears(&dir.path().join("begun")).await;
    drop(finn);
    assert!(ctx.server.accounts.exists("finn"));
    std::fs::write(dir.path().join("go"), "no").unwrap();
    for _ in 0..100 {
        if !ctx.server.accounts.exists("finn") {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    std::fs::write(dir.path().join("go"), "ok").unwrap();
    let mut finn = Conn::spawn(ctx.clone(), 13533);
    finn.send("CAP LS 302").await;
    finn.send("REGISTER finn finn@example.org finn-secret")
        .await;
    finn.expect("REGISTER VERIFICATION_REQUIRED finn").await;
}

/// Who waits for the code hears that it does not come, however long that
/// takes; whoever waits for nothing has to go as before.
#[tokio::test]
async fn a_client_is_told_that_its_code_could_not_be_sent() {
    let mut ctx = test_context();
    ctx.registration_timeout = Duration::from_secs(3);
    let dir = tempfile::tempdir().unwrap();
    ctx.server
        .registration
        .set_config(deliver_on_command(dir.path()));
    let mut gina = Conn::spawn(ctx.clone(), 13535);
    gina.send("CAP LS 302").await;
    gina.send("CAP REQ :standard-replies").await;
    gina.expect("ACK").await;
    gina.send("REGISTER gina gina@example.org gina-secret")
        .await;
    gina.expect("REGISTER VERIFICATION_REQUIRED gina").await;
    let mut hugo = Conn::spawn(ctx.clone(), 13536);
    hugo.send("CAP LS 302").await;
    hugo.send("REGISTER hugo hugo@example.org hugo-secret")
        .await;
    hugo.expect("REGISTER VERIFICATION_REQUIRED hugo").await;
    // The last one to come: once its time is up, theirs is, too.
    let mut idle = Conn::spawn(ctx.clone(), 13534);
    tokio::time::sleep(ctx.registration_timeout).await;
    assert!(
        until_closed(&mut idle)
            .await
            .contains("Registration timeout")
    );
    for conn in [&mut gina, &mut hugo] {
        let meanwhile = conn.sync().await;
        assert!(!meanwhile.contains("Could not send"), "{meanwhile}");
    }
    std::fs::write(dir.path().join("go"), "no").unwrap();
    // One line of the kind the client knows. Not a second answer to REGISTER.
    let told = until_closed(&mut gina).await;
    assert!(
        told.contains(":irc.test FAIL VERIFY DELIVERY_FAILED gina :Could not send"),
        "{told}"
    );
    assert!(
        !told.contains("NOTICE") && !told.contains("REGISTER"),
        "{told}"
    );
    let told = until_closed(&mut hugo).await;
    assert!(
        told.contains(" NOTICE ") && told.contains("Could not send"),
        "{told}"
    );
    assert!(!told.contains("FAIL"), "{told}");
    // Then the time is up for them, too, and the names are free.
    assert!(told.contains("Registration timeout"), "{told}");
    assert!(!ctx.server.accounts.exists("gina") && !ctx.server.accounts.exists("hugo"));
}

/// One that is quickly done does not make up for another that is not.
#[tokio::test]
async fn a_client_waits_for_every_code_it_asked_for() {
    let mut ctx = test_context();
    ctx.registration_timeout = Duration::from_secs(3);
    let dir = tempfile::tempdir().unwrap();
    let mut config = deliver_on_command(dir.path());
    let slow = config.command[2].clone();
    config.command[2] = format!("[ \"$FERRIXD_ACCOUNT\" = quick ] || {{ {slow}; }}");
    ctx.server.registration.set_config(config);
    let mut gina = Conn::spawn(ctx.clone(), 13538);
    gina.send("CAP LS 302").await;
    gina.send("CAP REQ :standard-replies").await;
    gina.expect("ACK").await;
    for name in ["slow", "quick"] {
        gina.send(&format!("REGISTER {name} {name}@example.org {name}-secret"))
            .await;
        gina.expect(&format!("REGISTER VERIFICATION_REQUIRED {name}"))
            .await;
    }
    let mut idle = Conn::spawn(ctx.clone(), 13539);
    tokio::time::sleep(ctx.registration_timeout).await;
    assert!(
        until_closed(&mut idle)
            .await
            .contains("Registration timeout")
    );
    std::fs::write(dir.path().join("go"), "no").unwrap();
    let told = until_closed(&mut gina).await;
    assert!(told.contains("FAIL VERIFY DELIVERY_FAILED slow "), "{told}");
    assert!(!told.contains("DELIVERY_FAILED quick"), "{told}");
    assert!(ctx.server.accounts.exists("quick") && !ctx.server.accounts.exists("slow"));
}

/// It does so for what was on its way when the time was up: one code after
/// the other is no way to stay without ever connecting.
#[tokio::test]
async fn a_client_cannot_stay_by_asking_for_more_and_more_codes() {
    let mut ctx = test_context();
    ctx.registration_timeout = Duration::from_secs(2);
    let dir = tempfile::tempdir().unwrap();
    let mut config = deliver_on_command(dir.path());
    config.max_per_ip_per_hour = 0;
    let slow = config.command[2].clone();
    let second = dir.path().join("second");
    config.command[2] = format!(
        "if [ \"$FERRIXD_ACCOUNT\" = second ]; then touch '{}'; exec sleep 20; fi; {slow}",
        second.display()
    );
    ctx.server.registration.set_config(config);
    let mut gina = Conn::spawn(ctx.clone(), 13543);
    gina.send("CAP LS 302").await;
    gina.send("REGISTER first g@example.org first-secret").await;
    gina.expect("REGISTER VERIFICATION_REQUIRED first").await;
    tokio::time::sleep(ctx.registration_timeout + Duration::from_millis(500)).await;
    gina.send("REGISTER second g@example.org second-secret")
        .await;
    gina.expect("REGISTER VERIFICATION_REQUIRED second").await;
    appears(&second).await;
    std::fs::write(dir.path().join("go"), "no").unwrap();
    // The first is still reported, the second is not waited for.
    let told = until_closed(&mut gina).await;
    assert!(
        told.contains("Could not send the verification code for first"),
        "{told}"
    );
    assert!(told.contains("Registration timeout"), "{told}");
    // Its code comes nevertheless.
    assert!(ctx.server.accounts.exists("second"));
}

/// The registration whose code could not be sent is undone, but no other one
/// that has the name by then, nor one that was completed all the same.
#[tokio::test]
async fn a_failed_mail_undoes_only_its_own_registration() {
    for (port, then) in [(13550, "stays"), (13551, "another"), (13552, "verified")] {
        let ctx = test_context();
        let dir = tempfile::tempdir().unwrap();
        let mut config = deliver_on_command(dir.path());
        config.command[2] += &format!("; touch {}/done; exit 1", dir.path().display());
        ctx.server.registration.set_config(config);
        let mut ida = Conn::spawn(ctx.clone(), port);
        ida.send("CAP REQ :standard-replies").await;
        ida.expect("ACK").await;
        ida.send("REGISTER ida ida@example.org first-secret").await;
        ida.expect("REGISTER VERIFICATION_REQUIRED ida").await;
        let accounts = &ctx.server.accounts;
        let first = accounts.info("ida").unwrap().created_ms;
        match then {
            "another" => {
                assert!(ctx.server.drop_account("ida", None, true));
                tokio::time::sleep(Duration::from_millis(5)).await;
                let mail = Some("new@example.org".to_owned());
                accounts.register("ida", pw("pw"), mail, None).unwrap();
                // Not verified either.
                accounts.update_managed("ida", |r| r.verified = false);
            }
            "verified" => {
                // (The mail got through, and only then was there an error.)
                accounts.update_managed("ida", |r| {
                    r.verified = true;
                    r.pending = None;
                });
            }
            _ => {}
        }
        std::fs::write(dir.path().join("go"), "no").unwrap();
        if then == "verified" {
            wait_for("the delivery to end", || dir.path().join("done").exists()).await;
            tokio::time::sleep(Duration::from_millis(300)).await;
            let told = ida.sync().await;
            assert!(!told.contains("DELIVERY_FAILED"), "{told}");
        } else {
            ida.expect("FAIL VERIFY DELIVERY_FAILED ida").await;
        }
        let now = accounts.info("ida").map(|i| i.created_ms);
        match then {
            "stays" => assert_eq!(now, None),
            "another" => assert!(now.is_some_and(|now| now != first), "{now:?}"),
            _ => assert_eq!(now, Some(first)),
        }
    }
}

/// A new address that cannot be reached is no reason to lose the account.
#[tokio::test]
async fn a_failed_mail_to_a_new_address_leaves_the_account() {
    let ctx = test_context_with_account("alice", pw("pw"));
    let dir = tempfile::tempdir().unwrap();
    ctx.server
        .registration
        .set_config(deliver_on_command(dir.path()));
    std::fs::write(dir.path().join("go"), "no").unwrap();
    ctx.server
        .accounts
        .register("ida", pw("pw"), None, None)
        .unwrap();
    let mut ida = Conn::spawn(ctx.clone(), 13537);
    sasl_register_caps(&mut ida, "ida", pw("pw"), "standard-replies").await;
    ida.send("ACCOUNT EMAIL ida@example.org").await;
    ida.expect("NOTE ACCOUNT VERIFICATION_REQUIRED ida").await;
    ida.expect("FAIL VERIFY DELIVERY_FAILED ida").await;
    assert!(ctx.server.accounts.exists("ida"));
}

/// With several devices, the one that asked is told, in the way it knows.
#[tokio::test]
async fn a_failed_mail_is_reported_to_the_device_that_asked() {
    let ctx = multiclient_context(false, false);
    let dir = tempfile::tempdir().unwrap();
    ctx.server
        .registration
        .set_config(deliver_on_command(dir.path()));
    std::fs::write(dir.path().join("go"), "no").unwrap();
    ctx.server
        .accounts
        .register("ida", pw("pw"), None, None)
        .unwrap();
    let mut phone = Conn::spawn(ctx.clone(), 13540);
    sasl_register_caps(&mut phone, "ida", pw("pw"), "standard-replies").await;
    let mut laptop = Conn::spawn(ctx.clone(), 13541);
    sasl_register_caps(&mut laptop, "ida", pw("pw"), "message-tags").await;

    laptop.send("ACCOUNT EMAIL laptop@example.org").await;
    let told = laptop.expect("Could not send").await;
    assert!(told.contains("NOTICE ida :Could not send"), "{told}");
    let other = phone.sync().await;
    assert!(!other.contains("Could not send"), "{other}");

    phone.send("ACCOUNT EMAIL phone@example.org").await;
    phone.expect("FAIL VERIFY DELIVERY_FAILED ida").await;
    let other = laptop.sync().await;
    assert!(!other.contains("Could not send"), "{other}");
}

#[tokio::test]
async fn requiring_an_account_is_announced_by_rehash_and_spares_the_connected() {
    let ctx = context_with_config(&alice_and_required(false));
    let caps = "batch message-tags draft/extended-isupport";
    let mut guest = client(&ctx, 13520, "guest", caps, &[]).await;
    let mut plain = client(&ctx, 13521, "plain", "", &[]).await;
    let mut third = Conn::spawn(ctx.clone(), 13522);
    let burst = third.register("third").await + &third.sync().await;
    assert!(!burst.contains("ACCOUNTREQUIRED"), "{burst}");
    let set = |on: bool| {
        let config = parse_config(&alice_and_required(on)).unwrap();
        ctx.server.apply_config(&config).unwrap();
    };
    set(true);
    let got = guest.expect(" 005 ").await;
    let line = got.lines().last().unwrap();
    assert!(
        line.starts_with("@batch=") && line.contains(" 005 guest draft/ACCOUNTREQUIRED :"),
        "{got}"
    );
    plain.expect(" 005 plain draft/ACCOUNTREQUIRED :").await;
    // Once more with the same setting is no news.
    set(true);
    assert!(!plain.sync().await.contains(" 005 "));
    set(false);
    plain.expect(" 005 plain -draft/ACCOUNTREQUIRED :").await;
    guest.expect(" 005 guest -draft/ACCOUNTREQUIRED :").await;
    let mut late = Conn::spawn(ctx.clone(), 13523);
    late.register("late").await;
}

/// `[[accounts]]` with these names, each with the password
/// `pw("<name>-secret")`.
fn accounts_in_config(required: bool, names: &[&str]) -> ferrixd::config::Config {
    let mut text = String::new();
    for name in names {
        let password = pw(&format!("{}-secret", name.to_ascii_lowercase()));
        text.push_str(&format!(
            "[[accounts]]\nname = \"{name}\"\npassword = \"{password}\"\n"
        ));
    }
    text.push_str(&format!(
        "[account_registration]\nmin_password_length = 1\nrequired = {required}\n"
    ));
    parse_config(&text).unwrap()
}

/// Who is logged in to an account that is taken out of the configuration
/// has to leave like with a deleted one; nobody else notices.
#[tokio::test]
async fn an_account_taken_out_of_the_configuration_ends_its_logins() {
    let mut ctx = test_context();
    // `early` waits unregistered while passwords are hashed, which takes long
    // on a busy machine.
    ctx.registration_timeout = Duration::from_secs(60);
    let set = |required: bool, names: &[&str]| {
        let config = accounts_in_config(required, names);
        ctx.server.apply_config(&config).unwrap();
    };
    set(true, &["alice", "bob"]);
    let mut alice = Conn::spawn(ctx.clone(), 13530);
    sasl_register_caps(&mut alice, "alice", pw("alice-secret"), "").await;
    let mut bob = Conn::spawn(ctx.clone(), 13531);
    sasl_register_caps(&mut bob, "bob", pw("bob-secret"), "").await;
    // Logged in, but not connected yet.
    let mut early = Conn::spawn(ctx.clone(), 13532);
    early.send("CAP REQ :sasl").await;
    early.expect("ACK").await;
    early.send("AUTHENTICATE PLAIN").await;
    early.expect("AUTHENTICATE +").await;
    let login = plain_payload("bob", pw("bob-secret"));
    early.send(&format!("AUTHENTICATE {login}")).await;
    early.expect(" 903 ").await;

    // The same accounts, also in another spelling: nothing happens.
    set(true, &["Alice", "BOB"]);
    assert!(!bob.sync().await.contains(" 901 "));
    set(true, &["alice"]);
    let got = until_closed(&mut bob).await;
    assert!(
        got.contains(" 901 bob ") && got.contains("FAIL * ACCOUNT_REQUIRED"),
        "{got}"
    );
    early.send("NICK early").await;
    early.send("USER early 0 * :Early").await;
    early.send("CAP END").await;
    let got = until_closed(&mut early).await;
    assert!(
        got.contains("FAIL * ACCOUNT_REQUIRED") && !got.contains(" 001 "),
        "{got}"
    );
    assert!(!alice.sync().await.contains(" 901 "));

    // It can come back, and stays then.
    set(true, &["alice", "bob"]);
    let mut bob = Conn::spawn(ctx.clone(), 13533);
    sasl_register_caps(&mut bob, "bob", pw("bob-secret"), "").await;
    set(true, &["alice", "bob"]);
    assert!(!bob.sync().await.contains(" 901 "));

    // Where guests are welcome, the user becomes one.
    set(false, &["alice", "bob"]);
    set(false, &["alice"]);
    bob.expect(" 901 bob ").await;
    assert!(!reply(&mut bob, "WHOIS bob").await.contains(" 330 "));
    assert!(reply(&mut alice, "WHOIS alice").await.contains(" 330 "));
    // The name is free, and its new owner has nothing to do with the old.
    bob.send("REGISTER bob * other-secret").await;
    bob.expect("REGISTER SUCCESS bob").await;
    assert!(!bob.sync().await.contains(" 901 "));
    assert!(reply(&mut bob, "WHOIS bob").await.contains(" 330 "));
}

/// The configuration can take the name of a registered account. That is
/// another account then, and nobody is logged in to it who was to the first.
#[tokio::test]
async fn an_account_of_the_configuration_ends_logins_to_a_registered_one_of_its_name() {
    for persistent in [true, false] {
        for required in [true, false] {
            let dir = empty_dir("config-takes-name");
            let ctx = if persistent {
                persistent_context(&dir.path().join("ferrixd.db"))
            } else {
                test_context()
            };
            let case = format!("persistent {persistent}, required {required}");
            let set = |names: &[&str]| {
                let config = accounts_in_config(required, names);
                ctx.server.apply_config(&config).unwrap();
            };
            set(&["carol"]);
            for name in ["alice", "bob"] {
                let accounts = &ctx.server.accounts;
                accounts.register(name, pw("pw"), None, None).unwrap();
                assert!(ctx.server.persist_account(name));
            }
            let mut carol = Conn::spawn(ctx.clone(), 13550);
            sasl_register_caps(&mut carol, "carol", pw("carol-secret"), "").await;
            let mut alice = Conn::spawn(ctx.clone(), 13551);
            sasl_register_caps(&mut alice, "alice", pw("pw"), "").await;
            let mut bob = Conn::spawn(ctx.clone(), 13552);
            sasl_register_caps(&mut bob, "bob", pw("pw"), "").await;

            set(&["carol", "BOB"]);
            let got = if required {
                until_closed(&mut bob).await
            } else {
                bob.sync().await
            };
            assert!(got.contains(" 901 bob "), "{case}: {got}");
            assert_eq!(got.contains("ACCOUNT_REQUIRED"), required, "{case}: {got}");
            assert!(!carol.sync().await.contains(" 901 "), "{case}");
            if !persistent {
                // Nothing kept the registered ones: they are all gone.
                continue;
            }
            assert!(!alice.sync().await.contains(" 901 "), "{case}");
            drop(bob);
            let server = ctx.server.clone();
            wait_for("bob to be gone", || server.find_client("bob").is_none()).await;

            // Without it, the registered one is there again.
            set(&["carol"]);
            let mut bob = Conn::spawn(ctx.clone(), 13553);
            sasl_register_caps(&mut bob, "bob", pw("pw"), "").await;
            assert!(!alice.sync().await.contains(" 901 "), "{case}");
        }
    }
}

/// Whoever is a guest when an account becomes required may stay, but nobody
/// becomes one after that, however close.
#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn nobody_becomes_a_guest_once_an_account_is_required() {
    let ctx = test_context();
    let require = |required| {
        let config = ferrixd::config::RegistrationConfig {
            required,
            ..Default::default()
        };
        ctx.server.registration.set_config(config);
    };
    let (mut stayed, mut refused) = (0, 0);
    let mut wait = Duration::from_micros(200);
    for round in 0..600u16 {
        require(false);
        let nick = format!("g{round}");
        let mut guest = Conn::spawn(ctx.clone(), 20000 + round);
        guest.send(&format!("NICK {nick}")).await;
        guest.sync().await;
        guest.send(&format!("USER {nick} 0 * :x")).await;
        let start = std::time::Instant::now();
        while start.elapsed() < wait {
            std::hint::spin_loop();
        }
        require(true);
        let guest_by_then = ctx
            .server
            .find_client(&nick)
            .is_some_and(|c| c.data.lock().registered);
        let got = expect_any(&mut guest, &[" 001 ", "ERROR "]).await;
        let guest_now = got.contains(" 001 ");
        assert_eq!(guest_now, guest_by_then, "round {round}: {got}");
        // Stay close to the moment it happens.
        if guest_now {
            stayed += 1;
            wait = wait.saturating_sub(Duration::from_micros(3));
        } else {
            refused += 1;
            wait += Duration::from_micros(3);
        }
    }
    assert!(stayed > 0 && refused > 0, "{stayed} {refused}");
}

/// The end of a SCRAM login, computed from the server's first message.
fn scram_final(bare: &str, server_first: &str, password: &str) -> String {
    let engine = base64::engine::general_purpose::STANDARD;
    let part = |key: &str| server_first.split(',').find_map(|p| p.strip_prefix(key));
    let salt = engine.decode(part("s=").unwrap()).unwrap();
    let rounds = part("i=").unwrap().parse().unwrap();
    let mut salted = [0u8; 32];
    ring::pbkdf2::derive(
        ring::pbkdf2::PBKDF2_HMAC_SHA256,
        rounds,
        &salt,
        password.as_bytes(),
        &mut salted,
    );
    let sign = |key: &[u8], data: &[u8]| {
        ring::hmac::sign(&ring::hmac::Key::new(ring::hmac::HMAC_SHA256, key), data)
    };
    let client_key = sign(&salted, b"Client Key");
    let stored = ring::digest::digest(&ring::digest::SHA256, client_key.as_ref());
    let without_proof = format!("c=biws,r={}", part("r=").unwrap());
    let signature = sign(
        stored.as_ref(),
        format!("{bare},{server_first},{without_proof}").as_bytes(),
    );
    let proof: Vec<u8> = client_key
        .as_ref()
        .iter()
        .zip(signature.as_ref())
        .map(|(a, b)| a ^ b)
        .collect();
    engine.encode(format!("{without_proof},p={}", engine.encode(proof)))
}

/// An account that comes back is another one: who logged in to the earlier
/// one, or was about to, does not get in with that.
#[tokio::test]
async fn a_login_from_before_an_account_was_taken_out_is_none_to_the_one_that_is_back() {
    let mut ctx = test_context();
    // The connections wait unregistered while passwords are hashed, which takes long
    // on a busy machine.
    ctx.registration_timeout = Duration::from_secs(60);
    let set = |names: &[&str], secret: &str| {
        let mut config = accounts_in_config(true, names);
        for account in &mut config.accounts {
            account.password = Some(secret.to_owned());
        }
        ctx.server.apply_config(&config).unwrap();
    };
    set(&["bob"], pw("old-secret"));
    let mut conns = Vec::new();
    for port in 13550..13554 {
        let mut conn = Conn::spawn(ctx.clone(), port);
        conn.send("CAP REQ :sasl").await;
        conn.expect("ACK").await;
        conns.push(conn);
    }
    let mut take = || conns.pop().unwrap();
    let (mut done, mut late, mut proven, mut fresh) = (take(), take(), take(), take());
    // Logged in, ...
    done.send("AUTHENTICATE PLAIN").await;
    done.expect("AUTHENTICATE +").await;
    let old = plain_payload("bob", pw("old-secret"));
    done.send(&format!("AUTHENTICATE {old}")).await;
    done.expect(" 903 ").await;
    // ... or only a word away from it, once with the password proven.
    let engine = base64::engine::general_purpose::STANDARD;
    let bare = "n=bob,r=nonce";
    let mut finals = Vec::new();
    for conn in [&mut late, &mut proven] {
        conn.send("AUTHENTICATE SCRAM-SHA-256").await;
        conn.expect("AUTHENTICATE +").await;
        conn.send(&format!(
            "AUTHENTICATE {}",
            engine.encode(format!("n,,{bare}"))
        ))
        .await;
        let first = conn.expect("AUTHENTICATE ").await;
        let first = first.trim().rsplit(' ').next().unwrap().to_owned();
        let first = String::from_utf8(engine.decode(first).unwrap()).unwrap();
        finals.push(scram_final(bare, &first, pw("old-secret")));
    }
    proven.send(&format!("AUTHENTICATE {}", finals[1])).await;
    proven.expect("AUTHENTICATE ").await;
    fresh.send("AUTHENTICATE PLAIN").await;
    fresh.expect("AUTHENTICATE +").await;

    set(&[], "");
    set(&["bob"], pw("new-secret"));
    late.send(&format!("AUTHENTICATE {}", finals[0])).await;
    late.expect("AUTHENTICATE ").await;
    for conn in [&mut late, &mut proven] {
        conn.send("AUTHENTICATE +").await;
        let got = conn.expect(" 90").await;
        assert!(got.contains(" 904 ") && !got.contains(" 900 "), "{got}");
    }
    for (name, mut conn) in [("done", done), ("late", late), ("proven", proven)] {
        conn.send(&format!("NICK {name}")).await;
        conn.send(&format!("USER {name} 0 * :x")).await;
        conn.send("CAP END").await;
        let got = until_closed(&mut conn).await;
        assert!(
            got.contains("FAIL * ACCOUNT_REQUIRED") && !got.contains(" 001 "),
            "{name}: {got}"
        );
    }
    // With the new password, also if the exchange was opened before.
    let new = plain_payload("bob", pw("new-secret"));
    fresh.send(&format!("AUTHENTICATE {new}")).await;
    fresh.expect(" 903 ").await;
    fresh.send("NICK fresh").await;
    fresh.send("USER fresh 0 * :x").await;
    fresh.send("CAP END").await;
    fresh.expect(" 001 ").await;
    assert!(!fresh.sync().await.contains(" 901 "));
}

/// An account that is deleted between the login and the end of the
/// registration lets nobody in; nobody knows of the connection yet to tell it.
#[tokio::test]
async fn a_login_to_an_account_deleted_before_registering_does_not_count() {
    let ctx = test_context();
    let set = |required: bool| {
        ctx.server
            .apply_config(&accounts_in_config(required, &[]))
            .unwrap();
    };
    for (i, (required, again)) in [(true, false), (true, true), (false, false)]
        .into_iter()
        .enumerate()
    {
        set(required);
        let register = || {
            let accounts = &ctx.server.accounts;
            accounts
                .register("bob", pw("bob-secret"), None, None)
                .unwrap();
        };
        register();
        let mut conn = Conn::spawn(ctx.clone(), 13580 + u16::try_from(i).unwrap());
        conn.send("CAP REQ :sasl").await;
        conn.expect("ACK").await;
        conn.send("AUTHENTICATE PLAIN").await;
        conn.expect("AUTHENTICATE +").await;
        conn.send(&format!(
            "AUTHENTICATE {}",
            plain_payload("bob", pw("bob-secret"))
        ))
        .await;
        conn.expect(" 903 ").await;
        assert!(ctx.server.drop_account("bob", None, true));
        if again {
            tokio::time::sleep(Duration::from_millis(5)).await;
            register();
        }
        conn.send("NICK bob").await;
        conn.send("USER bob 0 * :x").await;
        conn.send("CAP END").await;
        if required {
            let got = until_closed(&mut conn).await;
            assert!(got.contains("FAIL * ACCOUNT_REQUIRED"), "{got}");
            assert!(got.contains(" 901 ") && !got.contains(" 001 "), "{got}");
        } else {
            let got = conn.expect(" 001 ").await;
            assert!(got.contains(" 901 "), "{got}");
        }
        ctx.server.drop_account("bob", None, true);
    }
}

/// A login is one to the account whose password was checked, not to another
/// one that has its name by the end: a registered account that a configured
/// one was hiding, or one that was registered again.
#[tokio::test]
async fn a_login_does_not_end_up_in_another_account_of_the_same_name() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = test_context();
    let (store, records) =
        ferrixd::chanreg::ChanRegStore::open(&dir.path().join("db").display().to_string()).unwrap();
    ctx.server.attach_chanreg(store, records).unwrap();
    let register = |name: &str, secret: &str| {
        let accounts = &ctx.server.accounts;
        accounts.register(name, secret, None, None).unwrap();
        assert!(ctx.server.persist_account(name));
    };
    let set = |names: &[&str]| {
        let config = accounts_in_config(true, names);
        ctx.server.apply_config(&config).unwrap();
    };
    for name in ["bob", "carol", "dave"] {
        register(name, pw("registered-secret"));
    }
    set(&["bob"]);
    // Each up to the proof (`false`) or past it (`true`).
    let engine = base64::engine::general_purpose::STANDARD;
    let mut logins = Vec::new();
    for (i, (name, secret)) in [
        ("bob", pw("bob-secret")),
        ("carol", pw("registered-secret")),
        ("dave", pw("registered-secret")),
    ]
    .into_iter()
    .enumerate()
    {
        for proven in [false, true] {
            let port = 13560 + u16::try_from(i).unwrap() * 2 + u16::from(proven);
            let mut conn = Conn::spawn(ctx.clone(), port);
            conn.send("CAP REQ :sasl").await;
            conn.expect("ACK").await;
            conn.send("AUTHENTICATE SCRAM-SHA-256").await;
            conn.expect("AUTHENTICATE +").await;
            let bare = format!("n={name},r=nonce");
            let first = engine.encode(format!("n,,{bare}"));
            conn.send(&format!("AUTHENTICATE {first}")).await;
            let first = conn.expect("AUTHENTICATE ").await;
            let first = first.trim().rsplit(' ').next().unwrap().to_owned();
            let first = String::from_utf8(engine.decode(first).unwrap()).unwrap();
            let last = scram_final(&bare, &first, secret);
            if proven {
                conn.send(&format!("AUTHENTICATE {last}")).await;
                conn.expect("AUTHENTICATE ").await;
            }
            logins.push((name, proven, last, conn));
        }
    }

    // The configured `bob` goes, the registered one is back; `carol` is
    // somebody else now, and `dave` is gone.
    set(&[]);
    assert!(ctx.server.accounts.info("bob").unwrap().managed);
    assert!(ctx.server.drop_account("carol", None, true));
    tokio::time::sleep(Duration::from_millis(5)).await;
    register("carol", pw("another-secret"));
    assert!(ctx.server.drop_account("dave", None, true));
    for (name, proven, last, mut conn) in logins {
        if !proven {
            conn.send(&format!("AUTHENTICATE {last}")).await;
            conn.expect("AUTHENTICATE ").await;
        }
        conn.send("AUTHENTICATE +").await;
        let got = conn.expect(" 90").await;
        assert!(
            got.contains(" 904 ") && !got.contains(" 900 "),
            "{name} {proven}: {got}"
        );
        conn.send(&format!("NICK {name}")).await;
        conn.send(&format!("USER {name} 0 * :x")).await;
        conn.send("CAP END").await;
        let got = until_closed(&mut conn).await;
        assert!(got.contains("FAIL * ACCOUNT_REQUIRED"), "{name}: {got}");
    }
    // Their own passwords let them in.
    for (port, name, secret) in [
        (13570, "bob", pw("registered-secret")),
        (13571, "carol", pw("another-secret")),
    ] {
        let mut conn = Conn::spawn(ctx.clone(), port);
        sasl_register_caps(&mut conn, name, secret, "").await;
    }
}

/// Every device leaves, and so does a user who is only there because of
/// `always_on`: nobody is connected who could be told.
#[tokio::test]
async fn an_account_that_ends_takes_all_devices_and_always_on_users_along() {
    for (always_on, from_config) in [(false, true), (true, true), (true, false)] {
        let ctx = test_context();
        ctx.server
            .apply_config(&accounts_in_config(true, &["alice", "bob"]))
            .unwrap();
        ctx.server
            .set_multiclient_policy(ferrixd::config::MulticlientConfig {
                enabled: true,
                always_on,
                ..Default::default()
            });
        let mut alice = Conn::spawn(ctx.clone(), 13540);
        sasl_register_caps(&mut alice, "alice", pw("alice-secret"), "").await;
        alice.send("JOIN #room").await;
        alice.expect(" 366 ").await;
        let name = if from_config { "bob" } else { "carol" };
        let mut phone = Conn::spawn(ctx.clone(), 13541);
        if from_config {
            sasl_register_caps(&mut phone, "bob", pw("bob-secret"), "").await;
        } else {
            phone.send("CAP LS 302").await;
            phone.send("NICK carol").await;
            phone.send("USER carol 0 * :Carol").await;
            phone
                .send(&format!("REGISTER carol * {}", pw("carol-secret")))
                .await;
            phone.expect("REGISTER SUCCESS carol").await;
            phone.send("CAP END").await;
            phone.expect(" 001 carol ").await;
        }
        phone.send("JOIN #room").await;
        phone.expect(" 366 ").await;
        let mut laptop = Conn::spawn(ctx.clone(), 13542);
        sasl_register_caps(&mut laptop, name, pw(&format!("{name}-secret")), "").await;
        laptop.expect(" 366 ").await;
        if always_on {
            for conn in [&mut phone, &mut laptop] {
                conn.send("QUIT").await;
                until_closed(conn).await;
            }
            assert!(
                reply(&mut alice, &format!("ISON {name}"))
                    .await
                    .contains(&format!(":{name}"))
            );
        }
        if from_config {
            let mut config = accounts_in_config(true, &["alice"]);
            config.multiclient = ctx.server.multiclient_policy();
            ctx.server.apply_config(&config).unwrap();
        } else {
            ctx.server.drop_account(name, None, true);
        }
        if !always_on {
            for conn in [&mut phone, &mut laptop] {
                let got = until_closed(conn).await;
                assert!(got.contains("Account required"), "{got}");
            }
        }
        alice.expect(&format!(":{name}!")).await;
        wait_for("the user to be gone", || ctx.server.client_count() == 1).await;
    }
}

/// A client that fetched `ISUPPORT` early gets no second list when it is
/// connected, but what changed in between.
#[tokio::test]
async fn requiring_an_account_is_also_news_while_connecting() {
    let ctx = context_with_config(&alice_and_required(false));
    let set = |on: bool| {
        let config = parse_config(&alice_and_required(on)).unwrap();
        ctx.server.apply_config(&config).unwrap();
    };
    for (port, before, token) in [
        (13524, false, " draft/ACCOUNTREQUIRED "),
        (13525, true, " -draft/ACCOUNTREQUIRED "),
    ] {
        set(before);
        let mut alice = Conn::spawn(ctx.clone(), port);
        alice
            .send("CAP REQ :sasl batch message-tags draft/extended-isupport")
            .await;
        alice.expect("ACK").await;
        alice.send("AUTHENTICATE PLAIN").await;
        alice.expect("AUTHENTICATE +").await;
        let login = plain_payload("alice", pw("alice-secret"));
        alice.send(&format!("AUTHENTICATE {login}")).await;
        alice.expect(" 903 ").await;
        alice.send("ISUPPORT").await;
        let early = alice.expect("BATCH -").await;
        assert_eq!(early.contains("draft/ACCOUNTREQUIRED"), before, "{early}");
        set(!before);
        alice.send("NICK alice").await;
        alice.send("USER alice 0 * :Alice").await;
        alice.send("CAP END").await;
        let burst = alice.expect(" 422 ").await;
        let told: Vec<&str> = burst.lines().filter(|l| l.contains(" 005 ")).collect();
        assert!(told.len() == 1 && told[0].contains(token), "{burst}");
        assert!(told[0].starts_with("@batch="), "{burst}");
        alice.send("QUIT").await;
        until_closed(&mut alice).await;
    }
}

#[tokio::test]
async fn services_and_plugin_bots_need_no_account() {
    let wat = r#"(module (memory (export "memory") 1)
      (func (export "alloc") (param i32) (result i32) (i32.const 1024)))"#;
    let ctx = context_with_config(&format!(
        "{}[[services]]\nname = \"stats\"\npassword = \"svc-secret\"\n",
        alice_and_required(true)
    ));
    ctx.server.attach_plugins(plugin_host("guard", wat));
    ferrixd::bot::spawn(
        &ctx.server,
        "guard",
        &ferrixd::config::BotConfig {
            nick: "warden".to_owned(),
            realname: "Guard".to_owned(),
            channels: vec!["#help".to_owned()],
            reconnect: false,
            offered_in: Vec::new(),
        },
    );
    for _ in 0..100 {
        if ctx.server.bots.is_up("guard") && ctx.server.find_client("warden").is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let mut alice = Conn::spawn(ctx.clone(), 13530);
    sasl_register_caps(&mut alice, "alice", pw("alice-secret"), "").await;
    let whois = reply(&mut alice, "WHOIS warden").await;
    assert!(whois.contains("#help"), "{whois}");
    let mut stats = Conn::spawn(ctx.clone(), 13531);
    stats.send("PASS svc-secret").await;
    stats.send("SERVICE stats * * 0 0 :Statistics").await;
    stats.expect(" 383 ").await;
}

#[tokio::test]
async fn users_of_linked_servers_need_no_account_here() {
    let (_hub, _leaf, hub_ctx, leaf_ctx) = linked_call_servers("required").await;
    leaf_ctx
        .server
        .registration
        .set_config(ferrixd::config::RegistrationConfig {
            required: true,
            min_password_length: 1,
            ..Default::default()
        });
    leaf_ctx
        .server
        .accounts
        .set_password("bob", pw("bob-secret"))
        .unwrap();
    let mut guest = client(&hub_ctx, 13540, "guest", "", &["#t"]).await;
    let mut bob = Conn::spawn(leaf_ctx.clone(), 13541);
    sasl_register_caps(&mut bob, "bob", pw("bob-secret"), "").await;
    bob.send("JOIN #t").await;
    guest.expect("bob!").await;
    guest.send("PRIVMSG #t :hello").await;
    bob.expect("guest!~guest@127.0.0.1 PRIVMSG #t :hello").await;
}

/// The names of the tags on the first line of `text` that has `needle`,
/// without the `batch` a line of a batch is in.
fn tag_names(text: &str, needle: &str) -> std::collections::BTreeSet<String> {
    let line = text
        .lines()
        .find(|l| l.contains(needle))
        .unwrap_or_else(|| panic!("no line with {needle:?} in:\n{text}"));
    let tags = line.strip_prefix('@').unwrap_or_else(|| panic!("{line}"));
    let (tags, _) = tags.split_once(' ').unwrap();
    tags.split(';')
        .map(|tag| tag.split('=').next().unwrap_or(tag).to_owned())
        .filter(|name| name != "batch")
        .collect()
}

/// Send `target` one message of a line and one of two lines.
async fn single_and_multiline(from: &mut Conn, target: &str) -> String {
    from.sync().await;
    from.send(&format!("PRIVMSG {target} :single")).await;
    from.send(&format!("BATCH +m draft/multiline {target}"))
        .await;
    from.send(&format!("@batch=m PRIVMSG {target} :one")).await;
    from.send(&format!("@batch=m PRIVMSG {target} :two")).await;
    from.send("BATCH -m").await;
    from.sync().await
}

const BOT_CAPS: &str = "batch draft/multiline message-tags server-time account-tag echo-message \
                        draft/chathistory";

#[tokio::test]
async fn a_multiline_batch_of_a_bot_is_tagged_like_a_single_message() {
    let dir = empty_dir("bot-multiline");
    let db = dir.path().join("ferrixd.db");
    let start = || {
        let ctx = persistent_context(&db);
        for account in ["abot", "bob"] {
            ctx.server.accounts.set_password(account, pw("pw")).unwrap();
        }
        ctx
    };
    let ctx = start();
    let mut abot = Conn::spawn(ctx.clone(), 13400);
    sasl_register_caps(&mut abot, "abot", pw("pw"), BOT_CAPS).await;
    let mut bob = Conn::spawn(ctx.clone(), 13401);
    sasl_register_caps(&mut bob, "bob", pw("pw"), BOT_CAPS).await;
    abot.send("MODE abot +B").await;
    for conn in [&mut abot, &mut bob] {
        conn.send("JOIN #t,&anon").await;
        conn.expect("&anon :End of /NAMES").await;
    }
    let all = ["account", "bot", "msgid", "time"];
    for target in ["#t", "bob"] {
        let echo = single_and_multiline(&mut abot, target).await;
        let live = bob.sync().await;
        let replay = reply(&mut bob, &format!("CHATHISTORY LATEST {target} * 10")).await;
        let replay = if target == "bob" {
            // A conversation is named by the other side.
            reply(&mut bob, "CHATHISTORY LATEST abot * 10").await
        } else {
            replay
        };
        for (what, got) in [("echo", &echo), ("live", &live), ("history", &replay)] {
            let single = tag_names(got, ":single");
            assert!(single.iter().eq(all), "{what} {target}: {got}");
            assert_eq!(
                tag_names(got, "draft/multiline"),
                single,
                "{what} {target}: {got}"
            );
        }
    }

    // A channel that hides who speaks does not say that it was a bot.
    abot.send("MODE &anon +a").await;
    let echo = single_and_multiline(&mut abot, "&anon").await;
    let live = bob.sync().await;
    let replay = reply(&mut bob, "CHATHISTORY LATEST &anon * 10").await;
    for got in [&echo, &live, &replay] {
        for needle in [":single", "draft/multiline"] {
            assert!(tag_names(got, needle).iter().eq(["msgid", "time"]), "{got}");
        }
    }

    // What was said before `-B` stays a bot's, also after a restart.
    abot.send("MODE abot -B").await;
    let echo = single_and_multiline(&mut abot, "#t").await;
    assert!(!echo.contains(";bot"), "{echo}");
    ctx.server.history.flush_barrier().unwrap().await.unwrap();
    let mut bob = Conn::spawn(start(), 13402);
    sasl_register_caps(&mut bob, "bob", pw("pw"), BOT_CAPS).await;
    bob.send("JOIN #t").await;
    let replay = reply(&mut bob, "CHATHISTORY LATEST abot * 10").await;
    for needle in [":single", "draft/multiline"] {
        assert!(tag_names(&replay, needle).iter().eq(all), "{replay}");
    }
}

#[tokio::test]
async fn a_multiline_batch_of_a_bot_is_tagged_on_linked_servers() {
    let (_hub, _leaf, hub_ctx, leaf_ctx) = linked_call_servers("botml").await;
    let mut abot = client(&hub_ctx, 13410, "abot", BOT_CAPS, &["#t"]).await;
    abot.send("MODE abot +B").await;
    let mut bob = client(&leaf_ctx, 13411, "bob", BOT_CAPS, &["#t"]).await;
    abot.expect("bob!").await;
    for target in ["#t", "bob"] {
        single_and_multiline(&mut abot, target).await;
        let live = bob.expect("BATCH -").await;
        let other = if target == "bob" { "abot" } else { target };
        let replay = reply(&mut bob, &format!("CHATHISTORY LATEST {other} * 10")).await;
        for got in [&live, &replay] {
            let single = tag_names(got, ":single");
            assert!(single.iter().eq(["bot", "msgid", "time"]), "{got}");
            assert_eq!(tag_names(got, "draft/multiline"), single, "{got}");
        }
    }
}

/// Whoever is logged in to an account that another one takes the place of is
/// logged out, and so has nothing of what goes by the name.
#[tokio::test]
async fn a_replaced_account_ends_its_logins_only() {
    let ctx = test_context();
    new_account(&ctx, "bob");
    let mut old = Conn::spawn(ctx.clone(), 9777);
    sasl_register_caps(&mut old, "bob", pw("pw"), "standard-replies").await;
    let deliver = |record: &ferrixd::account::AccountRecord| {
        let fields = record.encode_fields();
        let server = &ctx.server;
        assert!(server.apply_remote_account("bob", record.updated_ms, &fields));
    };
    // A change of the same account leaves the login alone.
    let mut other = ctx.server.accounts.record("bob").unwrap();
    other.updated_ms += 1;
    deliver(&other);
    // Another one of the name, registered at the very same time.
    other.id = Some((u64::MAX >> 1) - 1);
    deliver(&other);
    old.expect(" 901 ").await;
    let key = ctx.server.accounts.info("bob").unwrap().key;
    let registered = ctx.server.register_channel_for("#other", ("bob", key));
    assert_eq!(registered, Some(true));
    let mut carol = Conn::spawn(ctx.clone(), 9778);
    carol.register("carol").await;
    carol.send("JOIN #other").await;
    carol.expect(" 366 ").await;
    old.send("JOIN #other").await;
    let joined = old.expect(" 366 ").await;
    assert!(!joined.contains("@bob"), "{joined}");
    old.send("NICK guest").await;
    old.expect("NICK").await;

    // A login to the new one stays, also when its record comes once more.
    let mut new = Conn::spawn(ctx.clone(), 9779);
    sasl_register_caps(&mut new, "bob", pw("pw"), "standard-replies").await;
    new.send("JOIN #other").await;
    assert!(new.expect(" 366 ").await.contains("@bob"));
    other.updated_ms += 1;
    deliver(&other);
    new.send("WHOIS bob").await;
    assert!(new.expect(" 318 ").await.contains(" 330 "));
}

/// The changes in the next `obsidianirc/cmdslist` batch.
async fn command_changes(conn: &mut Conn) -> Vec<String> {
    let opened = conn.expect(" obsidianirc/cmdslist").await;
    let opener = opened.lines().last().unwrap();
    let (_, reference) = opener.split_once("BATCH +").unwrap();
    let reference = reference.split(' ').next().unwrap().to_owned();
    let batch = conn.expect(&format!("BATCH -{reference}")).await;
    let tagged = format!("@batch={reference} :irc.test CMDSLIST ");
    batch
        .lines()
        .take_while(|line| !line.contains("BATCH -"))
        .flat_map(|line| {
            assert!(line.len() <= 510, "{line}");
            let list = line.strip_prefix(&tagged);
            list.unwrap_or_else(|| panic!("{line}")).split(' ')
        })
        .map(str::to_owned)
        .collect()
}

#[tokio::test]
async fn a_client_learns_which_commands_it_can_use() {
    let ctx = context_with_config(
        "[[operator_classes]]\nname = \"helper\"\nprivileges = [\"kill\", \"kline\"]\n\
         [[operators]]\nname = \"root\"\npassword = \"pw\"\nclass = \"helper\"\n",
    );
    let mut c = Conn::spawn(ctx.clone(), 13501);
    c.send("CAP REQ :batch obsidianirc/cmdslist labeled-response")
        .await;
    c.send("NICK cmds").await;
    c.send("USER c 0 * :c").await;
    c.send("CAP END").await;
    let burst = c.expect(" 422 ").await;
    assert!(!burst.contains("CMDSLIST"), "after the welcome: {burst}");
    let all = command_changes(&mut c).await;
    for name in ["+join", "+privmsg", "+oper", "+register", "+chathistory"] {
        assert!(all.iter().any(|c| c == name), "{name} in {all:?}");
    }
    for name in [
        "kill", "kline", "rehash", "call", "webpush", "pass", "users", "search", "token",
    ] {
        assert!(!all.contains(&format!("+{name}")), "{name} in {all:?}");
    }

    // The commands of the class appear and go away with the status. The
    // answer to a labeled command does not contain them.
    c.send("@label=up OPER root pw").await;
    let answer = c.expect(" obsidianirc/cmdslist").await;
    assert!(answer.contains("label=up"), "{answer}");
    assert_eq!(
        c.expect("CMDSLIST")
            .await
            .trim_end()
            .split_once("CMDSLIST ")
            .unwrap()
            .1,
        "+kill +kline +unkline"
    );
    c.send("MODE cmds -o").await;
    assert_eq!(
        command_changes(&mut c).await,
        ["-kill", "-kline", "-unkline"]
    );

    // A runtime switch, and a reload of the configuration.
    ctx.server.set_setting("calls", "on").unwrap();
    assert_eq!(command_changes(&mut c).await, ["+call"]);
    ctx.server.set_setting("registration", "off").unwrap();
    assert_eq!(command_changes(&mut c).await, ["-register"]);
    let more = parse_config("[e2ee]\nenabled = true\n").unwrap();
    ctx.server.apply_config(&more).unwrap();
    assert_eq!(command_changes(&mut c).await, ["+keys"]);
    ctx.server.apply_config(&more).unwrap();
    assert!(!c.sync().await.contains("CMDSLIST"), "nothing changed");

    // Taken again after registration, the list starts anew.
    reply(&mut c, "CAP REQ :-obsidianirc/cmdslist").await;
    ctx.server.set_setting("calls", "off").unwrap();
    assert!(!c.sync().await.contains("CMDSLIST"));
    c.send("CAP REQ :obsidianirc/cmdslist").await;
    let again = command_changes(&mut c).await;
    assert!(again.contains(&"+join".to_owned()), "{again:?}");
    assert!(!again.contains(&"+call".to_owned()), "{again:?}");

    // Not without `batch`, which frames it.
    let mut bare = Conn::spawn(ctx.clone(), 13502);
    bare.register_caps("bare", "obsidianirc/cmdslist").await;
    bare.expect(" 422 ").await;
    assert!(!bare.sync().await.contains("CMDSLIST"));
}

#[tokio::test]
async fn every_device_learns_about_an_operator_status() {
    let ctx = context_with_config(&format!(
        "[multiclient]\nenabled = true\n[[accounts]]\nname = \"ann\"\npassword = \"{}\"\n\
         [[operators]]\nname = \"root\"\npassword = \"pw\"\n",
        pw("pw")
    ));
    let caps = "batch obsidianirc/cmdslist";
    let mut one = Conn::spawn(ctx.clone(), 13503);
    sasl_register_caps(&mut one, "ann", pw("pw"), caps).await;
    command_changes(&mut one).await;
    let mut two = Conn::spawn(ctx.clone(), 13504);
    sasl_register_caps(&mut two, "ann", pw("pw"), caps).await;
    let all = command_changes(&mut two).await;
    assert!(all.contains(&"+join".to_owned()), "{all:?}");
    one.send("OPER root pw").await;
    for conn in [&mut one, &mut two] {
        let changes = command_changes(conn).await;
        assert!(changes.contains(&"+die".to_owned()), "{changes:?}");
    }
}

fn two_devices() -> String {
    format!(
        "[multiclient]\nenabled = true\n[[accounts]]\nname = \"alice\"\npassword = \"{}\"\n",
        pw("pw")
    )
}

/// `alice` on two connections: one in the clear, one over TLS with a client
/// certificate.
async fn alice_on_two_devices(ctx: &ConnContext, caps: &str) -> (Conn, Conn) {
    let mut one = Conn::spawn_from(ctx.clone(), "192.0.2.10:1", false);
    sasl_register_caps(&mut one, "alice", pw("pw"), caps).await;
    let mut two = Conn::spawn_tls(
        ctx.clone(),
        "192.0.2.20:1",
        Some("a1b2c3"),
        true,
        Some("X25519MLKEM768"),
    );
    sasl_register_caps(&mut two, "alice", pw("pw"), caps).await;
    one.sync().await;
    two.sync().await;
    (one, two)
}

/// `reply` with the references of its batches replaced by `B1`, `B2`, … in
/// the order they were opened, the times left out (also how long a
/// connection was idle: it is no longer 0 if a second begins meanwhile).
fn named_batches(reply: &str) -> Vec<String> {
    let mut text = reply.to_owned();
    let mut opened = Vec::new();
    for line in reply.lines() {
        if let Some((_, rest)) = line.split_once(" BATCH +") {
            opened.push(rest.split(' ').next().unwrap().to_owned());
        }
    }
    for (i, reference) in opened.iter().enumerate() {
        text = text.replace(reference, &format!("B{}", i + 1));
    }
    text.lines()
        .filter(|line| !line.contains("PONG"))
        .map(|line| {
            let mut line = line.trim_end().replace(":irc.test ", "");
            if line.contains(" 317 ") {
                let mut words: Vec<&str> = line.split(' ').collect();
                let idle: u64 = words[4].parse().expect("seconds");
                assert!(idle < 60, "just now: {line}");
                words[4] = "IDLE";
                line = words.join(" ");
            }
            match line.split_once("obby.world/since=") {
                Some((before, after)) => {
                    let (time, after) = after.split_once([' ', ';']).unwrap();
                    assert!(time.ends_with(".000Z") && time.len() == 24, "{time}");
                    format!("{before}since {after}")
                }
                None => line,
            }
        })
        .collect()
}

#[tokio::test]
async fn keepalives_do_not_end_the_idle_time() {
    use std::sync::atomic::Ordering::Relaxed;
    let ctx = context_with_config(&two_devices());
    let caps = "batch message-tags labeled-response obby.world/whois";
    let (mut one, _two) = alice_on_two_devices(&ctx, caps).await;
    let alice = ctx.server.find_client("alice").unwrap();
    let conns = alice.connections();
    alice.data.lock().last_active = 1;
    for conn in &conns {
        conn.last_command.store(1, Relaxed);
    }
    let active = || {
        let used = conns.iter().filter(|c| c.last_command.load(Relaxed) > 1);
        (alice.data.lock().last_active > 1, used.count())
    };
    one.send("PONG :irc.test").await;
    one.send("ping :still here").await;
    one.expect("still here").await;
    assert_eq!(active(), (false, 0));
    // Any other command does, on the device it comes from.
    reply(&mut one, "MODE alice").await;
    assert_eq!(active(), (true, 1));
}

#[tokio::test]
async fn whois_shows_each_connection_in_its_own_batch() {
    let caps = "batch message-tags labeled-response obby.world/whois";
    let ctx = context_with_config(&two_devices());
    let (mut one, _two) = alice_on_two_devices(&ctx, caps).await;
    let own = named_batches(&reply(&mut one, "WHOIS alice").await);
    let line = |text: &str| {
        own.iter()
            .position(|l| l.starts_with(text))
            .unwrap_or_else(|| panic!("{text} in {own:#?}"))
    };
    assert_eq!(own[0], "BATCH +B1 obby.world/whois alice");
    let order = [
        line("@batch=B1 311 alice alice "),
        line("@batch=B1;since ferrix.chat/this-connection BATCH +B2 obby.world/whois-session 1 2"),
        line("@batch=B2 378 alice alice :is connecting from ~alice@192.0.2.10 192.0.2.10"),
        line("@batch=B2 317 alice alice IDLE "),
        line("@batch=B1 BATCH -B2"),
        line("@batch=B1;since BATCH +B3 obby.world/whois-session 2 2"),
        line("@batch=B3 378 alice alice :is connecting from ~alice@192.0.2.20 192.0.2.20"),
        line("@batch=B3 671 alice alice :is using a secure connection (post-quantum"),
        line("@batch=B3 276 alice alice :has client certificate fingerprint a1b2c3"),
        line("@batch=B3 317 alice alice IDLE "),
        line("@batch=B1 BATCH -B3"),
        line("@batch=B1 318 alice alice "),
        line("BATCH -B1"),
    ];
    assert!(order.is_sorted(), "{own:#?}");
    assert_eq!(own.len() - 1, order[12], "nothing after it: {own:#?}");
    // Once each, and not outside the sessions.
    let count = |code: &str| own.iter().filter(|l| l.contains(code)).count();
    assert_eq!(
        [" 317 ", " 338 ", " 378 ", " 671 ", " 276 ", " 320 "].map(count),
        [2, 0, 2, 1, 1, 0],
        "{own:#?}"
    );

    // With a label: on the batch, which holds everything.
    let labeled = reply(&mut one, "@label=w1 WHOIS alice").await;
    let first = labeled.lines().next().unwrap();
    assert!(
        first.starts_with("@label=w1 :irc.test BATCH +")
            && first.trim_end().ends_with(" obby.world/whois alice"),
        "{labeled}"
    );
    assert_eq!(named_batches(&labeled)[1..], own[1..]);
    // Several targets: a batch for each, unknown nicks included.
    let both = named_batches(&reply(&mut one, "WHOIS alice,nobody").await);
    assert!(both.contains(&"BATCH +B4 obby.world/whois nobody".to_owned()));
    let end: Vec<&str> = both.iter().rev().take(4).map(String::as_str).collect();
    assert_eq!(end[0], "BATCH -B4");
    assert!(end[1].starts_with("@batch=B4 318 "), "{both:#?}");
    assert!(end[2].starts_with("@batch=B4 401 "), "{both:#?}");
}

#[tokio::test]
async fn whois_keeps_the_connections_of_others_private() {
    let caps = "batch message-tags obby.world/whois";
    let ctx = context_with_config(&format!("{}{ROOT}", two_devices()));
    let (mut one, _two) = alice_on_two_devices(&ctx, caps).await;
    let mut bob = client(&ctx, 13601, "bob", caps, &[]).await;
    let seen = named_batches(&reply(&mut bob, "WHOIS alice").await);
    let text = seen.join("\n");
    assert!(
        seen.contains(&"@batch=B1 320 bob alice :is connected from 2 sessions".to_owned()),
        "{text}"
    );
    for hidden in [
        "whois-session",
        " 378 ",
        " 338 ",
        " 276 ",
        "a1b2c3",
        "since",
        "192.0.2.20",
    ] {
        assert!(!text.contains(hidden), "{hidden} in {text}");
    }
    assert_eq!(text.matches(" 317 ").count(), 1, "{text}");
    // The number is not shown for one connection, nor when it is switched off.
    assert!(!reply(&mut bob, "WHOIS bob").await.contains("sessions"));
    let mut policy = ctx.server.multiclient_policy();
    policy.whois_sessions = false;
    ctx.server.set_multiclient_policy(policy);
    assert!(!reply(&mut bob, "WHOIS alice").await.contains("sessions"));

    // An operator who may see addresses gets the connections.
    reply(&mut bob, "OPER root pw").await;
    let seen = reply(&mut bob, "WHOIS alice").await;
    assert_eq!(seen.matches("+").count(), 3, "{seen}");
    assert!(seen.contains(" 378 bob alice :is connecting from ~alice@192.0.2.20 192.0.2.20"));
    assert!(!seen.contains("this-connection"), "{seen}");

    // Without the capability, or without `batch`, nothing changes.
    for caps in ["batch message-tags", "message-tags obby.world/whois"] {
        reply(&mut one, "CAP REQ :-batch -obby.world/whois").await;
        reply(&mut one, &format!("CAP REQ :{caps}")).await;
        let plain = reply(&mut one, "WHOIS alice").await;
        assert!(plain.contains(" 338 alice alice ~alice@192.0.2.10 192.0.2.10 "));
        for new in ["BATCH", " 378 ", " 276 ", "sessions"] {
            assert!(!plain.contains(new), "{new} in {plain}");
        }
    }
}

/// A site for link previews: its answers by URL, and what was asked of it.
type Asked = Arc<std::sync::Mutex<Vec<String>>>;

fn serve_site(ctx: &ConnContext, delay_ms: u64) -> Asked {
    let asked = Asked::default();
    let seen = asked.clone();
    let fetcher: ferrixd::preview::Fetcher = Arc::new(move |url: String, _, _| {
        seen.lock().unwrap().push(url.clone());
        Box::pin(async move {
            tokio::time::sleep(std::time::Duration::from_millis(delay_ms)).await;
            let page = |head: &str| (200, "text/html; charset=utf-8", head.as_bytes().to_vec());
            let (status, kind, body) = match url.as_str() {
                "https://site.test/article" => page(
                    "<title>x</title><meta property=og:title content='An Article; really'>\
                     <meta name=description content='What it says'>\
                     <meta property=og:image content=/a.png>",
                ),
                "https://site.test/plain" => page("<title>Plain</title>"),
                "https://site.test/a.png" => (200, "image/png", red_picture()),
                "https://site.test/moved" => (302, "https://site.test/plain", vec![]),
                "https://site.test/inward" => (302, "http://127.0.0.1/", vec![]),
                "https://site.test/loop" => (302, "/loop", vec![]),
                "https://site.test/file" => (200, "application/pdf", b"<title>x</title>".to_vec()),
                _ => (404, "text/html", vec![]),
            };
            let header = if status == 302 {
                "location"
            } else {
                "content-type"
            };
            Ok(ferrixd::netclient::Response {
                status,
                headers: vec![(header.to_owned(), kind.to_owned())],
                body,
            })
        })
    });
    ctx.server
        .previews
        .replace_backends(fetcher, env!("CARGO_BIN_EXE_ferrixd").into());
    asked
}

fn red_picture() -> Vec<u8> {
    let mut out = std::io::Cursor::new(Vec::new());
    image::RgbImage::from_pixel(1000, 500, image::Rgb([255, 0, 0]))
        .write_to(&mut out, image::ImageFormat::Png)
        .unwrap();
    out.into_inner()
}

fn preview_context(more: &str) -> ConnContext {
    context_with_config(&format!("[link_previews]\nenabled = true\n{more}"))
}

const TAGGED: &str = "message-tags echo-message batch draft/chathistory draft/multiline";

#[tokio::test]
async fn a_link_gets_its_preview_after_the_message() {
    let dir = tempfile::tempdir().unwrap();
    let images = dir.path().join("previews");
    let ctx = preview_context(&format!(
        "image_dir = \"{}\"\n[web]\nbind = \"127.0.0.1:0\"\npublic_url = \"https://chat.test\"\n",
        images.display()
    ));
    let asked = serve_site(&ctx, 100);
    let mut alice = client(&ctx, 13701, "alice", TAGGED, &["#c"]).await;
    let mut old = client(&ctx, 13702, "old", "", &["#c"]).await;
    alice
        .send("PRIVMSG #c :look: https://site.test/article#part.")
        .await;
    let msgid = msgid_of(&alice.expect("look: https").await, "look: https");
    let preview = alice.expect("link-preview-title").await;
    let line = preview.lines().last().unwrap();
    assert!(!preview.contains("PRIVMSG"), "the message came first");
    assert!(line.contains(" :irc.test TAGMSG #c"), "{line}");
    assert!(line.contains(&format!("+reply={msgid};")), "{line}");
    assert!(
        line.contains(r"obsidianirc/link-preview-title=An\sArticle\:\sreally;"),
        "{line}"
    );
    assert!(
        line.contains(r"obsidianirc/link-preview-snippet=What\sit\ssays;"),
        "{line}"
    );
    let (_, picture) = line
        .split_once("link-preview-meta=https://chat.test/previews/")
        .unwrap_or_else(|| panic!("{line}"));
    let picture = picture.split([';', ' ']).next().unwrap();
    // The stored picture is a small JPEG, whatever the site had.
    let stored = ctx.server.previews.picture(picture).await.unwrap();
    assert!(stored.starts_with(&[0xff, 0xd8, 0xff]) && stored.len() < 20_000);
    assert!(ctx.server.previews.picture("../Cargo.toml").await.is_none());

    // The history has it with its message, also without event-playback.
    let history = reply(&mut alice, "CHATHISTORY LATEST #c * 1").await;
    assert!(
        history.contains("look: https") && history.contains("link-preview-title=An"),
        "{history}"
    );
    // Who cannot read tags gets the message only.
    let plain = old.sync().await;
    assert!(
        plain.contains("look: https") && !plain.contains("TAGMSG"),
        "{plain}"
    );

    // The same link again, in the last line of a batch: not read again.
    for line in [
        "BATCH +m draft/multiline #c",
        "@batch=m PRIVMSG #c :first",
        "@batch=m PRIVMSG #c :https://site.test/article",
        "BATCH -m",
    ] {
        alice.send(line).await;
    }
    let again = alice.expect("link-preview-title").await;
    let batch = again.lines().find(|l| l.contains("BATCH +")).unwrap();
    let (_, id) = batch.split_once("msgid=").unwrap();
    let id = id.split([';', ' ']).next().unwrap();
    assert!(again.contains(&format!("+reply={id};")), "{again}");
    assert_eq!(
        *asked.lock().unwrap(),
        ["https://site.test/article", "https://site.test/a.png"]
    );
}

#[tokio::test]
async fn previews_are_only_made_where_they_are_wanted() {
    let ctx = preview_context("per_minute = 100\n");
    let asked = serve_site(&ctx, 0);
    let mut alice = client(&ctx, 13711, "alice", TAGGED, &["#c"]).await;
    let mut bob = client(&ctx, 13712, "bob", TAGGED, &["#c"]).await;
    let link = "https://site.test/plain";
    for line in [
        format!("PRIVMSG bob :{link}"),
        format!("NOTICE #c :{link}"),
        format!("PRIVMSG @#c :{link}"),
        format!("@+obby.world/e2ee=x PRIVMSG #c :{link}"),
        "PRIVMSG #c :http://site.test/plain https://site.test:8080/".to_owned(),
    ] {
        reply(&mut alice, &line).await;
    }
    // An operator of the channel switches them off.
    reply(&mut bob, "MODE #c +W").await;
    assert!(reply(&mut alice, "MODE #c +W").await.contains("MODE #c +W"));
    reply(&mut alice, &format!("PRIVMSG #c :{link}")).await;
    assert!(reply(&mut alice, "MODE #c -W").await.contains("MODE #c -W"));
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    assert!(asked.lock().unwrap().is_empty(), "{asked:?}");

    // Redirects are followed, but not to other addresses, nor for ever.
    for path in ["inward", "loop", "file", "gone", "moved"] {
        alice
            .send(&format!("PRIVMSG #c :https://site.test/{path}"))
            .await;
    }
    let seen = alice.expect("link-preview-title").await;
    assert!(seen.contains("link-preview-title=Plain;"), "{seen}");
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    let rest = alice.sync().await;
    assert!(!rest.contains("link-preview"), "{rest}");
    let asked = asked.lock().unwrap();
    let count = |path: &str| asked.iter().filter(|url| url.ends_with(path)).count();
    assert_eq!(
        ["/inward", "/loop", "/file", "/plain"].map(count),
        [1, 4, 1, 1]
    );
    assert!(
        !asked.iter().any(|url| url.contains("127.0.0.1")),
        "{asked:?}"
    );
}

#[tokio::test]
async fn a_deleted_message_gets_no_preview() {
    let ctx = preview_context("");
    let asked = serve_site(&ctx, 400);
    let mut alice = client(
        &ctx,
        13721,
        "alice",
        &format!("{TAGGED} draft/message-redaction"),
        &["#c"],
    )
    .await;
    alice.send("PRIVMSG #c :https://site.test/plain").await;
    let msgid = msgid_of(&alice.expect("site.test/plain").await, "site.test/plain");
    assert!(
        reply(&mut alice, &format!("REDACT #c {msgid}"))
            .await
            .contains("REDACT")
    );
    tokio::time::sleep(std::time::Duration::from_millis(600)).await;
    assert!(!alice.sync().await.contains("link-preview"));
    assert_eq!(asked.lock().unwrap().len(), 1, "it was being read");
}

/// The message is gone before the page is even asked for, and its preview does
/// not outlive it in the history.
#[tokio::test]
async fn neither_a_quick_nor_a_late_deletion_leaves_a_preview() {
    let ctx = preview_context("");
    serve_site(&ctx, 0);
    let mut alice = client(&ctx, 13722, "alice", TAGGED, &["#c"]).await;
    let channel = ctx.server.find_channel("#c").unwrap();
    ctx.server.history.redact_all("#c", "quick");
    ctx.server
        .preview_link(&channel, "quick", "https://site.test/plain", "alice");
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    assert!(!alice.sync().await.contains("link-preview"));

    alice.send("PRIVMSG #c :https://site.test/plain").await;
    let msgid = msgid_of(&alice.expect("site.test/plain").await, "site.test/plain");
    alice.expect("link-preview-title").await;
    let previews = || {
        let stored = ctx.server.history.view("#c", true);
        let previews = stored.iter().filter(|m| m.text.contains("link-preview"));
        previews.count()
    };
    assert_eq!(previews(), 1);
    reply(&mut alice, &format!("REDACT #c {msgid}")).await;
    assert_eq!(previews(), 0);
}

/// Deleted on one server while the preview comes from another.
#[tokio::test]
async fn a_preview_from_another_server_does_not_follow_a_deletion() {
    let (hub, leaf, hub_ctx, leaf_ctx) = linked_call_servers("late-preview").await;
    let mut alice = client(&hub_ctx, 13725, "alice", TAGGED, &["#c"]).await;
    let mut dora = client(&leaf_ctx, 13726, "dora", TAGGED, &["#c"]).await;
    alice.expect(":dora!").await;
    leaf.server.history.redact_all("#c", "gone");
    for msgid in ["gone", "kept"] {
        let tags = format!("+reply={msgid};obsidianirc/link-preview-title=T{msgid}");
        hub.server.relay_tagmsg(
            "hub.test",
            "#c",
            &tags,
            None,
            Some((&format!("p-{msgid}"), 1)),
        );
    }
    let seen = dora.expect("=Tkept").await;
    assert!(!seen.contains("=Tgone"), "{seen}");
    let stored = leaf.server.history.view("#c", true);
    let has = |text: &str| stored.iter().any(|m| m.text.contains(text));
    assert!(has("=Tkept") && !has("=Tgone"));
}

/// A deletion that has begun is done before the preview is decided on.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_preview_waits_for_a_deletion() {
    let ctx = preview_context("");
    let asked = serve_site(&ctx, 400);
    let mut alice = client(&ctx, 13723, "alice", TAGGED, &["#c"]).await;
    alice.send("PRIVMSG #c :https://site.test/plain").await;
    let msgid = msgid_of(&alice.expect("site.test/plain").await, "site.test/plain");
    {
        let _order = ctx.server.history_order("#c");
        // The page is read meanwhile.
        std::thread::sleep(std::time::Duration::from_millis(800));
        let stored = ctx.server.history.view("#c", true);
        assert!(!stored.iter().any(|m| m.text.contains("link-preview")));
        ctx.server.history.redact("#c", &msgid).unwrap();
    }
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    assert!(!alice.sync().await.contains("link-preview"));
    assert_eq!(asked.lock().unwrap().len(), 1, "it was being read");
}

/// Previews were turned off (`REHASH`) while the page was being read.
#[tokio::test]
async fn no_preview_comes_after_they_were_turned_off() {
    let ctx = preview_context("");
    let asked = serve_site(&ctx, 400);
    let mut alice = client(&ctx, 13722, "alice", TAGGED, &["#c"]).await;
    alice.send("PRIVMSG #c :https://site.test/plain").await;
    alice.expect("site.test/plain").await;
    ctx.server
        .previews
        .set_config(Default::default(), None, Vec::new());
    tokio::time::sleep(std::time::Duration::from_millis(600)).await;
    assert!(!alice.sync().await.contains("link-preview"));
    assert_eq!(asked.lock().unwrap().len(), 1, "it was being read");
}

#[tokio::test]
async fn clients_cannot_make_previews() {
    let ctx = preview_context("");
    let mut alice = client(&ctx, 13731, "alice", TAGGED, &["#c"]).await;
    let mut bob = client(&ctx, 13732, "bob", TAGGED, &["#c"]).await;
    let fake = "obsidianirc/link-preview-title=Fake;obsidianirc/link-preview-snippet=x;obsidianirc/link-preview-meta=https://evil.test/";
    alice.send(&format!("@+reply=x;{fake} TAGMSG #c")).await;
    alice.send(&format!("@{fake} PRIVMSG #c :hello")).await;
    alice.send(&format!("@+reply=x;{fake} TAGMSG bob")).await;
    alice.sync().await;
    let seen = bob.sync().await;
    assert!(
        seen.contains("hello") && seen.contains("+reply=x"),
        "{seen}"
    );
    assert!(!seen.contains("link-preview"), "{seen}");
}

#[tokio::test]
async fn one_server_of_a_network_makes_the_preview() {
    let (hub, leaf, hub_ctx, leaf_ctx) = linked_call_servers("previews").await;
    let on = ferrixd::config::LinkPreviewConfig {
        enabled: true,
        ..Default::default()
    };
    hub.server.previews.set_config(on.clone(), None, Vec::new());
    leaf.server.previews.set_config(on, None, Vec::new());
    let (here, there) = (serve_site(&hub_ctx, 0), serve_site(&leaf_ctx, 0));
    let mut alice = client(&hub_ctx, 13741, "alice", TAGGED, &["#c"]).await;
    let mut dora = client(&leaf_ctx, 13742, "dora", TAGGED, &["#c"]).await;
    alice.expect(":dora!").await;
    alice.send("PRIVMSG #c :https://site.test/plain").await;
    let msgid = msgid_of(&dora.expect("site.test/plain").await, "site.test/plain");
    let seen = dora.expect("link-preview-title=Plain").await;
    let line = seen.lines().last().unwrap();
    assert!(line.contains(" :hub.test TAGMSG #c"), "{line}");
    assert!(line.contains(&format!("+reply={msgid};")), "{line}");
    assert_eq!(here.lock().unwrap().len(), 1);
    assert!(there.lock().unwrap().is_empty());
    let history = reply(&mut dora, "CHATHISTORY LATEST #c * 1").await;
    assert!(history.contains("link-preview-title=Plain"), "{history}");

    // The tags of a user on a server that lets them through are taken off.
    let mask = hub.server.find_client("alice").unwrap().hostmask();
    let fake = "obsidianirc/link-preview-title=Fake";
    for tags in [fake.to_owned(), format!("+reply=x;{fake}")] {
        let source = mask.as_str();
        hub.server.relay_tagmsg(source, "#c", &tags, None, None);
        hub.server.relay_channel_message(
            source,
            "#c",
            false,
            None,
            None,
            Some(tags),
            "forged",
            None,
        );
    }
    dora.expect("forged").await;
    let seen = dora.expect("forged").await;
    assert!(seen.contains("+reply=x"), "{seen}");
    assert!(!seen.contains("Fake"), "{seen}");
}

/// `+M`: everybody may join and read, but who has no account speaks only with
/// voice or as an operator.
#[tokio::test]
async fn an_account_can_be_needed_to_speak() {
    let ctx = test_context_with_account("bob", pw("secret"));
    ctx.server
        .accounts
        .set_password("eve", pw("secret"))
        .unwrap();
    let caps = "batch draft/multiline message-tags draft/named-modes";
    // (An operator needs no account.)
    let mut op = client(&ctx, 13800, "opal", caps, &["#c"]).await;
    let changed = reply(&mut op, "PROP #c +obsidianirc/regonlyspeak").await;
    assert!(
        changed.contains(" PROP #c +obsidianirc/regonlyspeak\r\n"),
        "{changed}"
    );
    let modes = reply(&mut op, "MODE #c").await;
    assert!(modes.contains(" 324 opal #c +Mnt"), "{modes}");

    let mut bob = Conn::spawn(ctx.clone(), 13801);
    sasl_register_caps(&mut bob, "bob", pw("secret"), "message-tags").await;
    assert!(reply(&mut bob, "JOIN #c").await.contains(" 366 "));
    let mut eve = client(&ctx, 13802, "eve", &format!("{caps} sasl"), &["#c"]).await;
    op.sync().await;

    // Reading works, every way of speaking does not.
    for conn in [&mut op, &mut bob] {
        assert!(!reply(conn, "PRIVMSG #c :welcome").await.contains(" 404 "));
    }
    assert_eq!(eve.sync().await.matches(":welcome").count(), 2);
    op.sync().await;
    for line in [
        "PRIVMSG #c :hi",
        "PRIVMSG @#c :hi",
        "PRIVMSG #c :\x01ACTION hi\x01",
        "@+typing=active TAGMSG #c",
    ] {
        let refused = reply(&mut eve, line).await;
        assert!(
            refused.contains(" 404 eve #c :Cannot send to channel (+M: you need an account)"),
            "{line}: {refused}"
        );
    }
    eve.send("BATCH +1 draft/multiline #c").await;
    eve.send("@batch=1 PRIVMSG #c :hi").await;
    eve.send("BATCH -1").await;
    assert_eq!(eve.sync().await.matches(" 404 ").count(), 1);
    // (Nothing answers a NOTICE.)
    assert!(!reply(&mut eve, "NOTICE #c :hi").await.contains(" 404 "));
    let seen = op.sync().await;
    assert!(!seen.contains("hi"), "{seen}");

    // Voice and op each lift it, as long as they last.
    for rank in ['v', 'o'] {
        reply(&mut op, &format!("MODE #c +{rank} eve")).await;
        assert!(!reply(&mut eve, "PRIVMSG #c :now").await.contains(" 404 "));
        assert!(op.sync().await.contains("PRIVMSG #c :now"), "{rank}");
        reply(&mut op, &format!("MODE #c -{rank} eve")).await;
        assert!(reply(&mut eve, "PRIVMSG #c :now").await.contains(" 404 "));
    }
    // It takes nothing away from the other rules.
    reply(&mut op, "MODE #c +m").await;
    let refused = reply(&mut bob, "PRIVMSG #c :hi").await;
    assert!(refused.contains(" 404 bob #c :Cannot send to channel (+m)"));
    reply(&mut op, "MODE #c -m+b ~a:bob").await;
    let refused = reply(&mut bob, "PRIVMSG #c :hi").await;
    assert!(refused.contains(" 404 bob #c :Cannot send to channel (+b)"));

    // From the login on, without joining again.
    sasl_as(&mut eve, "eve", pw("secret")).await;
    assert!(!reply(&mut eve, "PRIVMSG #c :hi").await.contains(" 404 "));

    // Outside of a channel without `+n`, too.
    reply(&mut op, "MODE #c -n").await;
    let mut dan = client(&ctx, 13803, "dan", "", &[]).await;
    assert!(reply(&mut dan, "PRIVMSG #c :hi").await.contains(" 404 "));
    reply(&mut eve, "PART #c").await;
    assert!(!reply(&mut eve, "PRIVMSG #c :hi").await.contains(" 404 "));
    reply(&mut op, "MODE #c -M").await;
    assert!(!reply(&mut dan, "PRIVMSG #c :hi").await.contains(" 404 "));
}

/// Who may not speak under `+M` starts no call, and only listens in one.
#[tokio::test]
async fn who_needs_an_account_to_speak_listens_in_calls() {
    let ctx = group_calls_context();
    let mut config = ctx.server.calls.config();
    config.start_level = ferrixd::config::ChannelLevel::Member;
    config.require_account = false;
    ctx.server.calls.set_config(config);
    let caps = "message-tags standard-replies ferrix.chat/calls";
    let mut op = client(&ctx, 13804, "opal", caps, &["#room"]).await;
    reply(&mut op, "MODE #room +M").await;
    let mut alice = Conn::spawn(ctx.clone(), 13805);
    tagged_login(&mut alice, "alice").await;
    reply(&mut alice, "JOIN #room").await;
    let mut eve = client(&ctx, 13806, "eve", caps, &["#room"]).await;
    let refused = reply(&mut eve, "CALL START #room").await;
    assert!(refused.contains("FAIL CALL NOT_PERMITTED"), "{refused}");

    alice.send("CALL START #room").await;
    let started = eve.expect("CALL STARTED #room").await;
    let id = word_after(&started, "STARTED #room ");
    let mut joins = async |conn: &mut Conn, nick: &str| {
        conn.send(&format!("CALL JOIN {id}")).await;
        conn.expect("CALL JOINED").await;
        let event = alice.expect(&format!("{nick} JOIN")).await;
        event.lines().last().unwrap().to_owned()
    };
    let line = joins(&mut eve, "eve").await;
    assert!(line.contains("muted=yes"), "{line}");
    let line = joins(&mut op, "opal").await;
    assert!(line.contains("muted=no"), "{line}");
}

/// `+c`: a message with a color code is refused, with an answer also to a
/// `NOTICE`. Other formatting is not affected.
#[tokio::test]
async fn a_channel_can_refuse_colors() {
    let ctx = test_context();
    let caps = "batch draft/multiline message-tags draft/named-modes";
    let mut op = client(&ctx, 13810, "opal", caps, &["#c"]).await;
    let mut bob = client(&ctx, 13811, "bob", caps, &["#c", "#other"]).await;
    let changed = reply(&mut op, "PROP #c +obsidianirc/nocolor").await;
    assert!(
        changed.contains(" PROP #c +obsidianirc/nocolor\r\n"),
        "{changed}"
    );
    bob.sync().await;

    let refusal =
        |nick: &str| format!(" 404 {nick} #c :Cannot send to channel (+c: no color codes)");
    for command in ["PRIVMSG #c", "NOTICE #c", "PRIVMSG @#c", "NOTICE @#c"] {
        for text in [
            "\x0304red",
            "red at the \x034,12end",
            "\x04ff0000exactly red",
            "\x03",
            "\x02bold\x02 and \x0304red",
            "\x01ACTION is \x0304red\x01",
        ] {
            let refused = reply(&mut bob, &format!("{command} :{text}")).await;
            assert_eq!(refused.matches(&refusal("bob")).count(), 1, "{refused}");
        }
        // Behind the first line of a batch. The whole batch is refused, once.
        let (verb, target) = command.split_once(' ').unwrap();
        bob.send(&format!("BATCH +1 draft/multiline {target}"))
            .await;
        bob.send(&format!("@batch=1 {verb} {target} :plain")).await;
        bob.send(&format!("@batch=1 {verb} {target} :\x0304red"))
            .await;
        bob.send("BATCH -1").await;
        let refused = bob.sync().await;
        assert_eq!(refused.matches(&refusal("bob")).count(), 1, "{refused}");
    }
    let seen = op.sync().await;
    assert!(!seen.contains("bob"), "{seen}");
    // An operator is held to it, too.
    let refused = reply(&mut op, "PRIVMSG #c :\x0304red").await;
    assert!(refused.contains(&refusal("opal")), "{refused}");

    // Bold, italic, underline, strikethrough, fixed width, reverse, reset;
    // and a color that is only named.
    for text in [
        "plain",
        "\x02b\x02 \x1di\x1d \x1fu\x1f \x1es\x1e \x11m\x11 \x16r\x16 \x0f.",
        "^C04 \\x0304 #ff0000",
    ] {
        for command in ["PRIVMSG", "NOTICE"] {
            let answer = reply(&mut bob, &format!("{command} #c :{text}")).await;
            assert!(!answer.contains(" 404 "), "{answer}");
            let seen = op.sync().await;
            assert!(
                seen.contains(&format!("{command} #c :{text}\r\n")),
                "{seen}"
            );
        }
    }
    // Only in this channel, and only as long as it is set.
    for line in ["PRIVMSG #other :\x0304red", "PRIVMSG opal :\x0304red"] {
        assert!(!reply(&mut bob, line).await.contains(" 404 "), "{line}");
    }
    // Another reason still answers no NOTICE.
    reply(&mut op, "MODE #c +m").await;
    let answer = reply(&mut bob, "NOTICE #c :\x0304red").await;
    assert!(!answer.contains(" 404 "), "{answer}");
    reply(&mut op, "MODE #c -mc").await;
    let answer = reply(&mut bob, "PRIVMSG #c :\x0304red").await;
    assert!(!answer.contains(" 404 "), "{answer}");
    op.expect("PRIVMSG #c :\x0304red").await;
}

/// What the server cannot read it does not judge, whatever stands in the text
/// next to it, which nobody gets.
#[tokio::test]
async fn no_colors_lets_encrypted_messages_through() {
    let ctx = calls_context(60);
    let mut a = sealed_login(&ctx, 13812, "alice", "phone").await;
    let mut b = sealed_login(&ctx, 13813, "bob", "phone").await;
    reply(&mut a, "JOIN #room").await;
    reply(&mut b, "JOIN #room").await;
    reply(&mut a, "MODE #room +c").await;
    let sealed = ciphertext("room");
    b.send(&format!(
        "@+ferrix.chat/e2ee={sealed} PRIVMSG #room :\x0304red"
    ))
    .await;
    let got = a.expect("PRIVMSG #room").await;
    assert!(got.contains(&sealed) && !got.contains('\x03'), "{got}");
}

/// `+R`: private messages only from people with an account, and from
/// operators. Whoever is refused is told so, also after a `NOTICE`.
#[tokio::test]
async fn private_messages_can_need_an_account() {
    let ctx = test_context_with_oper("root", pw("pw"));
    for account in ["bob", "eve"] {
        ctx.server.accounts.set_password(account, pw("pw")).unwrap();
    }
    let caps = "batch draft/multiline message-tags echo-message draft/chathistory";
    let named = format!("{caps} draft/named-modes");
    let mut zed = client(&ctx, 13820, "zed", &named, &["#c"]).await;
    let changed = reply(&mut zed, "PROP zed +obsidianirc/regonlymsg").await;
    assert!(
        changed.contains(" PROP zed +obsidianirc/regonlymsg\r\n"),
        "{changed}"
    );
    assert!(
        reply(&mut zed, "MODE zed")
            .await
            .contains(" 221 zed +R\r\n")
    );
    // Setting it again changes nothing.
    assert!(!reply(&mut zed, "MODE zed +R").await.contains("zed +"));

    let mut eve = client(&ctx, 13821, "eve", &format!("{caps} sasl"), &["#c"]).await;
    zed.sync().await;
    let refusal = " 486 eve zed :You need an account to send private messages to this user\r\n";
    for line in [
        "PRIVMSG zed :psst",
        "NOTICE zed :psst",
        "PRIVMSG ZED :\x01VERSION\x01",
        "@+typing=active TAGMSG zed",
        "@+draft/react=x;+draft/reply=m1 TAGMSG zed",
    ] {
        let refused = reply(&mut eve, line).await;
        let refusal = refusal.replace("zed", if line.contains("ZED") { "ZED" } else { "zed" });
        assert_eq!(refused.matches(&refusal).count(), 1, "{line}: {refused}");
        assert!(!refused.contains(":eve!"), "{line}: {refused}");
    }
    for verb in ["PRIVMSG", "NOTICE"] {
        eve.send("BATCH +1 draft/multiline zed").await;
        eve.send(&format!("@batch=1 {verb} zed :psst")).await;
        eve.send(&format!("@batch=1 {verb} zed :hey")).await;
        eve.send("BATCH -1").await;
        let refused = eve.sync().await;
        assert_eq!(refused.matches(refusal).count(), 1, "{refused}");
        assert!(!refused.contains(":eve!"), "{refused}");
    }
    let seen = zed.sync().await;
    assert!(!seen.contains(":eve!"), "{seen}");
    // Nor is it in what either of them reads later.
    for (conn, other) in [(&mut zed, "eve"), (&mut eve, "zed")] {
        let old = reply(conn, &format!("CHATHISTORY LATEST {other} * 10")).await;
        assert!(!old.contains("psst") && !old.contains("hey"), "{old}");
    }

    // Channels are not private messages, and an invitation is none either.
    assert!(!reply(&mut eve, "PRIVMSG #c :hello").await.contains(" 486 "));
    zed.expect("PRIVMSG #c :hello").await;
    // Zed can write to a guest, who still cannot answer.
    reply(&mut zed, "PRIVMSG eve :hello").await;
    eve.expect("PRIVMSG eve :hello").await;
    assert!(reply(&mut eve, "PRIVMSG zed :hi").await.contains(refusal));
    // To oneself, without an account.
    reply(&mut eve, "MODE eve +R").await;
    let note = reply(&mut eve, "PRIVMSG eve :a note").await;
    assert!(
        note.contains("PRIVMSG eve :a note") && !note.contains(" 486 "),
        "{note}"
    );

    // With an account; as an operator, for as long as one is it.
    let mut bob = Conn::spawn(ctx.clone(), 13822);
    sasl_register_caps(&mut bob, "bob", pw("pw"), caps).await;
    let mut root = client(&ctx, 13823, "rooty", caps, &[]).await;
    reply(&mut root, &format!("OPER root {}", pw("pw"))).await;
    for (conn, nick) in [(&mut bob, "bob"), (&mut root, "rooty")] {
        for line in ["PRIVMSG zed :hi", "@+typing=active TAGMSG zed"] {
            assert!(!reply(conn, line).await.contains(" 486 "), "{nick}");
            let command = line.rsplit_once(" zed").unwrap().0;
            let command = command.rsplit(' ').next().unwrap();
            zed.expect(&format!(":{nick}!~{nick}@127.0.0.1 {command} zed"))
                .await;
        }
    }
    reply(&mut root, "MODE rooty -o").await;
    assert!(reply(&mut root, "PRIVMSG zed :hi").await.contains(" 486 "));
    // From the login on.
    sasl_as(&mut eve, "eve", pw("pw")).await;
    assert!(!reply(&mut eve, "PRIVMSG zed :hi").await.contains(" 486 "));
    zed.expect("PRIVMSG zed :hi").await;
    // And everybody without the mode.
    reply(&mut zed, "MODE zed -R").await;
    assert!(reply(&mut zed, "MODE zed").await.contains(" 221 zed +\r\n"));
    assert!(!reply(&mut root, "PRIVMSG zed :hi").await.contains(" 486 "));
}

/// A service and the bot of a plugin have no account, but belong to the
/// server: `+R` does not hold them back.
#[tokio::test]
async fn services_and_plugin_bots_reach_who_wants_accounts_only() {
    // Answers a private message to its bot.
    let wat = r#"(module
      (import "ferrix" "bot_say" (func $say (param i32 i32) (result i32)))
      (memory (export "memory") 1)
      (data (i32.const 0) "{\22target\22:\22zed\22,\22text\22:\22beep\22}")
      (func (export "alloc") (param i32) (result i32) (i32.const 1024))
      (func (export "ferrix_on_bot_message") (param i32 i32) (result i32)
        (call $say (i32.const 0) (i32.const 30))))"#;
    let ctx = context_with_service();
    ctx.server.attach_plugins(plugin_host("guard", wat));
    let world: std::sync::Arc<dyn ferrixd::plugin::WorldView> = ctx.server.clone();
    ctx.server
        .plugins()
        .unwrap()
        .set_world(std::sync::Arc::downgrade(&world));
    ferrixd::bot::spawn(
        &ctx.server,
        "guard",
        &ferrixd::config::BotConfig {
            nick: "warden".to_owned(),
            realname: "Guard".to_owned(),
            channels: Vec::new(),
            reconnect: false,
            offered_in: Vec::new(),
        },
    );
    wait_for("the bot", || {
        ctx.server.bots.is_up("guard") && ctx.server.find_client("warden").is_some()
    })
    .await;
    let mut zed = client(&ctx, 13824, "zed", "", &[]).await;
    reply(&mut zed, "MODE zed +R").await;
    zed.send("PRIVMSG warden :hello").await;
    let answer = zed.expect("beep").await;
    assert!(answer.contains(":warden!"), "{answer}");
    let mut stats = Conn::spawn(ctx.clone(), 13825);
    stats.send("PASS svcpw").await;
    stats.send("SERVICE stats * * 0 0 :Statistics").await;
    stats.expect(" 383 ").await;
    stats.send("NOTICE zed :up 3 days").await;
    zed.expect("up 3 days").await;
}

/// `+R` holds back calls as well, also where guests may call. Who has the
/// mode can still call a guest.
#[tokio::test]
async fn guests_do_not_ring_who_wants_accounts_only() {
    let (hub, leaf, hub_ctx, leaf_ctx) = linked_call_servers("regonly").await;
    for node in [&hub, &leaf] {
        let mut config = node.server.calls.config();
        config.require_account = false;
        config.start_level = ferrixd::config::ChannelLevel::Member;
        node.server.calls.set_config(config);
    }
    let caps = "message-tags standard-replies ferrix.chat/calls";
    let mut zed = client(&hub_ctx, 13826, "zed", caps, &["#room"]).await;
    reply(&mut zed, "MODE zed +R").await;
    let mut near = client(&hub_ctx, 13827, "near", caps, &["#room"]).await;
    let mut far = client(&leaf_ctx, 13828, "far", caps, &["#room"]).await;
    wait_for("the leaf to know the mode", || {
        leaf.server
            .find_remote_user("zed")
            .is_some_and(|u| u.only_accounts)
            && hub.server.find_remote_user("far").is_some()
    })
    .await;
    let frame = |kind: &str, id: &str, to: &str| {
        format!(
            "@+ferrix.chat/call={kind};+ferrix.chat/call-id={id};+ferrix.chat/call-data=eA TAGMSG {to}"
        )
    };
    for (conn, id) in [(&mut near, "n1"), (&mut far, "f1")] {
        let refused = reply(conn, &frame("offer", id, "zed")).await;
        assert!(
            refused.contains(&format!("FAIL TAGMSG ACCOUNT_REQUIRED zed {id} ")),
            "{refused}"
        );
    }
    // Into a call of the channel.
    let started = reply(&mut near, "CALL START #room").await;
    let id = word_after(&started, "STARTED #room ");
    let refused = reply(&mut near, &format!("CALL INVITE {id} zed")).await;
    assert!(
        refused.contains("FAIL CALL ACCOUNT_REQUIRED INVITE"),
        "{refused}"
    );
    wait_for("the leaf to know the call", || {
        leaf.server.calls.group(&id).is_some()
    })
    .await;
    far.send(&format!("CALL JOIN {id}")).await;
    far.expect("CALL JOINED").await;
    let refused = reply(&mut far, &format!("CALL INVITE {id} zed")).await;
    assert!(
        refused.contains("FAIL CALL ACCOUNT_REQUIRED INVITE"),
        "{refused}"
    );
    let seen = zed.sync().await;
    assert!(
        !seen.contains("call=offer") && !seen.contains("CALL INVITE"),
        "{seen}"
    );

    // The answer of a guest is part of a call that zed made.
    for (conn, nick, id) in [(&mut near, "near", "z1"), (&mut far, "far", "z2")] {
        zed.send(&frame("offer", id, nick)).await;
        conn.expect(&format!("call-id={id}")).await;
        conn.send(&frame("answer", id, "zed")).await;
        let answer = zed.expect("+ferrix.chat/call=answer").await;
        assert!(answer.contains(&format!("call-id={id}")), "{answer}");
        zed.send(&frame("hangup", id, nick)).await;
        conn.expect("+ferrix.chat/call=hangup").await;
    }

    // A call that rang before the mode goes on: it can be hung up.
    let leaf = &leaf;
    let far_knows = |only_accounts: bool| {
        wait_for("the leaf to know the mode", move || {
            let zed = leaf.server.find_remote_user("zed");
            zed.is_some_and(|u| u.only_accounts == only_accounts)
        })
    };
    reply(&mut zed, "MODE zed -R").await;
    far_knows(false).await;
    for (conn, id) in [(&mut near, "n2"), (&mut far, "f2")] {
        conn.send(&frame("offer", id, "zed")).await;
        zed.expect(&format!("call-id={id}")).await;
    }
    reply(&mut zed, "MODE zed +R").await;
    far_knows(true).await;
    for (conn, id) in [(&mut near, "n2"), (&mut far, "f2")] {
        conn.send(&frame("hangup", id, "zed")).await;
        let end = zed.expect("+ferrix.chat/call=hangup").await;
        assert!(end.contains(&format!("call-id={id}")), "{end}");
    }
    // A call that only the other server knows, as after a restart of this one.
    let sent = reply(&mut far, &frame("candidate", "old1", "zed")).await;
    assert!(!sent.contains(" 486 ") && !sent.contains("FAIL"), "{sent}");
}

/// How the list of a channel shows `mask` with an end in `secs` seconds. A
/// client can set it like this, too.
fn ends_in(secs: u64, mask: &str) -> String {
    ferrixd::timedban::with_end(ferrixd::state::now_unix() + secs, mask)
}

/// The masks in the ban list (or, with `e` or `I`, another) of a channel.
async fn list_masks(conn: &mut Conn, channel: &str, list: char) -> Vec<String> {
    let number = match list {
        'b' => " 367 ",
        'e' => " 348 ",
        _ => " 346 ",
    };
    reply(conn, &format!("MODE {channel} {list}"))
        .await
        .lines()
        .filter(|l| l.contains(number))
        .map(|l| l.split(' ').nth(4).unwrap().to_owned())
        .collect()
}

/// Bans, mutes and exceptions that end: the server takes them away and says
/// so, and none counts for a moment longer.
#[tokio::test]
async fn bans_can_end_by_themselves() {
    let ctx = test_context();
    let mut op = client(&ctx, 13830, "opal", "", &["#c"]).await;
    let mut bob = client(&ctx, 13831, "bob", "", &["#c"]).await;
    op.sync().await;

    // Minutes become the time of the end, for whoever sees it.
    let set = reply(&mut op, "MODE #c +b ~t:60:evil.example").await;
    let bans = list_masks(&mut bob, "#c", 'b').await;
    assert!(
        set.contains(&format!("MODE #c +b {}\r\n", bans[0])),
        "{set}"
    );
    let (end, mask) = ferrixd::timedban::split(&bans[0]).unwrap();
    assert_eq!(mask, "*!*@evil.example");
    let hour = ferrixd::state::now_unix() + 3600;
    assert!((hour - 10..=hour).contains(&end), "{end}");
    for lift in ["evil.example", "~t:5:evil.example", bans[0].as_str()] {
        let lifted = reply(&mut op, &format!("MODE #c -b {lift}")).await;
        assert!(
            lifted.contains(&format!("MODE #c -b {}", bans[0])),
            "{lifted}"
        );
        assert_eq!(list_masks(&mut op, "#c", 'b').await.len(), 0);
        reply(&mut op, &format!("MODE #c +b {}", bans[0])).await;
    }
    // Another end, or none, takes the place of the one before.
    let sooner = ends_in(600, "*!*@EVIL.example");
    let changed = reply(&mut op, &format!("MODE #c +b {sooner}")).await;
    assert!(
        changed.contains(&format!("MODE #c -b+b {} {sooner}\r\n", bans[0])),
        "{changed}"
    );
    let changed = reply(&mut op, "MODE #c +b evil.example").await;
    assert!(
        changed.contains(&format!("MODE #c -b+b {sooner} *!*@evil.example\r\n")),
        "{changed}"
    );
    // The longest mask that fits a line can be lifted, though its end makes
    // it longer in the list. (No user can set it, but another server.)
    let long = "x".repeat(510 - "MODE #c +b ~t:60:".len() - "!*@*".len());
    for lift in [format!("{long}!*@*"), format!("~t:1:{long}!*@*")] {
        let entry = ends_in(3600, &format!("{long}!*@*"));
        ctx.server.remote_mode("#c", "*", 0, "+b", &[entry]);
        let set = op.sync().await;
        assert!(set.contains(&format!("Z:{long}!*@*\r\n")), "{set}");
        assert_eq!(list_masks(&mut op, "#c", 'b').await.len(), 2);
        reply(&mut op, &format!("MODE #c -b {lift}")).await;
        assert_eq!(list_masks(&mut op, "#c", 'b').await.len(), 1);
    }
    // A ban without an end is not lifted with one.
    let kept = reply(&mut op, "MODE #c -b ~t:60:evil.example").await;
    assert!(!kept.contains("MODE #c -b"), "{kept}");
    reply(&mut op, "MODE #c -b evil.example").await;

    for bad in [
        "+b ~t:60",
        "+b ~t:0:bob",
        "+b ~t:1h:bob",
        "+b ~t:60:~m:",
        "+b ~t:60:~t:60:bob",
        "+b ~m:~t:60:bob",
        "+I ~t:60:~m:bob",
        "+b ~t:2020-01-01T00:00:00Z:bob",
        "-b ~t:x:bob",
    ] {
        let refused = reply(&mut op, &format!("MODE #c {bad}")).await;
        assert!(refused.contains(" 696 opal #c "), "{bad}: {refused}");
    }

    // A mute and a ban count until their end, before anybody removes them.
    let ends = [
        ends_in(2, "~m:bob!*@*"),
        ends_in(2, "bob!*@*"),
        ends_in(2, "*!*@127.0.0.1"),
        ends_in(2, "x!*@*"),
    ];
    let set = format!("MODE #c +b {}", ends[0]);
    reply(&mut op, &set).await;
    assert!(reply(&mut bob, "PRIVMSG #c :hi").await.contains(" 404 "));
    reply(&mut op, &format!("MODE #c +beI {}", ends[1..].join(" "))).await;
    bob.send("PART #c").await;
    bob.send("JOIN #c").await;
    assert!(bob.sync().await.contains("JOIN #c"), "the exception counts");
    reply(&mut op, "MODE #c -e *!*@127.0.0.1").await;
    bob.send("PART #c").await;
    bob.send("JOIN #c").await;
    assert!(bob.sync().await.contains(" 474 "));
    ctx.server.end_timed_bans();
    assert_eq!(list_masks(&mut op, "#c", 'b').await.len(), 2);
    tokio::time::sleep(Duration::from_millis(2100)).await;
    reply(&mut op, "WHO #c").await;
    let back = reply(&mut bob, "JOIN #c").await;
    assert!(back.contains("JOIN #c"), "{back}");
    let said = reply(&mut bob, "PRIVMSG #c :hi").await;
    assert!(!said.contains(" 404 "), "{said}");
    assert_eq!(list_masks(&mut op, "#c", 'b').await.len(), 2);

    // Then the server removes them, and once.
    ferrixd::state::spawn_ban_timer(&ctx.server);
    op.expect(&format!("MODE #c -I {}", ends[3])).await;
    let seen = bob.sync().await;
    assert!(
        seen.contains(&format!(
            ":irc.test MODE #c -bb {} {}\r\n",
            ends[0], ends[1]
        )),
        "{seen}"
    );
    tokio::time::sleep(Duration::from_millis(1200)).await;
    assert!(!bob.sync().await.contains("MODE"));
    for list in ['b', 'e', 'I'] {
        assert_eq!(list_masks(&mut op, "#c", list).await.len(), 0, "{list}");
    }
}

/// More masks than fit one message, each in the place of another: every
/// change is told, and `PROP` has a name for them.
#[tokio::test]
async fn long_bans_with_an_end_are_told_whole() {
    let ctx = test_context();
    let mut op = client(&ctx, 13832, "opal", "", &["#c"]).await;
    let mut bob = client(&ctx, 13833, "bob", "", &["#c"]).await;
    let names = "batch draft/named-modes";
    let mut zed = client(&ctx, 13834, "zed", names, &["#c"]).await;
    let masks: Vec<String> = (0..3)
        .map(|i| format!("*!*@{}{i}.example", "x".repeat(120)))
        .collect();
    reply(&mut op, &format!("MODE #c +bbb {}", masks.join(" "))).await;
    bob.sync().await;
    let timed: Vec<String> = masks.iter().map(|m| format!("~t:9:{m}")).collect();
    let echo = reply(&mut op, &format!("MODE #c +bbb {}", timed.join(" "))).await;
    let bans = list_masks(&mut op, "#c", 'b').await;
    for seen in [echo, bob.sync().await] {
        assert!(seen.lines().all(|l| l.len() <= 510), "{seen}");
        for mask in masks.iter().chain(&bans) {
            assert_eq!(seen.matches(&format!(" {mask}")).count(), 1, "{seen}");
        }
    }

    let set = "PROP #c +obsidianirc/timedban=5:zoe";
    zed.sync().await;
    assert!(reply(&mut zed, set).await.contains(" 482 "));
    reply(&mut op, "MODE #c +o zed").await;
    let set = reply(&mut zed, set).await;
    let ban = list_masks(&mut op, "#c", 'b').await.pop().unwrap();
    assert!(
        ban.starts_with("~t:") && ban.ends_with("Z:zoe!*@*"),
        "{ban}"
    );
    assert!(set.contains(&format!("PROP #c +ban={ban}\r\n")), "{set}");
    let list = reply(&mut zed, "PROP #c obsidianirc/timedban").await;
    assert!(list.contains(&format!(" 963 zed #c ban {ban} ")), "{list}");
    let lifted = reply(&mut zed, "PROP #c -obsidianirc/timedban=5:zoe").await;
    assert!(
        lifted.contains(&format!("PROP #c -ban={ban}\r\n")),
        "{lifted}"
    );
}

/// An entry of a list is refused if a line with it could get too long, for
/// anybody: the longest nick, host and server name, and any channel name.
#[tokio::test]
async fn masks_that_do_not_fit_a_line_are_refused() {
    let server_name = format!("irc.{}", "s".repeat(59));
    let nick = |start: &str| format!("{start}{}", "n".repeat(30 - start.len()));
    let (oper, reader) = (nick("op"), nick("zed"));
    let long_name = format!("#{}", "\u{1f980}".repeat(49));
    for channel in ["#c", &format!("#{}", "c".repeat(49)), &long_name] {
        let mut ctx = test_context();
        ctx.server = Server::new(ServerInfo {
            name: server_name.clone(),
            ..ctx.server.info.clone()
        });
        let mut op = client(&ctx, 13840, &oper, "", &[channel]).await;
        let caps = "batch draft/named-modes";
        let mut zed = client(&ctx, 13841, &reader, caps, &[channel]).await;
        let entry = ctx.server.find_client(&oper).unwrap();
        {
            let mut d = entry.data.lock();
            (d.user, d.host) = ("~tenletters".to_owned(), "h".repeat(63));
        }
        // What the longest line has room for.
        let max = 512 - 2 - 182 - channel.len().max(50);
        let mask = |len: usize| format!("{}!*@*", "x".repeat(len - 4));
        let sync = |seen: String| {
            for line in seen.lines() {
                assert!(line.len() <= 510, "{} bytes: {line}", line.len());
            }
            seen
        };
        for (list, prefix) in [('b', ""), ('e', "~m:"), ('I', ""), ('b', "~t:9:")] {
            // (The end is longer in the list than what is typed.)
            let end = if prefix == "~t:9:" { 24 } else { prefix.len() };
            let fits = format!("{prefix}{}", mask(max - end));
            let over = format!("{prefix}{}", mask(max - end + 1));
            let told = sync(reply(&mut op, &format!("MODE {channel} +{list} {over}")).await);
            assert!(
                told.contains(&format!(" 696 {oper} {channel} {list} "))
                    && told.contains(&format!("at most {max} bytes")),
                "{told}"
            );
            assert!(!sync(zed.sync().await).contains(channel));
            let told = sync(reply(&mut op, &format!("MODE {channel} +{list} {fits}")).await);
            assert!(told.contains(&mask(max - end)), "{told}");
            assert!(sync(zed.sync().await).contains("PROP"));
        }
        // Of an entry that is not too long, but wrong, the reason fits, too.
        let wrong = format!("~t:x:{}", mask(max - 5));
        let told = sync(reply(&mut op, &format!("MODE {channel} +b {wrong}")).await);
        assert!(
            told.contains(&format!(" b {wrong} :Invalid end: "))
                && told.contains(" 5270400 minutes\r\n"),
            "{told}"
        );
        // Also for the longest that can be sent, the reason is not cut off.
        let longest = mask(510 - format!("MODE {channel} +b ").len());
        let told = sync(reply(&mut op, &format!("MODE {channel} +b {longest}")).await);
        assert!(told.contains(&format!("at most {max} bytes")), "{told}");
        // Two that fit alone are told in two lines.
        let two = ["y", "z"].map(|c| format!("{c}{}", &mask(180)[1..]));
        if channel.len() <= 50 {
            let told = reply(&mut op, &format!("MODE {channel} +bb {}", two.join(" "))).await;
            for mask in &two {
                assert_eq!(
                    sync(told.clone()).matches(mask.as_str()).count(),
                    1,
                    "{told}"
                );
            }
        }
        for (list, name) in [('b', "ban"), ('e', "banex"), ('I', "invex")] {
            for (conn, ask) in [
                (&mut op, format!("MODE {channel} {list}")),
                (&mut zed, format!("PROP {channel} {name}")),
            ] {
                let listed = sync(reply(conn, &ask).await);
                assert!(listed.contains("xxx!*@*"), "{listed}");
            }
        }
        // A mask that is too long can be lifted, whoever has set it.
        let entry = mask(max + 60);
        ctx.server
            .remote_mode(channel, "*", 0, "+b", std::slice::from_ref(&entry));
        assert!(op.sync().await.contains(&entry));
        let lifted = reply(&mut op, &format!("MODE {channel} -b {entry}")).await;
        assert!(!lifted.contains(" 696 "), "{lifted}");
        assert!(!list_masks(&mut op, channel, 'b').await.contains(&entry));
        // A plugin or service is held to it like a user.
        let before = list_masks(&mut op, channel, 'b').await.len();
        ctx.server.server_mode(channel, "+b", &[mask(max + 1)]);
        assert_eq!(list_masks(&mut op, channel, 'b').await.len(), before);
        ctx.server.server_mode(channel, "+b", &[mask(max - 1)]);
        assert_eq!(list_masks(&mut op, channel, 'b').await.len(), before + 1);
    }
}

/// A channel does not get a name that takes so many bytes that a line with an
/// entry of its lists would be too long.
#[tokio::test]
async fn a_new_name_has_to_leave_room_for_the_lists() {
    let ctx = test_context();
    let mut op = client(&ctx, 13842, "opal", "standard-replies", &["#c"]).await;
    let mask = |len: usize| format!("{}!*@*", "x".repeat(len - 4));
    let long_name = |bytes: usize| format!("#{}{}", "\u{1f980}".repeat(12), "c".repeat(bytes - 49));
    // One that was too long before does not count.
    ctx.server.remote_mode("#c", "*", 0, "+b", &[mask(300)]);
    for list in ['b', 'e', 'I'] {
        reply(&mut op, &format!("MODE #c +{list} {}", mask(258))).await;
        assert!(list_masks(&mut op, "#c", list).await.contains(&mask(258)));
        // 70 bytes leave room for 258, and 71 do not.
        let name = long_name(71);
        let told = reply(&mut op, &format!("RENAME #c {name}")).await;
        assert!(
            told.contains(&format!("FAIL RENAME CANNOT_RENAME #c {name} :A ban")),
            "{list}: {told}"
        );
        assert!(ctx.server.find_channel(&name).is_none());
        let name = long_name(70);
        for (from, to) in [("#c", name.as_str()), (name.as_str(), "#c")] {
            let told = reply(&mut op, &format!("RENAME {from} {to}")).await;
            assert!(!told.contains("FAIL"), "{told}");
            assert!(ctx.server.find_channel(to).is_some());
        }
        reply(&mut op, &format!("MODE #c -{list} {}", mask(258))).await;
    }
    let name = long_name(71);
    let told = reply(&mut op, &format!("RENAME #c {name}")).await;
    assert!(!told.contains("FAIL"), "{told}");
}

/// The end outlives the server in a registered channel, and also comes while
/// it is down or nobody is in the channel.
#[tokio::test]
async fn bans_of_a_registered_channel_end_after_a_restart() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("ferrixd.db").display().to_string();
    let start = || {
        let ctx = test_context();
        let (store, records) = ferrixd::chanreg::ChanRegStore::open(&path).unwrap();
        ctx.server.attach_chanreg(store, records).unwrap();
        ctx
    };
    let ctx = start();
    let mut op = account_user(&ctx, 13835, "olga").await;
    reply(&mut op, "JOIN #kept").await;
    assert!(reply(&mut op, "REGISTER #kept").await.contains("SUCCESS"));
    let (soon, later) = (ends_in(2, "bob!*@*"), ends_in(4, "~m:zed!*@*"));
    let last = ends_in(3600, "eve!*@*");
    reply(&mut op, &format!("MODE #kept +bbb {soon} {later} {last}")).await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    drop(op);

    let ctx = start();
    let mut eve = client(&ctx, 13836, "eve", "", &[]).await;
    assert!(reply(&mut eve, "JOIN #kept").await.contains(" 474 "));
    tokio::time::sleep(Duration::from_millis(2100)).await;
    // `soon` was over before anybody was here.
    let mut bob = client(&ctx, 13837, "bob", "", &["#kept"]).await;
    assert_eq!(
        list_masks(&mut bob, "#kept", 'b').await,
        [later.clone(), last.clone()]
    );
    ferrixd::state::spawn_ban_timer(&ctx.server);
    bob.expect(&format!("MODE #kept -b {later}")).await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    drop(bob);
    let ctx = start();
    let mut bob = client(&ctx, 13838, "bob", "", &["#kept"]).await;
    assert_eq!(list_masks(&mut bob, "#kept", 'b').await, [last]);
}
