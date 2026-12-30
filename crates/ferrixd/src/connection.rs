//! Per-connection tasks.
//!
//! Each connection is driven by two tasks:
//!  * a **reader** (this function) that frames and parses inbound lines and
//!    dispatches commands, mutating shared state and queueing outbound messages;
//!  * a **writer** that drains the client's bounded SendQ mailbox to the socket.
//!
//! The reader owns the client lifecycle: when its loop ends it runs disconnect
//! cleanup exactly once, then signals the writer to flush and close.
//!
//! DoS controls: a per-IP connection cap, a token-bucket rate
//! limit on inbound commands ("Excess Flood"), and a bounded SendQ that closes a
//! client whose outbound queue overflows.

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use ferrix_protocol::{Limits, Message};
use futures_util::{SinkExt, StreamExt};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::time::Instant;
use tokio_util::codec::{FramedRead, FramedWrite};
use tracing::{debug, info};

use crate::codec::IrcCodec;
use crate::command;
use crate::metrics::Metrics;
use crate::session::Session;
use crate::state::{ClientEntry, LinkRoom, MailboxRx, Outbound, Server};

/// Room for the end of `session`'s multiline batch (its `lines`) on the
/// links it goes out on, `links` when it ended (see
/// [`Session::multiline_links`]). Those can change while it waits (its
/// channel renamed, a member joining from another peer): then the room is
/// for the links it goes out on now, waited for again, each time looked at
/// again once found, until they stay the same or [`LINK_ROOM_WAIT`] has
/// passed (then what room the links it goes out on have free is held, at
/// once). `None` when the connection is killed meanwhile: the batch is not
/// sent then, and the kill's reason stays for the teardown.
/// (`&mut`: a `Session` is not `Sync`, and the wait is held across awaits.)
pub(crate) async fn room_for_multiline_end(
    session: &mut Session,
    entry: &ClientEntry,
    links: Vec<String>,
    lines: usize,
) -> Option<LinkRoom> {
    let server = session.server.clone();
    let wait = async move {
        let deadline = Instant::now() + crate::state::LINK_ROOM_WAIT;
        let mut links = links;
        let mut last = false;
        loop {
            let room = server.room_on_links_until(&links, lines, deadline).await;
            let now = session.multiline_links();
            if now == links || last {
                return room;
            }
            // Past the wait, the room is still for the links it goes out on
            // now: what they have free is held once more, without a wait.
            last = Instant::now() >= deadline;
            drop(room);
            links = now;
        }
    };
    tokio::select! {
        biased;
        () = entry.kill.notified() => None,
        room = wait => Some(room),
    }
}
use crate::wire::Line;

/// How long a streamed reply (see `Session::finish_snapshot`) may take to
/// drain into a client's SendQ before the connection is closed.
const STREAM_TIMEOUT: Duration = Duration::from_secs(60);

/// Shared context handed to every connection.
#[derive(Debug, Clone)]
pub struct ConnContext {
    /// The shared server state.
    pub server: Arc<Server>,
    /// Parser length budgets.
    pub limits: Limits,
    /// Fatal frame length for the codec.
    pub max_line: usize,
    /// How long a connection may remain unregistered before being closed.
    pub registration_timeout: Duration,
    /// Maximum simultaneous connections from one source IP.
    pub max_clients_per_ip: u32,
    /// Bounded SendQ depth (queued lines) before a slow client is dropped.
    pub sendq_lines: usize,
    /// Inbound command burst allowance (token-bucket size).
    pub recv_burst: u32,
    /// Sustained inbound command rate per second (token-bucket refill).
    pub recv_rate: u32,
    /// Inbound lines that may wait for their turn before the client is
    /// disconnected.
    pub recv_queue: usize,
    /// Idle interval after which the server pings a quiet client (and, if the
    /// previous ping went unanswered, disconnects it).
    pub ping_interval: Duration,
}

/// What one line of an open multiline batch costs in the inbound token
/// bucket: a full `max-lines` batch (100) costs as much as 10 commands.
/// Advertised as `ISUPPORT ferrix.chat/MULTILINE-COST`, so clients pace
/// batch lines by it only on a server that charges this.
pub(crate) const MULTILINE_LINE_COST: f64 = 0.1;

/// Bytes of input that may wait for their turn, however few the lines are:
/// this bounds what a connection can make the server hold.
const RECV_QUEUE_BYTES: usize = 256 * 1024;

/// Input that was read and waits for its turn.
#[derive(Default)]
struct Waiting {
    lines: std::collections::VecDeque<bytes::Bytes>,
    bytes: usize,
    /// Why the input ended, once every line before that was handled.
    end: Option<String>,
}

impl Waiting {
    fn push(&mut self, line: bytes::Bytes) {
        self.bytes += line.len();
        self.lines.push_back(line);
    }

    fn pop(&mut self) -> Option<bytes::Bytes> {
        let line = self.lines.pop_front()?;
        self.bytes -= line.len();
        Some(line)
    }
}

/// What a line costs in the inbound token bucket. A line of an open
/// multiline batch costs a fraction of a command: the batch is one message,
/// bounded by its own advertised `max-lines`/`max-bytes`, and a client that
/// honours those must not be slowed down as a flooder.
fn line_cost(session: &Session, line: &[u8], limits: &Limits) -> f64 {
    match Message::parse_with(line, limits) {
        Ok(message) if session.is_multiline_line(&message) || session.is_upload_piece(&message) => {
            MULTILINE_LINE_COST
        }
        _ => 1.0,
    }
}

/// A simple token bucket for inbound-command rate limiting.
struct TokenBucket {
    tokens: f64,
    burst: f64,
    rate: f64,
    last: Instant,
}

impl TokenBucket {
    fn new(burst: u32, rate: u32, now: Instant) -> Self {
        Self {
            tokens: f64::from(burst),
            burst: f64::from(burst),
            rate: f64::from(rate.max(1)),
            last: now,
        }
    }

    /// Refill for elapsed time and try to consume one token.
    #[cfg(test)]
    fn try_consume(&mut self, now: Instant) -> bool {
        self.try_consume_cost(now, 1.0)
    }

    fn refill(&mut self, now: Instant) {
        let elapsed = now.duration_since(self.last).as_secs_f64();
        self.last = now;
        self.tokens = (self.tokens + elapsed * self.rate).min(self.burst);
    }

    /// When there are `cost` tokens (at most the burst), if nothing else is
    /// consumed.
    fn ready_at(&mut self, now: Instant, cost: f64) -> Instant {
        self.refill(now);
        let missing = cost.min(self.burst) - self.tokens;
        if missing <= 0.0 {
            now
        } else {
            now + Duration::from_secs_f64(missing / self.rate)
        }
    }

    /// Consume `cost` tokens once [`Self::ready_at`] has come.
    fn consume(&mut self, now: Instant, cost: f64) {
        self.refill(now);
        self.tokens = (self.tokens - cost).max(0.0);
    }

    /// Refill for elapsed time and try to consume `cost` tokens.
    #[cfg(test)]
    fn try_consume_cost(&mut self, now: Instant, cost: f64) -> bool {
        self.refill(now);
        if self.tokens >= cost {
            self.tokens -= cost;
            true
        } else {
            false
        }
    }
}

/// `peer` with an IPv4-mapped IPv6 address turned into the IPv4 one.
#[must_use]
pub fn canonical_peer(peer: SocketAddr) -> SocketAddr {
    SocketAddr::new(peer.ip().to_canonical(), peer.port())
}

/// Drive a single client connection to completion. `cert_fp` is the SHA-256
/// fingerprint of the client's TLS certificate, if it presented one (SASL
/// EXTERNAL); `None` for plaintext or certless connections. `secure` records
/// whether the transport is TLS (for `RPL_WHOISSECURE`), `kx` the TLS key
/// exchange group it negotiated (post-quantum hybrid or classical).
pub async fn serve<S>(
    stream: S,
    peer: SocketAddr,
    ctx: ConnContext,
    cert_fp: Option<String>,
    secure: bool,
    kx: Option<String>,
) where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let started = Instant::now();
    let _open = ctx.server.open_guard();
    // An IPv4 client on a dual-stack listener arrives as `::ffff:192.0.2.1`.
    // It is the IPv4 address everywhere: limits, bans, blocklists, cloaks.
    let peer = canonical_peer(peer);
    let (read_half, write_half) = tokio::io::split(stream);
    let mut reader = FramedRead::new(read_half, IrcCodec::new(ctx.max_line));
    let writer = FramedWrite::new(write_half, IrcCodec::new(ctx.max_line));

    // Draining for a rolling restart: no new arrivals.
    if ctx.server.is_draining() {
        let bytes = Line::bare()
            .command("ERROR")
            .trailing("Closing Link: this server is restarting, please try another")
            .build();
        turn_away(writer, bytes, &ctx.server).await;
        return;
    }

    // D-Line: refuse a banned IP before doing any further work.
    if let Some(reason) = ctx.server.matches_dline(&crate::mask::ip_text(peer.ip())) {
        info!(event = "connection.rejected", %peer, cause = "dline", "connection rejected: D-Lined");
        let bytes = Line::bare()
            .command("ERROR")
            .trailing(&format!("Closing Link: D-Lined: {reason}"))
            .build();
        turn_away(writer, bytes, &ctx.server).await;
        return;
    }

    // Connection throttle: reject if this IP already has too many connections.
    if !ctx
        .server
        .try_add_connection(peer.ip(), ctx.max_clients_per_ip)
    {
        debug!(event = "connection.rejected", %peer, cause = "per_ip_limit", "connection rejected: per-IP limit reached");
        let bytes = Line::bare()
            .command("ERROR")
            .trailing("Too many connections from your IP")
            .build();
        turn_away(writer, bytes, &ctx.server).await;
        return;
    }

    // DNS blocklists: refuse (or mark) listed addresses before any session
    // state exists. Bounded by per-list timeouts; fails open.
    // The host name is looked up meanwhile. A gateway's own address needs
    // neither.
    let gateway = ctx
        .server
        .is_webirc_gateway_ip(&crate::mask::ip_text(peer.ip()));
    let (listed, host_name) = tokio::join!(
        ctx.server
            .dnsbl
            .check(peer.ip(), gateway, &ctx.server.metrics),
        async {
            if gateway {
                None
            } else {
                ctx.server.host_names.lookup(peer.ip()).await
            }
        }
    );
    let dnsbl_mark = match listed {
        crate::dnsbl::Verdict::Clean => None,
        crate::dnsbl::Verdict::Mark { zone } => Some(zone),
        crate::dnsbl::Verdict::Reject { zone, reason } => {
            info!(event = "connection.rejected", %peer, cause = "dnsbl", %zone, %reason, "connection rejected: DNSBL listing");
            ctx.server.remove_connection(peer.ip());
            let bytes = Line::bare()
                .command("ERROR")
                .trailing(&format!("Closing Link: {reason}"))
                .build();
            turn_away(writer, bytes, &ctx.server).await;
            return;
        }
    };

    Metrics::incr(&ctx.server.metrics.connections_total);

    // Create the client's registry entry and bounded outbound mailbox.
    let id = ctx.server.alloc_id();
    let (entry, rx) = ClientEntry::new(id, crate::mask::ip_text(peer.ip()), ctx.sendq_lines);
    {
        let mut d = entry.data.lock();
        d.secure = secure;
        d.tls_kx = kx;
        d.cert_fingerprint.clone_from(&cert_fp);
        d.dnsbl_mark = dnsbl_mark;
        if let Some(name) = &host_name {
            d.host.clone_from(name);
        }
        d.real_host = host_name;
    }
    let mut writer_task = tokio::spawn(writer_loop(writer, rx, ctx.server.clone()));

    let mut session = Session::new(ctx.server.clone(), entry.clone(), peer, cert_fp);

    let reg_deadline = tokio::time::sleep(ctx.registration_timeout);
    tokio::pin!(reg_deadline);
    let mut bucket = TokenBucket::new(ctx.recv_burst, ctx.recv_rate, started);

    // Idle detection: PING a quiet client, disconnect if it fails to reply.
    let mut ping = tokio::time::interval(ctx.ping_interval);
    ping.tick().await; // consume the immediate first tick
    let mut awaiting_pong = false;
    let mut waiting = Waiting::default();
    let mut closing = ctx.server.closing();

    let reason = loop {
        // The user this connection acts as — itself, or (multiclient) the
        // user it attached to. Server-forced changes are addressed to it.
        let user = session.entry.clone();
        let batch_deadline = session.multiline_deadline();
        // When the next waiting line may be handled.
        let next_cost = waiting
            .lines
            .front()
            .map(|line| line_cost(&session, line, &ctx.limits));
        let next_at = next_cost.map(|cost| bucket.ready_at(Instant::now(), cost));
        if next_at.is_none()
            && let Some(end) = waiting.end.take()
        {
            break end;
        }
        let line = tokio::select! {
            biased;

            // Forced teardown: SendQ overflow, KILL, or K-Line.
            () = entry.kill.notified() => {
                break entry.take_kill_reason().unwrap_or_else(|| "Killed".to_owned());
            }

            // The server stops.
            reason = closing.wait_for(Option::is_some) => {
                break reason
                    .ok()
                    .and_then(|r| r.clone())
                    .unwrap_or_else(|| "Server shutting down".to_owned());
            }

            // An open multiline batch times out on its own clock, whatever
            // else the client sends meanwhile.
            () = async move {
                match batch_deadline {
                    Some(at) => tokio::time::sleep_until(at).await,
                    None => std::future::pending().await,
                }
            } => {
                session.expire_multiline();
                continue;
            }

            // Slot guard: a connection that never registers is closed.
            () = &mut reg_deadline, if !session.registered => {
                // (A delivery has a time limit of its own.)
                if session.awaits_last_delivery() {
                    reg_deadline
                        .as_mut()
                        .reset(tokio::time::Instant::now() + Duration::from_secs(1));
                    continue;
                }
                break "Registration timeout".to_owned();
            }

            // A server-forced nick change (nick reservation), applied here so
            // it runs through this session's ordinary NICK path.
            () = user.nudge.notified() => {
                session.apply_forced_logout();
                session.apply_services_login();
                if let Some(forced) = user.take_forced_nick() {
                    session.apply_forced_nick(forced);
                }
                if let Some(reason) = session.quit.take() {
                    break reason;
                }
                continue;
            }

            // Idle ping / ping-timeout.
            _ = ping.tick() => {
                if awaiting_pong {
                    break "Ping timeout".to_owned();
                }
                if session.registered {
                    entry.send_direct(Line::bare().command("PING").trailing(&ctx.server.info.name).build());
                    awaiting_pong = true;
                }
                continue;
            }

            // The next waiting line has its turn.
            () = async move {
                match next_at {
                    // Without a timer, which takes a millisecond at least.
                    Some(at) if at <= Instant::now() => {}
                    Some(at) => tokio::time::sleep_until(at).await,
                    None => std::future::pending().await,
                }
            } => match waiting.pop() {
                Some(line) => {
                    bucket.consume(Instant::now(), next_cost.unwrap_or(1.0));
                    line
                }
                None => continue,
            },

            // Input is read on while lines wait, so that a client that never
            // stops is told apart from one that sends a burst.
            frame = reader.next(), if waiting.end.is_none() => {
                match frame {
                    Some(Ok(line)) => {
                        awaiting_pong = false; // any inbound traffic clears the ping wait
                        waiting.push(bytes::Bytes::copy_from_slice(&line));
                        if waiting.lines.len() > ctx.recv_queue.max(1)
                            || waiting.bytes > RECV_QUEUE_BYTES
                        {
                            break "Excess Flood".to_owned();
                        }
                    }
                    Some(Err(err)) => waiting.end = Some(format!("Input error: {err}")),
                    None => waiting.end = Some("Connection closed".to_owned()),
                }
                continue;
            }
        };

        let parsed = Message::parse_with(&line, &ctx.limits);
        match parsed {
            Ok(message) => {
                Metrics::incr(&ctx.server.metrics.commands_total);
                if !is_keepalive(&message) {
                    let now = crate::state::now_unix();
                    session.entry.data.lock().last_active = now;
                    session
                        .conn
                        .last_command
                        .store(now, std::sync::atomic::Ordering::Relaxed);
                }
                command::settle(&ctx.server, &message).await;
                // A multiline batch ends: room for it on its links,
                // kept until it is relayed (see `LinkRoom`).
                let room = match session.multiline_end_room(&message) {
                    Some((links, lines)) => {
                        match room_for_multiline_end(&mut session, &entry, links, lines).await {
                            Some(room) => Some(room),
                            // Killed meanwhile: the batch goes nowhere.
                            None => {
                                break entry
                                    .take_kill_reason()
                                    .unwrap_or_else(|| "Killed".to_owned());
                            }
                        }
                    }
                    None => None,
                };
                // A logout forced while the command waited (its
                // account was dropped, say) applies before it runs.
                #[cfg(test)]
                ctx.server.race_hook.call_outer("command");
                session.apply_forced_logout();
                session.apply_services_login();
                // It may have to leave, and does so without.
                if let Some(reason) = session.quit.take() {
                    break reason;
                }
                session.begin_label(&message);
                let label = command::metric_label(&message);
                let started = Instant::now();
                command::dispatch(&mut session, &message);
                drop(room);
                let micros = started.elapsed().as_micros().min(u64::MAX as u128) as u64;
                ctx.server.metrics.commands.observe(label, micros);
                // A login that a central service checks: the answer belongs to
                // the command. This connection reads nothing until it is
                // there, which takes `[external_auth] timeout_secs` at most.
                if let Some(check) = session.take_external_check() {
                    let answer = {
                        let mut run = check.run(&ctx.server);
                        tokio::select! {
                            biased;
                            () = entry.kill.notified() => {
                                break entry
                                    .take_kill_reason()
                                    .unwrap_or_else(|| "Killed".to_owned());
                            }
                            reason = closing.wait_for(Option::is_some) => {
                                break reason
                                    .ok()
                                    .and_then(|r| r.clone())
                                    .unwrap_or_else(|| "Server shutting down".to_owned());
                            }
                            () = &mut reg_deadline, if !session.registered => {
                                break "Registration timeout".to_owned();
                            }
                            answer = &mut run => answer,
                        }
                    };
                    session.finish_external(check, answer);
                    // A `PONG` may be waiting to be read.
                    ping.reset();
                    awaiting_pong = false;
                }
                session.finish_label();
                session.sync_commands();
                // A reply larger than the SendQ goes out as the
                // client reads it; one that cannot drain in time
                // ends the connection like any SendQ overflow.
                if let Some(lines) = session.take_stream() {
                    let conn = session.conn.clone();
                    let drain = tokio::time::timeout(STREAM_TIMEOUT, async move {
                        for line in lines {
                            if !conn.send_direct_wait(line).await {
                                return false;
                            }
                        }
                        true
                    });
                    // A KILL (or K-Line) while the client is slow to
                    // read ends it now, with its own reason.
                    // An open multiline batch keeps its own clock
                    // meanwhile: its TIMEOUT is not held back by
                    // the drain.
                    tokio::pin!(drain);
                    let sent = loop {
                        let batch_deadline = session.multiline_deadline();
                        tokio::select! {
                            sent = &mut drain => break Some(sent),
                            () = entry.kill.notified() => break None,
                            () = async move {
                                match batch_deadline {
                                    Some(at) => tokio::time::sleep_until(at).await,
                                    None => std::future::pending().await,
                                }
                            } => session.expire_multiline(),
                        }
                    };
                    match sent {
                        // The client read the whole reply: the
                        // ticks missed while draining are not an
                        // unanswered ping.
                        Some(Ok(true)) => {
                            ping.reset();
                            awaiting_pong = false;
                        }
                        Some(_) => break "SendQ exceeded".to_owned(),
                        None => {
                            break entry
                                .take_kill_reason()
                                .unwrap_or_else(|| "Killed".to_owned());
                        }
                    }
                }
            }
            Err(
                ferrix_protocol::parser::ParseError::TagsTooLong { .. }
                | ferrix_protocol::parser::ParseError::BodyTooLong { .. },
            ) => {
                // Over-long input is refused, never relayed.
                session.numeric(
                    crate::numeric::ERR_INPUTTOOLONG,
                    &[],
                    Some("Input line was too long"),
                );
            }
            Err(ferrix_protocol::parser::ParseError::InvalidUtf8 { .. }) => {
                // UTF8ONLY: refuse the line visibly (IRCv3 utf8only).
                let verb = command_of(&line);
                // The utf8only spec mandates this FAIL whatever the
                // client negotiated.
                session.send(
                    Line::server(&ctx.server.info.name)
                        .command("FAIL")
                        .param(&verb)
                        .param("INVALID_UTF8")
                        .trailing("Message rejected: not UTF-8"),
                );
            }
            Err(ferrix_protocol::parser::ParseError::InvalidCommand) => {
                // A command token that is not a valid verb (e.g. with
                // `_` or digits) is still an unknown command: answer
                // 421, labeled when the client asked for a label.
                if let Some((verb, stand_in)) = unknown_command_stand_in(&line)
                    && let Ok(message) = Message::parse_with(&stand_in, &ctx.limits)
                {
                    session.begin_label(&message);
                    session.numeric(
                        crate::numeric::ERR_UNKNOWNCOMMAND,
                        &[&verb],
                        Some("Unknown command"),
                    );
                    session.end_label();
                }
            }
            Err(err) => debug!(%peer, %err, "ignoring malformed line"),
        }
        if let Some(reason) = session.quit.take() {
            break reason;
        }
    };

    // Attribute the disconnect for metrics.
    match reason.as_str() {
        "SendQ exceeded" => Metrics::incr(&ctx.server.metrics.sendq_drops_total),
        "Excess Flood" => {
            Metrics::incr(&ctx.server.metrics.flood_disconnects_total);
            ctx.server.snotice(
                crate::oper::Watch::Flood,
                &format!("{} disconnected for flooding", entry.real_hostmask()),
            );
        }
        "Registration timeout" => Metrics::incr(&ctx.server.metrics.registration_timeouts_total),
        _ => {}
    }

    let user = session.entry.clone();
    let attached = !Arc::ptr_eq(&user, &entry);
    if attached {
        // Another device of a multiclient user left: the user stays unless
        // this was its last connection.
        let remaining = user.detach(entry.id);
        ctx.server.after_connection_left(&user, remaining, &reason);
    } else if ctx.server.user_outlives_connection(&user) {
        // The user's own connection left, but other devices (or always-on)
        // keep it present.
        let remaining = user.mark_primary_closed();
        ctx.server.after_connection_left(&user, remaining, &reason);
    } else {
        // RFC 2811 nick delay: an involuntary departure holds the nick so
        // nobody can take it over before its owner reconnects.
        if reason == "Ping timeout" {
            let (nick, account, registered) = {
                let d = entry.data.lock();
                (d.nick.clone(), d.account.clone(), d.registered)
            };
            if registered {
                ctx.server
                    .hold_departed_nick(&nick, account.as_deref(), true);
            }
        }
        // Exactly-once cleanup: withdraw from linked peers, leave channels,
        // broadcast QUIT, release the nick.
        ctx.server.teardown_user(&entry, &reason);
    }
    ctx.server.remove_connection(peer.ip());

    // Ask the writer to flush queued messages, emit a final ERROR, and close.
    let farewell = Line::bare()
        .command("ERROR")
        .trailing(&format!("Closing link: {reason}"))
        .build();
    entry.close(farewell);
    drop(session);
    // Give the writer a moment to flush; if the socket is wedged (the reason we
    // may be here), abort it rather than hang forever.
    if tokio::time::timeout(Duration::from_secs(2), &mut writer_task)
        .await
        .is_err()
    {
        writer_task.abort();
    }

    info!(event = "connection.closed", %peer, elapsed = ?started.elapsed(), %reason, "connection finished");
}

/// Tell a connection that is refused why, and close it.
async fn turn_away<W>(
    mut writer: FramedWrite<W, IrcCodec>,
    bytes: bytes::Bytes,
    server: &crate::state::Server,
) where
    W: AsyncWrite + Unpin,
{
    let unsent = send_counted(&mut writer, bytes, server).await.err();
    finish(writer, unsent, server).await;
}

/// Write a line. It is counted once written, so a queue nobody reads is not
/// mistaken for throughput. The error is the length of an unsent line.
async fn send_counted<W>(
    writer: &mut FramedWrite<W, IrcCodec>,
    bytes: bytes::Bytes,
    server: &crate::state::Server,
) -> Result<(), u64>
where
    W: AsyncWrite + Unpin,
{
    let len = bytes.len() as u64;
    writer.send(bytes).await.map_err(|_| len)?;
    server.metrics.note_line_sent(len);
    Ok(())
}

/// Best-effort graceful shutdown (flush + TLS `close_notify`). The flush can
/// still deliver a line whose first write failed.
async fn finish<W>(
    mut writer: FramedWrite<W, IrcCodec>,
    unsent: Option<u64>,
    server: &crate::state::Server,
) where
    W: AsyncWrite + Unpin,
{
    if let (Ok(()), Some(len)) = (writer.close().await, unsent) {
        server.metrics.note_line_sent(len);
    }
}

/// Drain the mailbox to the socket until it closes or a `Close` is processed.
async fn writer_loop<W>(
    mut writer: FramedWrite<W, IrcCodec>,
    mut rx: MailboxRx,
    server: std::sync::Arc<crate::state::Server>,
) where
    W: AsyncWrite + Unpin,
{
    let mut unsent = None;
    while let Some(message) = rx.recv().await {
        let (bytes, last) = match message {
            Outbound::Line(bytes) => (bytes, false),
            Outbound::Close(bytes) => (bytes, true),
        };
        unsent = send_counted(&mut writer, bytes, &server).await.err();
        if last || unsent.is_some() {
            break;
        }
    }
    finish(writer, unsent, &server).await;
}

/// The (upper-cased) command of a raw line that failed to parse, or `*`:
/// skips the tag section and the source, then takes the first word if it is
/// a plausible command name.
/// Whether a client sends `message` by itself, with nobody there.
fn is_keepalive(message: &Message<'_>) -> bool {
    use ferrix_protocol::Command;
    matches!(message.command, Command::Named(name)
        if name.eq_ignore_ascii_case("PING") || name.eq_ignore_ascii_case("PONG"))
}

fn command_of(line: &[u8]) -> String {
    let mut words = line
        .split(|b| *b == b' ')
        .filter(|w| !w.is_empty())
        .skip_while(|w| w.first() == Some(&b'@'));
    let first = words.next().unwrap_or_default();
    let verb = if first.first() == Some(&b':') {
        words.next().unwrap_or_default()
    } else {
        first
    };
    if !verb.is_empty() && verb.len() <= 32 && verb.iter().all(u8::is_ascii_alphanumeric) {
        String::from_utf8_lossy(verb).to_ascii_uppercase()
    } else {
        "*".to_owned()
    }
}

/// For a line whose command token is not a valid verb: that token, and a
/// copy of the line with the token replaced by a stand-in verb, so the rest
/// (tags such as `label`) parses normally. `None` if the token is not a
/// plausible command (printable ASCII, at most 64 bytes).
fn unknown_command_stand_in(line: &[u8]) -> Option<(String, Vec<u8>)> {
    let mut pos = 0;
    let skip_word = |pos: &mut usize| {
        while line.get(*pos).is_some_and(|b| *b != b' ') {
            *pos += 1;
        }
        while line.get(*pos) == Some(&b' ') {
            *pos += 1;
        }
    };
    if line.first() == Some(&b'@') {
        skip_word(&mut pos);
    }
    if line.get(pos) == Some(&b':') {
        skip_word(&mut pos);
    }
    let start = pos;
    let end = line[start..]
        .iter()
        .position(|b| *b == b' ')
        .map_or(line.len(), |i| start + i);
    let token = &line[start..end];
    if token.is_empty() || token.len() > 64 || !token.iter().all(u8::is_ascii_graphic) {
        return None;
    }
    let mut stand_in = Vec::with_capacity(line.len());
    stand_in.extend_from_slice(&line[..start]);
    stand_in.extend_from_slice(b"UNKNOWN");
    stand_in.extend_from_slice(&line[end..]);
    Some((String::from_utf8_lossy(token).into_owned(), stand_in))
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod command_of_tests {
    use super::command_of;

    #[test]
    fn finds_the_command_of_a_raw_line() {
        assert_eq!(command_of(b"PRIVMSG bar hi\xaa"), "PRIVMSG");
        assert_eq!(command_of(b"@a=b :n!u@h privmsg #c :x"), "PRIVMSG");
        assert_eq!(command_of(b"\xff\xfe"), "*");
    }

    #[test]
    fn unknown_command_tokens_get_a_stand_in() {
        let (verb, line) = super::unknown_command_stand_in(b"@label=x NON_EXISTENT a b").unwrap();
        assert_eq!(verb, "NON_EXISTENT");
        assert_eq!(line, b"@label=x UNKNOWN a b");
        assert!(super::unknown_command_stand_in(b"@label=x").is_none());
    }
}

#[cfg(test)]
mod token_bucket_tests {
    use super::{MULTILINE_LINE_COST, TokenBucket};
    use std::time::Duration;
    use tokio::time::Instant;

    #[test]
    fn plain_lines_drain_the_burst() {
        let now = Instant::now();
        let mut bucket = TokenBucket::new(20, 10, now);
        for _ in 0..20 {
            assert!(bucket.try_consume(now));
        }
        assert!(!bucket.try_consume(now));
        assert!(bucket.try_consume(now + Duration::from_millis(100)));
    }

    #[test]
    fn multiline_batch_lines_are_cheap() {
        let now = Instant::now();
        let mut bucket = TokenBucket::new(20, 10, now);
        // A full 100-line multiline batch fits in half the burst.
        for _ in 0..100 {
            assert!(bucket.try_consume_cost(now, MULTILINE_LINE_COST));
        }
        assert!(bucket.try_consume(now));
    }
}

/// What comes in between the steps of a connection.
#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod race_tests {
    use super::*;
    use crate::test_secret::pw;
    use base64::Engine as _;
    use std::sync::atomic::{AtomicBool, Ordering};
    use tokio::io::{AsyncReadExt, AsyncWriteExt, DuplexStream};

    /// The hash of their password, made once: it takes long.
    fn hash() -> &'static str {
        static HASH: std::sync::OnceLock<String> = std::sync::OnceLock::new();
        HASH.get_or_init(|| crate::account::AccountStore::hash_password_random(pw("bob")).unwrap())
    }

    /// A server with the configured accounts `names` (password: `pw("bob")`).
    fn server(names: &[&str], more: &str) -> Arc<Server> {
        let server = Server::new(crate::state::ServerInfo {
            name: "irc.a".to_owned(),
            sid: "1AA".to_owned(),
            network: "n".to_owned(),
            description: "test server".into(),
            icon: None,
            version: "v".to_owned(),
            created: "c".to_owned(),
            casemapping: crate::casemap::CaseMapping::Ascii,
            chantypes: "#&+".to_owned(),
            motd: Vec::new(),
            history_len: 10,
            history_max_targets: 1000,
            max_channels: 50,
            cloak_key: None,
            sts: None,
        });
        configure(&server, names, more);
        server
    }

    fn configure(server: &Server, names: &[&str], more: &str) {
        let accounts: String = names
            .iter()
            .map(|n| {
                format!(
                    "[[accounts]]\nname = \"{n}\"\npassword_hash = \"{}\"\n",
                    hash()
                )
            })
            .collect();
        let config = crate::config::Config::from_toml(&format!(
            "[server]\nname = \"irc.a\"\nnetwork = \"n\"\ntls_bind = \"127.0.0.1:0\"\n\
             [tls]\nself_signed_dev = true\n{accounts}{more}"
        ));
        server.apply_config(&config.unwrap()).unwrap();
    }

    fn required(on: bool) -> String {
        format!("[account_registration]\nmin_password_length = 1\nrequired = {on}\n")
    }

    /// `does` it when the server gets to `point`, once. What is returned says
    /// whether that was so.
    fn at(
        server: &Arc<Server>,
        point: &'static str,
        does: impl Fn(&Arc<Server>) + Send + 'static,
    ) -> Arc<AtomicBool> {
        let (weak, done) = (Arc::downgrade(server), Arc::new(AtomicBool::new(false)));
        let came = done.clone();
        *server.race_hook.0.lock() = Some(Box::new(move |here| {
            if here == point && !done.swap(true, Ordering::SeqCst) {
                does(&weak.upgrade().unwrap());
            }
        }));
        came
    }

    fn context(server: &Arc<Server>) -> ConnContext {
        ConnContext {
            server: server.clone(),
            limits: Limits::default(),
            max_line: 16 * 1024,
            registration_timeout: Duration::from_secs(60),
            max_clients_per_ip: 100,
            sendq_lines: 1024,
            recv_burst: 100,
            recv_rate: 100,
            recv_queue: 100,
            ping_interval: Duration::from_secs(60),
        }
    }

    struct Client(DuplexStream);

    impl Client {
        fn new(server: &Arc<Server>) -> Self {
            let (client, stream) = tokio::io::duplex(64 * 1024);
            let ctx = context(server);
            let peer = SocketAddr::from(([127, 0, 0, 1], 1));
            tokio::spawn(serve(stream, peer, ctx, None, false, None));
            Self(client)
        }

        async fn send(&mut self, lines: &[&str]) {
            for line in lines {
                let line = format!("{line}\r\n");
                self.0.write_all(line.as_bytes()).await.unwrap();
            }
        }

        /// All up to the line with `needle` in it, or until it is closed.
        async fn until(&mut self, needle: &str) -> String {
            let mut got = Vec::new();
            let read = async {
                while let Ok(byte) = self.0.read_u8().await {
                    got.push(byte);
                    if byte == b'\n' && String::from_utf8_lossy(&got).contains(needle) {
                        break;
                    }
                }
            };
            let done = tokio::time::timeout(Duration::from_secs(20), read).await;
            let got = String::from_utf8(got).unwrap();
            assert!(done.is_ok(), "no {needle}: {got}");
            got
        }

        /// Log in to `account`, before the nick is known or after.
        async fn login(server: &Arc<Server>, account: &str, caps: &str, nick_first: bool) -> Self {
            let mut client = Self::new(server);
            let plain = base64::engine::general_purpose::STANDARD
                .encode(format!("{account}\0{account}\0{}", pw("bob")));
            client.send(&[&format!("CAP REQ :sasl {caps}")]).await;
            client.until(" ACK ").await;
            let nick = [&*format!("NICK {account}"), "USER u 0 * :r"];
            if nick_first {
                client.send(&nick).await;
            }
            client.send(&["AUTHENTICATE PLAIN"]).await;
            client.until("AUTHENTICATE +").await;
            client.send(&[&format!("AUTHENTICATE {plain}")]).await;
            client.until(" 903 ").await;
            if !nick_first {
                client.send(&nick).await;
            }
            client
        }

        async fn connected(server: &Arc<Server>, account: &str, caps: &str) -> Self {
            let mut client = Self::login(server, account, caps, false).await;
            client.send(&["CAP END", "PING :there"]).await;
            let got = client.until("PONG").await;
            assert!(got.contains(" 001 "), "{got}");
            client
        }
    }

    /// What a connection needs at times (a request to a login service, TLS
    /// included) is not part of the task that each one has as long as it
    /// lasts.
    #[tokio::test]
    async fn the_task_of_a_connection_stays_small() {
        let server = server(&[], "");
        let (_client, stream) = tokio::io::duplex(1024);
        let peer = SocketAddr::from(([127, 0, 0, 1], 1));
        let task = serve(stream, peer, context(&server), None, false, None);
        let size = std::mem::size_of_val(&task);
        assert!(size < 8 * 1024, "{size} bytes");
    }

    /// An account that goes while a connection registers with it lets nobody
    /// in, and nobody is logged in to it.
    #[tokio::test]
    async fn an_account_that_ends_while_registering_does_not_count() {
        for on in [true, false] {
            for registered in [true, false] {
                for nick_first in [true, false] {
                    let config = required(on);
                    let server = server(if registered { &[] } else { &["bob"] }, &config);
                    if registered {
                        let accounts = &server.accounts;
                        accounts.register("bob", pw("bob"), None, None).unwrap();
                    }
                    let mut bob = Client::login(&server, "bob", "", nick_first).await;
                    let came = at(&server, "register", move |server| {
                        if registered {
                            assert!(server.drop_account("bob", None, true));
                        } else {
                            configure(server, &[], &config);
                        }
                    });
                    bob.send(&["CAP END"]).await;
                    let case = format!("{on} {registered} {nick_first}");
                    if on {
                        let got = bob.until("ERROR ").await;
                        assert!(got.contains(" 901 "), "{case}: {got}");
                        assert!(got.contains("FAIL * ACCOUNT_REQUIRED"), "{case}: {got}");
                        assert!(!got.contains(" 001 "), "{case}: {got}");
                    } else {
                        // A guest from the start.
                        let got = bob.until(" 001 ").await;
                        assert!(got.contains(" 901 "), "{case}: {got}");
                        bob.send(&["PING :there"]).await;
                        let got = bob.until("PONG").await;
                        assert!(!got.contains(" 901 "), "{case}: {got}");
                        let user = server.find_client("bob").unwrap();
                        assert_eq!(user.data.lock().account, None, "{case}");
                    }
                    assert!(came.load(Ordering::SeqCst), "{case}");
                }
            }
        }
    }

    /// The last device leaves just when the account goes: nobody is left to
    /// notice, so the always-on user must not stay.
    #[tokio::test]
    async fn an_always_on_user_does_not_outlive_the_account_while_detaching() {
        for kill in [false, true] {
            let config = format!(
                "{}[multiclient]\nenabled = true\nalways_on = true\n",
                required(true)
            );
            let server = server(&["bob"], &config);
            let mut bob = Client::connected(&server, "bob", "").await;
            let came = at(&server, "detach", move |server| {
                if kill {
                    server.find_client("bob").unwrap().request_kill("Killed");
                } else {
                    configure(server, &[], &config);
                }
            });
            bob.send(&["QUIT"]).await;
            bob.until("ERROR ").await;
            assert!(came.load(Ordering::SeqCst));
            assert_eq!(server.client_count(), 0, "{kill}");
        }
    }

    /// A user that has to leave does so before another device is one of
    /// theirs: that one is told nothing any more, and must not stay.
    #[tokio::test]
    async fn no_device_joins_a_user_that_is_leaving() {
        for logged_out in [true, false] {
            joining_a_user_that_is_leaving(logged_out).await;
        }
    }

    async fn joining_a_user_that_is_leaving(logged_out: bool) {
        let config = format!("{}[multiclient]\nenabled = true\n", required(true));
        let server = server(&["bob"], &config);
        let mut phone = Client::connected(&server, "bob", "").await;
        let mut laptop = Client::login(&server, "bob", "", false).await;
        let came = at(&server, "attach", move |server| {
            // What `Session::leave_without_account` does, or a `KILL`.
            let bob = server.find_client("bob").unwrap();
            if logged_out {
                bob.data.lock().account = None;
            }
            bob.request_kill("Account required");
        });
        laptop.send(&["CAP END", "PING :there"]).await;
        phone.until("ERROR ").await;
        let got = laptop.until("PONG").await;
        assert!(!got.contains(" 001 "), "{got}");
        assert!(came.load(Ordering::SeqCst));
        // The account is still there: the laptop gets in on its own.
        laptop.send(&["NICK bob"]).await;
        laptop.until(" 001 ").await;
        let bob = server.find_client("bob").unwrap();
        assert!(!bob.was_killed());
        assert_eq!(bob.live_connections(), 1);
        assert_eq!(bob.data.lock().account.as_deref(), Some("bob"));
        assert_eq!(server.client_count(), 1);
    }

    /// The account is deleted and somebody else registers it. A device that
    /// logged in to the old one is none of its new owner's, nor is a new one
    /// of the old owner's, whenever that happens.
    #[tokio::test]
    async fn a_device_joins_only_a_user_of_the_very_same_account() {
        let config = format!("{}[multiclient]\nenabled = true\n", required(false));
        let register = |server: &Arc<Server>| {
            let accounts = &server.accounts;
            accounts.register("bob", pw("bob"), None, None).unwrap();
        };
        // The old owner's device comes while the new owner is there: they
        // are by the time it chooses, or once it has.
        for point in ["register", "attach"] {
            let server = server(&[], &config);
            register(&server);
            let _online = Client::connected(&server, "bob", "").await;
            let mut old = Client::login(&server, "bob", "", false).await;
            let bob = server.find_client("bob").unwrap();
            let came = at(&server, point, move |server| {
                assert!(server.drop_account("bob", None, true));
                std::thread::sleep(Duration::from_millis(5));
                register(server);
                // The user is the new owner's by now.
                let user = server.find_client("bob").unwrap();
                user.log_in(
                    crate::state::Login {
                        account: "bob".to_owned(),
                        key: server.accounts.info("bob").map(|i| i.key),
                        began: server.config_removals(),
                    },
                    |_| true,
                );
            });
            old.send(&["CAP END", "PING :there"]).await;
            let got = old.until("PONG").await;
            assert!(came.load(Ordering::SeqCst), "{point}");
            assert!(!got.contains(" 001 "), "{point}: {got}");
            assert_eq!(bob.live_connections(), 1, "{point}");
        }
        // The new owner's device comes while the old owner is still there.
        let server = server(&[], &config);
        register(&server);
        let _online = Client::connected(&server, "bob", "").await;
        let bob = server.find_client("bob").unwrap();
        bob.data.lock().account_key = Some(1.into());
        let mut new = Client::login(&server, "bob", "", false).await;
        new.send(&["CAP END", "PING :there"]).await;
        let got = new.until("PONG").await;
        assert!(!got.contains(" 001 "), "{got}");
        assert_eq!(bob.live_connections(), 1);
        // One of the same account still joins.
        let key = server.accounts.info("bob").map(|i| i.key);
        bob.data.lock().account_key = key;
        let _second = Client::connected(&server, "bob", "").await;
        assert_eq!(bob.live_connections(), 2);
    }

    /// The logout is for the login that ended. Who has just logged in to
    /// another account is not logged out of that one.
    #[tokio::test]
    async fn a_logout_does_not_hit_a_login_made_since() {
        for from_config in [true, false] {
            let config = required(true);
            let server = server(
                if from_config {
                    &["bob", "eve"]
                } else {
                    &["eve"]
                },
                &config,
            );
            if !from_config {
                let accounts = &server.accounts;
                accounts.register("bob", pw("bob"), None, None).unwrap();
            }
            let mut bob = Client::connected(&server, "bob", "").await;
            let user = server.find_client("bob").unwrap();
            // The new login is checked; now the old account goes.
            let came = at(&server, "login", move |server| {
                if from_config {
                    configure(server, &["eve"], &config);
                } else {
                    assert!(server.drop_account("bob", None, true));
                }
                assert!(server.find_client("bob").unwrap().logout_pending());
            });
            bob.send(&["AUTHENTICATE PLAIN"]).await;
            bob.until("AUTHENTICATE +").await;
            let plain = base64::engine::general_purpose::STANDARD
                .encode(format!("eve\0eve\0{}", pw("bob")));
            bob.send(&[&format!("AUTHENTICATE {plain}"), "PING :there"])
                .await;
            let got = bob.until("PONG").await;
            assert!(came.load(Ordering::SeqCst));
            assert!(got.contains(" 903 ") && !got.contains(" 901 "), "{got}");
            assert_eq!(user.data.lock().account.as_deref(), Some("eve"));
            assert!(!user.logout_pending());
        }
    }

    /// Nobody is logged in to an account they did not register or verify,
    /// only because it has the name by then.
    #[tokio::test]
    async fn a_registration_does_not_log_in_to_another_account_of_the_name() {
        let pending = |code: &str| crate::account::PendingVerification {
            code_hash: crate::verify::hash_code(code),
            expires_ms: crate::state::now_millis() + 60_000,
            new_email: None,
        };
        let register = move |server: &Arc<Server>, code: Option<&str>| {
            let mail = Some("bob@example.org".to_owned());
            let accounts = &server.accounts;
            accounts
                .register("bob", pw("bob"), mail, code.map(pending))
                .unwrap();
        };
        for (point, verify) in [("login", false), ("login", true), ("code", true)] {
            for then in ["stays", "gone", "another", "configured"] {
                let case = format!("{point} {verify} {then}");
                let server = server(&[], &required(false));
                if verify {
                    register(&server, Some("111111"));
                }
                let mut guest = Client::new(&server);
                guest
                    .send(&[
                        "CAP REQ :standard-replies",
                        "NICK guest",
                        "USER guest 0 * :x",
                        "CAP END",
                        "PING :there",
                    ])
                    .await;
                guest.until("PONG").await;
                let came = at(&server, point, move |server| match then {
                    "stays" => {}
                    "configured" => configure(server, &["bob"], &required(false)),
                    _ => {
                        assert!(server.drop_account("bob", None, true));
                        std::thread::sleep(Duration::from_millis(5));
                        if then == "another" {
                            register(server, Some("222222"));
                        }
                    }
                });
                let ask = if verify {
                    "VERIFY bob 111111"
                } else {
                    "REGISTER bob * secret"
                };
                guest.send(&[ask, "PING :there"]).await;
                let got = guest.until("PONG").await;
                assert!(came.load(Ordering::SeqCst), "{case}");
                let user = server.find_client("guest").unwrap();
                let account = user.data.lock().account.clone();
                if then == "stays" {
                    assert!(got.contains(" SUCCESS bob "), "{case}: {got}");
                    assert_eq!(account.as_deref(), Some("bob"), "{case}");
                    assert!(server.accounts.info("bob").unwrap().verified, "{case}");
                    continue;
                }
                assert!(!got.contains(" SUCCESS "), "{case}: {got}");
                let command = ask.split(' ').next().unwrap();
                assert!(got.contains(&format!("FAIL {command} ")), "{case}: {got}");
                assert_eq!(account, None, "{case}");
                if then == "another" {
                    let now = server.accounts.info("bob").unwrap();
                    assert!(!now.verified, "{case}: not by the code of the one before");
                }
            }
        }
    }

    /// Whose account goes while they log in is not told that they are logged
    /// in, and stays logged in to the one before, if there was one.
    #[tokio::test]
    async fn a_login_fails_if_its_account_goes_meanwhile() {
        for before in [false, true] {
            for then in ["gone", "another", "configured"] {
                let case = format!("{before} {then}");
                let server = server(&["eve"], &required(false));
                let register = |server: &Arc<Server>| {
                    let accounts = &server.accounts;
                    accounts.register("bob", pw("bob"), None, None).unwrap();
                };
                register(&server);
                let mut client = if before {
                    Client::connected(&server, "eve", "").await
                } else {
                    let mut guest = Client::new(&server);
                    guest
                        .send(&["CAP REQ :sasl", "NICK eve", "USER eve 0 * :x", "CAP END"])
                        .await;
                    guest.until(" 001 ").await;
                    guest
                };
                let came = at(&server, "login", move |server| {
                    if then == "configured" {
                        return configure(server, &["eve", "bob"], &required(false));
                    }
                    assert!(server.drop_account("bob", None, true));
                    if then == "another" {
                        std::thread::sleep(Duration::from_millis(5));
                        register(server);
                    }
                });
                client.send(&["AUTHENTICATE PLAIN"]).await;
                client.until("AUTHENTICATE +").await;
                let plain = base64::engine::general_purpose::STANDARD
                    .encode(format!("bob\0bob\0{}", pw("bob")));
                client
                    .send(&[&format!("AUTHENTICATE {plain}"), "PING :there"])
                    .await;
                let got = client.until("PONG").await;
                assert!(came.load(Ordering::SeqCst), "{case}");
                assert!(got.contains(" 904 "), "{case}: {got}");
                for not in [" 900 ", " 901 ", " 903 "] {
                    assert!(!got.contains(not), "{case}: {got}");
                }
                let user = server.find_client("eve").unwrap();
                let account = user.data.lock().account.clone();
                assert_eq!(account.as_deref(), before.then_some("eve"), "{case}");
            }
        }
    }

    /// Registrations whose time is up are deleted one after the other. Whoever
    /// has one of the names by its turn keeps it.
    #[test]
    fn the_end_of_a_registration_spares_its_successor() {
        let server = server(&[], &required(false));
        for name in ["bob", "eve"] {
            let pending = crate::account::PendingVerification {
                code_hash: crate::verify::hash_code("111111"),
                expires_ms: 1,
                new_email: None,
            };
            let mail = Some("x@example.org".to_owned());
            let accounts = &server.accounts;
            accounts.register(name, pw("bob"), mail, None).unwrap();
            accounts.update_managed(name, |r| {
                r.verified = false;
                r.pending = Some(pending.clone());
            });
        }
        let came = at(&server, "dropped", |server| {
            // (Either may be the first.)
            for name in ["bob", "eve"] {
                if server.accounts.exists(name) {
                    assert!(server.drop_account(name, None, true));
                    std::thread::sleep(Duration::from_millis(5));
                    let accounts = &server.accounts;
                    accounts.register(name, "new", None, None).unwrap();
                }
            }
        });
        assert_eq!(server.expire_unverified_accounts(), 1);
        assert!(came.load(Ordering::SeqCst));
        assert_eq!(server.accounts.names().len(), 1);
    }

    /// Nor does deleting an account log out who has registered its name
    /// again by the time that the logins are looked at.
    #[tokio::test]
    async fn deleting_an_account_spares_its_successor() {
        let server = server(&[], &required(true));
        let register = |server: &Arc<Server>, name: &str| {
            let accounts = &server.accounts;
            accounts.register(name, pw("bob"), None, None).unwrap();
        };
        register(&server, "bob");
        let mut old = Client::connected(&server, "bob", "").await;
        register(&server, "eve");
        let mut new = Client::connected(&server, "eve", "").await;
        let came = at(&server, "dropped", move |server| {
            std::thread::sleep(Duration::from_millis(5));
            register(server, "bob");
            // Eve's connection is the new owner's.
            let user = server.find_client("eve").unwrap();
            user.log_in(
                crate::state::Login {
                    account: "bob".to_owned(),
                    key: server.accounts.info("bob").map(|i| i.key),
                    began: server.config_removals(),
                },
                |_| true,
            );
        });
        assert!(server.drop_account("bob", None, true));
        assert!(came.load(Ordering::SeqCst));
        let got = old.until("ERROR ").await;
        assert!(got.contains("FAIL * ACCOUNT_REQUIRED"), "{got}");
        new.send(&["PING :there"]).await;
        let got = new.until("PONG").await;
        assert!(!got.contains(" 901 "), "{got}");
    }

    /// Who has to leave because the account is gone does not get to run the
    /// command that was waiting.
    #[tokio::test]
    async fn a_waiting_command_does_not_run_after_the_refusal() {
        for on in [true, false] {
            let config = required(on);
            let server = server(&["bob"], &config);
            let mut bob = Client::connected(&server, "bob", "").await;
            let came = at(&server, "command", move |server| {
                configure(server, &[], &config);
            });
            bob.send(&["REGISTER bob * secret", "PING :there"]).await;
            let got = bob.until(if on { "ERROR " } else { "PONG" }).await;
            assert!(got.contains(" 901 "), "{got}");
            assert_eq!(got.contains("FAIL * ACCOUNT_REQUIRED"), on, "{got}");
            // (Where guests may stay, it is an ordinary command of one.)
            assert_eq!(got.contains("REGISTER SUCCESS"), !on, "{got}");
            assert_eq!(server.accounts.info("bob").is_some(), !on);
            assert!(came.load(Ordering::SeqCst));
        }
    }

    /// The replies to a labeled command are held back until it is done. What
    /// is announced meanwhile overtakes them, but the client ends up with
    /// what is true.
    #[tokio::test]
    async fn a_labeled_isupport_list_is_not_the_last_word_if_it_is_out_of_date() {
        for caps in ["", " draft/extended-isupport"] {
            for on in [true, false] {
                for changes in [1, 2] {
                    for early in [true, false] {
                        let case = format!("{caps} {on} {changes} {early}");
                        let caps = format!("labeled-response batch{caps}");
                        let server = server(&["bob"], &required(on));
                        let mut bob = if early {
                            Client::login(&server, "bob", &caps, false).await
                        } else {
                            Client::connected(&server, "bob", &caps).await
                        };
                        let came = at(&server, "list", move |server| {
                            for change in 0..changes {
                                configure(server, &["bob"], &required(on ^ (change == 0)));
                            }
                        });
                        let ask = if early { "CAP END" } else { "VERSION" };
                        bob.send(&[&format!("@label=x {ask}"), "PING :there"]).await;
                        let got = bob.until("PONG").await;
                        assert!(got.contains(" CHANTYPES="), "{case}: {got}");
                        let last = got
                            .rfind("draft/ACCOUNTREQUIRED")
                            .is_some_and(|at| !got[..at].ends_with('-'));
                        let now = server.registration.account_required();
                        assert_eq!(now, on ^ (changes == 1));
                        assert_eq!(last, now, "{case}: {got}");
                        assert!(came.load(Ordering::SeqCst), "{case}");
                    }
                }
            }
        }
    }
}
