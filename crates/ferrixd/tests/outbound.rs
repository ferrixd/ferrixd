//! The two features that contact the outside on their own account, the
//! update check (`[updates]`) and the reports (`[reporting]`), driven
//! against a real HTTP server on loopback: what exactly is sent, that
//! nothing is sent unasked, and that failures stay in the background.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

#[path = "../src/test_secret.rs"]
mod test_secret;

use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::task::{Context, Poll};
use std::time::Duration;
use test_secret::pw;

use base64::Engine;
use base64::engine::general_purpose::STANDARD as B64;
use ferrix_protocol::Limits;
use ferrixd::account::AccountStore;
use ferrixd::casemap::CaseMapping;
use ferrixd::config::{Config, ReportingConfig, UpdatesConfig};
use ferrixd::connection::ConnContext;
use ferrixd::reporting::{self, Kind};
use ferrixd::state::{Server, ServerInfo};
use ferrixd::update;
use serde_json::{Value, json};
use sha2::Digest;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpSocket};
use tokio::sync::mpsc;

/// Names that must never show up in a request.
const SERVER: &str = "secret-host.example";
const NETWORK: &str = "secretnet";

fn server() -> Arc<Server> {
    Server::new(ServerInfo {
        name: SERVER.into(),
        sid: "42T".into(),
        network: NETWORK.into(),
        description: "secret description".into(),
        icon: None,
        version: "ferrixd-test".into(),
        created: "now".into(),
        casemapping: CaseMapping::Ascii,
        chantypes: "#&+".to_owned(),
        motd: Vec::new(),
        history_len: 100,
        history_max_targets: 1000,
        max_channels: 50,
        cloak_key: None,
        sts: None,
    })
}

fn context(server: &Arc<Server>) -> ConnContext {
    ConnContext {
        server: server.clone(),
        limits: Limits::default(),
        max_line: 8704,
        registration_timeout: Duration::from_secs(5),
        max_clients_per_ip: 100,
        sendq_lines: 1024,
        recv_burst: 100,
        recv_rate: 100,
        recv_queue: 256,
        ping_interval: Duration::from_secs(60),
    }
}

/// An IRC client on an in-memory socket: send `lines`, read until `needle`.
async fn irc(server: &Arc<Server>, lines: &str, needle: &str) -> String {
    let (client, end) = tokio::io::duplex(64 * 1024);
    tokio::spawn(ferrixd::connection::serve(
        end,
        "127.0.0.1:4242".parse().unwrap(),
        context(server),
        None,
        false,
        None,
    ));
    let (read, mut write) = tokio::io::split(client);
    write.write_all(lines.as_bytes()).await.unwrap();
    let mut read = BufReader::new(read);
    let mut seen = String::new();
    let wait = async {
        loop {
            let mut line = String::new();
            assert_ne!(
                read.read_line(&mut line).await.unwrap(),
                0,
                "closed: {seen}"
            );
            seen.push_str(&line);
            if line.contains(needle) {
                return line;
            }
        }
    };
    tokio::time::timeout(Duration::from_secs(5), wait)
        .await
        .unwrap_or_else(|_| panic!("no {needle:?}"))
}

/// An HTTP server that answers every request with `status` and `body`, and
/// hands over each raw request.
async fn http(status: &'static str, body: String) -> (String, mpsc::UnboundedReceiver<String>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let (tx, rx) = mpsc::unbounded_channel();
    tokio::spawn(async move {
        loop {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut raw = Vec::new();
            let mut buf = [0u8; 4096];
            loop {
                let n = stream.read(&mut buf).await.unwrap();
                raw.extend_from_slice(&buf[..n]);
                let text = String::from_utf8_lossy(&raw).into_owned();
                let whole = text.split_once("\r\n\r\n").is_some_and(|(head, body)| {
                    let expected =
                        header(head, "content-length").map_or(0, |v| v.parse::<usize>().unwrap());
                    body.len() >= expected
                });
                if n == 0 || whole {
                    break;
                }
            }
            let _ = tx.send(String::from_utf8(raw).unwrap());
            let answer = format!(
                "HTTP/1.1 {status}\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(answer.as_bytes()).await;
        }
    });
    (base, rx)
}

fn header<'a>(head: &'a str, name: &str) -> Option<&'a str> {
    head.lines()
        .filter_map(|l| l.split_once(": "))
        .find(|(k, _)| k.eq_ignore_ascii_case(name))
        .map(|(_, v)| v.trim())
}

async fn next(rx: &mut mpsc::UnboundedReceiver<String>) -> String {
    tokio::time::timeout(Duration::from_secs(5), rx.recv())
        .await
        .expect("no request arrived")
        .unwrap()
}

const AT_ONCE: (Duration, Duration) = (Duration::ZERO, Duration::from_millis(1));

fn manifest(version: &str) -> String {
    json!({"schema": 1, "releases": [{"version": version, "security": true, "plugin_abi": 99}]})
        .to_string()
}

fn updates(source: &str) -> UpdatesConfig {
    UpdatesConfig {
        enabled: true,
        source: source.to_owned(),
        ..UpdatesConfig::default()
    }
}

fn reports(url: &str, state: &std::path::Path) -> ReportingConfig {
    let mut config = ReportingConfig {
        url: url.to_owned(),
        state_file: Some(state.to_path_buf()),
        ..ReportingConfig::default()
    };
    config.listing.name = "Example".into();
    config.listing.description = "A public server".into();
    config.listing.address = "irc.example.org:6697".into();
    config.listing.tags = vec!["rust".into()];
    config
}

// ----------------------------------------------------------- defaults ---

const OLD_CONFIG: &str = r#"
    [server]
    name = "irc.example.org"
    tls_bind = "127.0.0.1:6697"
    [tls]
    self_signed_dev = true
"#;

/// A configuration written for an earlier release enables neither feature,
/// and the shipped example enables no report.
#[test]
fn upgraded_and_example_configurations_report_nothing() {
    let old = Config::from_toml(OLD_CONFIG).unwrap();
    assert!(!old.updates.enabled);
    assert!(!old.reporting.heartbeat.enabled && !old.reporting.listing.enabled);
    assert_eq!(old.reporting.url, "", "no built-in service");

    let example = Config::from_toml(include_str!("../../../ferrixd.example.toml")).unwrap();
    assert!(!example.reporting.heartbeat.enabled && !example.reporting.listing.enabled);
    assert_eq!(example.reporting.url, "");
}

#[test]
fn reporting_needs_a_service_a_state_file_and_tls() {
    let with = |extra: &str| Config::from_toml(&format!("{OLD_CONFIG}\n{extra}"));
    let on = "[reporting.heartbeat]\nenabled = true\n";
    for (bad, why) in [
        (format!("[reporting]\nstate_file = \"/x\"\n{on}"), "url"),
        (
            format!("[reporting]\nurl = \"https://d.example\"\n{on}"),
            "state_file",
        ),
        (
            format!("[reporting]\nurl = \"http://d.example\"\nstate_file = \"/x\"\n{on}"),
            "https",
        ),
        (
            "[reporting]\nurl = \"https://d.example\"\nstate_file = \"/x\"\n[reporting.listing]\nenabled = true\nname = \"n\"\naddress = \"192.168.0.1:6697\"\n".to_owned(),
            "publicly",
        ),
        ("[updates]\ninterval_hours = 0\n".to_owned(), "interval_hours"),
    ] {
        let err = with(&bad).unwrap_err().to_string();
        assert!(err.contains(why), "{err}");
    }
    let good = with(&format!(
        "[reporting]\nurl = \"https://d.example\"\nstate_file = \"/x\"\n{on}"
    ))
    .unwrap();
    assert!(good.reporting.heartbeat.enabled);
    assert!(!good.reporting.listing.enabled, "two separate switches");
}

/// Everything configured, nothing switched on: no connection at all.
#[tokio::test]
async fn nothing_is_sent_while_the_switches_are_off() {
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().join("reporting.json");
    let (base, mut rx) = http("200 OK", manifest("99.0.0")).await;
    let server = server();
    server.updates.set_config(UpdatesConfig {
        enabled: false,
        ..updates(&base)
    });
    server.reporting.set_config(reports(&base, &state));
    tokio::spawn(update::run_with(server.clone(), AT_ONCE));
    for kind in Kind::ALL {
        tokio::spawn(reporting::run_with(
            server.clone(),
            kind,
            AT_ONCE,
            Duration::from_millis(1),
        ));
    }
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(rx.try_recv().is_err());
    assert_eq!(server.updates.requests(), 0);
    assert!(!state.exists(), "no identity is made before it is needed");
}

/// Turned off at the very moment the timers fire: still nothing is sent.
#[tokio::test(start_paused = true)]
async fn switching_off_wins_over_a_timer_that_fires() {
    const AT: Duration = Duration::from_secs(10);
    let dir = tempfile::tempdir().unwrap();
    // Which of two ready events a `select!` takes is random without `biased`.
    for _ in 0..50 {
        let server = server();
        let mut on = reports("http://127.0.0.1:9", &dir.path().join("reporting.json"));
        let off = on.clone();
        on.heartbeat.enabled = true;
        server.reporting.set_config(on);
        server.updates.set_config(updates("http://127.0.0.1:9"));
        let tasks = [
            tokio::spawn(update::run_with(server.clone(), (AT, AT))),
            tokio::spawn(reporting::run_with(
                server.clone(),
                Kind::Heartbeat,
                (AT, AT),
                AT,
            )),
        ];
        // Both tasks take the notice of the first configuration and wait.
        for _ in 0..10 {
            tokio::task::yield_now().await;
        }
        // Both wake up only once this task, which holds the thread, waits.
        tokio::time::advance(AT).await;
        server.reporting.set_config(off);
        server.updates.set_config(UpdatesConfig::default());
        for _ in 0..10 {
            tokio::task::yield_now().await;
        }
        assert_eq!(server.updates.requests(), 0);
        let status = server.reporting.status();
        assert!(status["heartbeat"]["last_attempt"].is_null(), "{status}");
        tasks.iter().for_each(tokio::task::JoinHandle::abort);
    }
}

// ------------------------------------------------------- update check ---

/// The request is the same from every server: these bytes and no others.
#[tokio::test]
async fn an_update_check_sends_nothing_about_the_server() {
    let (base, mut rx) = http("200 OK", manifest("99.0.0")).await;
    let server = server();
    server
        .updates
        .set_config(updates(&format!("{base}/releases.json")));
    update::check(&server).await.unwrap();
    let host = base.strip_prefix("http://").unwrap();
    assert_eq!(
        next(&mut rx).await,
        format!(
            "GET /releases.json HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n\
             User-Agent: ferrixd\r\nAccept: application/json\r\n\r\n"
        )
    );
}

#[tokio::test]
async fn a_newer_release_shows_in_status_metrics_and_to_operators() {
    let (base, _rx) = http("200 OK", manifest("99.0.0")).await;
    let server = server();
    let hash = AccountStore::hash_password(pw("pw"), "admin").unwrap();
    server.opers.upsert_password("admin", hash);
    assert!(!ferrixd::metrics::render(&server).contains("update_available"));
    server.updates.set_config(updates(&base));
    tokio::spawn(update::run_with(server.clone(), AT_ONCE));
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while server.updates.findings().is_none() {
        assert!(tokio::time::Instant::now() < deadline, "no result");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    let status = ferrixd::control::status(&server)["update"].clone();
    assert_eq!(status["latest"], "99.0.0");
    assert_eq!(status["available"], true);
    assert_eq!(status["security"], true);
    assert_eq!(status["attention"].as_array().unwrap().len(), 2, "{status}");
    let metrics = ferrixd::metrics::render(&server);
    assert!(
        metrics.contains("ferrixd_update_available{latest=\"99.0.0\",security=\"true\"} 1"),
        "{metrics}"
    );
    let login = format!(
        "NICK root\r\nUSER root 0 * :r\r\nOPER admin {}\r\n",
        pw("pw")
    );
    let notice = irc(&server, &login, "99.0.0 is available").await;
    assert!(notice.contains(" NOTICE root :"), "{notice}");
}

/// Offline, rate limited, broken: an error to look up, and the server goes on.
#[tokio::test]
async fn a_failed_update_check_is_only_noted() {
    // Bound but not listening: it refuses connections, and no other server
    // of these tests can be given the port meanwhile.
    let refusing = TcpSocket::new_v4().unwrap();
    refusing.bind("127.0.0.1:0".parse().unwrap()).unwrap();
    let closed = format!("http://{}", refusing.local_addr().unwrap());
    let (limited, _a) = http("429 Too Many Requests", String::new()).await;
    let (broken, _b) = http("200 OK", "<html>not a manifest</html>".into()).await;
    for (source, expected) in [
        (closed, "fetching"),
        (limited, "status 429"),
        (broken, "malformed"),
    ] {
        let server = server();
        let failures = |n: &str| {
            ferrixd::metrics::render(&server)
                .contains(&format!("ferrixd_update_check_failures {n}"))
        };
        assert!(!failures(""), "absent while the check is off");
        server.updates.set_config(updates(&source));
        assert!(failures("0\n"));
        let err = update::check(&server).await.unwrap_err();
        assert!(failures("1\n"));
        assert!(err.contains(expected), "{err}");
        let status = server.updates.status();
        assert_eq!(status["last_error"], err);
        assert!(status.get("available").is_none(), "{status}");
        irc(&server, "NICK a\r\nUSER a 0 * :a\r\n", " 001 ").await;
    }
}

/// A source that accepts and never answers: the request ends by its timeout
/// (the clock is virtual), clients are served meanwhile, and turning the
/// check off ends it at once.
#[tokio::test]
async fn a_source_that_hangs_holds_up_nothing() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let source = format!("http://{}", listener.local_addr().unwrap());
    let server = server();
    server.updates.set_config(updates(&source));
    let task = tokio::spawn(update::run_with(server.clone(), AT_ONCE));
    let (mut stream, _) = tokio::time::timeout(Duration::from_secs(5), listener.accept())
        .await
        .unwrap()
        .unwrap();
    irc(&server, "NICK a\r\nUSER a 0 * :a\r\n", " 001 ").await;
    server.updates.set_config(UpdatesConfig::default());
    let mut rest = Vec::new();
    tokio::time::timeout(Duration::from_secs(5), stream.read_to_end(&mut rest))
        .await
        .expect("disabling must drop the request")
        .unwrap();
    task.abort();
}

/// `ctl update-check` runs outside the background task, so nothing cancels it
/// when a `REHASH` changes the settings: its result must not count any more.
#[tokio::test]
async fn a_result_for_settings_that_changed_meanwhile_is_dropped() {
    let changes: [fn(&mut UpdatesConfig); 2] = [
        |c| c.enabled = false,
        |c| c.include_prereleases = !c.include_prereleases,
    ];
    for change in changes {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let server = server();
        let mut config = updates(&format!("http://{}", listener.local_addr().unwrap()));
        server.updates.set_config(config.clone());
        let check = tokio::spawn({
            let server = server.clone();
            async move { update::check(&server).await }
        });
        let (mut stream, _) = listener.accept().await.unwrap();
        change(&mut config);
        server.updates.set_config(config);
        let body = manifest("99.0.0");
        let answer = format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        let mut request = [0; 1024];
        assert!(stream.read(&mut request).await.unwrap() > 0);
        stream.write_all(answer.as_bytes()).await.unwrap();
        drop(stream);
        let err = check.await.unwrap().unwrap_err();
        assert!(err.contains("settings changed"), "{err}");
        assert!(server.updates.findings().is_none());
    }
}

/// Turning only the notices off during a check keeps its result, but the
/// operators online are left alone.
#[tokio::test]
async fn notices_turned_off_during_a_check_are_not_sent() {
    for notify in [true, false] {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let server = server();
        let hash = AccountStore::hash_password(pw("pw"), "admin").unwrap();
        server.opers.upsert_password("admin", hash);
        let (client, end) = tokio::io::duplex(64 * 1024);
        let peer = "127.0.0.1:4242".parse().unwrap();
        tokio::spawn(ferrixd::connection::serve(
            end,
            peer,
            context(&server),
            None,
            false,
            None,
        ));
        let (read, mut write) = tokio::io::split(client);
        let mut lines = BufReader::new(read).lines();
        write
            .write_all(
                format!(
                    "NICK root\r\nUSER root 0 * :r\r\nOPER admin {}\r\n",
                    pw("pw")
                )
                .as_bytes(),
            )
            .await
            .unwrap();
        while !lines.next_line().await.unwrap().unwrap().contains(" 381 ") {}

        let mut config = updates(&format!("http://{}", listener.local_addr().unwrap()));
        server.updates.set_config(config.clone());
        let check = tokio::spawn({
            let server = server.clone();
            async move { update::check(&server).await }
        });
        let (mut stream, _) = listener.accept().await.unwrap();
        config.notify_operators = notify;
        server.updates.set_config(config);
        let body = manifest("99.0.0");
        let answer = format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        let mut request = [0; 1024];
        assert!(stream.read(&mut request).await.unwrap() > 0);
        stream.write_all(answer.as_bytes()).await.unwrap();
        drop(stream);
        assert!(check.await.unwrap().unwrap().available);

        write.write_all(b"PING :end\r\n").await.unwrap();
        let mut told = false;
        loop {
            let line = lines.next_line().await.unwrap().unwrap();
            told |= line.contains("99.0.0 is available");
            if line.contains("PONG") {
                break;
            }
        }
        assert_eq!(told, notify);
    }
}

/// The counters hold everything a client could read: also the last line of
/// a connection, and the only one of a refused connection.
#[tokio::test]
async fn closing_lines_are_counted() {
    for allowed in [100, 0] {
        let server = server();
        let (mut client, end) = tokio::io::duplex(64 * 1024);
        let mut context = context(&server);
        context.max_clients_per_ip = allowed;
        let peer = "127.0.0.1:4242".parse().unwrap();
        let task = tokio::spawn(ferrixd::connection::serve(
            end, peer, context, None, false, None,
        ));
        client
            .write_all(b"NICK a\r\nUSER a 0 * :a\r\nQUIT :bye\r\n")
            .await
            .unwrap();
        let mut seen = String::new();
        client.read_to_string(&mut seen).await.unwrap();
        task.await.unwrap();
        assert_eq!(seen.contains(" 001 "), allowed > 0, "{seen}");
        assert!(seen.lines().last().unwrap().contains("ERROR"), "{seen}");
        let metrics = ferrixd::metrics::render(&server);
        for (name, value) in [("lines", seen.lines().count()), ("bytes", seen.len())] {
            let expected = format!("ferrixd_{name}_sent_total {value}\n");
            assert!(metrics.contains(&expected), "{expected}{metrics}");
        }
    }
}

/// A socket whose first write fails.
struct FailsOnce(tokio::io::DuplexStream, bool);

impl tokio::io::AsyncRead for FailsOnce {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.0).poll_read(cx, buf)
    }
}

impl tokio::io::AsyncWrite for FailsOnce {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        if !std::mem::replace(&mut self.1, true) {
            return Poll::Ready(Err(std::io::ErrorKind::Other.into()));
        }
        Pin::new(&mut self.0).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.0).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.0).poll_shutdown(cx)
    }
}

/// A line that only the flush on closing delivers counts too.
#[tokio::test]
async fn a_line_delivered_by_closing_is_counted() {
    for allowed in [100, 0] {
        let server = server();
        let (mut client, end) = tokio::io::duplex(64 * 1024);
        let mut context = context(&server);
        context.max_clients_per_ip = allowed;
        let peer = "127.0.0.1:4242".parse().unwrap();
        let end = FailsOnce(end, false);
        let task = tokio::spawn(ferrixd::connection::serve(
            end, peer, context, None, false, None,
        ));
        client.write_all(b"PING :x\r\nQUIT\r\n").await.unwrap();
        let mut seen = String::new();
        client.read_to_string(&mut seen).await.unwrap();
        task.await.unwrap();
        assert_eq!(seen.lines().count(), 1, "{seen}");
        let metrics = ferrixd::metrics::render(&server);
        let expected = format!("ferrixd_bytes_sent_total {}\n", seen.len());
        assert!(metrics.contains(&expected), "{expected}{metrics}");
        assert!(metrics.contains("ferrixd_lines_sent_total 1\n"));
    }
}

#[tokio::test(start_paused = true)]
async fn an_unanswered_update_check_times_out() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let source = format!("http://{}", listener.local_addr().unwrap());
    let server = server();
    server.updates.set_config(updates(&source));
    let err = update::check(&server).await.unwrap_err();
    assert!(err.contains("timed out"), "{err}");
}

// ---------------------------------------------------------- reporting ---

/// Verify a request's signature as the service would; returns its body.
fn verified(request: &str) -> Value {
    let (head, body) = request.split_once("\r\n\r\n").unwrap();
    let mut first = head.lines().next().unwrap().split(' ');
    let (method, path) = (first.next().unwrap(), first.next().unwrap());
    let key = B64.decode(header(head, "ferrixd-key").unwrap()).unwrap();
    let signature = B64
        .decode(header(head, "ferrixd-signature").unwrap())
        .unwrap();
    let timestamp = header(head, "ferrixd-timestamp").unwrap();
    let digest = hex(&sha2::Sha256::digest(body.as_bytes()));
    let text = format!("ferrixd-report-v1\n{method}\n{path}\n{timestamp}\n{digest}");
    ring::signature::UnparsedPublicKey::new(&ring::signature::ED25519, &key)
        .verify(text.as_bytes(), &signature)
        .expect("the signature must verify");
    if body.is_empty() {
        return Value::Null;
    }
    let body: Value = serde_json::from_str(body).unwrap();
    assert_eq!(body["instance"], hex(&sha2::Sha256::digest(&key)[..16]));
    body
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn keys(value: &Value) -> Vec<&str> {
    let mut keys: Vec<&str> = value
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    keys.sort_unstable();
    keys
}

#[tokio::test]
async fn a_heartbeat_holds_the_documented_fields_and_nothing_personal() {
    let dir = tempfile::tempdir().unwrap();
    let (base, mut rx) = http("204 No Content", String::new()).await;
    let server = server();
    let mut config = reports(&base, &dir.path().join("reporting.json"));
    config.heartbeat.enabled = true;
    server.reporting.set_config(config);
    // (Kept open: the count is of connected users.)
    let (client, end) = tokio::io::duplex(64 * 1024);
    tokio::spawn(ferrixd::connection::serve(
        end,
        "203.0.113.77:4242".parse().unwrap(),
        context(&server),
        None,
        false,
        None,
    ));
    let (read, mut write) = tokio::io::split(client);
    write
        .write_all(b"NICK secretnick\r\nUSER secretuser 0 * :secret name\r\nJOIN #secretroom\r\n")
        .await
        .unwrap();
    let mut read = BufReader::new(read);
    let mut line = String::new();
    while !line.contains(" 366 ") {
        line.clear();
        read.read_line(&mut line).await.unwrap();
    }

    for kind in Kind::ALL {
        tokio::spawn(reporting::run_with(
            server.clone(),
            kind,
            AT_ONCE,
            Duration::from_millis(1),
        ));
    }
    let request = next(&mut rx).await;
    assert!(request.starts_with("POST /v1/heartbeat HTTP/1.1\r\n"));
    assert!(
        !request.to_ascii_lowercase().contains("secret") && !request.contains("203.0.113"),
        "{request}"
    );
    let body = verified(&request);
    assert_eq!(
        keys(&body),
        [
            "channels",
            "features",
            "instance",
            "os",
            "plugin_abi",
            "protocol",
            "uptime",
            "users",
            "version"
        ]
    );
    assert_eq!(body["users"], "1-9", "a range, not a count");
    assert_eq!(body["channels"], "1-9");

    // The preview is what is sent.
    let preview = reporting::control(&server, &["preview".into()])
        .await
        .unwrap();
    assert_eq!(preview["heartbeat"]["body"], body);
    assert_eq!(preview["listing"]["enabled"], false);

    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(
        rx.try_recv().is_err(),
        "the heartbeat never enables the listing"
    );
    let status = server.reporting.status();
    assert!(status["heartbeat"]["last_success"].is_u64(), "{status}");
    assert!(status["listing"]["last_attempt"].is_null());
}

#[tokio::test]
async fn a_listing_is_sent_verified_over_irc_and_removed() {
    let dir = tempfile::tempdir().unwrap();
    let (base, mut rx) = http("200 OK", "{}".into()).await;
    let server = server();
    let register = "NICK v\r\nUSER v 0 * :v\r\n";
    let nonce = "0123456789abcdef";
    let challenge = format!("LISTING CHALLENGE {nonce}\r\n");
    // Without a listing the command does not exist.
    irc(&server, &challenge, " 451 ").await;
    irc(&server, &format!("{register}{challenge}"), " 421 ").await;

    let mut config = reports(&base, &dir.path().join("reporting.json"));
    config.listing.enabled = true;
    server.reporting.set_config(config.clone());
    tokio::spawn(reporting::run_with(
        server.clone(),
        Kind::Listing,
        AT_ONCE,
        Duration::from_millis(1),
    ));
    let request = next(&mut rx).await;
    assert!(request.starts_with("PUT /v1/listing HTTP/1.1\r\n"));
    let listed_at: u64 = header(&request, "Ferrixd-Timestamp")
        .unwrap()
        .parse()
        .unwrap();
    let body = verified(&request);
    assert_eq!(
        keys(&body),
        [
            "address",
            "contact",
            "description",
            "instance",
            "name",
            "protocol",
            "tags",
            "tls",
            "website"
        ]
    );
    assert_eq!(body["address"], "irc.example.org:6697");
    assert!(!request.contains(SERVER), "only what the operator wrote");

    // The service connects to the address and asks for a proof, before
    // registering as a user.
    let proof = irc(&server, &challenge, "LISTING PROOF").await;
    let parts: Vec<&str> = proof.split_ascii_whitespace().collect();
    assert_eq!(parts[3], body["instance"]);
    let key = B64.decode(parts[4]).unwrap();
    let text = format!("ferrixd-listing-proof-v1\n{nonce}\nirc.example.org:6697");
    ring::signature::UnparsedPublicKey::new(&ring::signature::ED25519, &key)
        .verify(text.as_bytes(), &B64.decode(parts[5]).unwrap())
        .expect("the proof must verify");
    irc(&server, "LISTING CHALLENGE short\r\n", "INVALID_CHALLENGE").await;

    // Delisting is refused while the listing would come back by itself.
    let delist = ["delist".to_owned()];
    assert!(reporting::control(&server, &delist).await.is_err());
    config.listing.enabled = false;
    server.reporting.set_config(config);
    reporting::control(&server, &delist).await.unwrap();
    let request = next(&mut rx).await;
    assert!(request.starts_with("DELETE /v1/listing HTTP/1.1\r\n"));
    verified(&request);
    // Within the same second, and still not a replay to the service.
    let delisted_at: u64 = header(&request, "Ferrixd-Timestamp")
        .unwrap()
        .parse()
        .unwrap();
    assert!(delisted_at > listed_at, "{delisted_at} after {listed_at}");

    let reset = reporting::control(&server, &["reset-id".into()])
        .await
        .unwrap();
    assert_eq!(reset["removed"], json!(["listing"]));
}

/// The service fails at first: retried with growing waits, clients unaffected.
#[tokio::test]
async fn failed_reports_back_off_and_recover() {
    let dir = tempfile::tempdir().unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let attempts = Arc::new(AtomicUsize::new(0));
    let seen = attempts.clone();
    let (tx, mut times) = mpsc::unbounded_channel();
    tokio::spawn(async move {
        loop {
            let (mut stream, _) = listener.accept().await.unwrap();
            let _ = tx.send(tokio::time::Instant::now());
            // The first four fail, by a closed connection or an error status.
            let answer: &[u8] = match seen.fetch_add(1, Ordering::SeqCst) {
                0 | 2 => continue,
                1 | 3 => b"HTTP/1.1 503 Busy\r\nContent-Length: 0\r\n\r\n",
                _ => b"HTTP/1.1 204 OK\r\nContent-Length: 0\r\n\r\n",
            };
            let mut buf = [0u8; 4096];
            let _ = stream.read(&mut buf).await;
            let _ = stream.write_all(answer).await;
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    });
    let server = server();
    let mut config = reports(&base, &dir.path().join("reporting.json"));
    config.heartbeat.enabled = true;
    server.reporting.set_config(config);
    tokio::spawn(reporting::run_with(
        server.clone(),
        Kind::Heartbeat,
        AT_ONCE,
        Duration::from_millis(100),
    ));
    let mut at = Vec::new();
    for _ in 0..5 {
        at.push(
            tokio::time::timeout(Duration::from_secs(10), times.recv())
                .await
                .expect("the report must be retried")
                .unwrap(),
        );
    }
    irc(&server, "NICK a\r\nUSER a 0 * :a\r\n", " 001 ").await;
    // 100, 200, 400, 800 ms, each moved by up to a tenth.
    for (i, pair) in at.windows(2).enumerate() {
        let least = Duration::from_millis(90 << i);
        assert!(
            pair[1] - pair[0] >= least,
            "wait {i}: {:?}",
            pair[1] - pair[0]
        );
    }
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while server.reporting.status()["heartbeat"]["last_success"].is_null() {
        assert!(tokio::time::Instant::now() < deadline, "never recovered");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let status = server.reporting.status();
    assert_eq!(status["heartbeat"]["failures_in_a_row"], 0);
    let metrics = ferrixd::metrics::render(&server);
    assert!(metrics.contains("ferrixd_reports_total{report=\"heartbeat_failed\"} 4"));
}
