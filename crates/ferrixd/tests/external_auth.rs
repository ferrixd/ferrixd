//! Central logins (`[external_auth]`) against a provider and a directory that
//! the tests play themselves, over real TLS: SASL `OAUTHBEARER` with token
//! introspection, and `PLAIN` with an LDAP bind.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

#[path = "../src/test_secret.rs"]
mod test_secret;

use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use ferrix_protocol::Limits;
use ferrixd::casemap::CaseMapping;
use ferrixd::config::TlsConfig;
use ferrixd::connection::ConnContext;
use ferrixd::state::{Server, ServerInfo};
use test_secret::pw;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader, DuplexStream};
use tokio::io::{ReadHalf, WriteHalf};
use tokio::net::{TcpListener, TcpStream};
use tokio_rustls::server::TlsStream;

/// A server, and what the services were asked.
struct World {
    server: Arc<Server>,
    dir: tempfile::TempDir,
    /// Requests to the provider: head and body.
    asked: Arc<Mutex<Vec<String>>>,
    /// Names and passwords the directory was asked to bind.
    binds: Arc<Mutex<Vec<(String, String)>>>,
    oauth: String,
    ldap: String,
}

/// The variable whose value is the client secret: one that is always there.
const SECRET_ENV: &str = "PATH";

/// Run `serve` for every TLS connection to a new port of this host.
async fn tls_service<F>(
    tls: &TlsConfig,
    serve: impl Fn(TlsStream<TcpStream>) -> F + Send + 'static,
) -> u16
where
    F: Future<Output = ()> + Send + 'static,
{
    let config = ferrixd::tls::build_server_config(tls).unwrap();
    let acceptor = tokio_rustls::TlsAcceptor::from(config);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            if let Ok(stream) = acceptor.accept(stream).await {
                tokio::spawn(serve(stream));
            }
        }
    });
    port
}

/// Answer one introspection request as the provider does: the token
/// `good-<name>` belongs to `<name>`.
async fn provider(mut stream: TlsStream<TcpStream>, asked: Arc<Mutex<Vec<String>>>) {
    let mut request = Vec::new();
    let mut chunk = [0; 4096];
    let body = loop {
        let n = stream.read(&mut chunk).await.unwrap_or(0);
        if n == 0 {
            return;
        }
        request.extend_from_slice(&chunk[..n]);
        let text = String::from_utf8_lossy(&request).into_owned();
        let Some((head, body)) = text.split_once("\r\n\r\n") else {
            continue;
        };
        let length = head
            .lines()
            .find_map(|l| l.strip_prefix("Content-Length: "))
            .and_then(|l| l.parse::<usize>().ok())
            .unwrap();
        if body.len() == length {
            break body.to_owned();
        }
    };
    asked
        .lock()
        .unwrap()
        .push(String::from_utf8_lossy(&request).into_owned());
    let token = body
        .strip_prefix("token=")
        .and_then(|b| b.split('&').next())
        .unwrap();
    let answer = match token.split('-').collect::<Vec<_>>()[..] {
        ["good", name, ..] => format!(
            "{{\"active\":true,\"aud\":\"irc\",\"preferred_username\":\"{name}\",\"exp\":99999999999}}"
        ),
        ["other", ..] => {
            "{\"active\":true,\"aud\":\"web\",\"preferred_username\":\"alice\"}".to_owned()
        }
        ["slow", ..] => {
            tokio::time::sleep(Duration::from_secs(60)).await;
            return;
        }
        _ => "{\"active\":false}".to_owned(),
    };
    let reply = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{answer}",
        answer.len()
    );
    let _ = stream.write_all(reply.as_bytes()).await;
    let _ = stream.shutdown().await;
}

/// Answer one simple bind as a directory does: everybody's password is
/// `pw("directory")`, and a bind without one is anonymous and succeeds.
async fn directory(mut stream: TlsStream<TcpStream>, binds: Arc<Mutex<Vec<(String, String)>>>) {
    let mut request = [0; 1024];
    let n = stream.read(&mut request).await.unwrap_or(0);
    // 30 len | 02 01 01 | 60 len | 02 01 03 | 04 len name | 80 len password
    let Some(&[0x30, _, 2, 1, 1, 0x60, _, 2, 1, 3, 4, len, ..]) = request[..n].first_chunk::<12>()
    else {
        return;
    };
    let (name, rest) = request[12..n].split_at(usize::from(len));
    assert_eq!((rest[0], usize::from(rest[1])), (0x80, rest.len() - 2));
    let text = |b: &[u8]| String::from_utf8(b.to_vec()).unwrap();
    let (name, password) = (text(name), text(&rest[2..]));
    let code = if password.is_empty() || password == pw("directory") {
        0
    } else {
        49
    };
    let slow = password == pw("slow");
    binds.lock().unwrap().push((name, password));
    if slow {
        tokio::time::sleep(Duration::from_secs(60)).await;
    }
    let answer = [0x30, 12, 2, 1, 1, 0x61, 7, 0x0a, 1, code, 4, 0, 4, 0];
    let _ = stream.write_all(&answer).await;
    let _ = stream.read(&mut request).await; // the unbind
}

impl World {
    async fn new() -> Self {
        Self::with(CaseMapping::Ascii).await
    }

    async fn with(casemapping: CaseMapping) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let made = ferrixd::tls::generate_self_signed_pem(&["localhost".to_owned()]).unwrap();
        let (cert, key) = (dir.path().join("cert.pem"), dir.path().join("key.pem"));
        std::fs::write(&cert, &made.cert_pem).unwrap();
        std::fs::write(&key, &made.key_pem).unwrap();
        let tls = TlsConfig {
            cert: Some(cert),
            key: Some(key),
            self_signed_dev: false,
            dev_hostnames: Vec::new(),
            reload_interval_secs: 0,
            acme: None,
            hsts_max_age_secs: None,
            post_quantum: Default::default(),
        };
        let asked = Arc::<Mutex<Vec<String>>>::default();
        let binds = Arc::<Mutex<Vec<(String, String)>>>::default();
        let (a, b) = (asked.clone(), binds.clone());
        let oauth = tls_service(&tls, move |s| provider(s, a.clone())).await;
        let ldap = tls_service(&tls, move |s| directory(s, b.clone())).await;
        let ca: PathBuf = dir.path().join("cert.pem");
        let server = Server::new(ServerInfo {
            name: "irc.test".to_owned(),
            sid: "1AA".to_owned(),
            network: "TestNet".to_owned(),
            description: "test".to_owned(),
            icon: None,
            version: "ferrixd-test".to_owned(),
            created: "2026-12-22 00:00:00 UTC".to_owned(),
            casemapping,
            chantypes: "#&".to_owned(),
            motd: Vec::new(),
            history_len: 100,
            history_max_targets: 1000,
            max_channels: 50,
            cloak_key: None,
            sts: None,
        });
        Self {
            server,
            asked,
            binds,
            oauth: format!(
                "[external_auth.oauth]\nintrospection_url = \"https://localhost:{oauth}/introspect\"\n\
                 client_id = \"ferrixd\"\nclient_secret_env = \"{SECRET_ENV}\"\naudience = \"irc\"\nca_file = {ca:?}\n"
            ),
            ldap: format!(
                "[external_auth.ldap]\nurl = \"ldaps://localhost:{ldap}\"\n\
                 bind_dn = \"uid={{user}},ou=people,dc=test\"\nca_file = {ca:?}\n"
            ),
            dir,
        }
    }

    /// `REHASH` with `extra` in the configuration.
    fn configure(&self, extra: &str) {
        let path = self.dir.path().join("ferrixd.toml");
        let text = format!(
            "[server]\nname = \"irc.test\"\ntls_bind = \"127.0.0.1:0\"\n[tls]\nself_signed_dev = true\n{extra}"
        );
        std::fs::write(&path, text).unwrap();
        self.server.set_config_path(path);
        self.server.rehash().expect("REHASH");
    }

    /// Both services, and accounts for whoever comes.
    fn everything(&self) -> String {
        let (oauth, ldap) = (&self.oauth, &self.ldap);
        format!("[external_auth]\ncreate_accounts = true\ntimeout_secs = 2\n{oauth}{ldap}")
    }

    fn connect(&self) -> Conn {
        static NEXT: AtomicUsize = AtomicUsize::new(1);
        // Another address each time: failures are counted by address.
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        self.connect_from(&format!("10.0.{}.{}", n / 250, n % 250 + 1))
    }

    fn connect_from(&self, ip: &str) -> Conn {
        let ctx = ConnContext {
            server: self.server.clone(),
            limits: Limits::default(),
            max_line: 8704,
            registration_timeout: Duration::from_secs(20),
            max_clients_per_ip: 100,
            sendq_lines: 4096,
            // (The defaults of the configuration.)
            recv_burst: 20,
            recv_rate: 10,
            recv_queue: 256,
            ping_interval: Duration::from_secs(120),
        };
        let (client, server) = tokio::io::duplex(1024 * 1024);
        let peer = format!("{ip}:4000").parse().unwrap();
        tokio::spawn(ferrixd::connection::serve(
            server, peer, ctx, None, false, None,
        ));
        let (rd, writer) = tokio::io::split(client);
        Conn {
            writer,
            reader: BufReader::new(rd),
        }
    }

    /// A connection in its handshake that has chosen `mechanism`.
    async fn begin(&self, mechanism: &str) -> Conn {
        let mut conn = self.connect();
        conn.begin(mechanism).await;
        conn
    }
}

struct Conn {
    writer: WriteHalf<DuplexStream>,
    reader: BufReader<ReadHalf<DuplexStream>>,
}

impl Conn {
    async fn send(&mut self, line: &str) {
        self.writer
            .write_all(format!("{line}\r\n").as_bytes())
            .await
            .unwrap();
    }

    /// Everything up to a line with `needle`.
    async fn expect(&mut self, needle: &str) -> String {
        let mut got = String::new();
        loop {
            let mut line = String::new();
            let n = tokio::time::timeout(Duration::from_secs(10), self.reader.read_line(&mut line))
                .await
                .unwrap_or_else(|_| panic!("no {needle:?} in:\n{got}"))
                .unwrap();
            assert!(n != 0, "closed before {needle:?}:\n{got}");
            got.push_str(&line);
            if line.contains(needle) {
                return got;
            }
        }
    }

    async fn begin(&mut self, mechanism: &str) {
        self.send("CAP LS 302").await;
        self.send("CAP REQ :sasl").await;
        self.expect(" ACK ").await;
        self.send(&format!("AUTHENTICATE {mechanism}")).await;
        self.expect("AUTHENTICATE +").await;
    }

    /// Send a payload in lines of 400, as SASL wants it.
    async fn payload(&mut self, data: &str) {
        let text = STANDARD.encode(data);
        for piece in text.as_bytes().chunks(400) {
            let piece = std::str::from_utf8(piece).unwrap();
            self.send(&format!("AUTHENTICATE {piece}")).await;
        }
        if text.len().is_multiple_of(400) {
            self.send("AUTHENTICATE +").await;
        }
    }

    async fn bearer(&mut self, token: &str) {
        self.payload(&format!("n,,\x01auth=Bearer {token}\x01\x01"))
            .await;
    }

    async fn plain(&mut self, user: &str, password: &str) {
        self.payload(&format!("\0{user}\0{password}")).await;
    }

    /// Everything up to the message that the login worked.
    async fn logged_in(&mut self) -> String {
        self.expect(" 903 ").await
    }
}

#[tokio::test]
async fn a_token_logs_in_and_makes_the_account_if_that_is_wanted() {
    let world = World::new().await;
    world.configure(&world.oauth);
    // Not without a setting.
    let mut alice = world.begin("OAUTHBEARER").await;
    alice.bearer("good-alice").await;
    let got = alice.expect(" 904 ").await;
    assert!(got.contains("no account for you here"), "{got}");
    assert!(!world.server.accounts.exists("alice"));

    world.configure(&world.everything());
    let mut alice = world.begin("OAUTHBEARER").await;
    alice.bearer("good-alice").await;
    let got = alice.logged_in().await;
    assert!(got.contains(" 900 ") && got.contains(" alice :"), "{got}");
    let first = world.server.accounts.external_account("alice").unwrap();
    // The provider was asked as RFC 7662 says.
    let asked = world.asked.lock().unwrap().last().unwrap().clone();
    assert!(asked.starts_with("POST /introspect HTTP/1.1\r\n"));
    let secret = std::env::var(SECRET_ENV).unwrap();
    let client = STANDARD.encode(format!(
        "ferrixd:{}",
        ferrixd::httpd::percent_encode(&secret)
    ));
    assert!(asked.contains(&format!("Authorization: Basic {client}\r\n")));
    assert!(asked.ends_with("token=good-alice&token_type_hint=access_token"));

    // The next time it is the same account, also in the middle of a session.
    alice.send("NICK alice").await;
    alice.send("USER a 0 * :A").await;
    alice.send("CAP END").await;
    alice.expect(" 001 ").await;
    alice.send("AUTHENTICATE OAUTHBEARER").await;
    alice.expect("AUTHENTICATE +").await;
    alice.bearer("good-alice").await;
    alice.logged_in().await;
    let again = world.server.accounts.external_account("alice").unwrap();
    assert!(again == first, "another account of the name");
}

/// Tokens of several kilobytes come in many lines, and within the ordinary
/// flood limits.
#[tokio::test]
async fn a_long_token_is_put_together() {
    let world = World::new().await;
    world.configure(&world.everything());
    let mut alice = world.begin("OAUTHBEARER").await;
    let token = format!("good-alice-{}", "x".repeat(9_000));
    alice.bearer(&token).await;
    alice.logged_in().await;
    let asked = world.asked.lock().unwrap().pop().unwrap();
    assert!(asked.contains(&format!("token={token}&")));
    // There is an end to it.
    let mut greedy = world.begin("OAUTHBEARER").await;
    greedy.bearer(&"x".repeat(13_000)).await;
    greedy.expect(" 904 ").await;
}

#[tokio::test]
async fn a_token_that_is_not_for_us_is_refused_with_the_reason() {
    let world = World::new().await;
    world.configure(&world.everything());
    for token in ["bad", "other-app"] {
        let mut eve = world.begin("OAUTHBEARER").await;
        eve.bearer(token).await;
        let got = eve.expect("AUTHENTICATE ").await;
        let line = got.lines().last().unwrap();
        let why = STANDARD
            .decode(line.strip_prefix("AUTHENTICATE ").unwrap())
            .unwrap();
        assert_eq!(why, br#"{"status":"invalid_token"}"#);
        eve.send("AUTHENTICATE AQ==").await;
        eve.expect(" 904 ").await;
        // The exchange is over, and another one can begin.
        eve.send("AUTHENTICATE OAUTHBEARER").await;
        eve.expect("AUTHENTICATE +").await;
        eve.bearer("good-eve").await;
        eve.logged_in().await;
    }
    // Asking to be somebody else.
    let mut eve = world.begin("OAUTHBEARER").await;
    eve.payload("n,a=alice,\x01auth=Bearer good-eve\x01\x01")
        .await;
    let got = eve.expect(" 904 ").await;
    assert!(got.contains("another account"), "{got}");
    assert!(!world.server.accounts.exists("alice"));
}

#[tokio::test]
async fn the_directory_checks_passwords_of_accounts_without_one_here() {
    let world = World::new().await;
    world.configure(&world.everything());
    let mut alice = world.begin("PLAIN").await;
    alice.plain("alice", pw("directory")).await;
    alice.logged_in().await;
    assert!(world.server.accounts.external_account("alice").is_some());
    let bound = world.binds.lock().unwrap().pop().unwrap();
    assert_eq!(bound.0, "uid=alice,ou=people,dc=test");
    // The password stays there.
    assert_eq!(world.server.accounts.password_hash("alice"), None);

    let no_password = String::new();
    for (user, password) in [
        ("alice", pw("wrong")),
        // A bind without a password succeeds in the directory.
        ("alice", no_password.as_str()),
        ("bob", no_password.as_str()),
        ("bob", pw("wrong")),
        // The same person for the directory, another account for us.
        ("\u{ff41}lice", pw("directory")),
        ("alice bob", pw("directory")),
    ] {
        let mut eve = world.begin("PLAIN").await;
        eve.plain(user, password).await;
        eve.expect(" 904 ").await;
    }
    assert!(!world.server.accounts.exists("bob"));
    let binds = world.binds.lock().unwrap();
    assert!(binds.iter().all(|(_, password)| !password.is_empty()));
    assert_eq!(binds.len(), 2, "{:?}", binds.iter().map(|b| &b.0));
}

/// With `casemapping = "rfc1459"`, `[` and `{` are one letter in a name here, but
/// not in the directory.
#[tokio::test]
async fn names_that_are_equal_only_here_are_two_people() {
    let world = World::with(CaseMapping::Rfc1459).await;
    world.configure(&world.everything());
    let mut first = world.begin("PLAIN").await;
    first.plain("a[b", pw("directory")).await;
    first.logged_in().await;
    let mut other = world.begin("PLAIN").await;
    other.plain("a{b", pw("directory")).await;
    other.expect(" 904 ").await;
    let mut again = world.begin("PLAIN").await;
    again.plain("A[B", pw("directory")).await;
    again.logged_in().await;
}

/// An account that was registered here is its owner's: whoever has the same
/// name in the central login does not get in, and their password is not sent
/// to the directory.
#[tokio::test]
async fn a_central_login_does_not_take_over_an_account() {
    let world = World::new().await;
    world.configure(&world.everything());
    let accounts = &world.server.accounts;
    accounts.register("bob", pw("bob"), None, None).unwrap();

    let mut eve = world.begin("OAUTHBEARER").await;
    eve.bearer("good-bob").await;
    let got = eve.expect(" 904 ").await;
    assert!(
        got.contains("does not belong to the central login"),
        "{got}"
    );
    let mut eve = world.begin("PLAIN").await;
    eve.plain("bob", pw("directory")).await;
    eve.expect(" 904 ").await;
    let mut bob = world.begin("PLAIN").await;
    bob.plain("bob", pw("bob")).await;
    bob.logged_in().await;
    assert!(world.binds.lock().unwrap().is_empty());

    // The operator hands it over: from now on only the central login counts.
    let hand_over = async |name: &str| {
        let args = ["external", name, "on"].map(str::to_owned);
        let options = ferrixd::control::Options::default();
        ferrixd::control::execute(&world.server, "account", &args, options).await
    };
    hand_over("bob").await.unwrap();
    // Not one that whoever registered it could still confirm.
    let pending = ferrixd::account::PendingVerification {
        code_hash: "x".to_owned(),
        expires_ms: u64::MAX,
        new_email: None,
    };
    accounts
        .register("carl", pw("carl"), None, Some(pending))
        .unwrap();
    let err = hand_over("carl").await.unwrap_err();
    assert!(err.contains("account delete carl"), "{err}");
    assert_eq!(accounts.record("carl").unwrap().external, Some(false));
    let mut old = world.begin("PLAIN").await;
    old.plain("bob", pw("bob")).await;
    old.expect(" 904 ").await;
    let mut old = world.begin("SCRAM-SHA-256").await;
    old.payload("n,,n=bob,r=abc").await;
    let got = old.expect(" 904 ").await;
    assert!(got.contains(" 908 ") && got.contains(" PLAIN :"), "{got}");
    let mut bob = world.begin("OAUTHBEARER").await;
    bob.bearer("good-bob").await;
    bob.logged_in().await;
}

/// Nothing that somebody sets up here lets them in after the central login
/// has thrown them out.
#[tokio::test]
async fn an_account_of_the_central_login_has_no_other_way_in() {
    let world = World::new().await;
    world.configure(&world.everything());
    let mut alice = world.begin("OAUTHBEARER").await;
    alice.bearer("good-alice").await;
    alice.logged_in().await;
    alice.send("CAP REQ :standard-replies").await;
    for line in ["NICK alice", "USER a 0 * :A", "CAP END"] {
        alice.send(line).await;
    }
    alice.expect(" 001 ").await;
    let new = pw("a new password");
    for line in [
        "ACCOUNT LOGINTOKEN".to_owned(),
        format!("ACCOUNT PASSWORD x {new}"),
        format!("ACCOUNT CERT ADD {}", "ab".repeat(32)),
        "ACCOUNT PASSKEY LIST".to_owned(),
        "ACCOUNT EMAIL a@example.org".to_owned(),
    ] {
        alice.send(&line).await;
        let got = alice.expect("central login").await;
        assert!(got.contains("FAIL ACCOUNT ACCOUNT_READONLY"), "{got}");
    }
    alice.send("ACCOUNT INFO").await;
    alice.expect(":central login").await;
}

/// While the service is slow, only the connection that asked waits; and not
/// for longer than the setting says.
#[tokio::test]
async fn a_slow_service_holds_up_nobody_else() {
    let world = World::new().await;
    world.configure(&world.everything());
    let mut slow = world.begin("OAUTHBEARER").await;
    let started = std::time::Instant::now();
    slow.bearer("slow").await;
    let mut bob = world.begin("PLAIN").await;
    bob.plain("bob", pw("directory")).await;
    bob.logged_in().await;
    assert!(started.elapsed() < Duration::from_millis(1900));
    let got = slow.expect(" 904 ").await;
    assert!(got.contains("not available"), "{got}");
    assert!(started.elapsed() >= Duration::from_secs(2));
    // Nor is that a failed login: the connection can try again, and as often
    // as it likes. The same goes for the directory.
    for _ in 0..3 {
        slow.send("AUTHENTICATE PLAIN").await;
        slow.expect("AUTHENTICATE +").await;
        slow.plain("slow", pw("slow")).await;
        slow.expect(" 904 * :The login service is not available")
            .await;
    }
    slow.send("AUTHENTICATE PLAIN").await;
    slow.expect("AUTHENTICATE +").await;
    slow.plain("slow", pw("directory")).await;
    slow.logged_in().await;
}

/// A certificate that the configured authority did not issue is no provider.
#[tokio::test]
async fn services_need_a_certificate_that_is_trusted() {
    let world = World::new().await;
    let trusting = world.everything();
    // Without `ca_file`: public authorities only.
    let public: String = trusting
        .lines()
        .filter(|l| !l.starts_with("ca_file"))
        .map(|l| format!("{l}\n"))
        .collect();
    world.configure(&public);
    let mut alice = world.begin("OAUTHBEARER").await;
    alice.bearer("good-alice").await;
    let got = alice.expect(" 904 ").await;
    assert!(got.contains("not available"), "{got}");
    let mut alice = world.begin("PLAIN").await;
    alice.plain("alice", pw("directory")).await;
    let got = alice.expect(" 904 ").await;
    assert!(got.contains("not available"), "{got}");
    // One for another name (localhost is not 127.0.0.1).
    world.configure(&trusting.replace("//localhost:", "//127.0.0.1:"));
    let mut alice = world.begin("OAUTHBEARER").await;
    alice.bearer("good-alice").await;
    alice.expect("not available").await;
    assert!(world.asked.lock().unwrap().is_empty());
    assert!(world.binds.lock().unwrap().is_empty());
}

/// Wrong passwords and tokens are throttled like all others, for one
/// connection and for one address.
#[tokio::test]
async fn failed_central_logins_are_throttled() {
    let world = World::new().await;
    world.configure(&world.everything());
    let (mut tries, mut refused) = (0, false);
    while !refused {
        assert!(tries < 20, "never throttled");
        let mut eve = world.connect_from("192.0.2.7");
        eve.send("CAP REQ :sasl").await;
        eve.expect(" ACK ").await;
        for n in 0..3 {
            eve.send("AUTHENTICATE PLAIN").await;
            let got = eve.expect("AUTHENTICATE +\r\n").await;
            assert!(!got.contains("ERROR"), "{got}");
            eve.plain("alice", pw("wrong")).await;
            eve.expect(" 904 ").await;
            tries += 1;
            if tries == ferrixd::authlimit::MAX_FAILURES {
                refused = true;
                break;
            }
            if n == 2 {
                eve.expect("Too many failed authentication attempts").await;
            }
        }
    }
    let mut eve = world.connect_from("192.0.2.7");
    eve.send("CAP REQ :sasl").await;
    eve.expect(" ACK ").await;
    eve.send("AUTHENTICATE OAUTHBEARER").await;
    let got = eve.expect(" 904 ").await;
    assert!(got.contains("Too many failed"), "{got}");
    assert_eq!(world.binds.lock().unwrap().len(), tries);
}

/// Offered while it is configured; clients that want to know learn of changes.
#[tokio::test]
async fn the_mechanism_is_offered_while_there_is_a_provider() {
    let world = World::new().await;
    world.configure("");
    let mut bob = world.connect();
    bob.send("CAP LS 302").await;
    let got = bob.expect(" LS ").await;
    assert!(got.contains("sasl=PLAIN,EXTERNAL,SCRAM-SHA-256 "), "{got}");
    for line in ["CAP REQ :sasl", "NICK bob", "USER b 0 * :B", "CAP END"] {
        bob.send(line).await;
    }
    bob.expect(" 001 ").await;
    bob.send("AUTHENTICATE OAUTHBEARER").await;
    bob.expect(" 904 ").await;

    world.configure(&world.oauth);
    let got = bob.expect(" CAP bob NEW ").await;
    let with = "sasl=PLAIN,EXTERNAL,SCRAM-SHA-256,OAUTHBEARER";
    assert!(got.contains(with), "{got}");
    let mut new = world.connect();
    new.send("CAP LS 302").await;
    let got = new.expect(" LS ").await;
    assert!(got.contains(&format!("{with} ")), "{got}");
    // A directory needs no mechanism of its own.
    world.configure(&world.ldap);
    let got = bob.expect(" CAP bob NEW ").await;
    assert!(
        got.contains("sasl=PLAIN,EXTERNAL,SCRAM-SHA-256\r\n"),
        "{got}"
    );
}

/// Accounts of the configuration can belong to the central login, too, and
/// need no `create_accounts`.
#[tokio::test]
async fn an_account_of_the_configuration_can_be_a_central_one() {
    let world = World::new().await;
    world.configure(&format!(
        "{}[[accounts]]\nname = \"Carol\"\nexternal = true\n",
        world.oauth
    ));
    let mut carol = world.begin("OAUTHBEARER").await;
    carol.bearer("good-carol").await;
    let got = carol.logged_in().await;
    assert!(got.contains(" Carol :You are now"), "{got}");
}

/// What was issued to whoever logged in the other way ends with the change, and
/// only with that.
#[tokio::test]
async fn rehash_ends_upload_tokens_when_an_account_changes_hands() {
    let world = World::new().await;
    let set = |lines: &str| {
        let oauth = &world.oauth;
        world.configure(&format!("{oauth}[[accounts]]\nname = \"Carol\"\n{lines}"));
    };
    let tokens = &world.server.web_tokens;
    let key = ferrixd::account::AccountKey::default();
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| u64::try_from(d.as_millis()).unwrap())
        .unwrap();
    let (local, central) = ("fingerprints = [\"ab\"]\n", "external = true\n");
    set(local);
    let (token, _) = tokens.issue("carol", key, now).unwrap();
    set(local);
    assert!(tokens.check(&token).is_some());
    set(central);
    assert!(tokens.check(&token).is_none());
    let (token, _) = tokens.issue("carol", key, now).unwrap();
    set(central);
    assert!(tokens.check(&token).is_some());
    set(local);
    assert!(tokens.check(&token).is_none());
}
